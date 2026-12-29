//! VMMATE_D3D12_VALIDATE through the device (Linux Wine, no executor needed: a refusal
//! happens before any object is made). Each case is a rule of d3d12-validate.md §2, pinned by
//! the Windows-run test that row names. With the switch off the device answers as before,
//! printed per case (confirm step 2: today's face accepts every invalid case).

use super::super::objects::D12Device;
use super::*;
use std::mem::ManuallyDrop;
use vmmate_d3d12::rootsig::{Param, Range, RangeKind, RootParam, vis};
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::{self, Asm, Sig};

const VS: &[u8] =
    include_bytes!("../../../../../../tests/d3d12/cso/HelloTriangle/shaders_VSMain.cso");
const PS: &[u8] =
    include_bytes!("../../../../../../tests/d3d12/cso/HelloTriangle/shaders_PSMain.cso");

/// Runs `f` with the switch `on` for this thread.
fn with<T>(on: bool, f: impl FnOnce() -> T) -> T {
    FORCE.with(|c| c.set(Some(on)));
    let r = f();
    FORCE.with(|c| c.set(None));
    r
}

fn device() -> ID3D12Device {
    D12Device::create(None).expect("our D3D12 device")
}

fn hr<T>(r: windows_core::Result<T>) -> HRESULT {
    r.err().map_or(S_OK, |e| e.code())
}

fn create_rs(dev: &ID3D12Device, m: &RootSignature) -> windows_core::Result<ID3D12RootSignature> {
    let blob = m.serialize().expect("serialize");
    // SAFETY: a valid blob.
    unsafe { dev.CreateRootSignature(0, &blob) }
}

fn sig(params: Vec<RootParam>, flags: u32) -> RootSignature {
    RootSignature {
        version: 2,
        flags,
        params,
        samplers: vec![],
    }
}

fn srv_table(ranges: &[(u32, u32, u32, u32)]) -> RootParam {
    RootParam {
        param: Param::Table(
            ranges
                .iter()
                .map(|&(kind, count, base, offset)| Range {
                    kind: RangeKind::from_raw(kind).unwrap(),
                    count,
                    base,
                    space: 0,
                    flags: 0,
                    offset,
                })
                .collect(),
        ),
        visibility: vis::ALL,
    }
}

/// RS1-RS5: vkd3d tests/d3d12.c test_create_root_signature.
#[test]
fn root_signatures_the_runtime_refuses() {
    let dev = device();
    let srv = 0;
    let sampler = 3;
    let cases = [
        (
            "RS1 empty range",
            sig(vec![srv_table(&[(srv, 0, 0, 0)])], 0),
        ),
        (
            "RS2 range overflow",
            sig(vec![srv_table(&[(srv, 0x1000, 0xffff_f001, 0)])], 0),
        ),
        (
            "RS3 append after unbounded",
            sig(
                vec![srv_table(&[(srv, u32::MAX, 0, 0), (srv, 1, 16, u32::MAX)])],
                0,
            ),
        ),
        (
            "RS4 sampler and SRV in one table",
            sig(vec![srv_table(&[(srv, 8, 0, 0), (sampler, 1, 2, 10)])], 0),
        ),
        (
            "RS5 overlapping registers",
            sig(vec![srv_table(&[(srv, 8, 0, 0), (srv, 2, 7, 8)])], 0),
        ),
    ];
    for (name, m) in &cases {
        let off = hr(with(false, || create_rs(&dev, m)));
        eprintln!("{name}: switch off answers {:#010x}", off.0 as u32);
        assert_eq!(
            hr(with(true, || create_rs(&dev, m))),
            E_INVALIDARG,
            "{name}"
        );
    }
    let valid = sig(vec![srv_table(&[(srv, 8, 0, 0), (srv, 2, 8, 7)])], 0);
    assert_eq!(hr(with(true, || create_rs(&dev, &valid))), S_OK);
    // RS6: vkd3d test_root_signature_limits (a table offset past 2^32)
    let m = sig(vec![srv_table(&[(srv, 0x1001, 0, 0xffff_f000)])], 0);
    assert_eq!(hr(with(true, || create_rs(&dev, &m))), E_INVALIDARG);
    // RS7: vkd3d-proton test_root_signature_empty_blob, a shader without a root signature
    // SAFETY: a readable blob.
    let create = || hr(unsafe { dev.CreateRootSignature::<ID3D12RootSignature>(0, VS) });
    assert_eq!(with(false, create), E_INVALIDARG);
    assert_eq!(with(true, create), E_FAIL);
}

