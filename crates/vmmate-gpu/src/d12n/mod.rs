//! Native D3D12 command lists on Metal 4: the executor's encoding core
//! (docs/designs/d3d12-mtl4.md §5.4-§5.7, §5.9 and the review changes in §13).
//!
//! Everything here is written against the [`enc::Enc12`] trait, so it runs and is tested on the
//! CPU with a mock encoder; the input is S2's decoded `vmmate_gpucmd::cmd12` records. Nothing in
//! the executor calls this module yet; S3a wires it into the `Ext` handling and implements
//! `Enc12` on S1's MTL4 wrappers.
//!
//! - [`reg`]: `Reg12`, the read-mostly mirror of D3D12-visible executor objects (sharded
//!   `RwLock<IdMap<Arc<…>>>`), removal deferred to a reaper epoch (M2).
//! - [`va`]: the D3D12 GPU VA → (buffer, offset) interval map; overlaps allowed, the newest live
//!   placement wins (M2, H4, L4).
//! - [`root`]: root records written into allocator data pages, and the `VmmHeaps` record cache.
//! - [`barrier`]: the barrier policy (H1, M4) and the exact-mode stage-mask table.
//! - [`list`]: one list's Cmd12 records → `Enc12` calls (pass forming, state, draws, copies),
//!   read from a [`list::Cmds`] source (decoded slices, byte ranges or the producer's arena).
//! - [`d3d`]: the D3D12 API constants the records carry as plain numbers.
//! - [`host`]: `Native12`, the 1.39 Ext handlers (lists, executes, allocator resets, root
//!   signatures, PSO slots, VAs), the M1 commit order and the feedback, over the `Submit12`
//!   queue trait.
//! - [`check`]: the dry-run encoder behind a `ListClosed` check (the replay fallback).
//! - [`mtl4`]: `Enc12` on vmmate-metal's Metal 4 wrappers, data pages, the device residency
//!   set, jobs (allocator, command buffers, pages) and their pool, commit feedback.

pub(crate) mod ahead;
pub(crate) mod barrier;
pub(crate) mod check;
pub(crate) mod d3d;
pub(crate) mod enc;
#[cfg(any(test, fuzzing))]
pub(crate) mod fuzz;
pub(crate) mod glue;
pub(crate) mod host;
pub(crate) mod list;
#[cfg(test)]
pub(crate) mod mock;
pub(crate) mod mtl4;
pub(crate) mod pso;
pub(crate) mod reg;
pub(crate) mod root;
pub(crate) mod va;

#[cfg(test)]
mod gpu_s3b;
#[cfg(test)]
mod gpu_s5;
#[cfg(test)]
mod gpu_s5b;
#[cfg(test)]
mod gpu_s7;
#[cfg(test)]
mod tests;

/// `VMMATE_D3D12_MTL4`: native lists on Metal 4. On unless exactly `0` (the kill switch).
pub(crate) fn mtl4_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::allon::on_value(vmmate_brand::var("VMMATE_D3D12_MTL4").ok().as_deref())
    })
}
