//! Fog (docs/specs/d3d9-tables.md section M, FG-1 to FG-9, the cases FG-T names), run on the CPU
//! by the DXBC evaluator (ff_eval.rs): the fixed-function vertex and pixel shaders, and translated
//! vs_1_1, vs_3_0, ps_1_1, ps_2_0 and ps_3_0 shaders. Each expected value is a rule's statement
//! worked through. The device's own choices (FG-2, FG-5, FG-8 and which depth table fog reads)
//! are tested in vmmate-d3d (recorder_tests.rs `d3d9_fog_choice_and_constants`).

#[cfg(target_os = "macos")]
mod common;
mod sm_common;

#[path = "ff_eval.rs"]
mod eval;
#[path = "ff_random.rs"]
mod random;

use random::State;
use std::collections::HashMap;
use vmmate_d3d9::abi::{
    CB_FF, CB_FLOAT, CB_INTBOOL, CB_VMM, Fog, PsVariant, SamplerDim, Semantic, VsVariant, ps_vmm,
    usage, vs_vmm,
};
use vmmate_d3d9::ff::d3d::{self, fog, rs, ta, top, tss};
use vmmate_d3d9::ff::*;
use vmmate_d3d9::sm;

/// The colour fog is applied to (COLOR0 through the stages, or the pixel shader's oC0).
const C: [f32; 4] = [0.9, 0.5, 0.1, 0.75];
/// FOGCOLOR with an alpha that is not 0 (FG-4: ignored).
const FOG_COLOR: u32 = 0x8033_6699;

/// FG-4: f C + (1 - f) Cfog on red, green and blue, the alpha not fogged.
fn fogged(f: f32) -> [f32; 4] {
    let fc = d3d::color(FOG_COLOR);
    std::array::from_fn(|k| {
        if k == 3 {
            C[3]
        } else {
            f * C[k] + (1.0 - f) * fc[k]
        }
    })
}

fn close(a: [f32; 4], b: [f32; 4]) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4)
}

/// Lighting off, stage 0 selecting the diffuse colour, no texture.
fn state(position: Position) -> State {
    let mut rsv = d3d::default_render_states();
    rsv[rs::LIGHTING] = 0;
    rsv[rs::FOGCOLOR] = FOG_COLOR;
    let mut st = d3d::default_stage_states();
    st[0][tss::COLOROP] = top::SELECTARG1;
    st[0][tss::COLORARG1] = ta::DIFFUSE;
    st[0][tss::ALPHAARG1] = ta::DIFFUSE;
    State {
        rs: rsv,
        tss: st,
        vertex: VertexInputs {
            position,
            diffuse: true,
            specular: true,
            ..Default::default()
        },
        textures: [SamplerDim::None; 8],
        transforms: Transforms::default(),
        material: Material::default(),
        lights: [None; 8],
    }
}

fn set_fog(s: &mut State, table: u32, vertex: u32, [start, end, density]: [f32; 3]) {
    s.rs[rs::FOGENABLE] = 1;
    s.rs[rs::FOGTABLEMODE] = table;
    s.rs[rs::FOGVERTEXMODE] = vertex;
    s.rs[rs::FOGSTART] = start.to_bits();
    s.rs[rs::FOGEND] = end.to_bits();
    s.rs[rs::FOGDENSITY] = density.to_bits();
}

/// The pixel constants as the device fills them (core.rs `ps_vmm` and `ff::ps_constants`).
fn ps_cbs(s: &State) -> HashMap<u32, Vec<[f32; 4]>> {
    let mut m = vec![[0.0; 4]; ps_vmm::SIZE as usize];
    ps_constants(&s.inputs(), &mut m);
    m[ps_vmm::FOG_COLOR as usize] = d3d::color(s.rs[rs::FOGCOLOR]);
    m[ps_vmm::FOG_PARAMS as usize] = fog_params(&s.rs);
    HashMap::from([(CB_VMM, m)])
}

