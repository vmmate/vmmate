//! `Pso12` planning on the CPU (no Metal device): root-model translation of small DXBC
//! shaders, the input assembly, output state, kind and stage checks.

use super::*;
use crate::pipeline::Element;
use crate::shader::ShaderCache;
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::msl::root::{RootParam, RootRange, StaticSampler, visibility};
use vmmate_dxbc::opcodes::reg;

fn vs_bytes() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
    a.ins("mov", &[o(0, "xyzw"), v(0, "xyzw")])
        .ins("mov", &[o(1, "xy"), v(1, "xyxx")])
        .ins("ret", &[]);
    shader(
        &[
            Sig::f("POSITION", 0, 0, 0, 0xf),
            // declared uint, fed float data by the layout: reinterpreted
            Sig("TEXCOORD", 0, 0, 1, 1, 0x3),
        ],
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("TEXCOORD", 0, 0, 1, 0x3),
        ],
        &a,
    )
}

/// t0 sampled with s0 at the interpolated coordinate.
fn ps_bytes() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
    a.full(
        "dcl_resource",
        3,
        &[],
        &[Opnd::bare(reg::RESOURCE, &[0])],
        &[0x5555],
    )
    .full(
        "dcl_sampler",
        0,
        &[],
        &[Opnd::bare(reg::SAMPLER, &[0])],
        &[],
    )
    .ins("sample", &[o(0, "xyzw"), v(1, "xyxx"), t(0, "xyzw"), s(0)])
    .ins("ret", &[]);
    shader(
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("TEXCOORD", 0, 0, 1, 0x3),
        ],
        &[Sig::f("SV_Target", 0, 0, 0, 0xf)],
        &a,
    )
}

fn cs_bytes() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Compute, 5, 0);
    a.full("dcl_thread_group", 0, &[], &[], &[8, 4, 2])
        .ins("ret", &[]);
    shader(&[], &[], &a)
}

fn sampler(bias: f32) -> StaticSampler {
    StaticSampler {
        reg: 0,
        space: 0,
        slot: 3,
        visibility: visibility::PIXEL,
        desc: Some(root::SamplerDesc {
            filter: 0x15,
            address: [3; 3],
            mip_lod_bias: bias.to_bits(),
            max_anisotropy: 1,
            max_lod: f32::MAX.to_bits(),
            ..Default::default()
        }),
    }
}

/// t0 in a table visible to all stages, and one static sampler (a MipLODBias keeps it a slot).
fn layout(bias: f32) -> RootLayout {
    RootLayout {
        params: vec![RootParam::Table {
            offset: 0,
            ranges: vec![RootRange {
                class: root::ResClass::Srv,
                base: 0,
                count: 1,
                space: 0,
                table_offset: 0,
            }],
            visibility: visibility::ALL,
        }],
        static_samplers: vec![sampler(bias)],
        ..Default::default()
    }
}

fn element(sem: &str, slot: u32, offset: u32, step: u32) -> Element {
    Element {
        semantic: sem.into(),
        index: 0,
        format: vmmate_metal::VertexFormat::FLOAT4,
        size: 16,
        slot,
        offset,
        step,
        class: ComponentType::Float,
    }
}

fn input_layout(elements: Vec<Element>) -> Option<Arc<InputLayout>> {
    Some(Arc::new(InputLayout {
        serial: 1,
        elements,
        desc: Vec::new(),
    }))
}

fn desc(kind: u32) -> Pso12Desc {
    Pso12Desc {
        root_sig: 9,
        kind,
        shaders: [0; 8],
        input_layout: 0,
        blend: 0,
        raster: 0,
        depth: 0,
        sample_mask: u32::MAX,
        topology: 3,
        rtv_count: 1,
        rtv_formats: [formats::dxgi::R8G8B8A8_UNORM, 0, 0, 0, 0, 0, 0, 0],
        dsv_format: formats::dxgi::D32_FLOAT,
        samples: 1,
        quality: 0,
        strip_cut: 0,
        flags: 0,
    }
}

fn inputs(kind: u32, shaders: &[(usize, ShaderStage, Vec<u8>)]) -> Pso12Inputs {
    let mut cache = ShaderCache::default();
    let mut sh: [Option<Arc<Shader>>; 8] = Default::default();
    for (n, (i, st, bytes)) in shaders.iter().enumerate() {
        sh[*i] = Some(cache.get_or_compile(n as u32 + 1, *st, bytes).unwrap());
    }
    Pso12Inputs {
        desc: desc(kind),
        layout: Ok(Arc::new(layout(0.5))),
        shaders: sh,
        created: Default::default(),
        input_layout: input_layout(vec![
            element("POSITION", 0, 0, 0),
            element("TEXCOORD", 5, 16, 2),
        ]),
        blend: None,
        raster: None,
        depth: None,
    }
}

