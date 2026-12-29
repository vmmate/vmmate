//! The rules' cases, ported from the tests that pin them (d3d12-validate.md §2; intent, not
//! code). Shaders are containers built with vmmate-dxbc's assembler.

use super::*;
use crate::rootsig::{Param, RangeKind, RootParam, RootSignature, container, vis};
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::{self, Asm, Sig};

/// fxc's system value for SV_Target outputs in OSGN (none: the name says it).
const SV_TARGET: u32 = 0;
const R8G8B8A8_UNORM: u32 = 28;
const R32_UINT: u32 = 42;
/// D3D12_BLEND values.
const SRC_COLOR: u32 = 3;
const DEST_COLOR: u32 = 9;
const SRC1_COLOR: u32 = 16;
const SRC1_ALPHA: u32 = 18;
const SRC_ALPHA: u32 = 5;

fn program(kind: ShaderKind) -> Asm {
    let mut a = Asm::new(kind, 5, 0);
    a.ins("ret", &[]);
    a
}

/// A shader of `kind` writing `targets` (SV_Target registers) as its outputs.
fn shader(kind: ShaderKind, targets: &[u32]) -> Vec<u8> {
    let outs: Vec<Sig<'_>> = targets
        .iter()
        .map(|&r| Sig::f("SV_Target", r, SV_TARGET, r, 0xf))
        .collect();
    asm::shader(&[], &outs, &program(kind))
}

fn vs() -> Vec<u8> {
    asm::shader(
        &[],
        &[Sig::f("SV_Position", 0, 1, 0, 0xf)],
        &program(ShaderKind::Vertex),
    )
}

fn ps(targets: &[u32]) -> Vec<u8> {
    shader(ShaderKind::Pixel, targets)
}

/// `code` with an `RTS0` chunk holding `rs` appended.
fn with_rts0(code: &[u8], rs: &RootSignature) -> Vec<u8> {
    let mut c: Vec<([u8; 4], Vec<u8>)> = chunks(code)
        .unwrap()
        .iter()
        .map(|c| (c.tag, c.data.to_vec()))
        .collect();
    c.push((*b"RTS0", rs.to_rts0()));
    container(&c)
}

fn root(flags: u32) -> RootSignature {
    RootSignature {
        version: 2,
        flags,
        ..Default::default()
    }
}

/// A root signature with one SRV table in `space` (the embedded-signature cases).
fn root_space(space: u32) -> RootSignature {
    RootSignature {
        version: 2,
        flags: 0,
        params: vec![RootParam {
            param: Param::Table(vec![crate::rootsig::Range {
                kind: RangeKind::Srv,
                count: 1,
                base: 0,
                space,
                flags: 0,
                offset: 0,
            }]),
            visibility: vis::ALL,
        }],
        samplers: vec![],
    }
}

/// init_pipeline_state_desc's defaults: VS, PS writing SV_Target0, one RGBA8 target, no blend.
fn desc<'a>(vs: &'a [u8], ps: &'a [u8], rs: &'a RootSignature) -> Graphics<'a> {
    let mut rtv_formats = [0; 8];
    rtv_formats[0] = R8G8B8A8_UNORM;
    Graphics {
        vs: Some(vs),
        ps: Some(ps),
        gs: None,
        hs: None,
        ds: None,
        root: Root::Model(rs),
        independent_blend: false,
        rt: [RtBlend::default(); 8],
        rtv_formats,
        num_render_targets: 1,
        stream_output: false,
    }
}

fn blend(factors: [u32; 4]) -> RtBlend {
    RtBlend {
        blend: true,
        logic_op: false,
        factors,
    }
}

#[test]
fn every_rule_has_one_row_and_a_reason() {
    // (exhaustive: a new rule fails to compile here until it is listed)
    let all = |r: Rule| match r {
        Rule::NoVertexShader
        | Rule::StageKind
        | Rule::NoRootSignature
        | Rule::EmbeddedRootSignaturesDiffer
        | Rule::InactiveTargetFormat
        | Rule::BlendAndLogicOp
        | Rule::IndependentBlendLogicOp
        | Rule::StreamOutputFlag
        | Rule::DualSource
        | Rule::IntegerBlend
        | Rule::ComputeNoRootSignature => r,
    };
    let listed = [
        Rule::NoVertexShader,
        Rule::StageKind,
        Rule::NoRootSignature,
        Rule::EmbeddedRootSignaturesDiffer,
        Rule::InactiveTargetFormat,
        Rule::BlendAndLogicOp,
        Rule::IndependentBlendLogicOp,
        Rule::StreamOutputFlag,
        Rule::DualSource,
        Rule::IntegerBlend,
        Rule::ComputeNoRootSignature,
    ];
    assert_eq!(listed.len(), RULES.len());
    for r in listed {
        let r = all(r);
        assert_eq!(RULES.iter().filter(|row| row.0 == r).count(), 1, "{r:?}");
        assert!(!r.reason().is_empty() && !r.id().is_empty());
    }
    let mut ids: Vec<&str> = RULES.iter().map(|r| r.1).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), RULES.len(), "ids are unique");
}