/// The fixed-function pixel shader of `s` with the device's `fog` and `fog_z` on one pixel at
/// SV_Position `pos` with FOG0 `fog0`; COLOR0 is [`C`].
fn ff_pixel(s: &State, fog: Fog, fog_z: bool, fog0: [f32; 4], pos: [f32; 4]) -> [f32; 4] {
    let mut key = ps_key(&s.inputs(), 0, fog);
    key.fog_z = fog_z;
    let inputs = HashMap::from([(0, pos), (1, C), (2, [0.0; 4]), (11, fog0)]);
    eval::run(&ps(&key), &inputs, &ps_cbs(s)).0[&0]
}

/// The fixed-function vertex shader of `s` on one vertex: (COLOR1, FOG0).
fn ff_vertex(s: &State, pos: [f32; 4], specular: [f32; 4]) -> ([f32; 4], [f32; 4]) {
    let i = s.inputs();
    let dxbc = vs(&vs_key(&i));
    let cbs = HashMap::from([
        (CB_FF, vs_constants(&i)),
        (CB_VMM, vec![[0.0; 4]; vs_vmm::SIZE as usize]),
    ]);
    let feed = HashMap::from([(0, pos), (1, [0.0, 0.0, 1.0, 0.0]), (2, C), (3, specular)]);
    let o = eval::run(&dxbc, &feed, &cbs).0;
    (o[&2], o[&11])
}

/// A translated vs_1_1 to vs_3_0 shader on one vertex at (0, 0, 0.5) with float constants
/// `c`: its outputs by register.
fn sm_vertex(src: &str, c: &[[f32; 4]]) -> HashMap<u64, [f32; 4]> {
    sm_vertex_with(src, c, false, &VsVariant::default())
}

/// [`sm_vertex`] with boolean constant b0 and variant `v`.
fn sm_vertex_with(src: &str, c: &[[f32; 4]], b0: bool, v: &VsVariant) -> HashMap<u64, [f32; 4]> {
    let p = sm::parse(&sm_common::asm(src)).unwrap();
    let (dxbc, _) = sm::translate_vs(&p, v).unwrap();
    let mut f = vec![[0.0; 4]; 256];
    f[..c.len()].copy_from_slice(c);
    // 16 integer registers, then the booleans, one a register
    let mut ib = vec![[0.0; 4]; 32];
    ib[16][0] = f32::from_bits(u32::from(b0));
    let cbs = HashMap::from([
        (CB_FLOAT, f),
        (CB_INTBOOL, ib),
        (CB_VMM, vec![[0.0; 4]; vs_vmm::SIZE as usize]),
    ]);
    let feed = HashMap::from([(0, [0.0, 0.0, 0.5, 1.0])]);
    eval::run(&dxbc, &feed, &cbs).0
}

/// A translated pixel shader writing [`C`] (from c0) under `v`, on one pixel at SV_Position
/// `pos` with FOG0 `fog0`, the fog states of `s`.
fn sm_pixel(src: &str, v: &PsVariant, s: &State, fog0: [f32; 4], pos: [f32; 4]) -> [f32; 4] {
    let p = sm::parse(&sm_common::asm(src)).unwrap();
    let (dxbc, _) = sm::translate_ps(&p, v).unwrap();
    let mut cbs = ps_cbs(s);
    let mut f = vec![[0.0; 4]; 256];
    f[0] = C;
    cbs.insert(CB_FLOAT, f);
    let inputs = HashMap::from([(0, pos), (12, fog0)]);
    eval::run(&dxbc, &inputs, &cbs).0[&0]
}