fn gfx() -> Pso12Inputs {
    inputs(
        0,
        &[
            (stage::VS, ShaderStage::Vertex, vs_bytes()),
            (stage::PS, ShaderStage::Pixel, ps_bytes()),
        ],
    )
}

fn plan(inp: &Pso12Inputs) -> Result<Plan12, String> {
    plan12(inp, inp.layout.as_ref().unwrap())
}

fn gfx_plan(inp: &Pso12Inputs) -> GfxPlan {
    match plan(inp) {
        Ok(Plan12::Gfx(g)) => g,
        Ok(_) => panic!("not a graphics plan"),
        Err(e) => panic!("{e}"),
    }
}

/// A DXBC VS + PS on a root layout: root-model MSL, the input layout at the root vertex buffer
/// indices with dynamic strides, a reinterpreted input retranslated, colour and depth formats,
/// D3D12's default raster state, and the sampler slot the PS takes.
#[test]
fn dxbc_graphics_plan() {
    let g = gfx_plan(&gfx());
    let ps = g.ps.as_ref().unwrap();
    assert!(
        ps.source
            .contains("constant VmmHeaps &vmm_heaps [[buffer(1)]]"),
        "{}",
        ps.source
    );
    assert!(ps.source.contains("[[sampler(3)]]"), "{}", ps.source);
    assert_eq!(ps.samplers, vec![0]);
    assert!(g.vs.samplers.is_empty());
    let attrs: Vec<_> = g
        .attributes
        .iter()
        .map(|a| (a.location, a.buffer, a.offset))
        .collect();
    assert_eq!(
        attrs,
        [
            (0, ROOT_VERTEX_BUFFER_BASE, 0),
            (1, ROOT_VERTEX_BUFFER_BASE + 5, 16)
        ]
    );
    let layouts: Vec<_> = g
        .layouts
        .iter()
        .map(|l| (l.buffer, l.stride, l.instance_step_rate))
        .collect();
    assert_eq!(
        layouts,
        [
            (ROOT_VERTEX_BUFFER_BASE, DYNAMIC_STRIDE, 0),
            (ROOT_VERTEX_BUFFER_BASE + 5, DYNAMIC_STRIDE, 2)
        ]
    );
    // TEXCOORD is declared uint and fed float: the retranslated function takes it as float
    assert_eq!(g.vs.inputs[1].3, Some(ComponentType::Uint));
    assert_ne!(vs_source_as_declared(), g.vs.source);
    assert_eq!(g.out.n, 1);
    assert_eq!(g.out.colors[0], Some(PixelFormat::Rgba8Unorm));
    assert_eq!(g.out.depth, Some(PixelFormat::Depth32Float));
    assert_eq!(g.input_primitive, None);
    assert_eq!(g.raster.cull, Cull::Back);
    assert!(g.raster.depth_clip && !g.raster.front_ccw && !g.raster.wireframe);
    assert_eq!(Plan12::Gfx(g).samplers(), vec![0]);
    // a constexpr-expressible static sampler takes no slot
    let mut inp = gfx();
    inp.layout = Ok(Arc::new(layout(0.0)));
    assert!(gfx_plan(&inp).ps.unwrap().samplers.is_empty());
}

/// The vertex function translated with its inputs as declared (no reinterpretation).
fn vs_source_as_declared() -> String {
    let inp = gfx();
    let vs = inp.shaders[stage::VS].as_deref().unwrap();
    translate(
        vs,
        inp.layout.as_ref().unwrap(),
        vmmate_dxbc::msl::Options {
            msl: crate::shader::msl_opt(),
            ..Default::default()
        },
    )
    .unwrap()
    .source
}

#[test]
fn dxbc_compute_plan() {
    let inp = inputs(1, &[(stage::CS, ShaderStage::Compute, cs_bytes())]);
    let Ok(Plan12::Compute(c)) = plan(&inp) else {
        panic!("not a compute plan")
    };
    assert_eq!(c.threads, [8, 4, 2]);
    assert!(
        c.source
            .contains("constant VmmRoot &vmm_root [[buffer(0)]]"),
        "{}",
        c.source
    );
    assert!(c.samplers.is_empty());
}

#[test]
fn vertex_inputs_need_their_elements() {
    let mut inp = gfx();
    inp.input_layout = None;
    assert!(plan(&inp).err().unwrap().contains("no input layout"));
    let mut inp = gfx();
    inp.input_layout = input_layout(vec![element("POSITION", 0, 0, 0)]);
    assert!(plan(&inp).err().unwrap().contains("lacks TEXCOORD0"));
    let mut inp = gfx();
    inp.input_layout = input_layout(vec![
        element("POSITION", 0, 0, 0),
        element("TEXCOORD", ROOT_VERTEX_BUFFERS, 0, 0),
    ]);
    assert!(plan(&inp).err().unwrap().contains("input slot 16"));
}

