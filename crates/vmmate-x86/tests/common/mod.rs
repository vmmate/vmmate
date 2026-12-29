//! Shared helpers for `vmmate-x86` integration tests.

use std::collections::BTreeSet;
use vmmate_x86::state::fl;
use vmmate_x86::{CpuState, interp};

const ARITH: u64 = fl::CF | fl::PF | fl::AF | fl::ZF | fl::SF | fl::OF;

/// Step `cpu` through the interpreter until `cpu.rip == end`, returning the set of arithmetic
/// flag values (`rflags & ARITH`) observed before the first instruction and after every stepped
/// instruction (Contract B oracle: dead flags at an async suspend must belong to this
/// set, never a torn record).
///
/// # Safety
/// `cpu` must point to mapped guest code and memory valid until `end`, and `cpu.pending` must
/// remain live if guest code writes to it.
pub unsafe fn producers(cpu: &mut CpuState, end: u64) -> BTreeSet<u64> {
    let mut seen = BTreeSet::from([cpu.rflags() & ARITH]);
    while cpu.rip != end {
        // SAFETY: caller guarantees mapped guest code/memory and live CpuState.
        unsafe { interp::step(cpu) }.expect("interpreter step");
        seen.insert(cpu.rflags() & ARITH);
    }
    seen
}