/// FG-3: `LINEAR` (end - d) / (end - start), 1 at start and 0 at end; `EXP` 1 / e^(d density);
/// `EXP2` 1 / e^((d density)^2); clamped to 0 to 1. FG-3a: `LINEAR` with end = start is, as
/// pixel fog, 1 below start and 0 from start on, and as vertex fog 0 at every depth. FG-4 with a
/// fog colour whose alpha is not 0. Table fog with an affine projection (FG-7b), d from FOG0's
/// clip z and w as the device feeds it.
#[test]
fn fg3_formulas_clamp_and_blend() {
    let at = |table: u32, params: [f32; 3], d: f32| {
        let mut s = state(Position::Xyz);
        set_fog(&mut s, table, fog::NONE, params);
        let mode = table_mode(&s.rs).unwrap();
        ff_pixel(&s, mode, true, [0.0, d * 2.0, 2.0, 0.0], [0.0; 4])
    };
    let linear = |d| at(fog::LINEAR, [0.25, 0.75, 1.0], d);
    for (d, f) in [
        (0.25, 1.0),
        (0.75, 0.0),
        (0.375, 0.75),
        (0.0, 1.0),
        (1.0, 0.0),
    ] {
        let got = linear(d);
        assert!(close(got, fogged(f)), "linear d {d}: {got:?}");
    }
    for d in [0.0f32, 0.25, 1.0] {
        let got = at(fog::EXP, [0.0, 1.0, 2.0], d);
        assert!(close(got, fogged((-d * 2.0).exp())), "exp d {d}: {got:?}");
        let got = at(fog::EXP2, [0.0, 1.0, 2.0], d);
        assert!(
            close(got, fogged((-(d * 2.0).powi(2)).exp())),
            "exp2 d {d}: {got:?}"
        );
    }
    // a negative density gives a factor above 1: clamped
    assert!(close(at(fog::EXP, [0.0, 1.0, -2.0], 0.5), fogged(1.0)));
    assert!(close(at(fog::EXP2, [0.0, 1.0, 2.0], 4.0), fogged(0.0)));
    // FG-3a
    for (d, f) in [(0.25, 1.0), (0.5, 0.0), (0.75, 0.0)] {
        let got = at(fog::LINEAR, [0.5, 0.5, 1.0], d);
        assert!(close(got, fogged(f)), "end = start, d {d}: {got:?}");
        let mut s = state(Position::Xyz);
        set_fog(&mut s, fog::NONE, fog::LINEAR, [0.5, 0.5, 1.0]);
        let (_, f0) = ff_vertex(&s, [0.0, 0.0, d, 1.0], [0.0; 4]);
        assert_eq!(f0[0], 0.0, "vertex fog, end = start, d {d}");
    }
    // FG-1: the fog registers (start, end, density, 1 / (end - start))
    let mut s = state(Position::Xyz);
    set_fog(&mut s, fog::LINEAR, fog::NONE, [0.25, 0.75, 3.0]);
    assert_eq!(fog_params(&s.rs), [0.25, 0.75, 3.0, 2.0]);
    let d = d3d::default_render_states();
    assert_eq!(fog_params(&d), [0.0, 1.0, 1.0, 1.0]);
}

/// FG-2: with FOGENABLE `FALSE` no vertex output changes, whatever the modes: the specular
/// alpha passes, FOG0 holds no factor; the same as with every fog state at its default.
#[test]
fn fg2_fog_off_changes_no_vertex_output() {
    for position in [Position::Xyz, Position::Transformed] {
        let pos = [8.0, 8.0, 0.5, 1.0];
        let spec = [0.1, 0.2, 0.3, 0.4];
        let mut s = state(position);
        set_fog(&mut s, fog::NONE, fog::LINEAR, [0.0, 0.25, 2.0]);
        s.rs[rs::RANGEFOGENABLE] = 1;
        s.rs[rs::FOGENABLE] = 0;
        let off = ff_vertex(&s, pos, spec);
        assert_eq!(off, ff_vertex(&state(position), pos, spec));
        assert!(close(off.0, spec), "{off:?}");
        assert_eq!(off.1[0], 0.0);
        s.rs[rs::FOGTABLEMODE] = fog::EXP;
        assert_eq!(ff_vertex(&s, pos, spec), off);
    }
}

/// FG-5: with both modes set, pixel fog with the table formula and no vertex fog: FOG0.x holds
/// no factor. FG-9, fixed function: v1.w is the vertex's specular alpha under table fog, under
/// vertex fog (where FOG0.x holds the factor, not v1.w) and with fog off.
#[test]
fn fg5_table_mode_wins() {
    let mut s = state(Position::Xyz);
    set_fog(&mut s, fog::LINEAR, fog::LINEAR, [0.0, 1.0, 1.0]);
    let (c1, f0) = ff_vertex(&s, [0.0, 0.0, 0.5, 1.0], [0.0, 0.0, 0.0, 0.3]);
    assert_eq!((c1[3], f0[0]), (0.3, 0.0));
    s.rs[rs::FOGTABLEMODE] = fog::NONE;
    let (c1, f0) = ff_vertex(&s, [0.0, 0.0, 0.5, 1.0], [0.0, 0.0, 0.0, 0.3]);
    assert_eq!((c1[3], f0[0]), (0.3, 0.5));
    s.rs[rs::FOGENABLE] = 0;
    let (c1, f0) = ff_vertex(&s, [0.0, 0.0, 0.5, 1.0], [0.0, 0.0, 0.0, 0.3]);
    assert_eq!((c1[3], f0[0]), (0.3, 0.0));
}

