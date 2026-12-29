//! Stream-output mesh functions (vmmate-dxbc `gs::translate_so_mesh`): the D3D11 MSL stays
//! byte-identical (FNV-1a of the source, recorded before the D3D12 origin mode existed), and the
//! origin mode (D3D12 BufferFilledSize words, docs/designs/d3d12-streamout.md) adds its parts.

use vmmate_dxbc::ShaderKind::{Geometry, Vertex};
use vmmate_dxbc::asm::*;
use vmmate_dxbc::msl::gs::{InputTopology, SoLayout, translate_so_mesh};
use vmmate_dxbc::opcodes::reg;

fn io() -> [Sig<'static>; 2] {
    [
        Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
        Sig::f("COLOR", 0, 0, 1, 0xf),
    ]
}

fn vs() -> Vec<u8> {
    let ins = [
        Sig::f("POSITION", 0, 0, 0, 0xf),
        Sig::f("COLOR", 0, 0, 1, 0xf),
    ];
    let mut a = Asm::new(Vertex, 4, 0);
    a.ins("mov", &[o(0, "xyzw"), v(0, "xyzw")])
        .ins("mov", &[o(1, "xyzw"), v(1, "xyzw")])
        .ins("ret", &[]);
    shader(&ins, &io(), &a)
}

fn vin(vertex: u32, register: u32, swz: &str) -> Opnd {
    Opnd::src(reg::INPUT, &[vertex, register], swz)
}

/// gs_4_0, point in, a 4-vertex strip out (a fixed output of 2 triangles).
fn gs_quad() -> Vec<u8> {
    let mut a = Asm::new(Geometry, 4, 0);
    a.insc("dcl_gs_input_primitive", 1, &[])
        .insc("dcl_gs_output_primitive_topology", 5, &[])
        .full("dcl_max_output_vertex_count", 0, &[], &[], &[4]);
    for (dx, dy) in [(-0.25, -0.25), (-0.25, 0.25), (0.25, -0.25), (0.25, 0.25)] {
        a.ins(
            "add",
            &[
                o(0, "xy"),
                vin(0, 0, "xyxx"),
                Opnd::immf([dx, dy, 0.0, 0.0]),
            ],
        )
        .ins("mov", &[o(0, "zw"), vin(0, 0, "xxzw")])
        .ins("mov", &[o(1, "xyzw"), vin(0, 1, "xyzw")])
        .ins("emit", &[]);
    }
    a.ins("cut", &[]).ins("ret", &[]);
    shader(&io(), &io(), &a)
}

