//! `Config::x87_splits` (`VMMATE_X86_X87_SPLITS=1`): where a block's x87
//! groups (maximal runs of adjacent x87 instructions, what a double run can take) end, weighted
//! by how often the block runs. Diagnostic only: the translator records each block's shape
//! here, and the block's code bumps its entry counter at its first x87 group and a histogram of
//! MXCSR's controls and SW.PE at every group's start (X16/X17 only, no flags). The translation
//! cache is off with the switch (the code embeds these counters' addresses).

use super::a64::ZR;
use super::{Inst, Op, ST, Tr, X16, X17, class, class_of};
use crate::state::off;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// What ends an x87 group: the instruction after its last x87 instruction.
pub const CAUSES: [&str; 6] = ["sse_float", "sse_move", "int", "branch", "other", "end"];
const SSE_FLOAT: usize = 0;
const SSE_MOVE: usize = 1;
const INT: usize = 2;
const BRANCH: usize = 3;
const OTHER: usize = 4;
/// The group runs to the block's last translated instruction (the block cap or a cut).
const END: usize = 5;

/// One block's x87 groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shape {
    /// x87 instructions in the block.
    pub x87: u32,
    pub groups: u32,
    /// Group ends by cause ([`CAUSES`]).
    pub ends: [u32; 6],
    /// x87 instructions in the groups each cause ended.
    pub x87_by_end: [u32; 6],
    /// Gaps between two groups made of SSE instructions only (what a joint run would join).
    pub sse_gaps: u32,
    /// x87 instructions in the groups after such a gap.
    pub sse_gap_x87: u32,
    /// Gaps between two groups with an integer instruction and no branch (G1's case).
    pub int_gaps: u32,
}

fn cause(i: &Inst) -> usize {
    match class_of(i) {
        class::SSE if crate::interp::touches_mxcsr(i.op) => SSE_FLOAT,
        class::SSE => SSE_MOVE,
        class::INT | class::STRING => INT,
        class::BRANCH => BRANCH,
        _ => OTHER,
    }
}

/// The x87 groups of a block's translated instructions (threaded ones left out).
pub fn shape(insts: &[&Inst]) -> Shape {
    let x87 = |k: usize| matches!(insts[k].op, Op::X87(_));
    let mut s = Shape::default();
    let mut k = 0;
    let mut prev_end: Option<usize> = None;
    while k < insts.len() {
        if !x87(k) {
            k += 1;
            continue;
        }
        let a = k;
        while k < insts.len() && x87(k) {
            k += 1;
        }
        let n = (k - a) as u32;
        if let Some(b) = prev_end {
            let gap = &insts[b..a];
            if gap.iter().all(|i| class_of(i) == class::SSE) {
                s.sse_gaps += 1;
                s.sse_gap_x87 += n;
            } else if gap.iter().all(|i| class_of(i) != class::BRANCH)
                && gap.iter().any(|i| cause(i) == INT)
            {
                s.int_gaps += 1;
            }
        }
        let c = if k == insts.len() {
            END
        } else {
            cause(insts[k])
        };
        s.x87 += n;
        s.groups += 1;
        s.ends[c] += 1;
        s.x87_by_end[c] += n;
        prev_end = Some(k);
    }
    s
}

struct Rec {
    head: u64,
    bits32: bool,
    /// Entries into the block's first x87 group (its code bumps it).
    entries: &'static AtomicU64,
    shape: Shape,
}

static REG: Mutex<Vec<Rec>> = Mutex::new(Vec::new());

/// Group starts by MXCSR bits 6..15 (DAZ, the masks, RC, FTZ) and SW.PE (bit 10).
pub static ENTRY_MODES: [AtomicU64; 2048] = [const { AtomicU64::new(0) }; 2048];

/// Records the block at `head` (its translated instructions, threaded ones flagged) and returns
/// the entry counter its code bumps, or `None` without x87 instructions.
pub(super) fn record(
    head: u64,
    bits32: bool,
    insts: &[(u64, Inst, bool)],
) -> Option<&'static AtomicU64> {
    let v: Vec<&Inst> = insts.iter().filter(|e| !e.2).map(|e| &e.1).collect();
    let shape = shape(&v);
    if shape.groups == 0 {
        return None;
    }
    let entries: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
    REG.lock().unwrap_or_else(|e| e.into_inner()).push(Rec {
        head,
        bits32,
        entries,
        shape,
    });
    Some(entries)
}

/// Whether any block was recorded (the switch is on in this process).
pub fn any() -> bool {
    !REG.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

/// One head's executed totals, summed over its translations: entries, and per cause the x87
/// instructions run in the groups that cause ended (entries × the shape's counts).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Head {
    pub head: u64,
    pub bits32: bool,
    pub entries: u64,
    /// The shape of its last translation that ran.
    pub shape: Shape,
    pub x87: u64,
    pub x87_by_end: [u64; 6],
    pub ends: [u64; 6],
    pub sse_gaps: u64,
    pub sse_gap_x87: u64,
    pub int_gaps: u64,
}