/// FG-6a: d is |camera-space z| (here negative, through a non-identity VIEW), or with
/// RANGEFOGENABLE the camera-space distance; the specular alpha is not used for fog, and it
/// stays the specular alpha in v1.w (FG-9). FG-6 per vertex, interpolated: the pixel reads
/// FOG0.x.
#[test]
fn fg6a_camera_space_depth_and_range() {
    let mut s = state(Position::Xyz);
    set_fog(&mut s, fog::NONE, fog::LINEAR, [0.0, 10.0, 1.0]);
    s.transforms.view = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, -1.0, 0.0],
        [3.0, 4.0, -2.0, 1.0],
    ];
    s.transforms.world[3] = [0.0, 0.0, 0.25, 1.0];
    // camera space (3, 4, -2.5)
    let pos = [0.0, 0.0, 0.25, 1.0];
    let spec = [0.0, 0.0, 0.0, 0.9];
    let (c1, f0) = ff_vertex(&s, pos, spec);
    assert!((f0[0] - 0.75).abs() < 1e-5 && c1[3] == 0.9, "{c1:?} {f0:?}");
    s.rs[rs::RANGEFOGENABLE] = 1;
    let (c1, f0) = ff_vertex(&s, pos, spec);
    let f = 1.0 - 31.25f32.sqrt() / 10.0;
    assert!((f0[0] - f).abs() < 1e-5 && c1[3] == 0.9, "{c1:?} {f0:?}");
    s.rs[rs::FOGVERTEXMODE] = fog::EXP2;
    s.rs[rs::FOGDENSITY] = 0.25f32.to_bits();
    let (_, f0) = ff_vertex(&s, pos, spec);
    assert!((f0[0] - (-31.25f32 / 16.0).exp()).abs() < 1e-5, "{f0:?}");
    s.rs[rs::FOGVERTEXMODE] = fog::EXP;
    let (_, f0) = ff_vertex(&s, pos, spec);
    assert!(
        (f0[0] - (-31.25f32.sqrt() / 4.0).exp()).abs() < 1e-5,
        "{f0:?}"
    );
    let got = ff_pixel(&s, Fog::Vertex, false, [0.25, 0.0, 0.0, 0.0], [0.0; 4]);
    assert!(close(got, fogged(0.25)), "{got:?}");
}

/// FG-6b: untransformed, FOGVERTEXMODE `NONE`: f is the specular alpha as 0 to 1. FG-6c:
/// pre-transformed, f is the specular alpha whatever FOGVERTEXMODE and RANGEFOGENABLE are.
#[test]
fn fg6b_fg6c_specular_alpha() {
    let mut s = state(Position::Xyz);
    set_fog(&mut s, fog::NONE, fog::NONE, [0.0, 1.0, 1.0]);
    let pos = [0.0, 0.0, 0.5, 1.0];
    assert_eq!(ff_vertex(&s, pos, [0.0, 0.0, 0.0, 0.3]).1[0], 0.3);
    assert_eq!(ff_vertex(&s, pos, [0.0, 0.0, 0.0, 1.5]).1[0], 1.0);
    let mut s = state(Position::Transformed);
    set_fog(&mut s, fog::NONE, fog::LINEAR, [0.0, 0.1, 1.0]);
    s.rs[rs::RANGEFOGENABLE] = 1;
    let (c1, f0) = ff_vertex(&s, [8.0, 8.0, 0.5, 1.0], [0.0, 0.0, 0.0, 0.3]);
    assert_eq!((c1[3], f0[0]), (0.3, 0.3));
}