#[test]
fn defaults_are_valid() {
    let (v, p, rs) = (vs(), ps(&[0]), root(0));
    assert_eq!(graphics(&desc(&v, &p, &rs)), Ok(()));
    // no pixel shader at all (depth-only)
    let g = Graphics {
        ps: None,
        ..desc(&v, &p, &rs)
    };
    assert_eq!(graphics(&g), Ok(()));
}

/// G1: vkd3d-proton test_create_pipeline_state pipeline_desc_4 (a root signature only).
#[test]
fn g1_no_vertex_shader() {
    let (v, p, rs) = (vs(), ps(&[0]), root(0));
    let g = Graphics {
        vs: None,
        ps: None,
        ..desc(&v, &p, &rs)
    };
    assert_eq!(graphics(&g), Err(Rule::NoVertexShader));
}

/// G2: vkd3d-proton test_mismatching_pso_stages (the VS's bytecode as the PS).
#[test]
fn g2_stage_kind() {
    let (v, p, rs) = (vs(), ps(&[0]), root(0));
    assert_eq!(graphics(&desc(&v, &v, &rs)), Err(Rule::StageKind));
    assert_eq!(graphics(&desc(&p, &p, &rs)), Err(Rule::StageKind));
    let gs = shader(ShaderKind::Geometry, &[]);
    let g = Graphics {
        gs: Some(&p),
        ..desc(&v, &p, &rs)
    };
    assert_eq!(graphics(&g), Err(Rule::StageKind));
    let g = Graphics {
        gs: Some(&gs),
        ..desc(&v, &p, &rs)
    };
    assert_eq!(graphics(&g), Ok(()));
    // unreadable containers are the shader check's: not refused here
    let junk = b"not a shader".to_vec();
    assert_eq!(graphics(&desc(&v, &junk, &rs)), Ok(()));
}

/// G3, G4: vkd3d test_create_graphics_pipeline_state (root signature embedded in the
/// shaders) and vkd3d-proton test_root_signature_embedded.
#[test]
fn g3_g4_embedded_root_signatures() {
    let (v, p, rs) = (vs(), ps(&[0]), root(0));
    let none = |vs: &[u8], ps: &[u8]| {
        graphics(&Graphics {
            root: Root::None,
            ..desc(vs, ps, &rs)
        })
    };
    assert_eq!(none(&v, &p), Err(Rule::NoRootSignature));
    let (v0, p0) = (with_rts0(&v, &root_space(0)), with_rts0(&p, &root_space(0)));
    let p1 = with_rts0(&p, &root_space(1));
    assert_eq!(none(&v0, &p), Ok(()));
    assert_eq!(none(&v, &p0), Ok(()));
    assert_eq!(none(&v0, &p0), Ok(()));
    assert_eq!(none(&v0, &p1), Err(Rule::EmbeddedRootSignaturesDiffer));
    // signatures that differ only in their version are the same signature
    let mut v1 = root_space(0);
    v1.version = 1;
    let p0v1 = with_rts0(&p, &v1);
    assert_eq!(none(&v0, &p0v1), Ok(()));
    // an RTS0 this side cannot parse may be a root signature: not refused as none, and not
    // compared
    let mut bad = chunks(&v)
        .unwrap()
        .iter()
        .map(|c| (c.tag, c.data.to_vec()))
        .collect::<Vec<_>>();
    bad.push((*b"RTS0", vec![9, 0, 0, 0]));
    let vbad = container(&bad);
    assert_eq!(none(&vbad, &p), Ok(()));
    assert_eq!(none(&vbad, &p1), Ok(()));
    // an API root signature wins over the embedded ones
    assert_eq!(graphics(&desc(&v0, &p1, &rs)), Ok(()));
    // another implementation's root signature: nothing known, nothing refused
    let g = Graphics {
        root: Root::Foreign,
        stream_output: true,
        ..desc(&v, &p, &rs)
    };
    assert_eq!(graphics(&g), Ok(()));
}

