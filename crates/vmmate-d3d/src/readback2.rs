//! RB1 (`VMMATE_D3D11_READBACK2=1`, default off): a readback issued ahead of a Map(READ)
//! (a copy into a staging subresource, protocol 1.5 `ReadbackMemory`) is submitted on its
//! own, before the next draw or dispatch, instead of riding in whatever submission comes
//! next (usually the frame's Present). A Map that waits then waits for the work up to the
//! copy only, not for the rest of the frame recorded after it, and a Map a frame later
//! usually finds the bytes already there. Design: docs/designs/d3d11-readback2.md.
//!
//! The decision is a pure function here so it is host-testable; the recorder keeps the
//! state (`Recorder::readback_ahead` marks the fence due, `Recorder::submit_readback_due`
//! submits it).

use std::sync::OnceLock;

/// `VMMATE_D3D11_READBACK2` (read once): on unless `0` (all-on build).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch_on(std::env::var("VMMATE_D3D11_READBACK2").ok().as_deref()))
}

fn switch_on(v: Option<&str>) -> bool {
    crate::allon::on_value(v)
}

/// Early submissions per frame at most (counted between Presents). Each is one more Metal
/// command buffer for the executor thread (~0.2-0.3 ms of its CPU, `bench_commit_costs` in
/// vmmate-gpu); past the budget a readback rides in the next submission as on main.
pub const FLUSHES_PER_FRAME: u32 = 8;

/// Whether the readback issued ahead behind fence `due` (0: none) is submitted now, before
/// new GPU work is recorded: it is not submitted yet (`submitted` is the last fence
/// submitted) and the frame's budget is not spent (`flushes` early submissions so far).
pub fn submit_due(due: u64, submitted: u64, flushes: u32) -> bool {
    due > submitted && flushes < FLUSHES_PER_FRAME
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_values() {
        assert!(!switch_on(Some("0")), "the kill switch");
        for v in [None, Some(""), Some("1"), Some("2"), Some("on"), Some(" 1")] {
            assert!(switch_on(v), "{v:?}: on by default since the all-on build");
        }
    }

    #[test]
    fn submits_only_unsubmitted_fences_within_the_budget() {
        assert!(!submit_due(0, 0, 0), "nothing issued");
        assert!(
            !submit_due(5, 5, 0),
            "already submitted (a Present or a flush came first)"
        );
        assert!(!submit_due(4, 5, 0), "older fence");
        assert!(submit_due(6, 5, 0));
        assert!(submit_due(6, 5, FLUSHES_PER_FRAME - 1));
        assert!(
            !submit_due(6, 5, FLUSHES_PER_FRAME),
            "budget spent: main's route"
        );
    }
}
