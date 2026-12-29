//! Misaligned atomics in native code of an emulated process (2026-11-17).
//!
//! x86 allows a locked access across any boundary (a split lock); LSE atomics and LDAR/STLR take
//! an alignment fault (SIGBUS, DFSC 0x21) when the access crosses a 16-byte boundary (FEAT_LSE2
//! covers the rest; without FEAT_LSE2 any misaligned one faults). Generated code already copes
//! (misaligned locked operands go to the interpreter, misaligned ordered accesses are
//! back-patched: [`super::fault`]). Native code of the same process did not: an x64 program
//! that hands a misaligned object to an ARM64EC API runs it on arm64 atomics. For
//! example, a CRITICAL_SECTION in a packed structure need not be aligned; where
//! RtlEnterCriticalSection's CASAL on LockCount (crit + 8, 4 bytes) crosses a 16-byte boundary,
//! the process died.
//!
//! Wine's emulator hook (stage 0, [`super::fault`]) completes such an instruction here and
//! resumes after it: CAS, the LD<op> family, SWP and the ordered loads/stores, 1 to 8 bytes,
//! through the emulator's own guest atomics ([`crate::mem::cas_native`], [`crate::mem::rmw_native`]:
//! the aligned word that holds the operand, or the striped split lock for an operand across 16
//! bytes, the stripes x86 split locks take, never a stop of the other threads: this runs in a
//! signal handler, possibly on a thread that never emulated), so it stays
//! atomic against x86 code and other emulated sites.
//! Only when every byte is on readable (and, for a write, writable) pages: anything else is left
//! to Wine (a write-watched or unmapped page raises as before). CASP (a pair, 16-byte aligned on
//! Windows) and the exclusives (LDXR/STXR loops) are not handled.
//!
//! Kill switch: `VMMATE_X86_HOST_ATOMIC=0` (read once when Wine's hook is installed).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};

/// Instructions completed here.
pub static COMPLETED: AtomicU64 = AtomicU64::new(0);
/// `VMMATE_X86_HOST_ATOMIC` is not `0`.
pub(crate) static ON: AtomicBool = AtomicBool::new(true);

/// One decoded instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Insn {
    /// CAS{A,L,AL}{B,H,}: Rs = compare value (gets the old value), Rt = new value.
    Cas { size: u8, rs: u32, rt: u32, rn: u32 },
    /// LD<op>{A,L,AL}{B,H,} and SWP: Rt gets the old value, Rs is the operand.
    Rmw {
        op: Op,
        size: u8,
        rs: u32,
        rt: u32,
        rn: u32,
    },
    /// LDAR/LDAPR/LDAPUR (load) and STLR/STLUR (store): a fenced plain access.
    Ordered {
        load: bool,
        size: u8,
        rt: u32,
        rn: u32,
        off: i64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Add,
    Clr,
    Eor,
    Set,
    Smax,
    Smin,
    Umax,
    Umin,
    Swp,
}

/// Decodes the A64 word `w`, None for anything else.
pub fn decode(w: u32) -> Option<Insn> {
    let size = 1u8 << (w >> 30);
    let rs = (w >> 16) & 31;
    let rn = (w >> 5) & 31;
    let rt = w & 31;
    if w & 0x3fa0_7c00 == 0x08a0_7c00 {
        return Some(Insn::Cas { size, rs, rt, rn });
    }
    if w & 0x3f20_0c00 == 0x3820_0000 {
        let op = match ((w >> 15) & 1, (w >> 12) & 7) {
            (0, 0) => Op::Add,
            (0, 1) => Op::Clr,
            (0, 2) => Op::Eor,
            (0, 3) => Op::Set,
            (0, 4) => Op::Smax,
            (0, 5) => Op::Smin,
            (0, 6) => Op::Umax,
            (0, 7) => Op::Umin,
            (1, 0) => Op::Swp,
            // LDAPR: A = 1, R = 0, Rs = 31
            (1, 4) if rs == 31 && w & 0x00c0_0000 == 0x0080_0000 => {
                return Some(Insn::Ordered {
                    load: true,
                    size,
                    rt,
                    rn,
                    off: 0,
                });
            }
            _ => return None,
        };
        return Some(Insn::Rmw {
            op,
            size,
            rs,
            rt,
            rn,
        });
    }
    let off = (((w >> 12) & 0x1ff) as i64) << 55 >> 55;
    match () {
        // LDAPUR (the zero-extending form) / STLUR
        _ if w & 0x3fe0_0c00 == 0x1940_0000 => Some(Insn::Ordered {
            load: true,
            size,
            rt,
            rn,
            off,
        }),
        _ if w & 0x3fe0_0c00 == 0x1900_0000 => Some(Insn::Ordered {
            load: false,
            size,
            rt,
            rn,
            off,
        }),
        // LDAR / STLR
        _ if w & 0x3fff_fc00 == 0x08df_fc00 => Some(Insn::Ordered {
            load: true,
            size,
            rt,
            rn,
            off: 0,
        }),
        _ if w & 0x3fff_fc00 == 0x089f_fc00 => Some(Insn::Ordered {
            load: false,
            size,
            rt,
            rn,
            off: 0,
        }),
        _ => None,
    }
}

