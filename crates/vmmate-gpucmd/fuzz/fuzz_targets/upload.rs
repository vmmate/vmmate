//! The upload-heap logic the zero-copy executor relies on (vmmate_gpucmd::upload), driven by
//! arbitrary bytes: heap references and Data::resolve agree and stay in bounds, busy-update
//! plans partition the buffer, and the heap allocator never hands out a range that overlaps
//! one still live (not yet released by its fence) or lies outside the heap.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_gpucmd::Data;
use vmmate_gpucmd::upload::{HeapAlloc, heap_ref, plan_busy_update};

fn u64_at(d: &[u8], i: usize) -> u64 {
    let mut b = [0u8; 8];
    for (k, x) in b.iter_mut().enumerate() {
        *x = d.get(i + k).copied().unwrap_or(0);
    }
    u64::from_le_bytes(b)
}

fuzz_target!(|d: &[u8]| {
    if d.len() < 24 {
        return;
    }
    let (offset, len, heap_len) = (u64_at(d, 0), u64_at(d, 8), (u64_at(d, 16) % (1 << 20)) as usize);
    let heap = vec![0u8; heap_len];
    let r = heap_ref(offset, len, heap_len);
    let resolved = Data::Heap { offset, len }.resolve(&heap);
    assert_eq!(r.is_some(), resolved.is_some());
    if let Some(r) = r {
        assert!(r.start.checked_add(r.len).is_some_and(|e| e <= heap_len));
        assert_eq!(resolved.map(<[u8]>::len), Some(r.len));
    }
    // busy-update plans: untouched ranges + the update cover the buffer exactly
    let (blen, boff, n) = (offset as usize % (64 << 20), len as usize % (64 << 20), heap_len);
    if let Some(p) = plan_busy_update(blen, boff, n, d[0] & 1 != 0, d[0] & 2 != 0) {
        assert_eq!(p.untouched[0], 0..boff);
        assert_eq!(p.untouched[1], boff + n..blen);
        assert_eq!(p.untouched_bytes() + n, blen);
    } else {
        assert!(n == 0 || boff.checked_add(n).is_none_or(|e| e > blen));
    }
    // allocator: a script of allocations, fence marks and completions
    let cap = 256 * (1 + u64::from(d[1] % 64));
    let mut h = HeapAlloc::new(cap, 256);
    let mut live: Vec<(u64, u64, u64)> = Vec::new(); // (fence that frees it, offset, len)
    let (mut fence, mut done) = (1u64, 0u64);
    for c in d[24..].chunks(3) {
        match c[0] % 4 {
            0 | 1 => {
                let n = u64::from(u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)])) % (cap + 8);
                if let Some(o) = h.alloc(n) {
                    assert!(n > 0 && o + n <= cap && o % 256 == 0);
                    for &(_, lo, ln) in &live {
                        assert!(o + n <= lo || lo + ln <= o, "overlaps a live range");
                    }
                    live.push((u64::MAX, o, n));
                }
            }
            2 => {
                h.mark(fence);
                for l in live.iter_mut().filter(|l| l.0 == u64::MAX) {
                    l.0 = fence;
                }
                fence += 1;
            }
            _ => {
                done = (done + 1 + u64::from(*c.get(1).unwrap_or(&0) % 3)).min(fence - 1);
                h.retire(done);
                live.retain(|l| l.0 > done);
            }
        }
        assert!(h.in_use() <= cap);
    }
});