/// FG-6d: a vertex shader's oFog.x, clamped to 0 to 1 per vertex (vs_1_1 and vs_3_0's
/// `dcl_fog` output in the vertex shader); a vs_3_0 shader without a fog output gives f = 0.
/// FG-6e: without oFog, oD1.w as the shader left it, and 0 without an oD1 write; an oD1 write
/// under a mask without .w leaves .w as the last earlier write that ran left it, or 0 with none
/// (OWN where Windows defines no value); an oFog write that does not run (inside `if b0`) gives 1. FG-9 and FG-2: v1 is oD1 as written, its alpha
/// included, whether or not the shader writes oFog; the translation does not depend on the fog
/// states, so fog off leaves it so.
#[test]
fn fg6d_fg6e_fg9_vertex_shaders() {
    for (x, f) in [(0.25, 0.25), (1.5, 1.0), (-1.0, 0.0)] {
        let o = sm_vertex(
            "vs_1_1; dcl_position v0; mov oPos, v0; mov oD1, c0; mov oFog, c1.x",
            &[[0.1, 0.2, 0.3, 0.4], [x, 0.0, 0.0, 0.0]],
        );
        assert_eq!(o[&11][0], f, "oFog {x}");
        assert_eq!(o[&2], [0.1, 0.2, 0.3, 0.4], "oFog {x}");
    }
    let o = sm_vertex(
        "vs_1_1; dcl_position v0; mov oPos, v0; mov oD1, c0",
        &[[0.1, 0.2, 0.3, 0.4]],
    );
    assert_eq!((o[&11][0], o[&2]), (0.4, [0.1, 0.2, 0.3, 0.4]));
    // FG-6e: no earlier write named .w (vs11_d1rgb, vs11_d1rgb2): f = 0 and v1.w = 0 (OWN)
    let o = sm_vertex(
        "vs_1_1; dcl_position v0; mov oPos, v0; mov oD1.xyz, c0",
        &[[0.1, 0.2, 0.3, 0.4]],
    );
    assert_eq!((o[&11][0], o[&2]), (0.0, [0.1, 0.2, 0.3, 0.0]));
    // FG-6e: a masked write leaves .w as the earlier write left it (vs11_d1two: f = v1.w = 0.5
    // there)
    let c = [[0.1, 0.2, 0.3, 0.4], [0.5, 0.6, 0.7, 0.8]];
    let o = sm_vertex(
        "vs_1_1; dcl_position v0; mov oPos, v0; mov oD1, c0; mov oD1.xyz, c1",
        &c,
    );
    assert_eq!((o[&11][0], o[&2]), (0.4, [0.5, 0.6, 0.7, 0.4]));
    let o = sm_vertex(
        "vs_1_1; dcl_position v0; mov oPos, v0; mov oD1.xyz, c1; mov oD1, c0",
        &c,
    );
    assert_eq!((o[&11][0], o[&2]), (0.4, [0.1, 0.2, 0.3, 0.4]));
    let o = sm_vertex(
        "vs_1_1; dcl_position v0; mov oPos, v0; mov oD1.x, c1.yzwx",
        &c,
    );
    assert_eq!((o[&11][0], o[&2]), (0.0, [0.6, 0.0, 0.0, 0.0]));
    let o = sm_vertex(
        "vs_1_1; dcl_position v0; mov oPos, v0; mov oD1.xyz, c1; mov oD1.w, c0",
        &c,
    );
    assert_eq!((o[&11][0], o[&2]), (0.4, [0.5, 0.6, 0.7, 0.4]));
    // a masked write leaves the earlier write's .w whether or not it runs (vs20_d1mif)
    for b0 in [false, true] {
        let o = sm_vertex_with(
            "vs_2_0; dcl_position v0; mov oPos, v0; mov oD1, c0; if b0; add oD1.xy, c1, c1; endif",
            &c,
            b0,
            &VsVariant::default(),
        );
        let want = if b0 {
            (0.4, [1.0, 1.0, 0.3, 0.4])
        } else {
            (0.4, [0.1, 0.2, 0.3, 0.4])
        };
        assert_eq!((o[&11][0], o[&2]), want, "b0 {b0}");
    }
    // FG-6e: only oD1 writes feed f: an oD0 write after a masked oD1 write changes nothing
    let o = sm_vertex(
        "vs_1_1; dcl_position v0; mov oPos, v0; mov oD1.xyz, c1; mov oD0, c0",
        &c,
    );
    assert_eq!((o[&11][0], o[&2]), (0.0, [0.5, 0.6, 0.7, 0.0]));
    // FG-6e: m3x2, m3x3 and m4x3 leave oD1's .w unaffected and hand on nothing: f and v1.w stay
    // the .w of the last earlier write, or 0. `dst` first leaves c1.w in the scratch temp these
    // instructions reuse.
    let m = [
        c[0],
        c[1],
        [1.0, 0.0, 0.0, 0.3],
        [0.0, 1.0, 0.0, 0.3],
        [0.0, 0.0, 1.0, 0.3],
    ];
    for ins in [
        "m3x2 oD1.xy, v0, c2",
        "m3x3 oD1.xyz, v0, c2",
        "m4x3 oD1.xyz, v0, c2",
    ] {
        for (first, f) in [("", 0.0), ("mov oD1, c0;", 0.4)] {
            let src =
                format!("vs_2_0; dcl_position v0; mov oPos, v0; {first} dst r1, c1, c1; {ins}");
            let o = sm_vertex(&src, &m);
            assert_eq!((o[&11][0], o[&2][3]), (f, f), "{src}");
        }
    }
    // FG-6e: sincos and crs must write a temporary register; a vertex shader whose crs or sincos
    // names oD1 is refused at CreateVertexShader (crs: WIN, run 18; sincos: NEEDS-SOURCE,
    // retained), and with a temporary destination both are accepted
    for (ins, ok) in [
        ("crs oD1.xyz, c2, c3", false),
        ("sincos oD1.xy, c2.x, c3, c4", false),
        ("crs r2.xyz, c2, c3", true),
        ("sincos r2.xy, c2.x, c3, c4", true),
    ] {
        let src = format!("vs_2_0; dcl_position v0; mov oPos, v0; mov oD1, c0; {ins}");
        assert_eq!(sm::parse(&sm_common::asm(&src)).is_ok(), ok, "{src}");
    }
    let o = sm_vertex(
        "vs_1_1; dcl_position v0; mov oPos, v0; mov oD1, c0; m3x3 oD1.xyz, v0, c2",
        &m,
    );
    assert_eq!((o[&11][0], o[&2]), (0.4, [0.0, 0.0, 0.5, 0.4]));
    // FG-6e: the only oD1.w write sits in a branch that does not run: f = 0, as without an
    // oD1 write
    for (b0, want) in [(false, (0.0, [0.0; 4])), (true, (0.4, c[0]))] {
        let o = sm_vertex_with(
            "vs_2_0; dcl_position v0; mov oPos, v0; if b0; mov oD1, c0; endif",
            &c,
            b0,
            &VsVariant::default(),
        );
        assert_eq!((o[&11][0], o[&2]), want, "b0 {b0}");
    }
    // the only oD1 write is masked and does not run: f = 0, as without an oD1 write
    let o = sm_vertex(
        "vs_2_0; dcl_position v0; mov oPos, v0; if b0; mov oD1.xyz, c1; endif",
        &c,
    );
    assert_eq!((o[&11][0], o[&2]), (0.0, [0.0; 4]));
    // a predicated write changes only the components its mask names whose predicate lane is
    // true, so a predicated write under .xyz changes no .w
    for (p, want) in [
        ([1.0; 4], (0.4, [0.5, 0.6, 0.7, 0.4])),
        ([0.0; 4], (0.4, [0.1, 0.2, 0.3, 0.4])),
        ([1.0, 1.0, 1.0, 0.0], (0.4, [0.5, 0.6, 0.7, 0.4])),
        ([0.0, 0.0, 0.0, 1.0], (0.4, [0.1, 0.2, 0.3, 0.4])),
    ] {
        let o = sm_vertex(
            "vs_2_x; dcl_position v0; mov oPos, v0; mov oD1, c0; setp_gt p0, c2, c3
             (p0) mov oD1.xyz, c1",
            &[c[0], c[1], p, [0.5; 4]],
        );
        assert_eq!((o[&11][0], o[&2]), want, "predicate {p:?}");
    }
    // after the predicate swizzle: .x, .y and .z follow p0.y, p0.z and p0.w here
    for (p, want) in [
        ([1.0, 0.0, 0.0, 0.0], (0.4, [0.1, 0.2, 0.3, 0.4])),
        ([0.0, 1.0, 1.0, 1.0], (0.4, [0.5, 0.6, 0.7, 0.4])),
    ] {
        let o = sm_vertex(
            "vs_2_x; dcl_position v0; mov oPos, v0; mov oD1, c0; setp_gt p0, c2, c3
             (p0.yzwx) mov oD1.xyz, c1",
            &[c[0], c[1], p, [0.5; 4]],
        );
        assert_eq!((o[&11][0], o[&2]), want, "swizzled predicate {p:?}");
    }
    for b0 in [false, true] {
        let o = sm_vertex_with(
            "vs_2_0; dcl_position v0; mov oPos, v0; mov oD1, c0; if b0; mov oFog, c1.x; endif",
            &[[0.1, 0.2, 0.3, 0.4], [0.25, 0.0, 0.0, 0.0]],
            b0,
            &VsVariant::default(),
        );
        let f = if b0 { 0.25 } else { 1.0 };
        assert_eq!((o[&11][0], o[&2][3]), (f, 0.4), "b0 {b0}");
    }
    let fog0 = Semantic::new(usage::FOG, 0);
    let v = VsVariant {
        extra_outputs: vec![fog0],
        ..Default::default()
    };
    let o = sm_vertex_with(
        "vs_3_0; dcl_position v0; dcl_position o0; mov o0, v0",
        &[],
        false,
        &v,
    );
    assert_eq!(o[&13][0], 0.0, "vs_3_0 without a fog output");
    let o = sm_vertex("vs_1_1; dcl_position v0; mov oPos, v0", &[]);
    assert_eq!((o[&11][0], o[&2]), (0.0, [0.0; 4]));
    // FG-7b: FOG0.y and z are the clip z and w
    assert_eq!([o[&11][1], o[&11][2]], [0.5, 1.0]);
    // vs_3_0: the dcl_fog output, clamped where the pixel reads it
    for (x, f) in [(1.5, 1.0), (-0.5, 0.0), (0.25, 0.25)] {
        let o = sm_vertex(
            "vs_3_0; dcl_position v0; dcl_position o0; dcl_fog o1; dcl_texcoord o2
             mov o0, v0; mov o1, c0.x; mov o2, c0.x",
            &[[x, 0.0, 0.0, 0.0]],
        );
        assert_eq!((o[&2][0], o[&3][0]), (f, x), "vs_3_0 fog {x}");
    }
    let mut s = state(Position::Xyz);
    set_fog(&mut s, fog::NONE, fog::NONE, [0.0, 1.0, 1.0]);
    for (x, f) in [(1.5, 1.0), (-0.5, 0.0), (0.5, 0.5)] {
        let got = ff_pixel(&s, Fog::Vertex, false, [x, 0.0, 0.0, 0.0], [0.0; 4]);
        assert!(close(got, fogged(f)), "fixed function, FOG0.x {x}: {got:?}");
        let v = PsVariant {
            fog: Fog::Vertex,
            ..Default::default()
        };
        let got = sm_pixel("ps_2_0; mov oC0, c0", &v, &s, [x, 0.0, 0.0, 0.0], [0.0; 4]);
        assert!(close(got, fogged(f)), "ps_2_0, FOG0.x {x}: {got:?}");
    }
}