/// The general registers of a signal context: x0..x30, then sp.
pub type Regs = [u64; 32];

fn get(r: &Regs, n: u32) -> u64 {
    if n == 31 { 0 } else { r[n as usize] }
}

fn set(r: &mut Regs, n: u32, v: u64) {
    if n != 31 {
        r[n as usize] = v;
    }
}

fn mask(size: u8) -> u64 {
    if size == 8 {
        u64::MAX
    } else {
        (1u64 << (8 * size as u32)) - 1
    }
}

fn sext(v: u64, size: u8) -> i64 {
    let sh = 64 - 8 * size as u32;
    ((v << sh) as i64) >> sh
}

/// The operand's address and size, and whether the instruction writes it.
pub fn operand(i: &Insn, r: &Regs) -> (u64, u8, bool) {
    match *i {
        Insn::Cas { size, rn, .. } | Insn::Rmw { size, rn, .. } => (r[rn as usize], size, true),
        Insn::Ordered {
            load,
            size,
            rn,
            off,
            ..
        } => (r[rn as usize].wrapping_add(off as u64), size, !load),
    }
}

/// Carries out `i` on memory and `r` (the pc is the caller's).
///
/// # Safety
/// The operand ([`operand`]) is readable host memory, and writable when the instruction writes.
pub unsafe fn run(i: &Insn, r: &mut Regs) {
    let (addr, size, _) = operand(i, r);
    let m = mask(size);
    // a full barrier on both sides of every arm, as the faulting acquire-release instruction had:
    // the cross-16-byte path (the split-lock stripe) is a plain read and write under a spin lock
    fence(Ordering::SeqCst);
    // SAFETY: the caller's contract
    unsafe {
        match *i {
            Insn::Cas { rs, rt, .. } => {
                let old = crate::mem::cas_native(addr, size, get(r, rs) & m, get(r, rt) & m);
                set(r, rs, old);
            }
            Insn::Rmw { op, rs, rt, .. } => {
                let s = get(r, rs) & m;
                let (old, _) = crate::mem::rmw_native(addr, size, |o| {
                    (match op {
                        Op::Add => o.wrapping_add(s),
                        Op::Clr => o & !s,
                        Op::Eor => o ^ s,
                        Op::Set => o | s,
                        Op::Smax if sext(o, size) >= sext(s, size) => o,
                        Op::Smin if sext(o, size) <= sext(s, size) => o,
                        Op::Smax | Op::Smin => s,
                        Op::Umax => o.max(s),
                        Op::Umin => o.min(s),
                        Op::Swp => s,
                    }) & m
                });
                set(r, rt, old);
            }
            Insn::Ordered { load, rt, .. } => {
                if load {
                    set(r, rt, crate::mem::read(addr, size));
                } else {
                    crate::mem::write(addr, size, get(r, rt) & m);
                }
            }
        }
    }
    fence(Ordering::SeqCst);
    COMPLETED.fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    // The tests' operands all lie inside their own buffers.
    fn rd(a: u64, size: u8) -> u64 {
        // SAFETY: a and size name bytes of a live test buffer
        unsafe { crate::mem::read(a, size) }
    }

    fn wr(a: u64, size: u8, v: u64) {
        // SAFETY: as rd
        unsafe { crate::mem::write(a, size, v) }
    }

    fn go(i: &Insn, r: &mut Regs) {
        // SAFETY: every operand register points into a live test buffer
        unsafe { run(i, r) }
    }

    // CASAL w9, wzr, [x8]: RtlEnterCriticalSection's LockCount -1 -> 0
    const CASAL_W9_WZR_X8: u32 = 0x88e9_fd1f;
    // LDADDAL w9, w8, [x8]: the InterlockedIncrement/Decrement of the same functions
    const LDADDAL_W9_W8_X8: u32 = 0xb8e9_0108;

    #[repr(align(16))]
    struct Buf([u8; 64]);

    #[test]
    fn decodes_the_critical_section_atomics() {
        assert_eq!(
            decode(CASAL_W9_WZR_X8),
            Some(Insn::Cas {
                size: 4,
                rs: 9,
                rt: 31,
                rn: 8
            })
        );
        assert_eq!(
            decode(LDADDAL_W9_W8_X8),
            Some(Insn::Rmw {
                op: Op::Add,
                size: 4,
                rs: 9,
                rt: 8,
                rn: 8
            })
        );
        // CAS x1, x2, [sp]; SWPAL w0, w1, [x2]; LDCLRB w3, w4, [x5]; STLR x0, [x1]; LDAR w2, [x3]
        assert_eq!(
            decode(0xc8a1_7fe2),
            Some(Insn::Cas {
                size: 8,
                rs: 1,
                rt: 2,
                rn: 31
            })
        );
        assert_eq!(
            decode(0xb8e0_8041),
            Some(Insn::Rmw {
                op: Op::Swp,
                size: 4,
                rs: 0,
                rt: 1,
                rn: 2
            })
        );
        assert_eq!(
            decode(0x3823_10a4),
            Some(Insn::Rmw {
                op: Op::Clr,
                size: 1,
                rs: 3,
                rt: 4,
                rn: 5
            })
        );
        assert_eq!(
            decode(0xc89f_fc20),
            Some(Insn::Ordered {
                load: false,
                size: 8,
                rt: 0,
                rn: 1,
                off: 0
            })
        );
        assert_eq!(
            decode(0x88df_fc62),
            Some(Insn::Ordered {
                load: true,
                size: 4,
                rt: 2,
                rn: 3,
                off: 0
            })
        );
        // LDAPR w0, [x1]
        assert_eq!(
            decode(0xb8bf_c020),
            Some(Insn::Ordered {
                load: true,
                size: 4,
                rt: 0,
                rn: 1,
                off: 0
            })
        );
        // CASP (a pair), LDXR, a plain LDR, NOP: not handled
        assert_eq!(decode(0x4820_7c82), None);
        assert_eq!(decode(0x885f_7c20), None);
        assert_eq!(decode(0xb940_0020), None);
        assert_eq!(decode(0xd503_201f), None);
    }

    #[test]
    fn enter_and_leave_a_critical_section_across_16_bytes() {
        let mut b = Buf([0; 64]);
        let lock = b.0.as_mut_ptr() as u64 + 0x2e; // crit + 8 of a crit at +0x26: 4 bytes across 0x30
        wr(lock, 4, 0xffff_ffff);
        let mut r: Regs = [0; 32];
        r[8] = lock;
        r[9] = 0xffff_ffff;
        go(&decode(CASAL_W9_WZR_X8).unwrap(), &mut r);
        assert_eq!(r[9], 0xffff_ffff, "old value in Rs");
        assert_eq!(rd(lock, 4), 0, "taken");
        // contended: the compare fails, nothing is written
        r[9] = 0xffff_ffff;
        go(&decode(CASAL_W9_WZR_X8).unwrap(), &mut r);
        assert_eq!(r[9], 0);
        assert_eq!(rd(lock, 4), 0);
        // leave: InterlockedDecrement (LDADDAL of -1)
        r[8] = lock;
        r[9] = 0xffff_ffff;
        go(&decode(LDADDAL_W9_W8_X8).unwrap(), &mut r);
        assert_eq!(r[8], 0, "old value, zero-extended");
        assert_eq!(rd(lock, 4), 0xffff_ffff);
        assert!(b.0[..0x2e].iter().all(|&x| x == 0) && b.0[0x32..].iter().all(|&x| x == 0));
    }

    #[test]
    fn every_rmw_op_and_size_across_16_bytes() {
        let cases: &[(Op, u8, u64, u64, u64)] = &[
            (Op::Add, 2, 0xfffe, 3, 0x0001),
            (
                Op::Clr,
                8,
                0xff00_ff00_ff00_ff00,
                0xf0f0_f0f0_f0f0_f0f0,
                0x0f00_0f00_0f00_0f00,
            ),
            (Op::Eor, 4, 0x1234_5678, 0xffff_0000, 0xedcb_5678),
            (Op::Set, 2, 0x10, 0x01, 0x11),
            (Op::Smax, 4, 0xffff_fff0, 5, 5),
            (Op::Smin, 4, 0xffff_fff0, 5, 0xffff_fff0),
            (Op::Umax, 2, 0x8000, 5, 0x8000),
            (Op::Umin, 2, 0x8000, 5, 5),
            (Op::Swp, 8, 7, 0xdead_beef_0000_0001, 0xdead_beef_0000_0001),
        ];
        for &(op, size, old, s, new) in cases {
            for off in [0x0fu64, 0x0e, 0x0d, 0x09] {
                if off + (size as u64) <= 16 {
                    continue;
                }
                let mut b = Buf([0xaa; 64]);
                let a = b.0.as_mut_ptr() as u64 + off;
                wr(a, size, old);
                let mut r: Regs = [0; 32];
                r[2] = a;
                // high bits above the operand size are ignored
                r[0] = if size < 8 {
                    s | 0xffff_0000_0000_0000
                } else {
                    s
                };
                go(
                    &Insn::Rmw {
                        op,
                        size,
                        rs: 0,
                        rt: 1,
                        rn: 2,
                    },
                    &mut r,
                );
                assert_eq!(r[1], old, "{op:?} {size} old");
                assert_eq!(rd(a, size), new, "{op:?} {size} at {off:#x}");
                assert_eq!(b.0[off as usize - 1], 0xaa);
                assert_eq!(b.0[(off + size as u64) as usize], 0xaa);
            }
        }
    }

    #[test]
    fn zero_register_targets_and_ordered_accesses() {
        let mut b = Buf([0; 64]);
        let a = b.0.as_mut_ptr() as u64 + 0x1c; // 8 bytes across 0x20
        let mut r: Regs = [0; 32];
        r[3] = a - 4;
        r[5] = 0x0102_0304_0506_0708;
        // STLUR x5, [x3, #4]
        let st = Insn::Ordered {
            load: false,
            size: 8,
            rt: 5,
            rn: 3,
            off: 4,
        };
        assert_eq!(operand(&st, &r), (a, 8, true));
        go(&st, &mut r);
        assert_eq!(rd(a, 8), 0x0102_0304_0506_0708);
        go(
            &Insn::Ordered {
                load: true,
                size: 4,
                rt: 6,
                rn: 3,
                off: 4,
            },
            &mut r,
        );
        assert_eq!(r[6], 0x0506_0708);
        // STADD (Rt = xzr): memory changes, no register does
        r[7] = a;
        r[0] = 1;
        let before = r;
        go(
            &Insn::Rmw {
                op: Op::Add,
                size: 8,
                rs: 0,
                rt: 31,
                rn: 7,
            },
            &mut r,
        );
        assert_eq!(r, before);
        assert_eq!(rd(a, 8), 0x0102_0304_0506_0709);
    }

    #[test]
    fn concurrent_increments_across_16_bytes_lose_nothing() {
        let b = Box::new(Buf([0; 64]));
        let a = b.0.as_ptr() as u64 + 0x0e;
        let n = 20_000u64;
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(move || {
                    let mut r: Regs = [0; 32];
                    for _ in 0..n {
                        r[8] = a;
                        r[9] = 1;
                        go(&decode(LDADDAL_W9_W8_X8).unwrap(), &mut r);
                    }
                });
            }
        });
        assert_eq!(rd(a, 4), 4 * n);
    }
}