/// Each kind takes only its own stages; HS/DS/GS have no root-model translation.
#[test]
fn kinds_and_stages_are_checked() {
    for s in [stage::HS, stage::DS, stage::GS] {
        let mut inp = gfx();
        inp.shaders[s] = inp.shaders[stage::VS].clone();
        assert_eq!(
            plan(&inp).err().unwrap(),
            "tessellation/geometry in root mode"
        );
    }
    let mut inp = gfx();
    inp.desc.kind = 1;
    assert!(
        plan(&inp)
            .err()
            .unwrap()
            .contains("compute PSO with graphics")
    );
    let mut inp = gfx();
    inp.desc.kind = 3;
    assert_eq!(plan(&inp).err().unwrap(), "pso kind 3");
    let mut inp = gfx();
    inp.shaders[stage::VS] = inp.shaders[stage::PS].clone();
    assert!(plan(&inp).err().unwrap().contains("Pixel"));
    let mut inp = gfx();
    inp.desc.topology = 4;
    assert!(plan(&inp).err().unwrap().contains("topology"));
    let inp = inputs(2, &[(stage::PS, ShaderStage::Pixel, ps_bytes())]);
    assert!(plan(&inp).err().unwrap().contains("without MS"));
    let mut inp = inputs(1, &[(stage::CS, ShaderStage::Compute, cs_bytes())]);
    inp.desc.kind = 0;
    assert!(
        plan(&inp)
            .err()
            .unwrap()
            .contains("graphics PSO with compute")
    );
}

#[test]
fn output_state() {
    // a sample mask clearing a covered sample selects the DXBC pixel variant
    let mut inp = gfx();
    inp.desc.samples = 4;
    inp.desc.sample_mask = 0b0111;
    let g = gfx_plan(&inp);
    assert_eq!(g.out.samples, 4);
    assert!(g.ps.unwrap().source.contains("sample_mask"));
    // the mask over every sample is no mask
    inp.desc.sample_mask = 0b1111;
    assert!(!gfx_plan(&inp).ps.unwrap().source.contains("sample_mask"));
    let mut inp = gfx();
    inp.desc.rtv_formats[0] = formats::dxgi::A8_UNORM;
    assert!(plan(&inp).err().unwrap().contains("A8_UNORM"));
    let mut inp = gfx();
    inp.desc.dsv_format = formats::dxgi::R8G8B8A8_UNORM;
    assert!(plan(&inp).err().unwrap().contains("depth format"));
    let mut inp = gfx();
    inp.desc.rtv_formats[0] = formats::dxgi::D32_FLOAT;
    assert!(plan(&inp).err().unwrap().contains("render target format"));
    // a depth-only PSO
    let mut inp = gfx();
    inp.shaders[stage::PS] = None;
    inp.desc.rtv_count = 0;
    let g = gfx_plan(&inp);
    assert!(g.ps.is_none());
    assert_eq!(g.out.n, 0);
    inp.desc.sample_mask = 1;
    inp.desc.samples = 2;
    assert!(plan(&inp).err().unwrap().contains("without a pixel shader"));
}

#[test]
fn raster_and_static_samplers_map() {
    let r = raster12(Some(&formats::Raster {
        cull: mtl::CullMode::None,
        winding: mtl::Winding::CounterClockwise,
        fill: mtl::FillMode::Lines,
        clip: mtl::DepthClip::Clamp,
        bias: [1.0, 2.0, 3.0],
        scissor: true,
    }));
    assert_eq!(
        r,
        Raster {
            cull: Cull::None,
            front_ccw: true,
            wireframe: true,
            depth_bias: 1.0,
            slope_scale: 2.0,
            bias_clamp: 3.0,
            depth_clip: false,
        }
    );
    let d = static_sampler(sampler(0.5).desc.as_ref().unwrap()).unwrap();
    assert_eq!(d.lod_bias, 0.5);
    assert_eq!(d.border, mtl::BorderColor::TransparentBlack);
    let mut white = sampler(0.0).desc.unwrap();
    white.border = 4;
    assert_eq!(
        static_sampler(&white).unwrap().border,
        mtl::BorderColor::OpaqueWhite
    );
    white.flags = 1;
    assert!(static_sampler(&white).is_err());
    white.flags = 0;
    white.border = 5;
    assert!(static_sampler(&white).is_err());
}