/// FG-7a: w-fog (d the pixel's w) when the projection's fourth column is not (0, 0, 0, 1), with
/// pre-transformed vertices too; FG-7b: otherwise the device z, from FOG0's clip z and w after
/// the fixed function (FG-7c: unclamped, a pre-transformed z of 1.5 fogs with 1.5) or the
/// pixel's z. FOG0.y and z of the fixed function are the clip z and w.
#[test]
fn fg7_table_fog_depth() {
    for position in [Position::Xyz, Position::Transformed] {
        let mut s = state(position);
        set_fog(&mut s, fog::LINEAR, fog::NONE, [0.0, 10.0, 1.0]);
        s.transforms.projection[2][3] = 1.0;
        s.transforms.projection[3][3] = 0.0;
        let key = ps_key(&s.inputs(), 0, Fog::Linear);
        assert!(key.fog_w, "{position:?}");
        let got = ff_pixel(
            &s,
            Fog::Linear,
            false,
            [0.0, 7.0, 1.0, 0.0],
            [0.0, 0.0, 0.9, 2.5],
        );
        assert!(close(got, fogged(0.75)), "{position:?}: {got:?}");
        s.transforms.projection = IDENTITY;
        assert!(!ps_key(&s.inputs(), 0, Fog::Linear).fog_w);
    }
    let mut s = state(Position::Transformed);
    set_fog(&mut s, fog::LINEAR, fog::NONE, [0.0, 2.0, 1.0]);
    // rhw 0.5: clip w 2, clip z 1.5 x 2
    let (_, f0) = ff_vertex(&s, [8.0, 8.0, 1.5, 0.5], [0.0; 4]);
    assert_eq!([f0[1], f0[2]], [3.0, 2.0]);
    let got = ff_pixel(&s, Fog::Linear, true, f0, [0.0, 0.0, 1.0, 2.0]);
    assert!(close(got, fogged(0.25)), "{got:?}");
    let got = ff_pixel(&s, Fog::Linear, false, [0.0; 4], [0.0, 0.0, 0.5, 2.0]);
    assert!(close(got, fogged(0.75)), "{got:?}");
}

