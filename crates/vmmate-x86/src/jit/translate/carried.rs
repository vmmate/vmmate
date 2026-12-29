//! NZCV-CARRIER CARRIER_REC (Config::carrier_rec): a pending FLAGS2 producer whose
//! flags reach the block's RET goes to the carrier form without
//! its lazy record.
//!
//! With the carrier on, a RET hands the flags over in host NZCV (C = NOT CF), PF's source in
//! FRES and AF's in FS1 (bit 4 of FS1 ^ FRES). FLAGS2 writes a pending producer's record
//! before every instruction that does not keep it (RET, and POP or PUSH of a register the
//! record names), and the RET then converts that record: the record's words plus the
//! conversion's. Here the pending producer goes to the carrier instead, where FLAGS2 would
//! write its record:
//! - at the RET itself, when the RET writes no register the record names: the RET keeps it
//!   pending and its edge converts it ([`Tr::carrier_pending`]);
//! - before the first instruction that does not keep it, when that instruction and every
//!   one after it up to the block's RET are register or memory moves, LEA, PUSH, POP or NOP
//!   (an epilogue: `add rsp, 0x28; pop rbx; ret`): converted there, and kept in that form
//!   ([`Tr::cform`]) until the RET. The state records of those instructions name it as
//!   `FlagsAt::Nzcv` (kind NZCV: C = NOT CF), so a fault in one of them rebuilds the flags
//!   from the signal context's NZCV, FRES and FS1.
//!
//! Anything else that needs the flags while the carrier form is kept (a helper call, an exit
//! into Rust) writes its record form first ([`Tr::carrier_save`], from `f2_canon`). Should a
//! word emitted in that span write NZCV after all, the translation goes again without
//! STATEMAP (and so without FLAGS2 and this), as a broken construction rule does.

use super::*;

/// The instructions an epilogue's carrier form is kept across: their translations write
/// neither NZCV nor FRES and FS1, and read no flag.
fn keeps_cform(i: &Inst) -> bool {
    let plain = i.ops.iter().all(|o| {
        matches!(
            o,
            Operand::Gpr { .. } | Operand::Mem(_) | Operand::Imm(_) | Operand::None
        )
    });
    plain
        && !i.lock
        && i.vex == 0
        && i.rep == Rep::None
        && matches!(
            i.op,
            Op::Mov | Op::Movzx | Op::Movsx | Op::Movsxd | Op::Lea | Op::Nop | Op::Push | Op::Pop
        )
}

/// An instruction that writes every arithmetic flag and reads none: the carrier form kept
/// from the entry ends with it.
fn writes_every_flag(i: &Inst) -> bool {
    let plain = i.ops.iter().all(|o| {
        matches!(
            o,
            Operand::Gpr { .. } | Operand::Mem(_) | Operand::Imm(_) | Operand::None
        )
    });
    // (a memory destination stores after its NZCV write: a store fault there would be a
    // raising word after an NZCV write, and the block would be translated again without
    // STATEMAP; CMP and TEST store nothing)
    let stores = matches!(i.ops[0], Operand::Mem(_)) && !matches!(i.op, Op::Cmp | Op::Test);
    plain
        && !stores
        && !i.lock
        && i.vex == 0
        && i.rep == Rep::None
        && matches!(
            i.op,
            Op::Add | Op::Sub | Op::And | Op::Or | Op::Xor | Op::Cmp | Op::Test
        )
}

impl Tr<'_> {
    /// Config::carrier_rec is on for this translation (the carrier on, STATEMAP's records:
    /// FLAGS2's pending record is in force where one is pending). It is a record producer like
    /// FLAGS2 and YWB, so it needs FLAGS2 too: without FLAGS2, STATEMAP changes no code
    /// (VMMATE_X86_STATEMAP_CHECK's first pair).
    fn carrier_rec_on(&self) -> bool {
        self.cfg.carrier_rec && self.carrier && self.sm && self.cfg.flags2
    }

    /// Instruction k of `insts` does not keep the pending record (FLAGS2): true when it goes to
    /// the carrier instead (nothing for the caller to write), false when the caller writes the
    /// record as before.
    pub(super) fn carried_keep(&mut self, k: usize, insts: &[(u64, Inst, bool)]) -> bool {
        let Some(p) = self.f2 else {
            return false;
        };
        if self.rg.is_some() || !self.carrier_rec_on() || p.size < 4 || !matches!(p.kind, ADD | SUB)
        {
            return false;
        }
        let rest = &insts[k..];
        let Some(((_, last, _), body)) = rest.split_last() else {
            return false;
        };
        if last.op != Op::Ret || rest.iter().any(|x| x.2) || !body.iter().all(|x| keeps_cform(&x.1))
        {
            return false;
        }
        let rsp = 1u16 << reg::RSP;
        if body.is_empty() && p.guests & rsp == 0 {
            // (the RET's edge converts it: Tr::carrier_out)
            return true;
        }
        if !self.carrier_pending(p) {
            return false;
        }
        self.f2 = None;
        self.f2_nz = None;
        self.known = None;
        self.nzcv = None;
        self.cform = Some(self.a.code.len());
        true
    }

    /// A block whose entry flags only a fault reads (Config::fault_flags: its first
    /// instructions move data, then one writes every flag before any reads one): the carrier
    /// is kept as the carrier form up to that instruction instead of its record form at the
    /// entry (MRS and MOV), so a fault there rebuilds the flags from the signal context's
    /// NZCV, FRES and FS1. False: the entry saves it as before.
    pub(super) fn carried_entry(&mut self, insts: &[(u64, Inst, bool)]) -> bool {
        if !self.carrier_rec_on() {
            return false;
        }
        let Some(j) = insts.iter().take(8).position(|x| writes_every_flag(&x.1)) else {
            return false;
        };
        if insts[..j].iter().any(|x| !keeps_cform(&x.1)) || insts[..=j].iter().any(|x| x.2) {
            return false;
        }
        self.cform = Some(self.a.code.len());
        self.cform_entry = Some(j);
        self.carried = true;
        true
    }

    /// Before instruction `k` (usize::MAX: past the last): the entry's carrier form ends after
    /// the instruction that writes every flag, which [`Tr::carried_entry`] chose. Its words
    /// must have left NZCV alone up to that point (STATEMAP's check: a raising word after an
    /// NZCV write inside the record's range sends the translation again without STATEMAP).
    pub(super) fn cform_entry_end(&mut self, k: usize) {
        if self.cform_entry.is_some_and(|j| k > j) {
            self.cform_entry = None;
            self.cform = None;
            self.carried = false;
        }
    }

    /// The flags of the current instruction's state record while the carrier form is kept.
    pub(super) fn cform_state(&self) -> Option<super::super::statemap::FlagsAt> {
        use super::super::statemap::{FlagsAt, Loc};
        self.cform.map(|_| FlagsAt::Nzcv {
            kind: NZCV as u8,
            size: 8,
            res: Loc::Reserved(FRES as u8),
            aux: Loc::Reserved(FS1 as u8),
        })
    }

    /// At the RET's edge: the kept carrier form is the carrier (no word), unless a word since
    /// it was made wrote NZCV (then the translation goes again without STATEMAP).
    pub(super) fn cform_out(&mut self) -> bool {
        let Some(at) = self.cform.take() else {
            return false;
        };
        if !self.f2_nz_holds(at) {
            debug_assert!(
                false,
                "CARRIER_REC: NZCV written while the carrier form was kept"
            );
            self.cform_broken = true;
        }
        true
    }
}
