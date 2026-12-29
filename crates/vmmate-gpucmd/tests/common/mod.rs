//! Shared test helpers: a deterministic PRNG and one sample of every command.
#![allow(
    dead_code,
    reason = "shared by several test binaries (or included by #[path]); each uses only part of it"
)]

use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

/// xorshift64* (deterministic, no dependencies).
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    pub fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            *b = self.next() as u8;
        }
    }
}

pub static BLOB: [u8; 37] = *b"DXBC-not-really-but-37-bytes-of-data!";
pub static IDS: [u32; 3] = [7, 0, 9];
/// `roots::encode` of a root CBV at byte 0 (vertex slot 2) and four root constants at byte 8
/// (vertex slot 0, pixel slot 1): the 1.34 `Ext::IndirectCall` sample.
pub static ROOT_OPS: [u32; 16] = [
    1,
    0,
    0,
    0,
    0xFFFF_FF02,
    0xFFFF,
    4 << 8,
    8,
    0,
    4,
    0xFFFF_0100,
    0xFFFF,
    1,
    2,
    3,
    4,
];
pub static ELEMENTS: [InputElement<'static>; 2] = [
    InputElement {
        semantic: b"POSITION",
        semantic_index: 0,
        format: 6,
        input_slot: 0,
        aligned_byte_offset: 0,
        per_instance: false,
        instance_step_rate: 0,
    },
    InputElement {
        semantic: b"TEXCOORD",
        semantic_index: 1,
        format: 16,
        input_slot: 1,
        aligned_byte_offset: 12,
        per_instance: true,
        instance_step_rate: 1,
    },
];
pub static COLORS: [ColorAttachment; 2] = [
    ColorAttachment {
        rtv: 3,
        load: LoadAction::Clear,
        clear: [0.0, 0.25, 0.5, 1.0],
    },
    ColorAttachment {
        rtv: 4,
        load: LoadAction::Load,
        clear: [0.0; 4],
    },
];
pub static VBS: [VertexBuffer; 2] = [
    VertexBuffer {
        buffer: 1,
        stride: 20,
        offset: 0,
    },
    VertexBuffer {
        buffer: 2,
        stride: 8,
        offset: 64,
    },
];
pub static VIEWPORTS: [Viewport; 1] = [Viewport {
    x: 0.0,
    y: 0.0,
    width: 1280.0,
    height: 720.0,
    min_depth: 0.0,
    max_depth: 1.0,
}];
pub static RECTS: [Rect; 2] = [
    Rect {
        left: 0,
        top: 0,
        right: 640,
        bottom: 360,
    },
    Rect {
        left: -1,
        top: 2,
        right: 3,
        bottom: 4,
    },
];