/// The serializer leaves the RS rules to CreateRootSignature (vkd3d's create_root_signature helper
/// serializes first, so the tests do not pin which call refuses; serialize-only callers keep working).
#[test]
fn serializer_leaves_root_signature_rules_to_create() {
    // (the exports forward to Wine's d3d12 outside our DLL: their shared tail is tested)
    let empty = sig(vec![srv_table(&[(0, 0, 0, 0)])], 0);
    let serialize = || {
        let mut blob = std::ptr::null_mut();
        super::super::serialize_result(Some(empty.clone()), &mut blob, std::ptr::null_mut())
    };
    assert_eq!(with(false, serialize), S_OK);
    assert_eq!(with(true, serialize), S_OK);
}

fn code(c: &[u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE {
        pShaderBytecode: c.as_ptr().cast(),
        BytecodeLength: c.len(),
    }
}

fn elements() -> [D3D12_INPUT_ELEMENT_DESC; 2] {
    let e = |name, format, offset| D3D12_INPUT_ELEMENT_DESC {
        SemanticName: name,
        SemanticIndex: 0,
        Format: format,
        InputSlot: 0,
        AlignedByteOffset: offset,
        InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
        InstanceDataStepRate: 0,
    };
    [
        e(windows_core::s!("POSITION"), DXGI_FORMAT_R32G32B32_FLOAT, 0),
        e(
            windows_core::s!("COLOR"),
            DXGI_FORMAT_R32G32B32A32_FLOAT,
            12,
        ),
    ]
}

/// HelloTriangle's pipeline (init_pipeline_state_desc's shape): one RGBA8 target, no blend.
fn base(
    rs: &ID3D12RootSignature,
    el: &[D3D12_INPUT_ELEMENT_DESC],
) -> D3D12_GRAPHICS_PIPELINE_STATE_DESC {
    let mut p = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: ManuallyDrop::new(Some(rs.clone())),
        VS: code(VS),
        PS: code(PS),
        SampleMask: u32::MAX,
        RasterizerState: D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: D3D12_CULL_MODE_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        },
        InputLayout: D3D12_INPUT_LAYOUT_DESC {
            pInputElementDescs: el.as_ptr(),
            NumElements: el.len() as u32,
        },
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        ..Default::default()
    };
    p.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    p.BlendState.RenderTarget[0].RenderTargetWriteMask = 0xf;
    p
}

fn create_pso(
    dev: &ID3D12Device,
    d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
) -> windows_core::Result<ID3D12PipelineState> {
    // SAFETY: a valid description whose pointers outlive the call.
    unsafe { dev.CreateGraphicsPipelineState::<ID3D12PipelineState>(d) }
}

fn blend_on(t: &mut D3D12_RENDER_TARGET_BLEND_DESC, dest: D3D12_BLEND, dest_alpha: D3D12_BLEND) {
    t.BlendEnable = true.into();
    t.SrcBlend = D3D12_BLEND_SRC_COLOR;
    t.DestBlend = dest;
    t.BlendOp = D3D12_BLEND_OP_ADD;
    t.SrcBlendAlpha = D3D12_BLEND_SRC_ALPHA;
    t.DestBlendAlpha = dest_alpha;
    t.BlendOpAlpha = D3D12_BLEND_OP_ADD;
}

