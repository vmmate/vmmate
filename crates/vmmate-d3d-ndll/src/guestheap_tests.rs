//! The guest arena's invariants: what it hands out lies inside regions it was given, is aligned and
//! never overlaps; frees coalesce, idle chunks beyond one go back; regions from the guest are checked.
use super::*;

const C0: u32 = 0x1000_0000;

fn chunk(h: &mut GuestHeap, base: u32) {
    h.add(
        base,
        Need {
            bytes: CHUNK,
            big: false,
        },
    )
    .unwrap();
}

#[test]
fn an_empty_heap_asks_for_a_chunk_then_serves_from_it() {
    let mut h = GuestHeap::default();
    assert_eq!(
        h.alloc(100, 0),
        Err(AllocErr::Need(Need {
            bytes: CHUNK,
            big: false
        }))
    );
    chunk(&mut h, C0);
    let a = h.alloc(100, 0).unwrap();
    let b = h.alloc(100, 0).unwrap();
    assert_eq!(a, C0);
    assert_eq!(b, C0 + 112);
    assert_eq!(
        h.stats(),
        HeapStats {
            committed: u64::from(CHUNK),
            in_use: 224,
            grows: 1
        }
    );
}

#[test]
fn alignment_is_served_and_the_gap_stays_usable() {
    let mut h = GuestHeap::default();
    chunk(&mut h, C0);
    let a = h.alloc(16, 0).unwrap();
    let p = h.alloc(16 << 10, 16 << 10).unwrap();
    assert_eq!(p % (16 << 10), 0);
    assert_eq!(p, C0 + (16 << 10));
    let g = h.alloc(32, 0).unwrap();
    assert!(g > a && g < p, "the leading gap is reused: {g:#x}");
    assert_eq!(h.alloc(1, 48), Err(AllocErr::Invalid));
    assert_eq!(h.alloc(1, MAX_ALIGN * 2), Err(AllocErr::Invalid));
    assert_eq!(h.alloc(u32::MAX, 0), Err(AllocErr::Invalid));
}

#[test]
fn big_allocations_get_their_own_region_and_go_back_at_once() {
    let mut h = GuestHeap::default();
    let need = Need {
        bytes: 2 << 20,
        big: true,
    };
    assert_eq!(h.alloc((2 << 20) - 5, 4096), Err(AllocErr::Need(need)));
    h.add(0x2000_0000, need).unwrap();
    let p = h.alloc((2 << 20) - 5, 4096).unwrap();
    assert_eq!(p, 0x2000_0000);
    assert_eq!(
        h.alloc(BIG, 0),
        Err(AllocErr::Need(Need {
            bytes: BIG,
            big: true
        }))
    );
    assert!(h.free(p));
    assert!(!h.free(p));
    assert_eq!(h.take_releases(), vec![0x2000_0000]);
    h.add(0x3000_0000, need).unwrap();
    h.add(
        0x4000_0000,
        Need {
            bytes: BIG,
            big: true,
        },
    )
    .unwrap();
    assert_eq!(
        h.take_releases(),
        vec![0x3000_0000],
        "an unused big region goes when the next arrives"
    );
    assert_eq!(h.alloc(BIG, 0), Ok(0x4000_0000));
    assert_eq!(h.stats().committed, u64::from(BIG));
    assert_eq!(h.stats().in_use, u64::from(BIG));
    assert!(h.free(0x4000_0000));
    assert_eq!(h.stats().committed, 0);
    assert_eq!(h.stats().in_use, 0);
}

