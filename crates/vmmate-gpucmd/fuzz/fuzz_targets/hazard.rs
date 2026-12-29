#![no_main]
//! ER2's hazard primitives (docs/designs/gpu-hazard-ranges.md) under arbitrary input, against
//! naive oracles: `Ranges` never answers "no overlap" for a range it was given, and `Named`
//! answers exactly like a list of its members (never "unnamed" for a member's overlap).

use libfuzzer_sys::fuzz_target;
use vmmate_gpucmd::hazard::{Mem, Named, Ranges};

fn word(b: &[u8], i: usize) -> u64 {
    let mut w = [0u8; 2];
    for (k, x) in w.iter_mut().enumerate() {
        *x = b.get(i + k).copied().unwrap_or(0);
    }
    u64::from(u16::from_le_bytes(w))
}

fuzz_target!(|data: &[u8]| {
    let mut ranges = Ranges::<u8>::default();
    let mut given: Vec<(u8, u64, u64)> = Vec::new();
    let mut named = Named::<u8>::default();
    let mut members: Vec<Mem<u8>> = Vec::new();
    for c in data.chunks(6) {
        let (k, a, b) = (c[0], word(c, 1), word(c, 3));
        let heap = k & 3;
        let (start, end) = (a.min(b), a.max(b));
        let m = match k >> 6 {
            0 => Mem::Own(usize::from(k & 7)),
            1 => Mem::Sparse,
            _ => Mem::Placed { heap, start, end },
        };
        match (k >> 2) & 3 {
            0 => {
                ranges.insert(heap, start, end);
                given.push((heap, start, end));
            }
            1 => {
                named.add(m);
                members.push(m);
            }
            2 => {
                if let Some(i) = members.iter().position(|x| *x == m) {
                    members.swap_remove(i);
                    named.remove(m);
                }
            }
            _ => {}
        }
        // every range given still overlaps itself; a query matching one overlaps
        for &(h, s, e) in &given {
            assert!(ranges.overlaps(h, s, e));
        }
        let want = members.iter().any(|x| x.hits(&m));
        assert_eq!(named.names(&m), want, "{m:?} against {members:?}");
    }
});