/// One instance of every command (covers every opcode and every Data kind).
pub fn all_commands() -> Vec<Cmd<'static>> {
    let mut blend = BlendDesc {
        alpha_to_coverage: true,
        ..Default::default()
    };
    blend.targets[0] = RtBlend {
        enable: true,
        src: 5,
        dst: 6,
        op: 1,
        src_alpha: 2,
        dst_alpha: 1,
        op_alpha: 1,
        write_mask: 15,
    };
    blend.targets[7].write_mask = 3;
    vec![
        Cmd::CreateBuffer {
            id: 1,
            desc: BufferDesc {
                size: 4096,
                bind_flags: 1,
                usage: 0,
                cpu_access: 0,
                misc_flags: 0,
                structure_stride: 0,
            },
            init: Data::Inline(&BLOB),
        },
        Cmd::CreateBuffer {
            id: 2,
            desc: BufferDesc {
                size: 1 << 20,
                ..Default::default()
            },
            init: Data::Heap {
                offset: 4096,
                len: 1 << 20,
            },
        },
        Cmd::CreateBuffer {
            id: 5,
            desc: BufferDesc {
                size: 256,
                bind_flags: 4,
                ..Default::default()
            },
            init: Data::None,
        },
        Cmd::CreateTexture2D {
            id: 3,
            desc: Texture2DDesc {
                width: 1280,
                height: 720,
                mip_levels: 1,
                array_size: 1,
                format: 87,
                sample_count: 1,
                bind_flags: 0x28,
                ..Default::default()
            },
            row_pitch: 5120,
            init: Data::Heap {
                offset: 0,
                len: 5120 * 720,
            },
        },
        Cmd::CreateView {
            id: 4,
            kind: ViewKind::RenderTarget,
            desc: ViewDesc {
                resource: 3,
                format: 87,
                dimension: 4,
                ..Default::default()
            },
        },
        Cmd::CreateView {
            id: 6,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: 3,
                format: 87,
                dimension: 4,
                mip: 0,
                mip_levels: 1,
                first_slice: 0,
                slices: 1,
            },
        },
        Cmd::CreateShader {
            id: 10,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&BLOB),
        },
        Cmd::CreateShader {
            id: 11,
            stage: ShaderStage::Pixel,
            dxbc: Data::Heap {
                offset: 77,
                len: 999,
            },
        },
        Cmd::CreateInputLayout {
            id: 12,
            elements: List::Slice(&ELEMENTS),
            signature: Data::Inline(&BLOB[..9]),
        },
        Cmd::CreateBlendState {
            id: 13,
            desc: blend,
        },
        Cmd::CreateRasterizerState {
            id: 14,
            desc: RasterizerDesc {
                fill: 3,
                cull: 2,
                front_ccw: true,
                depth_bias: -5,
                depth_bias_clamp: 0.5,
                slope_scaled_depth_bias: 1.5,
                depth_clip: true,
                scissor: true,
                multisample: false,
                antialiased_line: true,
            },
        },
        Cmd::CreateDepthStencilState {
            id: 15,
            desc: DepthStencilDesc {
                depth_enable: true,
                depth_write: true,
                depth_func: 2,
                stencil_enable: true,
                stencil_read_mask: 0xff,
                stencil_write_mask: 0x0f,
                front: StencilFace {
                    fail: 1,
                    depth_fail: 2,
                    pass: 3,
                    func: 8,
                },
                back: StencilFace {
                    fail: 4,
                    depth_fail: 5,
                    pass: 6,
                    func: 7,
                },
            },
        },
        Cmd::CreateSampler {
            id: 16,
            desc: SamplerDesc {
                filter: 0x15,
                address: [1, 3, 4],
                mip_lod_bias: -0.5,
                max_anisotropy: 16,
                comparison: 8,
                border: [1.0, 0.0, 0.5, 1.0],
                min_lod: 0.0,
                max_lod: 1000.0,
            },
        },
        Cmd::Destroy { id: 99 },
        Cmd::UpdateSubresource {
            id: 5,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&BLOB[..16]),
        },
        Cmd::UpdateSubresource {
            id: 3,
            subresource: 2,
            dst_box: Some(Box3 {
                left: 1,
                top: 2,
                front: 0,
                right: 30,
                bottom: 40,
                back: 1,
            }),
            row_pitch: 116,
            depth_pitch: 4640,
            data: Data::Heap {
                offset: 1 << 33,
                len: 4640,
            },
        },
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment {
                dsv: 8,
                depth_load: 1,
                clear_depth: 1.0,
                stencil_load: 2,
                clear_stencil: 0x80,
            },
        },
        Cmd::BeginPass {
            colors: List::Slice(&[]),
            depth: DepthAttachment::default(),
        },
        Cmd::EndPass,
        Cmd::SetState {
            state: PipelineState {
                vs: 10,
                ps: 11,
                input_layout: 12,
                blend: 13,
                rasterizer: 14,
                depth_stencil: 15,
                topology: 4,
                sample_mask: u32::MAX,
                rt_formats: [87, 28, 0, 0, 0, 0, 0, 0],
                depth_format: 45,
                sample_count: 1,
            },
        },
        Cmd::SetDynamic {
            state: DynamicState {
                blend_factor: [1.0, 0.5, 0.25, 0.0],
                stencil_ref: 3,
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetIndexBuffer {
            buffer: 2,
            format: 57,
            offset: 128,
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: 5,
            offset: 0,
            size: 256,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 13,
            bytes: &BLOB[..32],
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 2,
            views: List::Slice(&IDS),
        },
        Cmd::SetSamplers {
            stage: ShaderStage::Compute,
            start_slot: 13,
            samplers: List::Slice(&IDS),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORTS),
        },
        Cmd::SetScissors {
            rects: List::Slice(&RECTS),
        },
        Cmd::ClearRenderTargetView {
            rtv: 4,
            color: [0.1, 0.2, 0.3, 0.4],
        },
        Cmd::ClearDepthStencilView {
            dsv: 8,
            flags: 3,
            depth: 1.0,
            stencil: 255,
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::DrawIndexed {
            index_count: 36,
            instance_count: 100,
            start_index: 6,
            base_vertex: -4,
            start_instance: 2,
        },
        Cmd::Present {
            texture: 3,
            hwnd: 0x0001_0002_0003_0004,
            sync_interval: 1,
            flags: 0,
        },
        Cmd::Fence {
            value: u64::MAX - 1,
        },
    ]
}