/// A pixel shader writing SV_Target0 and SV_Target1 (dual-source blending's outputs).
fn dual_ps() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
    a.ins("mov", &[asm::o(0, "xyzw"), asm::Opnd::immf([1.0; 4])])
        .ins("mov", &[asm::o(1, "xyzw"), asm::Opnd::immf([0.5; 4])])
        .ins("ret", &[]);
    let t = |r| Sig::f("SV_Target", r, 64, r, 0xf);
    asm::shader(&[Sig::f("SV_Position", 0, 1, 0, 0xf)], &[t(0), t(1)], &a)
}

/// G1-G10: each refused with the switch on; the valid base is accepted by the rules.
#[test]
fn pipelines_the_runtime_refuses() {
    let dev = device();
    let rs = create_rs(&dev, &sig(vec![], 1)).expect("root signature");
    let el = elements();
    let ps2 = dual_ps();
    with(true, || validate::graphics(&base(&rs, &el))).expect("the base is valid");
    type Edit<'a> = Box<dyn Fn(&mut D3D12_GRAPHICS_PIPELINE_STATE_DESC) + 'a>;
    let cases: Vec<(&str, Edit<'_>)> = vec![
        (
            "G1 no vertex shader",
            Box::new(|d| d.VS = Default::default()),
        ),
        (
            "G2 the vertex shader as the pixel shader",
            Box::new(|d| d.PS = code(VS)),
        ),
        (
            "G3 no root signature",
            Box::new(|d| d.pRootSignature = ManuallyDrop::new(None)),
        ),
        (
            "G5 a format past NumRenderTargets",
            Box::new(|d| d.RTVFormats[1] = DXGI_FORMAT_R8G8B8A8_UNORM),
        ),
        (
            "G6 blend and logic op",
            Box::new(|d| {
                let t = &mut d.BlendState.RenderTarget[0];
                blend_on(t, D3D12_BLEND_DEST_COLOR, D3D12_BLEND_DEST_ALPHA);
                t.LogicOpEnable = true.into();
            }),
        ),
        (
            "G7 independent blend and logic op",
            Box::new(|d| {
                d.BlendState.IndependentBlendEnable = true.into();
                for t in &mut d.BlendState.RenderTarget {
                    t.LogicOpEnable = true.into();
                }
            }),
        ),
        (
            "G8 stream output without the root flag",
            Box::new(|d| d.StreamOutput.NumEntries = 1),
        ),
        (
            "G9 dual source with a second target",
            Box::new(|d| {
                d.PS = code(&ps2);
                blend_on(
                    &mut d.BlendState.RenderTarget[0],
                    D3D12_BLEND_SRC1_COLOR,
                    D3D12_BLEND_SRC1_ALPHA,
                );
                d.NumRenderTargets = 2;
                d.RTVFormats[1] = DXGI_FORMAT_R8G8B8A8_UNORM;
            }),
        ),
        (
            "G10 blending on an integer target",
            Box::new(|d| {
                d.RTVFormats[0] = DXGI_FORMAT_R32_UINT;
                blend_on(
                    &mut d.BlendState.RenderTarget[0],
                    D3D12_BLEND_DEST_COLOR,
                    D3D12_BLEND_DEST_ALPHA,
                );
            }),
        ),
    ];
    for (name, edit) in &cases {
        let mut d = base(&rs, &el);
        edit(&mut d);
        // G9 with the switch off reaches the executor, and an older executor
        // (vmmate-gpu pipeline.rs refuses dual source beside a second target) hands Metal a
        // descriptor its validation layer aborts on: d3d-wine-tests runs the installed engine's
        if !name.starts_with("G9") {
            let off = hr(with(false, || create_pso(&dev, &d)));
            eprintln!("{name}: switch off answers {:#010x}", off.0 as u32);
        }
        assert_eq!(
            hr(with(true, || create_pso(&dev, &d))),
            E_INVALIDARG,
            "{name}"
        );
    }
    // the accepted neighbours of G9: the second target without a format
    let mut d = base(&rs, &el);
    d.PS = code(&ps2);
    blend_on(
        &mut d.BlendState.RenderTarget[0],
        D3D12_BLEND_SRC1_COLOR,
        D3D12_BLEND_SRC1_ALPHA,
    );
    d.NumRenderTargets = 2;
    with(true, || validate::graphics(&d)).expect("dual source on one target");
    // stream output with the flag
    let so = create_rs(
        &dev,
        &sig(vec![], 1 | vmmate_d3d12::psocheck::ALLOW_STREAM_OUTPUT),
    )
    .expect("root signature");
    let mut d = base(&so, &el);
    d.StreamOutput.NumEntries = 1;
    with(true, || validate::graphics(&d)).expect("stream output with the flag");
}