#[test]
fn frees_coalesce_and_a_second_idle_chunk_is_released() {
    let mut h = GuestHeap::default();
    chunk(&mut h, C0);
    let a: Vec<u32> = (0..4).map(|_| h.alloc(BIG - GRAN, 0).unwrap()).collect();
    assert_eq!(
        h.alloc(BIG - GRAN, 0),
        Err(AllocErr::Need(Need {
            bytes: CHUNK,
            big: false
        }))
    );
    chunk(&mut h, C0 + CHUNK);
    let b = h.alloc(BIG - GRAN, 0).unwrap();
    assert!(b >= C0 + CHUNK);
    for &x in [a[1], a[3], a[0], a[2]].iter() {
        assert!(h.free(x));
    }
    assert!(h.take_releases().is_empty(), "the first idle chunk is kept");
    assert!(h.free(b));
    assert_eq!(h.take_releases(), vec![C0 + CHUNK]);
    assert_eq!(h.stats().committed, u64::from(CHUNK));
    assert_eq!(
        h.alloc(BIG - GRAN, 0).unwrap(),
        C0,
        "the kept chunk serves again, coalesced"
    );
}

#[test]
fn regions_from_the_guest_are_checked() {
    let mut h = GuestHeap::default();
    let c = Need {
        bytes: CHUNK,
        big: false,
    };
    assert_eq!(h.add(0, c), Err(RegionErr::Failed));
    assert_eq!(h.add(C0 + 0x1000, c), Err(RegionErr::Unaligned));
    assert_eq!(
        h.add(
            C0,
            Need {
                bytes: CHUNK + REGION_ALIGN,
                big: false
            }
        ),
        Err(RegionErr::Unaligned)
    );
    assert_eq!(
        h.add(
            C0,
            Need {
                bytes: REGION_ALIGN,
                big: true
            }
        ),
        Err(RegionErr::Unaligned)
    );
    assert_eq!(h.add(0xFFF0_0000, c), Err(RegionErr::Wraps));
    chunk(&mut h, C0);
    assert_eq!(
        h.add(C0 + CHUNK - REGION_ALIGN, c),
        Err(RegionErr::Overlaps)
    );
    assert_eq!(
        h.add(
            C0 - REGION_ALIGN,
            Need {
                bytes: 2 << 20,
                big: true
            }
        ),
        Err(RegionErr::Overlaps)
    );
    assert_eq!(
        h.add(
            C0,
            Need {
                bytes: BIG,
                big: true
            }
        ),
        Err(RegionErr::Overlaps)
    );
    assert!(h.add(C0 + CHUNK, c).is_ok());
    assert!(
        h.add(
            C0 - (2 << 20),
            Need {
                bytes: 2 << 20,
                big: true
            }
        )
        .is_ok()
    );
    assert!(!h.free(C0 + 16), "an address never handed out");
}

