//! The loop budget across group barriers: a loop whose body holds
//! a thread group barrier spends the group-uniform counter `vmm_spin_g`, so every thread of the
//! group leaves it at the same head instead of some skipping the barrier the rest wait at. Loops
//! without a barrier, before it or nested in it, keep the per-thread `vmm_spin`
//! (tests/hlsl/budget_barrier.hlsl).

use vmmate_dxbc::msl::{
    loop_budget, loop_budget_decl, loop_budget_group_decl, loop_budget_group_head, loop_budget_head,
};
use vmmate_dxil::{Options, translate};

#[test]
fn queue_loop_with_group_barriers_spends_the_group_budget() {
    let (Some(thread), Some(group)) = (
        loop_budget_head(loop_budget(), true),
        loop_budget_group_head(loop_budget(), true),
    ) else {
        return;
    };
    let p = format!(
        "{}/tests/slots/budget-barrier.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    let bytes = std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"));
    let t = translate(&bytes, &Options::default()).expect("translates");
    let src = &t.source;
    let lines: Vec<&str> = src.lines().map(str::trim).collect();
    let at = |want: &str| lines.iter().position(|l| *l == want);
    let heads: Vec<(usize, &str)> = lines
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[0] == "while (true) {")
        .map(|(i, w)| (i + 1, w[1]))
        .collect();
    let groups: Vec<usize> = heads.iter().filter(|h| h.1 == group).map(|h| h.0).collect();
    let threads: Vec<usize> = heads
        .iter()
        .filter(|h| h.1 == thread)
        .map(|h| h.0)
        .collect();
    assert_eq!(heads.len(), 3, "{src}");
    assert_eq!(groups.len(), 1, "{src}");
    assert_eq!(threads.len(), 2, "{src}");
    // the divergent loop comes first; the barrier sits inside the queue loop
    let barrier = lines
        .iter()
        .position(|l| l.starts_with("threadgroup_barrier("))
        .expect("a barrier");
    assert!(threads[0] < groups[0] && groups[0] < barrier, "{src}");
    let decl = loop_budget_decl(loop_budget(), Some("vmm_uav_sizes"));
    assert!(at(&decl).is_some(), "{src}");
    assert!(
        at(&loop_budget_group_decl(loop_budget())).is_some(),
        "{src}"
    );
    assert_eq!(src.matches("vmm_spin_g -= 1u;").count(), 1, "{src}");
}