/// The integer formats psocheck knows are DXGI's UINT and SINT formats.
#[test]
fn integer_formats_are_dxgi_uint_and_sint() {
    for f in [
        DXGI_FORMAT_R32G32B32A32_UINT,
        DXGI_FORMAT_R32G32B32A32_SINT,
        DXGI_FORMAT_R32G32B32_UINT,
        DXGI_FORMAT_R32G32B32_SINT,
        DXGI_FORMAT_R16G16B16A16_UINT,
        DXGI_FORMAT_R16G16B16A16_SINT,
        DXGI_FORMAT_R32G32_UINT,
        DXGI_FORMAT_R32G32_SINT,
        DXGI_FORMAT_R10G10B10A2_UINT,
        DXGI_FORMAT_R8G8B8A8_UINT,
        DXGI_FORMAT_R8G8B8A8_SINT,
        DXGI_FORMAT_R16G16_UINT,
        DXGI_FORMAT_R16G16_SINT,
        DXGI_FORMAT_R32_UINT,
        DXGI_FORMAT_R32_SINT,
        DXGI_FORMAT_R8G8_UINT,
        DXGI_FORMAT_R8G8_SINT,
        DXGI_FORMAT_R16_UINT,
        DXGI_FORMAT_R16_SINT,
        DXGI_FORMAT_R8_UINT,
        DXGI_FORMAT_R8_SINT,
    ] {
        assert!(vmmate_d3d12::psocheck::integer_format(f.0 as u32), "{f:?}");
    }
    for f in [
        DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R32_FLOAT,
    ] {
        assert!(!vmmate_d3d12::psocheck::integer_format(f.0 as u32), "{f:?}");
    }
}

/// Pipeline state without shaders through a stream (vkd3d-proton test_create_pipeline_state pipeline_desc_4):
/// a root signature subobject alone.
#[test]
fn stream_without_shaders() {
    let dev = device();
    let rs = create_rs(&dev, &sig(vec![], 1)).expect("root signature");
    let mut s = Vec::new();
    s.extend_from_slice(
        &D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE
            .0
            .to_le_bytes(),
    );
    s.resize(size_of::<usize>(), 0);
    s.extend_from_slice(&(rs.as_raw() as usize).to_le_bytes());
    let dev2: ID3D12Device2 = dev.cast().expect("ID3D12Device2");
    let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: s.len(),
        pPipelineStateSubobjectStream: s.as_mut_ptr().cast(),
    };
    // SAFETY: a valid stream whose root signature outlives the call.
    let create = || hr(unsafe { dev2.CreatePipelineState::<ID3D12PipelineState>(&desc) });
    eprintln!(
        "stream without shaders: switch off answers {:#010x}",
        with(false, create).0 as u32
    );
    assert_eq!(with(true, create), E_INVALIDARG);
}

/// C1: vkd3d tests/d3d12.c test_create_compute_pipeline_state (pRootSignature NULL).
#[test]
fn compute_without_a_root_signature() {
    let dev = device();
    let mut a = Asm::new(ShaderKind::Compute, 5, 0);
    a.ins("ret", &[]);
    let cs = asm::shader(&[], &[], &a);
    let d = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        CS: code(&cs),
        ..Default::default()
    };
    // SAFETY: a valid description.
    let create = || hr(unsafe { dev.CreateComputePipelineState::<ID3D12PipelineState>(&d) });
    eprintln!(
        "compute without a root signature: switch off answers {:#010x}",
        with(false, create).0 as u32
    );
    assert_eq!(with(true, create), E_INVALIDARG);
}