/// G5: test_create_graphics_pipeline_state (inactive render target formats).
#[test]
fn g5_inactive_target_format() {
    let (v, p, rs) = (vs(), ps(&[0]), root(0));
    let mut g = desc(&v, &p, &rs);
    g.rtv_formats[1] = R8G8B8A8_UNORM;
    assert_eq!(graphics(&g), Err(Rule::InactiveTargetFormat));
    g.num_render_targets = 2;
    assert_eq!(graphics(&g), Ok(()));
    // more than 8: clamped, as the PSO path does
    g.num_render_targets = 9;
    assert_eq!(graphics(&g), Ok(()));
}

/// G6, G7: test_create_graphics_pipeline_state (blend and logic op).
#[test]
fn g6_g7_blend_and_logic_op() {
    let (v, p, rs) = (vs(), ps(&[0]), root(0));
    let mut g = desc(&v, &p, &rs);
    g.rt[0] = blend([SRC_COLOR, DEST_COLOR, SRC_ALPHA, 10]);
    assert_eq!(graphics(&g), Ok(()));
    g.rt[0].logic_op = true;
    assert_eq!(graphics(&g), Err(Rule::BlendAndLogicOp));
    g.rtv_formats[0] = R32_UINT;
    assert_eq!(graphics(&g), Err(Rule::BlendAndLogicOp));
    g.rtv_formats[0] = R8G8B8A8_UNORM;
    g.rt[0].blend = false;
    assert_eq!(graphics(&g), Ok(()));
    g.independent_blend = true;
    g.rt = [g.rt[0]; 8];
    assert_eq!(graphics(&g), Err(Rule::IndependentBlendLogicOp));
    // no render target in use: nothing blends
    let mut g = desc(&v, &p, &rs);
    g.rt[0] = RtBlend {
        logic_op: true,
        ..blend([SRC_COLOR, DEST_COLOR, SRC_ALPHA, 10])
    };
    g.rtv_formats[0] = 0;
    g.num_render_targets = 0;
    assert_eq!(graphics(&g), Ok(()));
}

/// G8: test_create_graphics_pipeline_state (stream output without the root flag).
#[test]
fn g8_stream_output_flag() {
    let (v, p) = (vs(), ps(&[0]));
    let (rs, so) = (root(0), root(ALLOW_STREAM_OUTPUT));
    let g = Graphics {
        stream_output: true,
        ..desc(&v, &p, &rs)
    };
    assert_eq!(graphics(&g), Err(Rule::StreamOutputFlag));
    let g = Graphics {
        stream_output: true,
        ..desc(&v, &p, &so)
    };
    assert_eq!(graphics(&g), Ok(()));
    // the embedded root signature's flags serve without an API one
    let v_so = with_rts0(&v, &so);
    let g = Graphics {
        stream_output: true,
        root: Root::None,
        ..desc(&v_so, &p, &rs)
    };
    assert_eq!(graphics(&g), Ok(()));
}

/// G9: vkd3d-proton test_dual_source_blending, every non-todo row in order.
#[test]
fn g9_dual_source() {
    let (v, rs) = (vs(), root(0));
    let (p, p3) = (ps(&[0, 1]), ps(&[0, 1, 2]));
    let dual = blend([SRC_COLOR, SRC1_COLOR, SRC_ALPHA, SRC1_ALPHA]);
    let mut g = desc(&v, &p, &rs);
    g.rt[0] = dual;
    assert_eq!(graphics(&g), Ok(()), "one render target");
    g.num_render_targets = 2;
    g.rtv_formats[1] = R8G8B8A8_UNORM;
    assert_eq!(graphics(&g), Err(Rule::DualSource));
    // a write mask of 0 on RT1 is not enough (write masks are not read)
    g.independent_blend = true;
    assert_eq!(graphics(&g), Err(Rule::DualSource));
    g.rtv_formats[1] = 0;
    g.independent_blend = false;
    assert_eq!(graphics(&g), Ok(()), "RT1 without a format");
    g.num_render_targets = 3;
    assert_eq!(graphics(&g), Ok(()));
    g.rtv_formats[2] = R8G8B8A8_UNORM;
    assert_eq!(graphics(&g), Ok(()), "RT2 the shader does not write");
    g.ps = Some(&p3);
    assert_eq!(graphics(&g), Err(Rule::DualSource), "RT2 written");
    g.num_render_targets = 1;
    g.rtv_formats[2] = 0;
    assert_eq!(graphics(&g), Ok(()), "o2 written but not bound");
    g.ps = Some(&p);
    g.independent_blend = true;
    assert_eq!(graphics(&g), Ok(()));
    g.rt[1] = g.rt[0];
    assert_eq!(graphics(&g), Err(Rule::DualSource), "blending on RT1");
    g.rt[1].factors = [SRC_COLOR, SRC_COLOR, SRC_ALPHA, SRC_ALPHA];
    assert_eq!(graphics(&g), Err(Rule::DualSource));
    g.num_render_targets = 2;
    g.rtv_formats[1] = R8G8B8A8_UNORM;
    g.independent_blend = false;
    assert_eq!(graphics(&g), Err(Rule::DualSource));
    // a target register past 8: no test pins it (vkd3d-proton refuses it), accepted
    let p9 = ps(&[0, 9]);
    let mut g = desc(&v, &p9, &rs);
    g.rt[0] = dual;
    assert_eq!(graphics(&g), Ok(()));
    // only SV_Target outputs count: a depth output at register 1 is not a second target
    let depth = asm::shader(
        &[],
        &[
            Sig::f("SV_Target", 0, SV_TARGET, 0, 0xf),
            Sig::f("SV_Depth", 0, 65, 1, 0x1),
        ],
        &program(ShaderKind::Pixel),
    );
    let mut g = desc(&v, &depth, &rs);
    g.rt[0] = dual;
    g.num_render_targets = 2;
    g.rtv_formats[1] = R8G8B8A8_UNORM;
    assert_eq!(graphics(&g), Ok(()));
}