fn rounds() -> u32 {
    std::env::var("VMMATE_D9_HEAP_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8_000)
}

/// Random alloc/free against a model of live ranges: every answer lies in a region the heap was
/// given, is aligned, overlaps no live range; counters match; everything freed leaves one idle chunk.
#[test]
fn random_sequences_keep_every_invariant() {
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut h = GuestHeap::default();
    let mut next_base = 0x0100_0000u32;
    let mut regions: Vec<(u32, u32)> = Vec::new();
    let mut freed: Vec<(u32, u32)> = Vec::new();
    let mut live: BTreeMap<u32, u32> = BTreeMap::new();
    for _ in 0..rounds() {
        for b in h.take_releases() {
            let i = regions.iter().position(|&(x, _)| x == b).unwrap();
            freed.push(regions.swap_remove(i));
        }
        let r = rnd();
        if r % 2 == 0 && !live.is_empty() {
            let k = *live.keys().nth((r >> 8) as usize % live.len()).unwrap();
            live.remove(&k);
            assert!(h.free(k));
            continue;
        }
        let len = match (r >> 1) % 16 {
            0 => (r >> 16) as u32 % (3 << 20) + 1,
            1..=4 => (r >> 16) as u32 % (256 << 10) + 1,
            _ => (r >> 16) as u32 % 4096 + 1,
        };
        let align = [0, 16, 256, 4096, 16 << 10, 64 << 10][(r >> 40) as usize % 6];
        let p = loop {
            match h.alloc(len, align) {
                Ok(p) => break p,
                Err(AllocErr::Need(n)) => {
                    let base = match freed.iter().position(|&(_, l)| l == n.bytes) {
                        Some(i) => freed.swap_remove(i).0,
                        None => {
                            next_base += n.bytes + REGION_ALIGN;
                            next_base - n.bytes - REGION_ALIGN
                        }
                    };
                    h.add(base, n).unwrap();
                    regions.push((base, n.bytes));
                }
                Err(AllocErr::Invalid) => unreachable!(),
            }
        };
        assert_eq!(p % align.max(GRAN), 0);
        let end = p + len;
        assert!(
            regions.iter().any(|&(b, l)| p >= b && end <= b + l),
            "{p:#x}+{len} outside"
        );
        if let Some((&q, &l)) = live.range(..end).next_back() {
            assert!(q + l <= p, "{p:#x}+{len} overlaps {q:#x}+{l}");
        }
        live.insert(p, len);
    }
    for b in h.take_releases() {
        regions.retain(|&(x, _)| x != b);
    }
    let held: u64 = regions.iter().map(|&(_, l)| u64::from(l)).sum();
    assert_eq!(h.stats().committed, held);
    for k in live.keys().copied().collect::<Vec<_>>() {
        assert!(h.free(k));
    }
    for b in h.take_releases() {
        regions.retain(|&(x, _)| x != b);
    }
    assert_eq!(h.stats().in_use, 0);
    assert_eq!(
        regions.len(),
        KEEP_IDLE as usize,
        "one idle chunk left: {regions:x?}"
    );
    assert_eq!(h.stats().committed, u64::from(CHUNK));
}

/// Row 439 N3: a block reports dirty once any of its bytes was handed out before; fresh memory
/// (the region's zero pages) is clean, and coalescing a dirty block into clean space keeps it dirty.
#[test]
fn reused_blocks_report_dirty_and_fresh_ones_clean() {
    let mut h = GuestHeap::default();
    chunk(&mut h, C0);
    let (a, da) = h.alloc_dirty(100, 0).unwrap();
    assert_eq!((a, da), (C0, 0));
    let (b, db) = h.alloc_dirty(100, 0).unwrap();
    assert_eq!((b, db), (C0 + 112, 0));
    assert!(h.free(a));
    assert_eq!(h.alloc_dirty(100, 0).unwrap(), (a, 112));
    assert!(h.free(a));
    assert!(h.free(b));
    let (c, dc) = h.alloc_dirty(1000, 0).unwrap();
    assert_eq!(
        (c, dc),
        (C0, 224),
        "only the bytes handed out before are dirty"
    );
    assert!(h.free(c));
    let (d, dd) = h.alloc_dirty(64 << 10, 64 << 10).unwrap();
    assert_eq!(
        (d, dd),
        (C0, 1008),
        "a freed prefix coalesced into the untouched tail"
    );
    let (e, de) = h.alloc_dirty(64 << 10, 64 << 10).unwrap();
    assert_eq!((e, de), (C0 + (64 << 10), 0), "untouched space stays clean");
    let big = Need {
        bytes: 2 << 20,
        big: true,
    };
    h.add(0x4000_0000, big).unwrap();
    assert_eq!(h.alloc_dirty(2 << 20, 0).unwrap(), (0x4000_0000, 0));
}

/// Releases that did not go out come back ahead of newer ones; a refused region is owed its
/// VirtualFree unless its base is one the heap holds.
#[test]
fn releases_put_back_keep_their_order() {
    let mut h = GuestHeap::default();
    chunk(&mut h, C0);
    h.give_back(0x2000_0000);
    h.give_back(C0);
    h.give_back(0);
    let r = h.take_releases();
    assert_eq!(r, vec![0x2000_0000]);
    h.give_back(0x3000_0000);
    h.put_back_releases(r);
    assert!(h.releases_due());
    assert_eq!(h.take_releases(), vec![0x2000_0000, 0x3000_0000]);
    assert!(!h.releases_due());
}