/// FG-8: fog after ps_1_1, ps_1_4, ps_2_0 and ps_2_x (vertex or table, the depth of FG-7), never
/// after ps_3_0;
/// FG-4: the alpha is not fogged.
#[test]
fn fg8_pixel_shaders() {
    let mut s = state(Position::Xyz);
    set_fog(&mut s, fog::LINEAR, fog::NONE, [0.0, 10.0, 1.0]);
    let table = |fog_w, fog_z| PsVariant {
        fog: Fog::Linear,
        fog_w,
        fog_z,
        ..Default::default()
    };
    let (fog0, pos) = ([0.0, 5.0, 2.0, 0.0], [0.0, 0.0, 5.0, 7.5]);
    for src in [
        "ps_1_1; mov r0, c0",
        "ps_1_4; mov r0, c0",
        "ps_2_0; mov oC0, c0",
        "ps_2_x; mov oC0, c0",
    ] {
        let got = sm_pixel(src, &table(false, true), &s, fog0, pos);
        assert!(close(got, fogged(0.75)), "{src} z from FOG0: {got:?}");
        let got = sm_pixel(src, &table(true, false), &s, fog0, pos);
        assert!(close(got, fogged(0.25)), "{src} w: {got:?}");
        let got = sm_pixel(src, &table(false, false), &s, fog0, pos);
        assert!(close(got, fogged(0.5)), "{src} pixel z: {got:?}");
        let got = sm_pixel(src, &PsVariant::default(), &s, fog0, pos);
        assert!(close(got, C), "{src} no fog: {got:?}");
    }
    // EXP and EXP2 with density 1 at d = 0.5 (from FOG0)
    for (mode, f) in [(Fog::Exp, (-0.5f32).exp()), (Fog::Exp2, (-0.25f32).exp())] {
        set_fog(&mut s, fog::LINEAR, fog::NONE, [0.0, 10.0, 1.0]);
        let v = PsVariant {
            fog: mode,
            fog_z: true,
            ..Default::default()
        };
        let got = sm_pixel("ps_2_0; mov oC0, c0", &v, &s, [0.0, 1.0, 2.0, 0.0], pos);
        assert!(close(got, fogged(f)), "{mode:?}: {got:?}");
    }
    // FG-3a, pixel fog: 1 below start and 0 above
    set_fog(&mut s, fog::LINEAR, fog::NONE, [0.5, 0.5, 1.0]);
    for (d, f) in [(0.25, 1.0), (0.75, 0.0)] {
        let got = sm_pixel(
            "ps_2_0; mov oC0, c0",
            &table(false, true),
            &s,
            [0.0, d, 1.0, 0.0],
            pos,
        );
        assert!(close(got, fogged(f)), "end = start, d {d}: {got:?}");
    }
    let got = sm_pixel("ps_3_0; mov oC0, c0", &table(false, false), &s, fog0, pos);
    assert!(close(got, C), "ps_3_0: {got:?}");
}