/// One instance of every protocol 1.1 command (covers every 1.1 opcode, both box forms
/// and every Data kind).
pub fn all_ext() -> Vec<Ext<'static>> {
    let region = Ext::PresentRegion {
        left: 3,
        top: 4,
        right: 50,
        bottom: 9,
    };
    let bx = Box3 {
        left: 1,
        top: 2,
        front: 3,
        right: 17,
        bottom: 18,
        back: 4,
    };
    let mut v = vec![
        Ext::CreateTexture1D {
            id: 40,
            desc: Texture1DDesc {
                width: 256,
                mip_levels: 9,
                array_size: 2,
                format: 28,
                usage: 0,
                bind_flags: 8,
                cpu_access: 0,
                misc_flags: 0,
            },
            init: Data::Inline(&BLOB),
        },
        Ext::CreateTexture1D {
            id: 41,
            desc: Texture1DDesc {
                width: 16,
                mip_levels: 1,
                array_size: 1,
                format: 2,
                usage: 3,
                cpu_access: 0x20000,
                ..Default::default()
            },
            init: Data::None,
        },
        Ext::CreateTexture3D {
            id: 42,
            desc: Texture3DDesc {
                width: 32,
                height: 32,
                depth: 32,
                mip_levels: 6,
                format: 61,
                usage: 0,
                bind_flags: 8,
                cpu_access: 0,
                misc_flags: 0,
            },
            row_pitch: 32,
            depth_pitch: 1024,
            init: Data::Heap {
                offset: 1 << 12,
                len: 32 * 1024,
            },
        },
        Ext::CopyResource { dst: 3, src: 42 },
        Ext::CopySubresourceRegion {
            dst: 3,
            dst_subresource: 1,
            dst_x: 10,
            dst_y: 20,
            dst_z: 0,
            src: 42,
            src_subresource: 7,
            src_box: Some(bx),
        },
        Ext::CopySubresourceRegion {
            dst: 5,
            dst_subresource: 0,
            dst_x: 64,
            dst_y: 0,
            dst_z: 0,
            src: 2,
            src_subresource: 0,
            src_box: None,
        },
        Ext::ResolveSubresource {
            dst: 3,
            dst_subresource: 0,
            src: 8,
            src_subresource: 0,
            format: 87,
        },
        Ext::GenerateMips { view: 6 },
        Ext::Readback {
            resource: 3,
            subresource: 0,
            src_box: None,
            offset: 1 << 20,
            len: 5120 * 720,
            row_pitch: 5120,
            depth_pitch: 5120 * 720,
        },
        Ext::Readback {
            resource: 42,
            subresource: 2,
            src_box: Some(bx),
            offset: 256,
            len: 3 * 16 * 16,
            row_pitch: 16,
            depth_pitch: 256,
        },
    ];
    v.push(region);
    // 1.9: a decoded frame's IOSurface as an NV12 texture's two planes
    v.push(Ext::ImportSurface {
        luma: 70,
        chroma: 71,
        format: 103,
        width: 1920,
        height: 1080,
        surface: 0x1234,
    });
    // 1.10: pipeline prewarm hints
    v.push(Ext::PrewarmPipeline {
        state: PipelineState {
            vs: 1,
            ps: 2,
            topology: 4,
            sample_mask: u32::MAX,
            rt_formats: [28, 0, 0, 0, 0, 0, 0, 0],
            depth_format: 45,
            sample_count: 1,
            ..Default::default()
        },
    });
    v.push(Ext::PrewarmCompute { shader: 30 });
    v.push(Ext::ViewSwizzle {
        view: 31,
        swizzle: [0, 0, 0, 5],
    });
    v.push(Ext::CreateHeap {
        id: 32,
        size: 1 << 20,
        textures: false,
    });
    v.push(Ext::Place {
        resource: 33,
        heap: 32,
        offset: 0,
        size: 4096,
    });
    // 1.19: descriptor heaps
    static HEAP_RECS: [u32; 8] = [1, 51, 0, 0, 3, 7, 256, 64];
    v.push(Ext::DescriptorHeap {
        id: 60,
        count: 1024,
        samplers: false,
    });
    v.push(Ext::HeapWrite {
        heap: 60,
        first: 5,
        entries: List::Slice(&HEAP_RECS),
    });
    static HEAP_BASES: [u32; 3] = [0, 17, 999_999];
    v.push(Ext::HeapTables {
        stage: ShaderStage::Pixel,
        res: 60,
        smp: 61,
        bases: List::Slice(&HEAP_BASES),
    });
    // 1.3: compute and UAVs
    static UAVS: [u32; 3] = [11, 0, 12];
    static COUNTS: [u32; 3] = [0, u32::MAX, 7];
    v.extend([
        Ext::CreateUnorderedAccessView {
            id: 50,
            desc: UavDesc {
                resource: 2,
                format: 0,
                dimension: 1,
                mip: 0,
                first: 4,
                count: 60,
                flags: 1,
            },
        },
        Ext::CreateUnorderedAccessView {
            id: 51,
            desc: UavDesc {
                resource: 42,
                format: 42,
                dimension: 8,
                mip: 1,
                first: 0,
                count: u32::MAX,
                flags: 0,
            },
        },
        Ext::SetComputeShader { shader: 9 },
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Compute,
            start_slot: 1,
            views: List::Slice(&UAVS),
            counts: List::Slice(&COUNTS),
        },
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Pixel,
            start_slot: 5,
            views: List::Slice(&UAVS),
            counts: List::Slice(&[]),
        },
        Ext::Dispatch {
            x: 65535,
            y: 2,
            z: 1,
        },
        Ext::DispatchIndirect {
            buffer: 2,
            offset: 12,
        },
        Ext::DrawIndirect {
            buffer: 3,
            offset: 16,
        },
        Ext::DrawIndexedIndirect {
            buffer: 4,
            offset: u32::MAX - 3,
        },
        Ext::IndirectCount {
            buffer: 5,
            offset: 8,
            index: u32::MAX,
            work: 1 << 20,
        },
        Ext::BufferVa {
            buffer: 6,
            va: 1 << 32,
            len: (1 << 40) + 3,
        },
        Ext::IndirectCall {
            args: 7,
            first: 24,
            stride: 44,
            n: 1024,
            at: 24,
            ops: List::Slice(&ROOT_OPS),
        },
        Ext::IndirectCallEnd,
        Ext::ShaderReplay,
        // 1.39 (D3D12 on Metal 4)
        Ext::ListClosed {
            list: 70,
            generation: 3,
            alloc: 71,
            n_cmds: 12,
            flags: 1,
            word: 0x7f00_0000_0040,
            device: 0x7f00_0000_0048,
            ranges: List::Slice(&[
                ArenaRange {
                    addr: 0x7f00_0001_0000,
                    len: 65536,
                },
                ArenaRange {
                    addr: 0x7f00_0004_0000,
                    len: 128,
                },
            ]),
        },
        Ext::Execute12 {
            queue: 0,
            lists: List::Slice(&[
                ListRef {
                    list: 70,
                    generation: 3,
                },
                ListRef {
                    list: 72,
                    generation: 1,
                },
            ]),
        },
        Ext::AllocReset {
            alloc: 71,
            epoch: 4,
            ack: 0x7f00_0000_0008,
        },
        Ext::RootSig12 {
            id: 73,
            flags: 1,
            size: 32,
            params: List::Slice(&[
                RootParam12 {
                    kind: 0,
                    visibility: 0,
                    offset: 0,
                    reg: 0,
                    space: 0,
                    first: 0,
                    num: 3,
                },
                RootParam12 {
                    kind: 1,
                    visibility: 1,
                    offset: 16,
                    reg: 1,
                    space: 0,
                    first: 0,
                    num: 0,
                },
                RootParam12 {
                    kind: 4,
                    visibility: 5,
                    offset: 24,
                    reg: 0,
                    space: 0,
                    first: 0,
                    num: 1,
                },
            ]),
            ranges: List::Slice(&[RootRange12 {
                class: 0,
                base: 0,
                count: u32::MAX,
                space: 1,
                table_offset: 0,
                flags: 0,
            }]),
            samplers: List::Slice(&[StaticSampler12 {
                filter: 0x15,
                address_u: 1,
                address_v: 1,
                address_w: 3,
                mip_lod_bias: 0.0,
                max_anisotropy: 16,
                comparison: 4,
                border_color: 2,
                min_lod: 0.0,
                max_lod: 1000.0,
                reg: 0,
                space: 0,
                visibility: 5,
            }]),
        },
        Ext::Pso12 {
            id: 74,
            word: 0x7f00_0000_0048,
            desc: Pso12Desc {
                root_sig: 73,
                kind: 0,
                shaders: [75, 0, 0, 0, 76, 0, 0, 0],
                input_layout: 77,
                blend: 78,
                raster: 79,
                depth: 80,
                sample_mask: u32::MAX,
                topology: 3,
                rtv_count: 1,
                rtv_formats: [28, 0, 0, 0, 0, 0, 0, 0],
                dsv_format: 40,
                samples: 1,
                quality: 0,
                strip_cut: 0,
                flags: 1,
            },
        },
        Ext::Va12 {
            va: 0x1_0000_0000,
            len: 0x1_0000,
            buffer: 81,
            offset: 0,
            flags: vmmate_gpucmd::cmd::va12_flags::GPU_READ_ONLY,
        },
        // 1.40
        Ext::PersistPass { persist: false },
        Ext::PersistPass { persist: true },
        // 1.41
        Ext::CbSlab { buffer: 7 },
        Ext::ClearUnorderedAccessView {
            view: 50,
            float: false,
            values: [1, 2, 3, u32::MAX],
        },
        Ext::ClearUnorderedAccessView {
            view: 51,
            float: true,
            values: [0.5f32.to_bits(), 0, 0, 1.0f32.to_bits()],
        },
        Ext::CopyStructureCount {
            dst: 2,
            offset: 16,
            view: 50,
        },
        // 1.4
        Ext::BufferMemory {
            buffer: 2,
            addr: 0x7f00_0000_0000,
            len: 0x8000,
        },
        // 1.16
        Ext::CopyBufferToTexture {
            dst: 3,
            dst_subresource: 1,
            dst_box: vmmate_gpucmd::cmd::Box3 {
                left: 0,
                top: 0,
                front: 0,
                right: 8,
                bottom: 4,
                back: 1,
            },
            src: 2,
            offset: 512,
            row_pitch: 256,
            depth_pitch: 1024,
        },
    ]);
    v
}

/// Every command of every protocol version.
pub fn all_any() -> Vec<Any<'static>> {
    all_commands()
        .into_iter()
        .map(Any::Core)
        .chain(all_ext().into_iter().map(Any::Ext))
        .collect()
}

/// A small, cheap, varied command derived from `seed` (stress tests check it back).
pub fn seeded(seed: u64, scratch: &[u8]) -> Cmd<'_> {
    match seed % 4 {
        0 => Cmd::Draw {
            vertex_count: seed as u32,
            instance_count: (seed >> 32) as u32,
            start_vertex: 1,
            start_instance: 2,
        },
        1 => Cmd::Fence { value: seed },
        2 => Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 1,
            bytes: &scratch[..(seed % 61) as usize],
        },
        _ => Cmd::CreateBuffer {
            id: seed as u32,
            desc: BufferDesc {
                size: (seed >> 8) as u32,
                ..Default::default()
            },
            init: Data::Inline(&scratch[..(seed % 200) as usize]),
        },
    }
}
