#![no_main]
//! The ER1 resume tracker (docs/designs/gpu-resume.md) under untrusted input: any command
//! stream the decoder accepts, interleaved with draws, UAV writes, merges and encoder ends.
//! No panic; an encoder with nothing recorded never splits.

use libfuzzer_sys::fuzz_target;
use vmmate_gpucmd::decode_any_record;
use vmmate_gpucmd::resume::{Pending, Tracker};

fuzz_target!(|data: &[u8]| {
    let mut t = Tracker::new();
    let mut p = Pending::default();
    let mut rest = data;
    // a control byte, then for kind 0 an opcode (u16) and a length-prefixed payload
    while let Some((&k, tail)) = rest.split_first() {
        rest = tail;
        match k % 8 {
            0 => {
                let [o0, o1, len, more @ ..] = rest else {
                    break;
                };
                let n = usize::from(*len).min(more.len());
                let (payload, next) = more.split_at(n);
                rest = next;
                let mut rec = Vec::with_capacity(n + 8);
                rec.extend_from_slice(&((n + 8) as u32).to_le_bytes());
                rec.extend_from_slice(&[*o0, *o1, 0, 0]);
                rec.extend_from_slice(payload);
                if let Ok(c) = decode_any_record(&rec) {
                    t.observe(&c);
                }
            }
            1 | 2 => {
                let indirect = (k & 0x10 != 0).then(|| u32::from(k >> 5));
                if t.conflict(&p, indirect).is_some() {
                    p.clear();
                }
                t.note_draw(&mut p, indirect);
            }
            3 => t.uav_writes(&mut p),
            4 => p.add_opaque(),
            5 => p.merged_by_texture(),
            6 => p.add(u32::from(k)),
            _ => p.clear(),
        }
        let empty = Pending::default();
        assert_eq!(t.conflict(&empty, None), None);
    }
});
