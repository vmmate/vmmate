#![no_main]
//! The occlusion tracker and decoder under untrusted input: any Begin/End/draw/flush order from
//! the producer, any payload. Checks the invariants the sum kernel relies on.

use libfuzzer_sys::fuzz_target;
use vmmate_gpucmd::occlusion::{SLOTS, Tracker, apply};
use vmmate_gpucmd::{Any, Ext, decode_any_record, encode_record};

fuzz_target!(|data: &[u8]| {
    // the decoder: the input as a record payload under the occlusion opcode
    let mut rec = Vec::with_capacity(data.len() + 8);
    rec.extend_from_slice(&((data.len() + 8) as u32).to_le_bytes());
    rec.extend_from_slice(&vmmate_gpucmd::cmd::op::OCCLUSION.to_le_bytes());
    rec.extend_from_slice(&[0, 0]);
    rec.extend_from_slice(data);
    if let Ok(Any::Ext(c @ Ext::Occlusion(_))) = decode_any_record(&rec) {
        assert_eq!(decode_any_record(&encode_record(&c)), Ok(Any::Ext(c)));
    }

    // the tracker: 3 bytes per event
    let cells = u32::from(data.first().copied().unwrap_or(0)) * 4;
    let mut t = Tracker::new(cells);
    let mut vis = vec![0u64; SLOTS as usize];
    let mut out = vec![0u64; cells as usize];
    for (i, ev) in data.get(1..).unwrap_or_default().chunks(3).enumerate() {
        let (k, a, b) = (ev[0], u32::from(*ev.get(1).unwrap_or(&0)), *ev.get(2).unwrap_or(&0));
        match k % 6 {
            0 => t.begin(a | (u32::from(b) << 8), b & 1 != 0),
            1 => t.end(a | (u32::from(b) << 8)),
            2 | 3 => {
                if let Some(m) = t.draw(u64::from(a % 8), b & 3 != 0) {
                    assert!(m.slot < SLOTS);
                    vis[m.slot as usize] = vis[m.slot as usize].wrapping_add(u64::from(b) * 1000 + i as u64);
                }
            }
            4 => t.blind(),
            _ => {
                let f = t.flush();
                let mut seen = std::collections::BTreeSet::new();
                for e in &f.entries {
                    assert!(seen.insert(e.cell), "one entry per cell");
                    assert!(e.cell < cells);
                    let end = e.first as usize + e.count as usize;
                    assert!(end <= f.slots.len());
                    assert!(f.slots[e.first as usize..end].iter().all(|&s| s < SLOTS));
                    let old = out[e.cell as usize];
                    out[e.cell as usize] = apply(e, &f.slots, &vis, old);
                }
                vis.fill(0);
            }
        }
    }
});
