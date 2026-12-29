use super::*;

#[test]
fn ranges_merge_and_overlap() {
    let mut r = Ranges::<u32>::default();
    assert!(r.is_empty());
    r.insert(1, 10, 20);
    r.insert(1, 30, 40);
    assert_eq!(r.len(), 2);
    assert!(r.overlaps(1, 15, 16));
    assert!(r.overlaps(1, 0, 11));
    assert!(!r.overlaps(1, 20, 30), "half-open: 20..30 touches neither");
    assert!(!r.overlaps(2, 10, 20), "other key");
    // a range bridging both merges them (touching ends merge too)
    r.insert(1, 20, 30);
    assert_eq!(r.len(), 1);
    assert!(r.overlaps(1, 25, 26));
    // empty ranges count as one byte
    r.insert(3, 5, 5);
    assert!(r.overlaps(3, 5, 5));
    assert!(!r.overlaps(3, 6, 6));
    r.clear();
    assert!(r.is_empty() && !r.overlaps(1, 0, u64::MAX));
}

#[test]
fn ranges_past_the_cap_only_grow() {
    let mut r = Ranges::<u32>::default();
    for i in 0..(MAX_RANGES as u64 + 10) {
        r.insert(1, i * 10, i * 10 + 1);
    }
    assert!(r.len() <= MAX_RANGES);
    // collapsed: every gap inside the span overlaps now, nothing outside it
    assert!(r.overlaps(1, 5, 6));
    assert!(!r.overlaps(1, (MAX_RANGES as u64 + 10) * 10, u64::MAX));
    // many keys past the cap: everything overlaps
    let mut r = Ranges::<u32>::default();
    for k in 0..(MAX_RANGES as u32 + 2) {
        r.insert(k, 0, 1);
    }
    assert!(r.overlaps(u32::MAX, 100, 101));
}

fn placed(heap: u32, start: u64, end: u64) -> Mem<u32> {
    Mem::Placed { heap, start, end }
}

#[test]
fn memories_hit_by_identity_or_overlap() {
    assert!(Mem::<u32>::Own(1).hits(&Mem::Own(1)));
    assert!(!Mem::<u32>::Own(1).hits(&Mem::Own(2)));
    assert!(placed(7, 0, 10).hits(&placed(7, 9, 12)));
    assert!(!placed(7, 0, 10).hits(&placed(7, 10, 12)));
    assert!(!placed(7, 0, 10).hits(&placed(8, 0, 10)), "another heap");
    assert!(!Mem::Own(1).hits(&placed(7, 0, 10)));
    assert!(Mem::Sparse.hits(&placed(7, 0, 10)) && Mem::<u32>::Sparse.hits(&Mem::Sparse));
    assert!(!Mem::<u32>::Sparse.hits(&Mem::Own(1)));
}

#[test]
fn named_counts_references() {
    let mut n = Named::<u32>::default();
    assert!(n.is_empty() && !n.names(&Mem::Own(1)));
    n.add(Mem::Own(1));
    n.add(Mem::Own(1));
    n.add(placed(7, 100, 200));
    assert!(n.names(&Mem::Own(1)) && !n.names(&Mem::Own(2)));
    assert!(n.names(&placed(7, 150, 151)));
    assert!(n.names(&placed(7, 0, 101)));
    assert!(!n.names(&placed(7, 200, 300)) && !n.names(&placed(7, 0, 100)));
    assert!(!n.names(&placed(8, 100, 200)));
    assert!(
        n.names(&Mem::Sparse),
        "a sparse texture may map any placed byte"
    );
    n.remove(Mem::Own(1));
    assert!(n.names(&Mem::Own(1)), "still referenced once");
    n.remove(Mem::Own(1));
    assert!(!n.names(&Mem::Own(1)));
    n.remove(Mem::Own(1));
    n.add(Mem::Sparse);
    assert!(
        n.names(&placed(9, 0, 1)),
        "sparse members may map any heap byte"
    );
    n.remove(Mem::Sparse);
    n.remove(placed(7, 100, 200));
    assert!(n.is_empty());
}

#[test]
fn named_finds_short_ranges_behind_long_ones() {
    let mut n = Named::<u32>::default();
    // a long range starting far before the query, and many short ones after it
    n.add(placed(1, 0, 1_000_000));
    for i in 0..100u64 {
        n.add(placed(1, 2_000_000 + i * 10, 2_000_000 + i * 10 + 5));
    }
    assert!(n.names(&placed(1, 999_999, 1_000_001)));
    assert!(!n.names(&placed(1, 1_000_000, 2_000_000)));
    assert!(n.names(&placed(1, 2_000_004, 2_000_006)));
    assert!(!n.names(&placed(1, 2_000_005, 2_000_010)));
}