/// gs_4_0, point in, a point out only when its red is nonzero (a varying output).
fn gs_var() -> Vec<u8> {
    let mut a = Asm::new(Geometry, 4, 0);
    a.insc("dcl_gs_input_primitive", 1, &[])
        .insc("dcl_gs_output_primitive_topology", 1, &[])
        .full("dcl_max_output_vertex_count", 0, &[], &[], &[1])
        .insc("if", 0x80, &[vin(0, 1, "xxxx")])
        .ins("mov", &[o(0, "xyzw"), vin(0, 0, "xyzw")])
        .ins("mov", &[o(1, "xyzw"), vin(0, 1, "xyzw")])
        .ins("emit", &[])
        .ins("endif", &[])
        .ins("ret", &[]);
    shader(&io(), &io(), &a)
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// (name, geometry shader, topology, layout): one target, two targets with a gap, rasterized.
fn cases() -> Vec<(&'static str, Option<Vec<u8>>, InputTopology, SoLayout)> {
    let one = SoLayout::new(&[(0, 0, 4, 0), (1, 0, 4, 0)], [0; 4], false).unwrap();
    let two = SoLayout::new(
        &[(0, 0, 4, 0), (0xff, 0, 1, 1), (1, 0, 3, 1)],
        [0, 32, 0, 0],
        false,
    )
    .unwrap();
    let rast = SoLayout::new(&[(1, 1, 2, 0)], [0; 4], true).unwrap();
    vec![
        ("vs-tri-one", None, InputTopology::TriangleList, one.clone()),
        (
            "vs-strip-two",
            None,
            InputTopology::TriangleStrip,
            two.clone(),
        ),
        (
            "vs-points-rast",
            None,
            InputTopology::PointList,
            rast.clone(),
        ),
        (
            "gs-quad-one",
            Some(gs_quad()),
            InputTopology::PointList,
            one.clone(),
        ),
        (
            "gs-quad-two",
            Some(gs_quad()),
            InputTopology::PointList,
            two,
        ),
        (
            "gs-var-rast",
            Some(gs_var()),
            InputTopology::PointList,
            rast,
        ),
        ("gs-var-one", Some(gs_var()), InputTopology::PointList, one),
    ]
}

/// The D3D11 stream-output MSL, as it was before the origin mode (2026-11-06, origin/main 98a61945)
/// plus `VmmSoDraw::cull` (a rasterized stream whose scissor is empty still streams)
/// and the rasterized position marked `[[position, invariant]]`.
#[test]
fn d3d11_so_msl_unchanged() {
    let want: &[(&str, u64)] = &[
        ("vs-tri-one", 0x4b32_f07b_56eb_38a4),
        ("vs-strip-two", 0x06c9_d42a_2498_40f4),
        ("vs-points-rast", 0xe197_4c50_2afe_40a1),
        ("gs-quad-one", 0xe3f2_b653_c044_ed1b),
        ("gs-quad-two", 0x07d9_246e_d8ed_a6cb),
        ("gs-var-rast", 0x8431_f28f_7fd3_714a),
        ("gs-var-one", 0x3434_94bb_8b17_31a6),
    ];
    let vs = vs();
    let mut got = Vec::new();
    for (name, gs, t, so) in cases() {
        let m = translate_so_mesh(gs.as_deref(), &vs, t, &so).unwrap();
        got.push((name, fnv(&m.source)));
    }
    if want.is_empty() {
        panic!("record these: {got:#x?}");
    }
    assert_eq!(got, want);
}

#[test]
fn origin_mode_reads_the_snapshot_and_keeps_words_in_range() {
    use vmmate_dxbc::msl::gs::{SO_ORIGIN_SLOT, translate_so_mesh_origin};
    let vs = vs();
    for (name, gs, t, so) in cases() {
        let d3d11 = translate_so_mesh(gs.as_deref(), &vs, t, &so)
            .unwrap()
            .source;
        let m = translate_so_mesh_origin(gs.as_deref(), &vs, t, &so)
            .unwrap()
            .source;
        if let Ok(dir) = std::env::var("VMM_SO_DUMP") {
            std::fs::write(format!("{dir}/{name}-d3d11.metal"), &d3d11).unwrap();
            std::fs::write(format!("{dir}/{name}-origin.metal"), &m).unwrap();
        }
        assert!(!d3d11.contains("vmm_soorg"), "{name}");
        assert!(
            m.contains(&format!(
                "device const uint *vmm_soorg [[buffer({SO_ORIGIN_SLOT})]]"
            )),
            "{name}: {m}"
        );
        assert!(m.contains("VmmSoDraw vmm_sd = vmm_sod;"), "{name}");
        for b in so.slots() {
            assert!(
                m.contains(&format!(
                    "atomic_fetch_min_explicit(vmm_soc{b}, vmm_sod.size[{b}], memory_order_relaxed);"
                )),
                "{name}: target {b} clamped"
            );
            assert!(
                m.contains(&format!(
                    "vmm_sd.base[{b}] = min(vmm_soorg[{b}], vmm_sod.size[{b}]);"
                )),
                "{name}: target {b} starts at its clamped word"
            );
            assert!(
                m.contains(&format!(
                    "atomic_fetch_max_explicit(vmm_soc{b}, vmm_sb{b} + vmm_cnt * "
                )),
                "{name}: fixed output advances word {b}"
            );
        }
        // after the prologue only the local copy is read (its bases and limit are the GPU's)
        let tail = &m[m.find("vmm_sd.limit = uint(vmm_lim);").unwrap()..];
        // (except the draw's cull flag, which the GPU never changes)
        assert!(
            !tail.replace("vmm_sod.cull", "").contains("vmm_sod."),
            "{name}: {tail}"
        );
        assert!(
            m.contains("ulong vmm_lim = ulong(vmm_sod.limit);"),
            "{name}"
        );
    }
}

/// The origin mode's arithmetic for one target on the CPU (the MSL's statements, in u32 and u64
/// as written there): whatever the app's word, every write lands inside the view and the word
/// ends inside it.
#[test]
fn origin_arithmetic_never_leaves_the_view() {
    // fixed output: (word before, view size, primitives, bytes per primitive)
    for (word, size, total, per) in [
        (0u32, 1024u32, 10u32, 48u32),
        (1000, 1024, 10, 48),
        (1024, 1024, 10, 48),
        (1025, 1024, 10, 48),
        (0xffff_fff0, 1024, 10, 48),
        (u32::MAX, 1 << 31, u32::MAX, 4),
        (96, 96, 1, 96),
    ] {
        let base = word.min(size);
        let lim = (u64::from(total)).min(u64::from(size - base) / u64::from(per)) as u32;
        let mut w = word.min(size);
        for first in 0..lim.min(64) {
            let at = u64::from(base) + u64::from(first) * u64::from(per);
            assert!(
                at + u64::from(per) <= u64::from(size),
                "{word:#x}: write at {at}"
            );
            w = w.max(base + (first + 1) * per);
        }
        assert!(w <= size, "{word:#x}: word {w}");
        if word <= size {
            assert_eq!(
                u64::from(w),
                u64::from(word) + u64::from(lim.min(64)) * u64::from(per)
            );
        }
    }
    // append, one target: the counter is the word (clamped first), each invocation reserves
    for (word, size, cnt, lb) in [
        (0u32, 100u32, 3u32, 12u32),
        (99, 100, 3, 12),
        (0xffff_fff0, 100, 3, 12),
    ] {
        let mut c = word.min(size);
        for _ in 0..20 {
            let o = c;
            c = c.wrapping_add(cnt * lb);
            let k = if o <= size {
                cnt.min((size - o) / lb)
            } else {
                0
            };
            if k < cnt {
                c = c.min(o + k * lb);
            }
            assert!(u64::from(o) + u64::from(k * lb) <= u64::from(size));
        }
        assert!(c <= size, "{word:#x}: counter {c}");
    }
}

/// A guest-written stride past D3D's 2048 bytes (the reviewer's fuzz input carried
/// 0xd3303030) is refused before any code multiplies it, and a primitive's bytes are checked.
#[test]
fn strides_past_the_d3d_maximum_are_refused() {
    let e = [(1u8, 0u8, 4u8, 0u8)];
    for st in [0xd330_3030u32, 2052, !3u32] {
        assert!(
            SoLayout::new(&e, [st, 0, 0, 0], true).is_err(),
            "stride {st:#x}"
        );
    }
    let so = SoLayout::new(&e, [2048, 16, 0, 0], true).unwrap();
    assert_eq!(so.primitive_bytes(3).unwrap(), [6144, 48, 0, 0]);
    assert!(so.primitive_bytes(u32::MAX).is_err());
    let vs = vs();
    for origin in [false, true] {
        let t = InputTopology::TriangleList;
        let m = if origin {
            vmmate_dxbc::msl::gs::translate_so_mesh_origin(None, &vs, t, &so)
        } else {
            translate_so_mesh(None, &vs, t, &so)
        }
        .unwrap();
        assert!(
            m.source.contains("6144u"),
            "a whole primitive at the maximum stride"
        );
    }
}