/// Every recorded head with its executed totals, the busiest (x87 instructions run) first.
pub fn heads() -> Vec<Head> {
    let reg = REG.lock().unwrap_or_else(|e| e.into_inner());
    let mut by: std::collections::HashMap<(u64, bool), Head> = Default::default();
    for r in reg.iter() {
        let n = r.entries.load(Relaxed);
        let h = by.entry((r.head, r.bits32)).or_insert_with(|| Head {
            head: r.head,
            bits32: r.bits32,
            shape: r.shape,
            ..Head::default()
        });
        if n != 0 {
            h.shape = r.shape;
        }
        h.entries += n;
        h.x87 += n * r.shape.x87 as u64;
        for c in 0..CAUSES.len() {
            h.x87_by_end[c] += n * r.shape.x87_by_end[c] as u64;
            h.ends[c] += n * r.shape.ends[c] as u64;
        }
        h.sse_gaps += n * r.shape.sse_gaps as u64;
        h.sse_gap_x87 += n * r.shape.sse_gap_x87 as u64;
        h.int_gaps += n * r.shape.int_gaps as u64;
    }
    let mut v: Vec<Head> = by.into_values().collect();
    v.sort_by(|a, b| b.x87.cmp(&a.x87).then(a.head.cmp(&b.head)));
    v
}

