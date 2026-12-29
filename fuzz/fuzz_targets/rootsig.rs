//! Serialized root signatures (a DXBC container with RTS0, or a bare RTS0 payload): the
//! D3D12 runtime's parser (and its re-serialization) and the DXIL translator's reader; the
//! runtime's root-signature and pipeline-state checks (VMMATE_D3D12_VALIDATE: `validate`,
//! `psocheck`) on the same bytes as shader containers.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_d3d12::psocheck::{self, Root, RtBlend};
use vmmate_d3d12::rootsig::{RootSignature, rts0_payload};

fuzz_target!(|data: &[u8]| {
    if let Ok(sig) = RootSignature::parse(data) {
        let _ = sig.dwords();
        let _ = sig.validate();
        if let Ok(blob) = sig.serialize()
            && let Err(e) = RootSignature::parse(&blob)
        {
            panic!("re-serialized root signature does not parse: {e:?}");
        }
    }
    let p = rts0_payload(data).unwrap_or(data);
    let _ = vmmate_dxil::rootsig::parse_rts0(p);
    pso(data);
});

/// The bytes as a pipeline: a 48-byte head (render-target count, formats, blend), the rest
/// split into a vertex and a pixel shader at a point the head picks.
fn pso(data: &[u8]) {
    let Some((head, rest)) = data.split_at_checked(48) else {
        return;
    };
    let cut = (rest.len() as u64 * u64::from(head[0]) / 255) as usize;
    let (vs, ps) = rest.split_at(cut);
    let mut rt = [RtBlend::default(); 8];
    for (i, t) in rt.iter_mut().enumerate() {
        let b = head[8 + i];
        *t = RtBlend {
            blend: b & 1 != 0,
            logic_op: b & 2 != 0,
            factors: [
                u32::from(b >> 2),
                u32::from(head[16 + i]),
                0,
                u32::from(head[24 + i] & 31),
            ],
        };
    }
    let rtv_formats: [u32; 8] = std::array::from_fn(|i| u32::from(head[32 + i]));
    let g = psocheck::Graphics {
        vs: Some(vs),
        ps: Some(ps),
        gs: (head[1] & 1 != 0).then_some(ps),
        hs: None,
        ds: None,
        root: Root::None,
        independent_blend: head[2] & 1 != 0,
        rt,
        rtv_formats,
        num_render_targets: u32::from(head[3]),
        stream_output: head[4] & 1 != 0,
    };
    let _ = psocheck::graphics(&g);
    let _ = psocheck::compute(&psocheck::Compute {
        cs: Some(rest),
        root: Root::None,
    });
}