/// G10: vkd3d-proton test_integer_blending_pipeline_state.
#[test]
fn g10_integer_blend() {
    let (v, rs) = (vs(), root(0));
    let (p, none) = (ps(&[0]), ps(&[]));
    let mut g = desc(&v, &none, &rs);
    g.rtv_formats[0] = R32_UINT;
    g.rt[0] = blend([SRC_ALPHA, 7, 2, 1]);
    assert_eq!(graphics(&g), Ok(()), "the shader writes no render target");
    g.ps = Some(&p);
    assert_eq!(graphics(&g), Err(Rule::IntegerBlend));
    g.rtv_formats[0] = R8G8B8A8_UNORM;
    assert_eq!(graphics(&g), Ok(()));
    // a later integer target: refused with its own blend description, accepted under RT0's
    // broadcast one (not pinned by a Windows test)
    let p01 = ps(&[0, 1]);
    let mut g = desc(&v, &p01, &rs);
    g.num_render_targets = 2;
    g.rtv_formats[1] = R32_UINT;
    g.rt[0] = blend([SRC_ALPHA, 7, 2, 1]);
    assert_eq!(graphics(&g), Ok(()));
    g.independent_blend = true;
    assert_eq!(graphics(&g), Ok(()), "RT1's own description does not blend");
    g.rt[1] = g.rt[0];
    assert_eq!(graphics(&g), Err(Rule::IntegerBlend));
}

#[test]
fn integer_formats() {
    let ints = (0..=191).filter(|&f| integer_format(f)).count();
    assert_eq!(ints, 21);
    assert!(integer_format(R32_UINT) && !integer_format(R8G8B8A8_UNORM));
}

/// C1: vkd3d test_create_compute_pipeline_state (pRootSignature NULL).
#[test]
fn c1_compute_root_signature() {
    let cs = shader(ShaderKind::Compute, &[]);
    let c = |cs: &[u8], root| compute(&Compute { cs: Some(cs), root });
    assert_eq!(c(&cs, Root::None), Err(Rule::ComputeNoRootSignature));
    assert_eq!(c(&with_rts0(&cs, &root(0)), Root::None), Ok(()));
    let rs = root(0);
    assert_eq!(c(&cs, Root::Model(&rs)), Ok(()));
    assert_eq!(c(&cs, Root::Foreign), Ok(()));
}

#[test]
fn hostile_containers_do_not_panic() {
    let (v, rs) = (vs(), root(0));
    let p = ps(&[0, 1]);
    for n in 0..p.len() {
        let mut g = desc(&v, &p[..n], &rs);
        g.root = Root::None;
        g.rt[0] = blend([SRC1_COLOR, SRC1_COLOR, SRC1_ALPHA, SRC1_ALPHA]);
        let _ = graphics(&g);
    }
    // a chunk count and offsets at the end of the address space
    let mut c = vec![0u8; 40];
    c[..4].copy_from_slice(b"DXBC");
    c[28..32].copy_from_slice(&2u32.to_le_bytes());
    c[32..36].copy_from_slice(&(u32::MAX - 3).to_le_bytes());
    c[36..40].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(chunks(&c).is_none());
    c[28..32].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(chunks(&c).is_none());
}
