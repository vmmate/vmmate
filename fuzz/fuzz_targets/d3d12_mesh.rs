//! D3D12 mesh shaders (docs/designs/d3d12-mesh.md): the pixel-shader / mesh-shader signature
//! linkage at pipeline creation (two DXIL containers), DISPATCH_MESH command signatures and
//! their argument records, and the executor protocol's records (Ext::DispatchMesh among them).
//! The first byte picks the parser; run with debug assertions (`-a`) so overflows trap.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_d3d12::indirect::{Budget, RawArg, Signature, decode};
use vmmate_d3d12::mesh::{grid_runs, link_pixel};

fn word(b: &[u8], i: usize) -> u32 {
    b.get(i * 4..i * 4 + 4)
        .map_or(0, |w| u32::from_le_bytes(w.try_into().unwrap_or_default()))
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 3 {
        0 => {
            // [split u16] ms bytes, ps bytes
            if rest.len() < 2 {
                return;
            }
            let at = usize::from(u16::from_le_bytes([rest[0], rest[1]]));
            let rest = &rest[2..];
            let (ms, ps) = rest.split_at(at.min(rest.len()));
            let _ = link_pixel(ms, ps);
            let _ = link_pixel(ps, ms);
        }
        1 => {
            // stride, n (<= 8) argument descriptions of 4 words, then records
            let stride = word(rest, 0);
            let n = (word(rest, 1) % 9) as usize;
            let args: Vec<RawArg> = (0..n)
                .map(|i| RawArg {
                    ty: word(rest, 2 + i * 4) % 16,
                    a: word(rest, 3 + i * 4),
                    b: word(rest, 4 + i * 4),
                    c: word(rest, 5 + i * 4),
                })
                .collect();
            let recs = rest.get((2 + n * 4) * 4..).unwrap_or_default();
            for s in [Signature::new_mesh(stride, &args, None), Signature::new(stride, &args, None)]
                .into_iter()
                .flatten()
            {
                let mut budget = Budget::default();
                let step = (s.stride as usize).max(1);
                for rec in recs.chunks(step).take(64) {
                    if let Some(d) = decode(&s, rec) {
                        let _ = budget.admit(&d);
                    }
                }
            }
            let _ = grid_runs([word(rest, 0), word(rest, 1), word(rest, 2)]);
        }
        _ => {
            let _ = vmmate_gpucmd::decode_any_record(rest);
        }
    }
});