fn per_cause(v: &[u64; 6]) -> String {
    CAUSES
        .iter()
        .zip(v)
        .map(|(c, n)| format!("{c} {n}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The report lines: process totals, the `top` heads, and the group-start modes.
pub fn report(top: usize) -> Vec<String> {
    let hs = heads();
    let mut tot = Head::default();
    for h in &hs {
        tot.entries += h.entries;
        tot.x87 += h.x87;
        for c in 0..CAUSES.len() {
            tot.x87_by_end[c] += h.x87_by_end[c];
            tot.ends[c] += h.ends[c];
        }
        tot.sse_gaps += h.sse_gaps;
        tot.sse_gap_x87 += h.sse_gap_x87;
        tot.int_gaps += h.int_gaps;
    }
    let mut out = vec![format!(
        "vmmate-x86: x87 splits: heads {} entries {} x87 run {} | x87 by group end: {} | group ends: {} | sse-only gaps {} (x87 after them {}) int gaps {}",
        hs.len(),
        tot.entries,
        tot.x87,
        per_cause(&tot.x87_by_end),
        per_cause(&tot.ends),
        tot.sse_gaps,
        tot.sse_gap_x87,
        tot.int_gaps
    )];
    for h in hs.iter().take(top).filter(|h| h.entries != 0) {
        let s = &h.shape;
        out.push(format!(
            "vmmate-x86: x87 splits head {:#x}{} entries {} x87 run {} | shape: x87 {} groups {} ends {} sse-only gaps {} (x87 after {}) int gaps {}",
            h.head,
            if h.bits32 { " i386" } else { "" },
            h.entries,
            h.x87,
            s.x87,
            s.groups,
            s.ends
                .iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join("/"),
            s.sse_gaps,
            s.sse_gap_x87,
            s.int_gaps
        ));
    }
    let mut modes: Vec<(usize, u64)> = ENTRY_MODES
        .iter()
        .enumerate()
        .map(|(k, n)| (k, n.load(Relaxed)))
        .filter(|&(_, n)| n != 0)
        .collect();
    modes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    for (k, n) in modes.into_iter().take(8) {
        out.push(format!(
            "vmmate-x86: x87 splits group starts: mxcsr controls {:#06x} (daz {} masks {:#04x} rc {} ftz {}) sw.pe {}: {n}",
            (k & 0x3ff) << 6,
            k & 1,
            (k >> 1) & 0x3f,
            (k >> 7) & 3,
            (k >> 9) & 1,
            (k >> 10) & 1
        ));
    }
    out
}

impl Tr<'_> {
    /// At an x87 group's start: the block's entry counter (`entries`, its first group only),
    /// then the group-start mode count. X16/X17 only, no flags.
    pub(super) fn x87_splits_bump(&mut self, entries: Option<&'static AtomicU64>) {
        if let Some(e) = entries {
            self.a.mov_imm(true, X16, e as *const AtomicU64 as u64);
            self.a.mov_imm(true, X17, 1);
            self.a.ldopal(8, 0, X17, ZR, X16);
        }
        self.a.ldr_uoff(4, X16, ST, off::MXCSR);
        self.a.ubfx(false, X16, X16, 6, 10);
        self.a.ldr_uoff(4, X17, ST, off::X87_CW_SW);
        self.a.ubfx(false, X17, X17, 16 + 5, 1);
        self.a.orr_lsl(false, X16, X16, X17, 10);
        self.a.mov_imm(true, X17, ENTRY_MODES.as_ptr() as u64);
        self.a.add_lsl(true, X16, X17, X16, 3);
        self.a.mov_imm(true, X17, 1);
        self.a.ldopal(8, 0, X17, ZR, X16);
    }
}

/// Tests: forget every recorded block and mode count.
pub fn reset() {
    REG.lock().unwrap_or_else(|e| e.into_inner()).clear();
    for m in &ENTRY_MODES {
        m.store(0, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_bytes(b: &[u8], m32: bool) -> Vec<Inst> {
        let mut v = Vec::new();
        let mut at = 0;
        while at < b.len() {
            let i = crate::decode::decode_mode(&b[at..], 0x1000 + at as u64, m32).unwrap();
            at += i.len as usize;
            v.push(i);
        }
        v
    }

    fn insts(hex: &str, m32: bool) -> Vec<Inst> {
        let b: Vec<u8> = (0..hex.len() / 2)
            .map(|k| u8::from_str_radix(&hex[2 * k..2 * k + 2], 16).unwrap())
            .collect();
        decode_bytes(&b, m32)
    }

    fn shape_of(src: &str, m32: bool) -> Shape {
        let b = if m32 { "%ebx" } else { "%rbx" };
        let src = format!(
            "{}_p:\n{}\n_e:\n",
            if m32 { ".code32\n" } else { "" },
            src.replace("%B", b).replace("; ", "\n")
        );
        let obj = crate::testkit::assemble(&src).expect("assemble");
        let v = decode_bytes(obj.func("p"), m32);
        shape(&v.iter().collect::<Vec<_>>())
    }

    /// One block for each thing that can end a group, and one whose gap holds two kinds.
    #[test]
    fn a_block_for_each_group_end() {
        // (block, first group's end and x87 instructions, last group's (it runs to the block's
        // end), SSE-only gaps, integer gaps)
        let blocks = [
            (
                "fldl (%B); fsqrt; sqrtsd %xmm1, %xmm0; fstpl 8(%B)",
                Some((SSE_FLOAT, 2)),
                1,
                1,
                0,
            ),
            (
                "flds (%B); fabs; fchs; movaps %xmm3, %xmm2; fstps 4(%B)",
                Some((SSE_MOVE, 3)),
                1,
                1,
                0,
            ),
            (
                "fld1; lea 8(%B), %ecx; add $2, %ecx; fldz; fcompp",
                Some((INT, 1)),
                2,
                0,
                1,
            ),
            (
                "fldl (%B); fstpl 8(%B); jne 1f; 1: fld1",
                Some((BRANCH, 2)),
                1,
                0,
                0,
            ),
            (
                "fldz; vxorps %xmm1, %xmm2, %xmm3; fstps (%B)",
                Some((OTHER, 1)),
                1,
                0,
                0,
            ),
            ("fldpi; fld %st(0); fmulp", None, 3, 0, 0),
            (
                "flds (%B); movaps %xmm3, %xmm2; not %edx; fadds 4(%B); fstps 8(%B)",
                Some((SSE_MOVE, 1)),
                2,
                0,
                1,
            ),
        ];
        for m32 in [true, false] {
            for (src, first, last, sse_gaps, int_gaps) in blocks {
                let mut want = Shape {
                    x87: last,
                    groups: 1,
                    sse_gaps,
                    sse_gap_x87: sse_gaps * last,
                    int_gaps,
                    ..Shape::default()
                };
                want.ends[END] = 1;
                want.x87_by_end[END] = last;
                if let Some((cause, n)) = first {
                    want.x87 += n;
                    want.groups += 1;
                    want.ends[cause] = 1;
                    want.x87_by_end[cause] = n;
                }
                assert_eq!(shape_of(src, m32), want, "{src} (m32 {m32})");
            }
        }
    }

    /// Integer gaps, a branch end, MMX, the block-end case, a float-led SSE gap.
    #[test]
    fn causes() {
        // fld1; mov eax,ebx; fld1; faddp; jmp
        let v = insts("d9e889d8d9e8dec1eb00", true);
        let r: Vec<&Inst> = v.iter().collect();
        let s = shape(&r);
        assert_eq!((s.x87, s.groups), (3, 2));
        assert_eq!(s.ends[INT], 1);
        assert_eq!(s.ends[BRANCH], 1);
        assert_eq!(s.x87_by_end[BRANCH], 2);
        assert_eq!((s.sse_gaps, s.int_gaps), (0, 1));
        // fld1; emms; fld1
        let v = insts("d9e80f77d9e8", true);
        let r: Vec<&Inst> = v.iter().collect();
        let s = shape(&r);
        assert_eq!(s.ends[OTHER], 1, "{s:?}");
        assert_eq!(s.ends[END], 1);
        assert_eq!((s.sse_gaps, s.int_gaps), (0, 0));
        // fld1; addps xmm0,xmm1; movaps xmm2,xmm0; fld1
        let v = insts("d9e80f58c10f28d0d9e8", true);
        let r: Vec<&Inst> = v.iter().collect();
        let s = shape(&r);
        assert_eq!(s.ends[SSE_FLOAT], 1, "{s:?}");
        assert_eq!((s.sse_gaps, s.sse_gap_x87), (1, 1));
    }
}
