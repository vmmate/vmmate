//! Differential parity test for gpucmd decode-only internals.
//!
//! Keeps a self-contained, test-only verbatim copy of the pre-optimization sequential decoder
//! (`RefReader`, `for _ in 0..count` `ref_list_decode`, sequential `wire_struct!` decoders for
//! all 22 `wire_struct!` types, verbatim old `ref_cmd_decode`, and `Ext::is_ext`-dispatching
//! `ref_any_decode`) and asserts exact parity against the optimized decoders across four corpora:
//!   1. All 99 opcodes (29 Core + all 70 Ext) + edge values + all 22 `wire_struct!`s.
//!   2. Exhaustive boundary prefix cuts, single-byte corruptions, and multi-fault precedence.
//!   3. Randomized ring streams (`trusted = false` and `trusted = true`) with wraps + bad records.
//!   4. Deterministic 200,000-pair differential fuzzing.
mod common;

use common::{BLOB, COLORS, ELEMENTS, RECTS, Rng, VBS, VIEWPORTS, all_commands, all_ext};
use std::collections::BTreeSet;
use vmmate_gpucmd::cmd::{
    BUFFER_MEMORY_ALIGN, BlendDesc, Box3, BufferDesc, ColorAttachment, DepthAttachment,
    DepthStencilDesc, DynamicState, LoadAction, PipelineState, RECORD_HEADER, RasterizerDesc,
    RtBlend, SamplerDesc, ShaderStage, SoDecl, StencilFace, Texture1DDesc, Texture2DDesc,
    Texture3DDesc, TileRun, UavDesc, UpscaleParams, ViewDesc, Viewport, gamma, limits, op,
    timestamp,
};
use vmmate_gpucmd::occlusion::Occlusion;
use vmmate_gpucmd::ring::{Error as RingReadError, HEADER_SIZE};
use vmmate_gpucmd::wire::{Item, Reader, Sink};
use vmmate_gpucmd::{
    Any, Cmd, Command, Consumer, Data, DecodeError, Ext, List, OwnedRing, Producer,
    decode_any_record, decode_record, encode_record,
};

// ============================================================================
// Test-only verbatim copy of the pre-optimization sequential decoder
// ============================================================================

mod ref_dec {
    use vmmate_gpucmd::cmd::{
        BlendDesc, Box3, BufferDesc, ColorAttachment, DepthAttachment, DepthStencilDesc,
        DynamicState, InputElement, LoadAction, PipelineState, RECORD_HEADER, RasterizerDesc, Rect,
        RtBlend, SamplerDesc, ShaderStage, SoDecl, StencilFace, Texture1DDesc, Texture2DDesc,
        Texture3DDesc, TileRun, UavDesc, UpscaleParams, VertexBuffer, ViewDesc, ViewKind, Viewport,
        limits, op,
    };
    use vmmate_gpucmd::{Any, Cmd, Data, DecodeError, Ext, List};

    #[derive(Clone)]
    pub struct RefReader<'a> {
        bytes: &'a [u8],
        opcode: u16,
    }

    impl<'a> RefReader<'a> {
        pub fn new(bytes: &'a [u8], opcode: u16) -> Self {
            RefReader { bytes, opcode }
        }
        pub fn opcode(&self) -> u16 {
            self.opcode
        }
        pub fn remaining(&self) -> &'a [u8] {
            self.bytes
        }
        fn truncated(&self) -> DecodeError {
            DecodeError::Truncated {
                opcode: self.opcode,
            }
        }
        pub fn bad(&self, field: &'static str) -> DecodeError {
            DecodeError::BadValue {
                opcode: self.opcode,
                field,
            }
        }
        pub fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
            if n > self.bytes.len() {
                return Err(self.truncated());
            }
            let (head, tail) = self.bytes.split_at(n);
            self.bytes = tail;
            Ok(head)
        }
        fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
            let (head, tail) = self
                .bytes
                .split_first_chunk::<N>()
                .ok_or(self.truncated())?;
            self.bytes = tail;
            Ok(*head)
        }
        pub fn u8(&mut self) -> Result<u8, DecodeError> {
            Ok(self.array::<1>()?[0])
        }
        pub fn bool(&mut self, field: &'static str) -> Result<bool, DecodeError> {
            match self.u8()? {
                0 => Ok(false),
                1 => Ok(true),
                _ => Err(self.bad(field)),
            }
        }
        pub fn u32(&mut self) -> Result<u32, DecodeError> {
            self.array().map(u32::from_le_bytes)
        }
        pub fn i32(&mut self) -> Result<i32, DecodeError> {
            self.array().map(i32::from_le_bytes)
        }
        pub fn f32(&mut self) -> Result<f32, DecodeError> {
            self.array().map(f32::from_le_bytes)
        }
        pub fn u64(&mut self) -> Result<u64, DecodeError> {
            self.array().map(u64::from_le_bytes)
        }
        pub fn finish(self) -> Result<(), DecodeError> {
            if self.bytes.is_empty() {
                Ok(())
            } else {
                Err(DecodeError::TrailingBytes {
                    opcode: self.opcode,
                })
            }
        }
    }

    pub trait RefItem<'a>: Sized + Copy {
        fn ref_decode(r: &mut RefReader<'a>) -> Result<Self, DecodeError>;
    }

    impl<'a> RefItem<'a> for u32 {
        fn ref_decode(r: &mut RefReader<'a>) -> Result<Self, DecodeError> {
            r.u32()
        }
    }

    pub fn ref_list_decode<'a, T: RefItem<'a>>(
        r: &mut RefReader<'a>,
        max: u32,
        field: &'static str,
    ) -> Result<List<'a, T>, DecodeError> {
        let count = r.u32()?;
        if count > max {
            return Err(DecodeError::TooMany {
                opcode: r.opcode(),
                field,
                count,
            });
        }
        let start = r.remaining();
        for _ in 0..count {
            T::ref_decode(r)?;
        }
        let used = start.len() - r.remaining().len();
        Ok(List::Wire {
            bytes: start.get(..used).unwrap_or_default(),
            count,
            opcode: r.opcode(),
        })
    }

    trait RefScalar: Sized {
        fn get(r: &mut RefReader<'_>, field: &'static str) -> Result<Self, DecodeError>;
    }

    macro_rules! ref_scalar {
        ($t:ty, $m:ident) => {
            impl RefScalar for $t {
                fn get(r: &mut RefReader<'_>, _: &'static str) -> Result<Self, DecodeError> {
                    r.$m()
                }
            }
        };
    }
    ref_scalar!(u8, u8);
    ref_scalar!(u32, u32);
    ref_scalar!(i32, i32);
    ref_scalar!(f32, f32);
    ref_scalar!(u64, u64);

    impl RefScalar for bool {
        fn get(r: &mut RefReader<'_>, field: &'static str) -> Result<Self, DecodeError> {
            r.bool(field)
        }
    }

    impl<T: RefScalar + Copy + Default, const N: usize> RefScalar for [T; N] {
        fn get(r: &mut RefReader<'_>, field: &'static str) -> Result<Self, DecodeError> {
            let mut out = [T::default(); N];
            for v in &mut out {
                *v = T::get(r, field)?;
            }
            Ok(out)
        }
    }

    macro_rules! ref_wire_struct {
        ($name:ident { $($f:ident : $t:ty),* $(,)? }) => {
            impl<'a> RefItem<'a> for $name {
                fn ref_decode(r: &mut RefReader<'a>) -> Result<Self, DecodeError> {
                    Ok($name { $($f: RefScalar::get(r, stringify!($f))?),* })
                }
            }
        };
    }

    macro_rules! ref_nested {
        ($($t:ty),*) => {$(
            impl RefScalar for $t {
                fn get(r: &mut RefReader<'_>, _: &'static str) -> Result<Self, DecodeError> {
                    <$t as RefItem>::ref_decode(r)
                }
            }
        )*};
    }

    // All 22 wire_struct! types in cmd.rs
    ref_wire_struct!(BufferDesc {
        size: u32,
        bind_flags: u32,
        usage: u32,
        cpu_access: u32,
        misc_flags: u32,
        structure_stride: u32
    });
    ref_wire_struct!(Texture2DDesc {
        width: u32,
        height: u32,
        mip_levels: u32,
        array_size: u32,
        format: u32,
        sample_count: u32,
        sample_quality: u32,
        usage: u32,
        bind_flags: u32,
        cpu_access: u32,
        misc_flags: u32,
    });
    ref_wire_struct!(Texture1DDesc {
        width: u32,
        mip_levels: u32,
        array_size: u32,
        format: u32,
        usage: u32,
        bind_flags: u32,
        cpu_access: u32,
        misc_flags: u32,
    });
    ref_wire_struct!(Texture3DDesc {
        width: u32,
        height: u32,
        depth: u32,
        mip_levels: u32,
        format: u32,
        usage: u32,
        bind_flags: u32,
        cpu_access: u32,
        misc_flags: u32,
    });
    ref_wire_struct!(ViewDesc {
        resource: u32,
        format: u32,
        dimension: u32,
        mip: u32,
        mip_levels: u32,
        first_slice: u32,
        slices: u32
    });
    ref_wire_struct!(RtBlend {
        enable: bool,
        src: u8,
        dst: u8,
        op: u8,
        src_alpha: u8,
        dst_alpha: u8,
        op_alpha: u8,
        write_mask: u8
    });
    ref_wire_struct!(StencilFace {
        fail: u8,
        depth_fail: u8,
        pass: u8,
        func: u8
    });
    ref_nested!(RtBlend, StencilFace);
    ref_wire_struct!(UavDesc {
        resource: u32,
        format: u32,
        dimension: u32,
        mip: u32,
        first: u32,
        count: u32,
        flags: u32
    });
    ref_wire_struct!(BlendDesc {
        alpha_to_coverage: bool,
        independent_blend: bool,
        targets: [RtBlend; 8]
    });
    ref_wire_struct!(RasterizerDesc {
        fill: u32,
        cull: u32,
        front_ccw: bool,
        depth_bias: i32,
        depth_bias_clamp: f32,
        slope_scaled_depth_bias: f32,
        depth_clip: bool,
        scissor: bool,
        multisample: bool,
        antialiased_line: bool,
    });
    ref_wire_struct!(DepthStencilDesc {
        depth_enable: bool,
        depth_write: bool,
        depth_func: u8,
        stencil_enable: bool,
        stencil_read_mask: u8,
        stencil_write_mask: u8,
        front: StencilFace,
        back: StencilFace,
    });
    ref_wire_struct!(SamplerDesc {
        filter: u32,
        address: [u32; 3],
        mip_lod_bias: f32,
        max_anisotropy: u32,
        comparison: u32,
        border: [f32; 4],
        min_lod: f32,
        max_lod: f32,
    });
    ref_wire_struct!(Box3 {
        left: u32,
        top: u32,
        front: u32,
        right: u32,
        bottom: u32,
        back: u32
    });
    ref_wire_struct!(SoDecl {
        register: u8,
        lane: u8,
        count: u8,
        slot: u8
    });
    ref_wire_struct!(VertexBuffer {
        buffer: u32,
        stride: u32,
        offset: u32
    });
    ref_wire_struct!(Viewport {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        min_depth: f32,
        max_depth: f32
    });
    ref_wire_struct!(Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32
    });
    ref_wire_struct!(PipelineState {
        vs: u32,
        ps: u32,
        input_layout: u32,
        blend: u32,
        rasterizer: u32,
        depth_stencil: u32,
        topology: u32,
        sample_mask: u32,
        rt_formats: [u32; 8],
        depth_format: u32,
        sample_count: u32,
    });
    ref_wire_struct!(UpscaleParams {
        kind: u32,
        render_width: u32,
        render_height: u32,
        jitter: [f32; 2],
        motion_scale: [f32; 2],
        pre_exposure: f32,
        flags: u32,
    });
    ref_wire_struct!(DynamicState {
        blend_factor: [f32; 4],
        stencil_ref: u32
    });
    ref_wire_struct!(DepthAttachment {
        dsv: u32,
        depth_load: u32,
        clear_depth: f32,
        stencil_load: u32,
        clear_stencil: u8
    });
    ref_wire_struct!(TileRun {
        level: u32,
        slice: u32,
        x: u32,
        y: u32,
        w: u32,
        heap_tile: u32
    });

    fn ref_shader_stage(r: &mut RefReader<'_>) -> Result<ShaderStage, DecodeError> {
        match r.u32()? {
            0 => Ok(ShaderStage::Vertex),
            1 => Ok(ShaderStage::Pixel),
            2 => Ok(ShaderStage::Geometry),
            3 => Ok(ShaderStage::Hull),
            4 => Ok(ShaderStage::Domain),
            5 => Ok(ShaderStage::Compute),
            6 => Ok(ShaderStage::Amplification),
            7 => Ok(ShaderStage::Mesh),
            _ => Err(r.bad("shader stage")),
        }
    }

    fn ref_shader_stage_bound(r: &mut RefReader<'_>) -> Result<ShaderStage, DecodeError> {
        match ref_shader_stage(r)? {
            ShaderStage::Amplification | ShaderStage::Mesh => Err(r.bad("bound shader stage")),
            s => Ok(s),
        }
    }

    fn ref_view_kind(r: &mut RefReader<'_>) -> Result<ViewKind, DecodeError> {
        match r.u32()? {
            0 => Ok(ViewKind::RenderTarget),
            1 => Ok(ViewKind::DepthStencil),
            2 => Ok(ViewKind::ShaderResource),
            _ => Err(r.bad("view kind")),
        }
    }

    fn ref_load_action(r: &mut RefReader<'_>) -> Result<LoadAction, DecodeError> {
        match r.u32()? {
            0 => Ok(LoadAction::Load),
            1 => Ok(LoadAction::Clear),
            2 => Ok(LoadAction::DontCare),
            _ => Err(r.bad("load action")),
        }
    }

    impl<'a> RefItem<'a> for ColorAttachment {
        fn ref_decode(r: &mut RefReader<'a>) -> Result<Self, DecodeError> {
            Ok(ColorAttachment {
                rtv: r.u32()?,
                load: ref_load_action(r)?,
                clear: RefScalar::get(r, "clear")?,
            })
        }
    }

    impl<'a> RefItem<'a> for InputElement<'a> {
        fn ref_decode(r: &mut RefReader<'a>) -> Result<Self, DecodeError> {
            let n = r.u32()?;
            if n > limits::SEMANTIC_NAME {
                return Err(r.bad("semantic name length"));
            }
            let semantic = r.take(n as usize)?;
            let e = InputElement {
                semantic,
                semantic_index: r.u32()?,
                format: r.u32()?,
                input_slot: r.u32()?,
                aligned_byte_offset: r.u32()?,
                per_instance: r.bool("per_instance")?,
                instance_step_rate: r.u32()?,
            };
            if e.input_slot >= limits::VERTEX_BUFFERS {
                return Err(r.bad("input slot"));
            }
            Ok(e)
        }
    }

    fn ref_data_decode<'a>(r: &mut RefReader<'a>) -> Result<Data<'a>, DecodeError> {
        match r.u32()? {
            0 => Ok(Data::None),
            1 => {
                let n = r.u32()? as usize;
                Ok(Data::Inline(r.take(n)?))
            }
            2 => Ok(Data::Heap {
                offset: r.u64()?,
                len: r.u64()?,
            }),
            _ => Err(r.bad("data kind")),
        }
    }

    fn ref_decode_box(r: &mut RefReader<'_>) -> Result<Option<Box3>, DecodeError> {
        Ok(if r.bool("has box")? {
            Some(RefItem::ref_decode(r)?)
        } else {
            None
        })
    }

    fn ref_slots_fit(
        r: &RefReader<'_>,
        start: u32,
        count: usize,
        max: u32,
    ) -> Result<(), DecodeError> {
        match (start as u64).checked_add(count as u64) {
            Some(end) if end <= max as u64 => Ok(()),
            _ => Err(r.bad("slot range")),
        }
    }

    /// Verbatim pre-optimization `Cmd::decode`.
    pub fn ref_cmd_decode<'a>(
        opcode: u16,
        flags: u16,
        payload: &'a [u8],
    ) -> Result<Cmd<'a>, DecodeError> {
        if flags != 0 {
            return Err(DecodeError::BadFlags { opcode, flags });
        }
        let r = &mut RefReader::new(payload, opcode);
        let cmd = match opcode {
            op::CREATE_BUFFER => Cmd::CreateBuffer {
                id: r.u32()?,
                desc: RefItem::ref_decode(r)?,
                init: ref_data_decode(r)?,
            },
            op::CREATE_TEXTURE2D => Cmd::CreateTexture2D {
                id: r.u32()?,
                desc: RefItem::ref_decode(r)?,
                row_pitch: r.u32()?,
                init: ref_data_decode(r)?,
            },
            op::CREATE_VIEW => Cmd::CreateView {
                id: r.u32()?,
                kind: ref_view_kind(r)?,
                desc: RefItem::ref_decode(r)?,
            },
            op::CREATE_SHADER => Cmd::CreateShader {
                id: r.u32()?,
                stage: ref_shader_stage(r)?,
                dxbc: ref_data_decode(r)?,
            },
            op::CREATE_INPUT_LAYOUT => Cmd::CreateInputLayout {
                id: r.u32()?,
                elements: ref_list_decode(r, limits::INPUT_ELEMENTS, "input elements")?,
                signature: ref_data_decode(r)?,
            },
            op::CREATE_BLEND_STATE => Cmd::CreateBlendState {
                id: r.u32()?,
                desc: RefItem::ref_decode(r)?,
            },
            op::CREATE_RASTERIZER_STATE => Cmd::CreateRasterizerState {
                id: r.u32()?,
                desc: RefItem::ref_decode(r)?,
            },
            op::CREATE_DEPTH_STENCIL_STATE => Cmd::CreateDepthStencilState {
                id: r.u32()?,
                desc: RefItem::ref_decode(r)?,
            },
            op::CREATE_SAMPLER => Cmd::CreateSampler {
                id: r.u32()?,
                desc: RefItem::ref_decode(r)?,
            },
            op::DESTROY => Cmd::Destroy { id: r.u32()? },
            op::UPDATE_SUBRESOURCE => Cmd::UpdateSubresource {
                id: r.u32()?,
                subresource: r.u32()?,
                dst_box: ref_decode_box(r)?,
                row_pitch: r.u32()?,
                depth_pitch: r.u32()?,
                data: ref_data_decode(r)?,
            },
            op::BEGIN_PASS => {
                let colors = ref_list_decode(r, limits::RENDER_TARGETS, "color attachments")?;
                let depth: DepthAttachment = RefItem::ref_decode(r)?;
                if depth.depth_load > LoadAction::DontCare as u32
                    || depth.stencil_load > LoadAction::DontCare as u32
                {
                    return Err(r.bad("depth load action"));
                }
                Cmd::BeginPass { colors, depth }
            }
            op::END_PASS => Cmd::EndPass,
            op::SET_STATE => Cmd::SetState {
                state: RefItem::ref_decode(r)?,
            },
            op::SET_DYNAMIC => Cmd::SetDynamic {
                state: RefItem::ref_decode(r)?,
            },
            op::SET_VERTEX_BUFFERS => {
                let start_slot = r.u32()?;
                let buffers: List<'_, VertexBuffer> =
                    ref_list_decode(r, limits::VERTEX_BUFFERS, "vertex buffers")?;
                ref_slots_fit(r, start_slot, buffers.len(), limits::VERTEX_BUFFERS)?;
                Cmd::SetVertexBuffers {
                    start_slot,
                    buffers,
                }
            }
            op::SET_INDEX_BUFFER => Cmd::SetIndexBuffer {
                buffer: r.u32()?,
                format: r.u32()?,
                offset: r.u32()?,
            },
            op::SET_CONSTANT_BUFFER => {
                let c = Cmd::SetConstantBuffer {
                    stage: ref_shader_stage_bound(r)?,
                    slot: r.u32()?,
                    buffer: r.u32()?,
                    offset: r.u32()?,
                    size: r.u32()?,
                };
                if let Cmd::SetConstantBuffer { slot, .. } = c {
                    ref_slots_fit(r, slot, 1, limits::CONSTANT_BUFFERS)?;
                }
                c
            }
            op::SET_CONSTANT_BYTES => {
                let stage = ref_shader_stage_bound(r)?;
                let slot = r.u32()?;
                ref_slots_fit(r, slot, 1, limits::CONSTANT_BUFFERS)?;
                let n = r.u32()?;
                if n > limits::INLINE_CONSTANTS {
                    return Err(DecodeError::TooMany {
                        opcode,
                        field: "inline constant bytes",
                        count: n,
                    });
                }
                Cmd::SetConstantBytes {
                    stage,
                    slot,
                    bytes: r.take(n as usize)?,
                }
            }
            op::SET_SHADER_RESOURCES | op::SET_SAMPLERS => {
                let stage = ref_shader_stage_bound(r)?;
                let start_slot = r.u32()?;
                let max = if opcode == op::SET_SAMPLERS {
                    limits::SAMPLERS
                } else {
                    limits::SHADER_RESOURCES
                };
                let ids: List<'_, u32> = ref_list_decode(r, max, "bindings")?;
                ref_slots_fit(r, start_slot, ids.len(), max)?;
                if opcode == op::SET_SAMPLERS {
                    Cmd::SetSamplers {
                        stage,
                        start_slot,
                        samplers: ids,
                    }
                } else {
                    Cmd::SetShaderResources {
                        stage,
                        start_slot,
                        views: ids,
                    }
                }
            }
            op::SET_VIEWPORTS => Cmd::SetViewports {
                viewports: ref_list_decode(r, limits::VIEWPORTS, "viewports")?,
            },
            op::SET_SCISSORS => Cmd::SetScissors {
                rects: ref_list_decode(r, limits::VIEWPORTS, "scissor rects")?,
            },
            op::CLEAR_RTV => Cmd::ClearRenderTargetView {
                rtv: r.u32()?,
                color: RefScalar::get(r, "color")?,
            },
            op::CLEAR_DSV => Cmd::ClearDepthStencilView {
                dsv: r.u32()?,
                flags: r.u32()?,
                depth: r.f32()?,
                stencil: r.u8()?,
            },
            op::DRAW => Cmd::Draw {
                vertex_count: r.u32()?,
                instance_count: r.u32()?,
                start_vertex: r.u32()?,
                start_instance: r.u32()?,
            },
            op::DRAW_INDEXED => Cmd::DrawIndexed {
                index_count: r.u32()?,
                instance_count: r.u32()?,
                start_index: r.u32()?,
                base_vertex: r.i32()?,
                start_instance: r.u32()?,
            },
            op::PRESENT => Cmd::Present {
                texture: r.u32()?,
                hwnd: r.u64()?,
                sync_interval: r.u32()?,
                flags: r.u32()?,
            },
            op::FENCE => Cmd::Fence { value: r.u64()? },
            _ => return Err(DecodeError::UnknownOpcode(opcode)),
        };
        r.clone().finish()?;
        Ok(cmd)
    }

    /// Verbatim pre-optimization `Any::decode` routing.
    pub fn ref_any_decode<'a>(
        opcode: u16,
        flags: u16,
        payload: &'a [u8],
    ) -> Result<Any<'a>, DecodeError> {
        if Ext::is_ext(opcode) {
            Ext::decode(opcode, flags, payload).map(Any::Ext)
        } else {
            ref_cmd_decode(opcode, flags, payload).map(Any::Core)
        }
    }

    fn ref_split_record(rec: &[u8]) -> Result<(u16, u16, &[u8]), DecodeError> {
        let Some((hdr, payload)) = rec.split_first_chunk::<RECORD_HEADER>() else {
            return Err(DecodeError::Truncated { opcode: 0 });
        };
        let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let opcode = u16::from_le_bytes([hdr[4], hdr[5]]);
        let flags = u16::from_le_bytes([hdr[6], hdr[7]]);
        if len != rec.len() {
            return Err(DecodeError::Truncated { opcode });
        }
        Ok((opcode, flags, payload))
    }

    pub fn ref_decode_record(rec: &[u8]) -> Result<Cmd<'_>, DecodeError> {
        let (opcode, flags, payload) = ref_split_record(rec)?;
        ref_cmd_decode(opcode, flags, payload)
    }

    pub fn ref_decode_any_record(rec: &[u8]) -> Result<Any<'_>, DecodeError> {
        let (opcode, flags, payload) = ref_split_record(rec)?;
        ref_any_decode(opcode, flags, payload)
    }

    /// Iterates a `List` using the verbatim old sequential `RefItem::ref_decode`.
    pub fn ref_list_items<'a, T: RefItem<'a>>(list: List<'a, T>) -> Vec<T> {
        match list {
            List::Slice(s) => s.to_vec(),
            List::Wire {
                bytes,
                count,
                opcode,
            } => {
                let mut r = RefReader::new(bytes, opcode);
                let mut out = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    match T::ref_decode(&mut r) {
                        Ok(item) => out.push(item),
                        Err(_) => break,
                    }
                }
                out
            }
        }
    }
}

use ref_dec::{
    RefItem, RefReader, ref_any_decode, ref_cmd_decode, ref_decode_any_record, ref_decode_record,
    ref_list_decode, ref_list_items,
};

// ============================================================================
// Comparison oracle (bit-exact re-encode, PartialEq when non-NaN, List::iter)
// ============================================================================

fn encode_item<'a, T: Item<'a>>(item: &T) -> Vec<u8> {
    let mut v = Vec::new();
    item.encode(&mut v);
    v
}

fn assert_list_parity<'a, T: Item<'a> + RefItem<'a> + PartialEq + core::fmt::Debug>(
    new_list: List<'a, T>,
    old_list: List<'a, T>,
    ctx: &str,
) {
    assert_eq!(new_list.len(), old_list.len(), "{ctx}: list len");
    assert_eq!(
        new_list.is_empty(),
        old_list.is_empty(),
        "{ctx}: list is_empty"
    );
    let new_items: Vec<T> = new_list.iter().collect();
    let old_items: Vec<T> = ref_list_items(old_list);
    assert_eq!(new_items.len(), old_items.len(), "{ctx}: iter len");
    for (i, (a, b)) in new_items.iter().zip(&old_items).enumerate() {
        assert_eq!(encode_item(a), encode_item(b), "{ctx}: item {i} wire bytes");
    }
}

fn has_nan_cmd(cmd: &Cmd<'_>) -> bool {
    match *cmd {
        Cmd::CreateRasterizerState { desc, .. } => {
            desc.depth_bias_clamp.is_nan() || desc.slope_scaled_depth_bias.is_nan()
        }
        Cmd::CreateSampler { desc, .. } => {
            desc.mip_lod_bias.is_nan()
                || desc.min_lod.is_nan()
                || desc.max_lod.is_nan()
                || desc.border.iter().any(|f| f.is_nan())
        }
        Cmd::BeginPass { colors, depth } => {
            depth.clear_depth.is_nan() || colors.iter().any(|c| c.clear.iter().any(|f| f.is_nan()))
        }
        Cmd::SetDynamic { state } => state.blend_factor.iter().any(|f| f.is_nan()),
        Cmd::SetViewports { viewports } => viewports.iter().any(|v| {
            v.x.is_nan()
                || v.y.is_nan()
                || v.width.is_nan()
                || v.height.is_nan()
                || v.min_depth.is_nan()
                || v.max_depth.is_nan()
        }),
        Cmd::ClearRenderTargetView { color, .. } => color.iter().any(|f| f.is_nan()),
        Cmd::ClearDepthStencilView { depth, .. } => depth.is_nan(),
        _ => false,
    }
}

fn has_nan_any(cmd: &Any<'_>) -> bool {
    match cmd {
        Any::Core(c) => has_nan_cmd(c),
        Any::Ext(Ext::Upscale { params, .. }) => {
            params.jitter.iter().any(|f| f.is_nan())
                || params.motion_scale.iter().any(|f| f.is_nan())
                || params.pre_exposure.is_nan()
        }
        Any::Ext(Ext::DepthBounds { min, max }) => min.is_nan() || max.is_nan(),
        Any::Ext(_) => false,
    }
}

fn assert_cmd_lists_parity(new: &Cmd<'_>, old: &Cmd<'_>, ctx: &str) {
    match (*new, *old) {
        (
            Cmd::CreateInputLayout { elements: a, .. },
            Cmd::CreateInputLayout { elements: b, .. },
        ) => assert_list_parity(a, b, ctx),
        (Cmd::BeginPass { colors: a, .. }, Cmd::BeginPass { colors: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        (Cmd::SetVertexBuffers { buffers: a, .. }, Cmd::SetVertexBuffers { buffers: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        (Cmd::SetShaderResources { views: a, .. }, Cmd::SetShaderResources { views: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        (Cmd::SetSamplers { samplers: a, .. }, Cmd::SetSamplers { samplers: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        (Cmd::SetViewports { viewports: a }, Cmd::SetViewports { viewports: b }) => {
            assert_list_parity(a, b, ctx)
        }
        (Cmd::SetScissors { rects: a }, Cmd::SetScissors { rects: b }) => {
            assert_list_parity(a, b, ctx)
        }
        _ => {}
    }
}

fn assert_ext_lists_parity(new: &Ext<'_>, old: &Ext<'_>, ctx: &str) {
    match (*new, *old) {
        (
            Ext::SetUnorderedAccessViews {
                views: va,
                counts: ca,
                ..
            },
            Ext::SetUnorderedAccessViews {
                views: vb,
                counts: cb,
                ..
            },
        ) => {
            assert_list_parity(va, vb, ctx);
            assert_list_parity(ca, cb, ctx);
        }
        (
            Ext::CreateStreamOutput { entries: a, .. },
            Ext::CreateStreamOutput { entries: b, .. },
        ) => assert_list_parity(a, b, ctx),
        (Ext::IndirectCall { ops: a, .. }, Ext::IndirectCall { ops: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        (Ext::HeapWrite { entries: a, .. }, Ext::HeapWrite { entries: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        (Ext::HeapTables { bases: a, .. }, Ext::HeapTables { bases: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        (Ext::TileMappings { runs: a, .. }, Ext::TileMappings { runs: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        (Ext::GammaRamp { ramp: a, .. }, Ext::GammaRamp { ramp: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        (Ext::HdrOutput { meta: a, .. }, Ext::HdrOutput { meta: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        (Ext::VertexBufferSizes { sizes: a, .. }, Ext::VertexBufferSizes { sizes: b, .. }) => {
            assert_list_parity(a, b, ctx)
        }
        _ => {}
    }
}

fn assert_cmd_result_parity(
    new: Result<Cmd<'_>, DecodeError>,
    old: Result<Cmd<'_>, DecodeError>,
    ctx: &str,
) {
    match (new, old) {
        (Ok(n), Ok(o)) => {
            assert_eq!(encode_record(&n), encode_record(&o), "{ctx}: re-encode");
            if !has_nan_cmd(&n) {
                assert_eq!(n, o, "{ctx}: PartialEq");
            }
            assert_cmd_lists_parity(&n, &o, ctx);
        }
        (Err(ne), Err(oe)) => assert_eq!(ne, oe, "{ctx}: DecodeError"),
        (n, o) => panic!("{ctx}: Ok/Err mismatch: new={n:?}, old={o:?}"),
    }
}

fn assert_any_result_parity(
    new: Result<Any<'_>, DecodeError>,
    old: Result<Any<'_>, DecodeError>,
    ctx: &str,
) {
    match (new, old) {
        (Ok(n), Ok(o)) => {
            assert_eq!(encode_record(&n), encode_record(&o), "{ctx}: re-encode");
            if !has_nan_any(&n) {
                assert_eq!(n, o, "{ctx}: PartialEq");
            }
            match (&n, &o) {
                (Any::Core(nc), Any::Core(oc)) => assert_cmd_lists_parity(nc, oc, ctx),
                (Any::Ext(ne), Any::Ext(oe)) => assert_ext_lists_parity(ne, oe, ctx),
                _ => panic!("{ctx}: Core/Ext variant mismatch"),
            }
        }
        (Err(ne), Err(oe)) => assert_eq!(ne, oe, "{ctx}: DecodeError"),
        (n, o) => panic!("{ctx}: Ok/Err mismatch: new={n:?}, old={o:?}"),
    }
}

fn assert_both_decoders_parity(opcode: u16, flags: u16, payload: &[u8], ctx: &str) {
    assert_cmd_result_parity(
        Cmd::decode(opcode, flags, payload),
        ref_cmd_decode(opcode, flags, payload),
        ctx,
    );
    assert_any_result_parity(
        Any::decode(opcode, flags, payload),
        ref_any_decode(opcode, flags, payload),
        ctx,
    );
}

// ============================================================================
// Full 99-opcode sample builder (all 29 Core + all 70 Ext)
// ============================================================================

static SO_DECLS: [SoDecl; 2] = [
    SoDecl {
        register: 0,
        lane: 0,
        count: 4,
        slot: 0,
    },
    SoDecl {
        register: 0xff,
        lane: 0,
        count: 2,
        slot: 0,
    },
];

static TILE_RUNS: [TileRun; 2] = [
    TileRun {
        level: 0,
        slice: 0,
        x: 0,
        y: 0,
        w: 4,
        heap_tile: 0,
    },
    TileRun {
        level: 1,
        slice: 0,
        x: 2,
        y: 1,
        w: 2,
        heap_tile: 4,
    },
];

static GAMMA_WORDS: [u32; gamma::WORDS as usize] = [0x0001_0002; gamma::WORDS as usize];
static HDR_META: [u32; vmmate_gpucmd::hdr::META_WORDS as usize] =
    [1000; vmmate_gpucmd::hdr::META_WORDS as usize];
static VB_SIZES: [u32; 3] = [256, u32::MAX, 4096];
static MAX_VB_SIZES: [u32; limits::VERTEX_BUFFERS as usize] =
    [1024; limits::VERTEX_BUFFERS as usize];

fn all_ext_full() -> Vec<Ext<'static>> {
    let mut v = all_ext();
    v.extend([
        // The 28 Ext opcodes outside common::all_ext()
        Ext::DispatchMesh {
            amplification: 1,
            x: 2,
            y: 3,
            z: 4,
            buffer: 0,
            offset: 0,
        },
        Ext::ReadbackMemory {
            resource: 3,
            subresource: 0,
            src_box: None,
            addr: BUFFER_MEMORY_ALIGN * 4,
            len: BUFFER_MEMORY_ALIGN * 2,
            row_pitch: 64,
            depth_pitch: 256,
        },
        Ext::SetGeometryShader { shader: 10 },
        Ext::CreateStreamOutput {
            id: 80,
            shader: 10,
            rasterize: true,
            strides: [16, 0, 0, 0],
            entries: List::Slice(&SO_DECLS),
        },
        Ext::SetStreamOutputTargets {
            buffers: [1, 0, 0, 0],
            offsets: [0, u32::MAX, 0, 0],
        },
        Ext::DrawAuto,
        Ext::ReadStreamOutputStatistics { offset: 64 },
        Ext::SetStreamOutputTargets12 {
            buffers: [1, 2, 0, 0],
            offsets: [0, 16, 0, 0],
            sizes: [256, 512, 0, 0],
            filled: [3, 0, 0, 0],
            filled_offsets: [8, 0, 0, 0],
        },
        Ext::StreamOutputQuery {
            buffer: 1,
            offset: 16,
        },
        Ext::ResolveStreamOutputQueries {
            src: 1,
            src_offset: 16,
            count: 4,
            dst: 2,
            dst_offset: 32,
            zero: false,
        },
        Ext::Discard { id: 3 },
        Ext::ResolveHint {
            src: 3,
            dst: 4,
            dst_subresource: 0,
        },
        Ext::DepthBounds { min: 0.1, max: 0.9 },
        Ext::VertexBufferSizes {
            start_slot: 1,
            sizes: List::Slice(&VB_SIZES),
        },
        Ext::VertexBufferSizes {
            start_slot: limits::VERTEX_BUFFERS,
            sizes: List::Slice(&[]),
        },
        Ext::VertexBufferSizes {
            start_slot: 0,
            sizes: List::Slice(&MAX_VB_SIZES),
        },
        Ext::UavCounter {
            view: 50,
            buffer: 2,
            offset: 4,
        },
        Ext::TilePool {
            id: 90,
            size: TileRun::TILE_BYTES * 2,
            heap: 32,
        },
        Ext::ReserveTexture {
            resource: 3,
            tile_w: 64,
            tile_h: 64,
            packed_mip: 4,
        },
        Ext::TileMappings {
            resource: 3,
            pool: 90,
            runs: List::Slice(&TILE_RUNS),
        },
        Ext::SetTessShaders { hs: 20, ds: 21 },
        Ext::Upscale {
            context: 1,
            color: 2,
            depth: 3,
            motion: 4,
            exposure: 5,
            reactive: 6,
            output: 7,
            params: UpscaleParams {
                kind: 1,
                render_width: 1280,
                render_height: 720,
                jitter: [0.25, -0.25],
                motion_scale: [1.0, -1.0],
                pre_exposure: 1.0,
                flags: 3,
            },
        },
        Ext::GammaRamp {
            hwnd: 0x100,
            ramp: List::Slice(&[]),
        },
        Ext::GammaRamp {
            hwnd: 0x101,
            ramp: List::Slice(&GAMMA_WORDS),
        },
        Ext::HdrOutput {
            hwnd: 0x100,
            space: 0,
            meta: List::Slice(&[]),
        },
        Ext::HdrOutput {
            hwnd: 0x101,
            space: 1,
            meta: List::Slice(&HDR_META),
        },
        Ext::ShareTexture {
            id: 3,
            key: 0xCAFE_BABE,
        },
        Ext::OpenSharedTexture {
            id: 91,
            key: 0xCAFE_BABE,
        },
        Ext::Timestamp {
            kind: timestamp::GPU,
            target: 2,
            offset: 16,
        },
        Ext::Occlusion(Occlusion::Begin {
            cell: 0,
            binary: false,
        }),
        Ext::QueueLane { lane: 0 },
        Ext::LaneSignal { lane: 0, point: 1 },
        Ext::LaneWait {
            lane: 1,
            on: 0,
            point: 1,
        },
        Ext::PersistPass { persist: false },
        Ext::PersistPass { persist: true },
        Ext::CbSlab { buffer: 0 },
        Ext::CbSlab { buffer: 7 },
    ]);
    v
}

/// One sample per distinct opcode (all 29 Core + all 70 Ext).
fn one_per_opcode_records() -> Vec<(u16, Vec<u8>)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for c in all_commands() {
        let op = c.opcode();
        if seen.insert(op) {
            out.push((op, encode_record(&c)[RECORD_HEADER..].to_vec()));
        }
    }
    for e in all_ext_full() {
        let op = e.opcode();
        if seen.insert(op) {
            out.push((op, encode_record(&e)[RECORD_HEADER..].to_vec()));
        }
    }
    out
}

fn check_item_parity<T>(sample: &T, name: &str)
where
    T: for<'a> Item<'a> + for<'a> RefItem<'a> + PartialEq + core::fmt::Debug,
{
    let mut wire = Vec::new();
    sample.encode(&mut wire);

    // Exact, truncated at every prefix, trailing +1 byte, and single-byte bitflips.
    for cut in 0..=wire.len() {
        let slice = &wire[..cut];
        let mut r_new = Reader::new(slice, 0x01);
        let mut r_old = RefReader::new(slice, 0x01);
        match (T::decode(&mut r_new), T::ref_decode(&mut r_old)) {
            (Ok(n), Ok(o)) => {
                assert_eq!(encode_item(&n), encode_item(&o), "{name} cut={cut} bytes");
                assert_eq!(r_new.remaining(), r_old.remaining(), "{name} cut={cut} rem");
            }
            (Err(ne), Err(oe)) => assert_eq!(ne, oe, "{name} cut={cut} err"),
            (n, o) => panic!("{name} cut={cut}: mismatch new={n:?} old={o:?}"),
        }
    }

    let mut longer = wire.clone();
    longer.push(0x5A);
    let mut r_new = Reader::new(&longer, 0x01);
    let mut r_old = RefReader::new(&longer, 0x01);
    assert_eq!(
        encode_item(&T::decode(&mut r_new).unwrap()),
        encode_item(&T::ref_decode(&mut r_old).unwrap()),
        "{name} trailing item bytes"
    );
    assert_eq!(r_new.remaining(), r_old.remaining(), "{name} trailing rem");

    // Mutate every byte to 0x00, 0x01, 0x02, 0xFF (catches bool/validation drift).
    for pos in 0..wire.len() {
        for &val in &[0x00u8, 0x01, 0x02, 0xFF] {
            let mut mutated = wire.clone();
            mutated[pos] = val;
            let mut r_new = Reader::new(&mutated, 0x02);
            let mut r_old = RefReader::new(&mutated, 0x02);
            match (T::decode(&mut r_new), T::ref_decode(&mut r_old)) {
                (Ok(n), Ok(o)) => {
                    assert_eq!(
                        encode_item(&n),
                        encode_item(&o),
                        "{name} mut[{pos}]={val:#x}"
                    );
                    assert_eq!(r_new.remaining(), r_old.remaining());
                }
                (Err(ne), Err(oe)) => assert_eq!(ne, oe, "{name} mut[{pos}]={val:#x} err"),
                (n, o) => panic!("{name} mut[{pos}]={val:#x}: new={n:?} old={o:?}"),
            }
        }
    }

    // List::decode vs ref_list_decode for counts 0..=3 + truncation + TooMany
    for count in [0u32, 1, 2, 3, 5] {
        let mut buf = Vec::new();
        buf.extend_from_slice(&count.to_le_bytes());
        for _ in 0..count.min(3) {
            buf.extend_from_slice(&wire);
        }
        for cut in [0, 2, 4, buf.len().saturating_sub(1), buf.len()] {
            let s = &buf[..cut.min(buf.len())];
            let mut r_new = Reader::new(s, 0x28);
            let mut r_old = RefReader::new(s, 0x28);
            // Direct List parity via encode_record/Cmd is also covered; here compare via RefReader
            // vs Reader using the exact same item decoder.
            let old_res = ref_list_decode::<T>(&mut r_old, 3, "items");
            // Emulate List::decode contract using FIXED_UNVALIDATED_LEN:
            let new_res: Result<List<'_, T>, DecodeError> = (|| {
                let c = r_new.u32()?;
                if c > 3 {
                    return Err(DecodeError::TooMany {
                        opcode: r_new.opcode(),
                        field: "items",
                        count: c,
                    });
                }
                if let Some(stride) = T::FIXED_UNVALIDATED_LEN {
                    let total = usize::try_from(c)
                        .ok()
                        .and_then(|n| n.checked_mul(stride))
                        .ok_or(DecodeError::Truncated {
                            opcode: r_new.opcode(),
                        })?;
                    let bytes = r_new.take(total)?;
                    return Ok(List::Wire {
                        bytes,
                        count: c,
                        opcode: r_new.opcode(),
                    });
                }
                let start = r_new.remaining();
                for _ in 0..c {
                    T::decode(&mut r_new)?;
                }
                let used = start.len() - r_new.remaining().len();
                Ok(List::Wire {
                    bytes: start.get(..used).unwrap_or_default(),
                    count: c,
                    opcode: r_new.opcode(),
                })
            })();
            match (new_res, old_res) {
                (Ok(nl), Ok(ol)) => {
                    assert_list_parity(nl, ol, &format!("{name} list c={count} cut={cut}"));
                    assert_eq!(r_new.remaining(), r_old.remaining());
                }
                (Err(ne), Err(oe)) => assert_eq!(ne, oe, "{name} list c={count} cut={cut}"),
                (n, o) => panic!("{name} list c={count} cut={cut}: new={n:?} old={o:?}"),
            }
        }
    }
}

// ============================================================================
// Corpus 1: All 99 opcodes (29 Core + all 70 Ext) + edge values + all 22 wire_struct!s
// ============================================================================

#[test]
fn corpus1_all_90_opcodes_edges_and_all_22_wire_structs() {
    let core_cmds = all_commands();
    let ext_cmds = all_ext_full();

    let mut seen_core = BTreeSet::new();
    for (i, c) in core_cmds.iter().enumerate() {
        let rec = encode_record(c);
        let payload = &rec[RECORD_HEADER..];
        let opcode = c.opcode();
        seen_core.insert(opcode);
        assert_both_decoders_parity(opcode, 0, payload, &format!("core[{i}] op={opcode:#x}"));
        assert_cmd_result_parity(
            decode_record(&rec),
            ref_decode_record(&rec),
            &format!("decode_record core[{i}]"),
        );
        assert_any_result_parity(
            decode_any_record(&rec),
            ref_decode_any_record(&rec),
            &format!("decode_any_record core[{i}]"),
        );
    }
    assert_eq!(seen_core.len(), 29, "expected all 29 Core opcodes");

    let mut seen_ext = BTreeSet::new();
    for (i, e) in ext_cmds.iter().enumerate() {
        let rec = encode_record(e);
        let payload = &rec[RECORD_HEADER..];
        let opcode = e.opcode();
        seen_ext.insert(opcode);
        assert_both_decoders_parity(opcode, 0, payload, &format!("ext[{i}] op={opcode:#x}"));
        assert_any_result_parity(
            decode_any_record(&rec),
            ref_decode_any_record(&rec),
            &format!("decode_any_record ext[{i}]"),
        );
    }

    // Dynamically verify every Ext::is_ext opcode in 0..=u16::MAX is covered and disjoint from Core.
    let all_known_ext: BTreeSet<u16> = (0..=u16::MAX).filter(|&o| Ext::is_ext(o)).collect();
    assert_eq!(
        seen_ext, all_known_ext,
        "Ext corpus must cover every Ext::is_ext opcode"
    );
    assert!(
        seen_core.is_disjoint(&seen_ext),
        "Core and Ext opcodes must be disjoint"
    );

    // Edge cases: empty & max-length Lists, start_slot + count == max, NaN / -0.0 / inf floats.
    let max_colors = [COLORS[0]; limits::RENDER_TARGETS as usize];
    let max_vbs = [VBS[0]; limits::VERTEX_BUFFERS as usize];
    let max_srvs = [42u32; limits::SHADER_RESOURCES as usize];
    let max_smps = [7u32; limits::SAMPLERS as usize];
    let max_vps = [VIEWPORTS[0]; limits::VIEWPORTS as usize];
    let max_rects = [RECTS[0]; limits::VIEWPORTS as usize];
    let max_elems = [ELEMENTS[0]; limits::INPUT_ELEMENTS as usize];
    let nan_vp = [Viewport {
        x: f32::NAN,
        y: -0.0,
        width: f32::INFINITY,
        height: f32::NEG_INFINITY,
        min_depth: f32::from_bits(0x7fc0_1234),
        max_depth: f32::from_bits(0xffc0_5678),
    }];
    let nan_color = [ColorAttachment {
        rtv: 1,
        load: LoadAction::Clear,
        clear: [f32::from_bits(0x7fc0_0001), -0.0, f32::INFINITY, 1.0],
    }];

    let edge_cmds: Vec<Cmd<'_>> = vec![
        Cmd::CreateInputLayout {
            id: 1,
            elements: List::Slice(&[]),
            signature: Data::None,
        },
        Cmd::CreateInputLayout {
            id: 2,
            elements: List::Slice(&max_elems),
            signature: Data::Inline(&BLOB),
        },
        Cmd::BeginPass {
            colors: List::Slice(&max_colors),
            depth: DepthAttachment {
                dsv: 1,
                depth_load: 2,
                clear_depth: f32::from_bits(0x7fc0_0002),
                stencil_load: 1,
                clear_stencil: 0xFF,
            },
        },
        Cmd::BeginPass {
            colors: List::Slice(&nan_color),
            depth: DepthAttachment::default(),
        },
        Cmd::SetVertexBuffers {
            start_slot: limits::VERTEX_BUFFERS,
            buffers: List::Slice(&[]),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&max_vbs),
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Compute,
            start_slot: 0,
            views: List::Slice(&max_srvs),
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Vertex,
            start_slot: limits::SHADER_RESOURCES,
            views: List::Slice(&[]),
        },
        Cmd::SetSamplers {
            stage: ShaderStage::Domain,
            start_slot: 0,
            samplers: List::Slice(&max_smps),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&[]),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&max_vps),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&nan_vp),
        },
        Cmd::SetScissors {
            rects: List::Slice(&[]),
        },
        Cmd::SetScissors {
            rects: List::Slice(&max_rects),
        },
        Cmd::SetDynamic {
            state: DynamicState {
                blend_factor: [f32::from_bits(0x7fc0_abcd), -0.0, f32::NEG_INFINITY, 1.0],
                stencil_ref: 0xDEAD_BEEF,
            },
        },
        Cmd::ClearRenderTargetView {
            rtv: 9,
            color: [f32::from_bits(0x7fc0_0003), -0.0, 0.5, f32::INFINITY],
        },
        Cmd::ClearDepthStencilView {
            dsv: 9,
            flags: 3,
            depth: f32::from_bits(0x7fc0_0004),
            stencil: 0xAA,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Hull,
            slot: limits::CONSTANT_BUFFERS - 1,
            bytes: &[],
        },
    ];
    for (i, c) in edge_cmds.iter().enumerate() {
        let rec = encode_record(c);
        assert_both_decoders_parity(
            c.opcode(),
            0,
            &rec[RECORD_HEADER..],
            &format!("edge[{i}] op={:#x}", c.opcode()),
        );
    }

    // Direct Item::decode parity on all 22 wire_struct! types + u32 + ColorAttachment.
    check_item_parity(&0x1234_5678u32, "u32");
    check_item_parity(
        &BufferDesc {
            size: 1024,
            bind_flags: 1,
            usage: 2,
            cpu_access: 3,
            misc_flags: 4,
            structure_stride: 16,
        },
        "BufferDesc",
    );
    check_item_parity(
        &Texture2DDesc {
            width: 1920,
            height: 1080,
            mip_levels: 5,
            array_size: 2,
            format: 87,
            sample_count: 4,
            sample_quality: 0,
            usage: 0,
            bind_flags: 0x28,
            cpu_access: 0,
            misc_flags: 1,
        },
        "Texture2DDesc",
    );
    check_item_parity(
        &Texture1DDesc {
            width: 256,
            mip_levels: 3,
            array_size: 4,
            format: 28,
            usage: 0,
            bind_flags: 8,
            cpu_access: 0,
            misc_flags: 0,
        },
        "Texture1DDesc",
    );
    check_item_parity(
        &Texture3DDesc {
            width: 32,
            height: 32,
            depth: 16,
            mip_levels: 4,
            format: 61,
            usage: 0,
            bind_flags: 8,
            cpu_access: 0,
            misc_flags: 0,
        },
        "Texture3DDesc",
    );
    check_item_parity(
        &ViewDesc {
            resource: 3,
            format: 87,
            dimension: 4,
            mip: 1,
            mip_levels: 4,
            first_slice: 0,
            slices: 2,
        },
        "ViewDesc",
    );
    let rt = RtBlend {
        enable: true,
        src: 5,
        dst: 6,
        op: 1,
        src_alpha: 2,
        dst_alpha: 1,
        op_alpha: 1,
        write_mask: 0x1F,
    };
    check_item_parity(&rt, "RtBlend");
    let sf = StencilFace {
        fail: 1,
        depth_fail: 2,
        pass: 3,
        func: 4,
    };
    check_item_parity(&sf, "StencilFace");
    check_item_parity(
        &UavDesc {
            resource: 2,
            format: 42,
            dimension: 1,
            mip: 0,
            first: 4,
            count: 60,
            flags: 1,
        },
        "UavDesc",
    );
    check_item_parity(
        &BlendDesc {
            alpha_to_coverage: true,
            independent_blend: false,
            targets: [rt; 8],
        },
        "BlendDesc",
    );
    check_item_parity(
        &RasterizerDesc {
            fill: 3,
            cull: 2,
            front_ccw: true,
            depth_bias: -7,
            depth_bias_clamp: 0.25,
            slope_scaled_depth_bias: -1.5,
            depth_clip: true,
            scissor: false,
            multisample: true,
            antialiased_line: false,
        },
        "RasterizerDesc",
    );
    check_item_parity(
        &DepthStencilDesc {
            depth_enable: true,
            depth_write: false,
            depth_func: 4,
            stencil_enable: true,
            stencil_read_mask: 0xFF,
            stencil_write_mask: 0x0F,
            front: sf,
            back: sf,
        },
        "DepthStencilDesc",
    );
    check_item_parity(
        &SamplerDesc {
            filter: 0x15,
            address: [1, 2, 3],
            mip_lod_bias: -0.5,
            max_anisotropy: 16,
            comparison: 4,
            border: [0.0, 0.25, 0.5, 1.0],
            min_lod: 0.0,
            max_lod: 100.0,
        },
        "SamplerDesc",
    );
    check_item_parity(
        &Box3 {
            left: 1,
            top: 2,
            front: 3,
            right: 4,
            bottom: 5,
            back: 6,
        },
        "Box3",
    );
    check_item_parity(&SO_DECLS[0], "SoDecl");
    check_item_parity(&VBS[0], "VertexBuffer");
    check_item_parity(&VIEWPORTS[0], "Viewport");
    check_item_parity(&RECTS[1], "Rect");
    check_item_parity(
        &PipelineState {
            vs: 1,
            ps: 2,
            input_layout: 3,
            blend: 4,
            rasterizer: 5,
            depth_stencil: 6,
            topology: 4,
            sample_mask: u32::MAX,
            rt_formats: [87, 28, 0, 0, 0, 0, 0, 0],
            depth_format: 45,
            sample_count: 1,
        },
        "PipelineState",
    );
    check_item_parity(
        &UpscaleParams {
            kind: 1,
            render_width: 1280,
            render_height: 720,
            jitter: [0.1, -0.2],
            motion_scale: [1.0, 1.0],
            pre_exposure: 2.0,
            flags: 7,
        },
        "UpscaleParams",
    );
    check_item_parity(
        &DynamicState {
            blend_factor: [1.0, 0.5, 0.25, 0.0],
            stencil_ref: 9,
        },
        "DynamicState",
    );
    check_item_parity(
        &DepthAttachment {
            dsv: 8,
            depth_load: 1,
            clear_depth: 1.0,
            stencil_load: 2,
            clear_stencil: 0x80,
        },
        "DepthAttachment",
    );
    check_item_parity(&TILE_RUNS[0], "TileRun");
    check_item_parity(&COLORS[0], "ColorAttachment");
}

// ============================================================================
// Corpus 2: Exhaustive boundary cuts, corruptions & multi-fault precedence
// ============================================================================

#[test]
fn corpus2_exhaustive_boundaries_and_multifault_precedence() {
    let base = one_per_opcode_records();
    assert_eq!(base.len(), 99, "expected 29 Core + 70 Ext base records");

    for (opcode, payload) in &base {
        // Non-zero flags must always produce identical BadFlags before any payload/opcode check.
        for &flags in &[1u16, 0x8000, 0xFFFF] {
            assert_both_decoders_parity(
                *opcode,
                flags,
                payload,
                &format!("badflags op={opcode:#x} flags={flags:#x}"),
            );
            assert_both_decoders_parity(
                *opcode,
                flags,
                &[],
                &format!("badflags-empty op={opcode:#x} flags={flags:#x}"),
            );
        }

        // Prefix cuts 0..=payload.len() and trailing +1/+2 bytes.
        for cut in 0..=payload.len() {
            assert_both_decoders_parity(
                *opcode,
                0,
                &payload[..cut],
                &format!("prefix op={opcode:#x} cut={cut}"),
            );
        }
        for extra in [1usize, 2] {
            let mut p = payload.clone();
            p.resize(payload.len() + extra, 0xAB);
            assert_both_decoders_parity(
                *opcode,
                0,
                &p,
                &format!("trailing op={opcode:#x} +{extra}"),
            );
        }

        // Single-byte corruptions at every offset.
        for pos in 0..payload.len() {
            for &val in &[0x00u8, 0x01, 0x02, 0xFF] {
                let mut p = payload.clone();
                p[pos] = val;
                assert_both_decoders_parity(
                    *opcode,
                    0,
                    &p,
                    &format!("corrupt op={opcode:#x} [{pos}]={val:#x}"),
                );
            }
        }
    }

    // BadFlags on unknown opcodes too.
    for &op_unknown in &[0u16, 0x00FF, 0x7777, 0xFFFF] {
        for &flags in &[0u16, 1, 0xFFFF] {
            assert_both_decoders_parity(
                op_unknown,
                flags,
                &[1, 2, 3, 4],
                &format!("unknown op={op_unknown:#x} flags={flags:#x}"),
            );
        }
    }

    // Explicit multi-fault precedence matrix:
    // 1. SetConstantBuffer: len 0..=24 x stage x slot
    let stages = [0u32, 5, 6, 7, 8, 99, u32::MAX];
    let slots = [0u32, 13, 14, u32::MAX];
    for &stage in &stages {
        for &slot in &slots {
            let mut full = Vec::with_capacity(24);
            full.extend_from_slice(&stage.to_le_bytes());
            full.extend_from_slice(&slot.to_le_bytes());
            full.extend_from_slice(&1u32.to_le_bytes());
            full.extend_from_slice(&0u32.to_le_bytes());
            full.extend_from_slice(&64u32.to_le_bytes());
            full.extend_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
            for len in 0..=24 {
                assert_both_decoders_parity(
                    op::SET_CONSTANT_BUFFER,
                    0,
                    &full[..len],
                    &format!("scb stage={stage} slot={slot} len={len}"),
                );
            }
        }
    }

    // 2. BeginPass: truncated with bad LoadAction=3, and bad depth_load + trailing bytes.
    let mut bp_bad_load = Vec::new();
    bp_bad_load.extend_from_slice(&2u32.to_le_bytes()); // count = 2
    bp_bad_load.extend_from_slice(&1u32.to_le_bytes()); // rtv
    bp_bad_load.extend_from_slice(&3u32.to_le_bytes()); // bad LoadAction (truncated right after)
    assert_both_decoders_parity(op::BEGIN_PASS, 0, &bp_bad_load, "bp bad load + trunc");

    let mut bp_bad_depth_trailing = Vec::new();
    bp_bad_depth_trailing.extend_from_slice(&0u32.to_le_bytes()); // 0 colors
    bp_bad_depth_trailing.extend_from_slice(&1u32.to_le_bytes()); // dsv
    bp_bad_depth_trailing.extend_from_slice(&9u32.to_le_bytes()); // bad depth_load
    bp_bad_depth_trailing.extend_from_slice(&1.0f32.to_le_bytes()); // clear_depth
    bp_bad_depth_trailing.extend_from_slice(&0u32.to_le_bytes()); // stencil_load
    bp_bad_depth_trailing.push(0); // clear_stencil
    bp_bad_depth_trailing.push(0x99); // trailing byte
    assert_both_decoders_parity(
        op::BEGIN_PASS,
        0,
        &bp_bad_depth_trailing,
        "bp bad depth_load + trailing",
    );

    // 3. Validated state creates: truncated with bool=2 at every bool field offset.
    for cmd in [
        all_commands()
            .into_iter()
            .find(|c| c.opcode() == op::CREATE_BLEND_STATE)
            .unwrap(),
        all_commands()
            .into_iter()
            .find(|c| c.opcode() == op::CREATE_RASTERIZER_STATE)
            .unwrap(),
        all_commands()
            .into_iter()
            .find(|c| c.opcode() == op::CREATE_DEPTH_STENCIL_STATE)
            .unwrap(),
    ] {
        let payload = encode_record(&cmd)[RECORD_HEADER..].to_vec();
        for pos in 4..payload.len() {
            let mut p = payload.clone();
            p[pos] = 2;
            for cut in [pos + 1, (pos + 4).min(p.len()), p.len()] {
                assert_both_decoders_parity(
                    cmd.opcode(),
                    0,
                    &p[..cut],
                    &format!("state-bool op={:#x} pos={pos} cut={cut}", cmd.opcode()),
                );
            }
        }
    }

    // 4. SetShaderResources / SetSamplers / SetVertexBuffers multi-fault combos.
    for (opcode, max) in [
        (op::SET_SHADER_RESOURCES, limits::SHADER_RESOURCES),
        (op::SET_SAMPLERS, limits::SAMPLERS),
    ] {
        // bad stage + count > max + truncated
        for stage in [0u32, 6, 99] {
            for start_slot in [0u32, max, u32::MAX] {
                for count in [0u32, 2, max + 1] {
                    let mut p = Vec::new();
                    p.extend_from_slice(&stage.to_le_bytes());
                    p.extend_from_slice(&start_slot.to_le_bytes());
                    p.extend_from_slice(&count.to_le_bytes());
                    p.extend_from_slice(&1u32.to_le_bytes()); // only 1 item present
                    p.extend_from_slice(&2u32.to_le_bytes());
                    p.push(0xCC); // possible trailing
                    for len in [4, 8, 12, 16, 20, p.len()] {
                        assert_both_decoders_parity(
                            opcode,
                            0,
                            &p[..len.min(p.len())],
                            &format!(
                                "bind op={opcode:#x} s={stage} st={start_slot} c={count} l={len}"
                            ),
                        );
                    }
                }
            }
        }
    }

    // SetVertexBuffers: start_slot + count > max + truncation vs trailing.
    for start_slot in [0u32, limits::VERTEX_BUFFERS, u32::MAX] {
        for count in [1u32, limits::VERTEX_BUFFERS + 1] {
            let mut p = Vec::new();
            p.extend_from_slice(&start_slot.to_le_bytes());
            p.extend_from_slice(&count.to_le_bytes());
            p.extend_from_slice(&[0u8; 12]);
            p.push(0xEE);
            for len in [4, 8, 12, 20, p.len()] {
                assert_both_decoders_parity(
                    op::SET_VERTEX_BUFFERS,
                    0,
                    &p[..len.min(p.len())],
                    &format!("vb st={start_slot} c={count} l={len}"),
                );
            }
        }
    }

    // 5. SetConstantBytes: bad stage + bad slot + n > 4096 + truncation + trailing.
    for stage in [0u32, 7, 99] {
        for slot in [0u32, limits::CONSTANT_BUFFERS] {
            for n in [0u32, 4, limits::INLINE_CONSTANTS + 1] {
                let mut p = Vec::new();
                p.extend_from_slice(&stage.to_le_bytes());
                p.extend_from_slice(&slot.to_le_bytes());
                p.extend_from_slice(&n.to_le_bytes());
                p.extend_from_slice(&[1, 2, 3, 4, 5]);
                for len in [4, 8, 12, 14, 16, p.len()] {
                    assert_both_decoders_parity(
                        op::SET_CONSTANT_BYTES,
                        0,
                        &p[..len.min(p.len())],
                        &format!("cbuf-bytes s={stage} sl={slot} n={n} l={len}"),
                    );
                }
            }
        }
    }
}

// ============================================================================
// Corpus 3: Randomized ring stream (`trusted = false` AND `trusted = true`)
// ============================================================================

struct RawCmd<'a> {
    opcode: u16,
    payload: &'a [u8],
}

impl Command for RawCmd<'_> {
    fn opcode(&self) -> u16 {
        self.opcode
    }
    fn encode_payload<S: Sink>(&self, s: &mut S) {
        s.put(self.payload);
    }
}

fn run_ring_corpus(trusted: bool, seed: u64) {
    const CAP: usize = 1 << 14; // 16 KiB: forces hundreds of wraps across 20,000 records
    const TOTAL: usize = 20_000;

    let all_records = one_per_opcode_records();
    // Hot draw-loop Core records like a game's (70% weight).
    let hot_ops = [
        op::SET_STATE,
        op::SET_DYNAMIC,
        op::SET_CONSTANT_BUFFER,
        op::SET_SHADER_RESOURCES,
        op::SET_SAMPLERS,
        op::SET_VERTEX_BUFFERS,
        op::SET_INDEX_BUFFER,
        op::DRAW_INDEXED,
        op::DRAW,
        op::SET_VIEWPORTS,
        op::SET_SCISSORS,
        op::BEGIN_PASS,
        op::END_PASS,
    ];
    let hot_records: Vec<&(u16, Vec<u8>)> = all_records
        .iter()
        .filter(|(o, _)| hot_ops.contains(o))
        .collect();

    let mut ring = OwnedRing::new(CAP).unwrap();
    let (base, len) = (ring.as_mut_ptr(), ring.len());
    // SAFETY: `ring` outlives both `p` and `c`; single producer and single consumer on this thread.
    let (mut p, mut c) = unsafe {
        (
            Producer::attach(base, len).unwrap(),
            Consumer::attach(base, len).unwrap(),
        )
    };
    c.set_trusted(trusted);
    assert_eq!(c.trusted(), trusted);

    let mut rng = Rng(seed);
    let mut queued: Vec<(u16, u16, Vec<u8>)> = Vec::new();
    let mut processed = 0usize;
    let mut write_pos = 0usize;

    let drain_and_verify =
        |c: &mut Consumer, queued: &mut Vec<(u16, u16, Vec<u8>)>, trusted: bool| {
            for (idx, (opcode, flags, payload)) in queued.drain(..).enumerate() {
                let got = c.next_any().expect("ring must yield queued record");
                let new_res = match got {
                    Ok(any) => Ok(any),
                    Err(RingReadError::Decode(e)) => Err(e),
                    Err(RingReadError::Ring(r)) => {
                        panic!("unexpected RingError {r:?} at idx={idx} trusted={trusted}")
                    }
                };
                let old_res = ref_any_decode(opcode, flags, &payload);
                assert_any_result_parity(
                    new_res,
                    old_res,
                    &format!("ring trusted={trusted} idx={idx} op={opcode:#x} flags={flags:#x}"),
                );
            }
            assert!(c.next_any().is_none(), "ring should be empty after batch");
        };

    while processed < TOTAL {
        let batch = (rng.below(64) as usize + 1).min(TOTAL - processed);
        for _ in 0..batch {
            let roll = rng.below(100);
            let (opcode, flags, payload): (u16, u16, Vec<u8>) = if roll < 70 {
                let (op, pl) = hot_records[rng.below(hot_records.len() as u64) as usize];
                (*op, 0, pl.clone())
            } else if roll < 95 {
                let (op, pl) = &all_records[rng.below(all_records.len() as u64) as usize];
                (*op, 0, pl.clone())
            } else {
                // 5% malformed records: BadFlags, Truncated, TrailingBytes, UnknownOpcode, BadValue, TooMany
                match rng.below(6) {
                    0 => {
                        let (op, pl) = &all_records[rng.below(all_records.len() as u64) as usize];
                        (*op, 1, pl.clone())
                    }
                    1 => {
                        let (op, pl) = &all_records[rng.below(all_records.len() as u64) as usize];
                        let cut = if pl.is_empty() {
                            0
                        } else {
                            rng.below(pl.len() as u64) as usize
                        };
                        (*op, 0, pl[..cut].to_vec())
                    }
                    2 => {
                        let (op, pl) = &all_records[rng.below(all_records.len() as u64) as usize];
                        let mut p2 = pl.clone();
                        p2.push(0xFF);
                        (*op, 0, p2)
                    }
                    3 => (0x7000 + rng.below(0x100) as u16, 0, vec![1, 2, 3, 4]),
                    4 => {
                        // BadValue: SetConstantBuffer with invalid stage or slot
                        let mut p2 = vec![0u8; 20];
                        p2[0] = 99;
                        (op::SET_CONSTANT_BUFFER, 0, p2)
                    }
                    _ => {
                        // TooMany: SetViewports with count = 999
                        let mut p2 = Vec::new();
                        p2.extend_from_slice(&999u32.to_le_bytes());
                        (op::SET_VIEWPORTS, 0, p2)
                    }
                }
            };

            let rec_len = RECORD_HEADER + payload.len();
            let stride = rec_len.div_ceil(8) * 8;
            let raw = RawCmd {
                opcode,
                payload: &payload,
            };
            if p.try_push(&raw).is_err() {
                p.commit();
                drain_and_verify(&mut c, &mut queued, trusted);
                p.try_push(&raw).expect("push must fit after drain");
            }
            if flags != 0 {
                // Patch the 2 flag bytes inside the 8-aligned record header before commit.
                let hdr_off = HEADER_SIZE + (write_pos & (CAP - 1));
                let flag_bytes = flags.to_le_bytes();
                // SAFETY: `hdr_off + 6..hdr_off + 8` is inside the ring's data area (8-aligned
                // header never wraps) and belongs exclusively to this uncommitted producer record.
                unsafe {
                    *base.add(hdr_off + 6) = flag_bytes[0];
                    *base.add(hdr_off + 7) = flag_bytes[1];
                }
            }
            write_pos = write_pos.wrapping_add(stride);
            queued.push((opcode, flags, payload));
            processed += 1;
        }
        p.commit();
        drain_and_verify(&mut c, &mut queued, trusted);
    }
}

#[test]
fn corpus3_randomized_ring_stream_copy_out_and_trusted() {
    run_ring_corpus(false, 0x1023_0001_CAFE_0001);
    run_ring_corpus(true, 0x1023_0001_CAFE_0002);
}

// ============================================================================
// Corpus 4: Deterministic differential fuzz (100,000 iterations x 2 = 200,000 pairs)
// ============================================================================

#[test]
fn corpus4_deterministic_differential_fuzz() {
    const ITERS: usize = 100_000;
    let base = one_per_opcode_records();
    let mut rng = Rng(0x1023_D1FF_F022_2026);
    let mut scratch = [0u8; 96];

    for iter in 0..ITERS {
        // (a) Mutated/truncated/extended record from the 90-opcode corpus with random flags.
        let (base_op, base_pl) = &base[rng.below(base.len() as u64) as usize];
        let mut p = base_pl.clone();
        match rng.below(5) {
            0 => {
                // truncate
                let cut = rng.below((p.len() + 1) as u64) as usize;
                p.truncate(cut);
            }
            1 => {
                // extend
                let extra = rng.below(8) as usize + 1;
                for _ in 0..extra {
                    p.push(rng.next() as u8);
                }
            }
            2 if !p.is_empty() => {
                // flip 1..=3 bytes
                let flips = rng.below(3) as usize + 1;
                for _ in 0..flips {
                    let idx = rng.below(p.len() as u64) as usize;
                    p[idx] ^= (rng.next() as u8).max(1);
                }
            }
            3 if p.len() >= 4 => {
                // overwrite a u32 word with an edge value
                let off = rng.below((p.len() - 3) as u64) as usize;
                let edge =
                    [0u32, 1, 2, 6, 7, 8, 14, 16, 32, 128, 4096, u32::MAX][rng.below(12) as usize];
                p[off..off + 4].copy_from_slice(&edge.to_le_bytes());
            }
            _ => {}
        }
        let flags = match rng.below(8) {
            0 => 1,
            1 => rng.next() as u16,
            _ => 0,
        };
        assert_both_decoders_parity(
            *base_op,
            flags,
            &p,
            &format!("fuzz-mut iter={iter} op={base_op:#x}"),
        );

        // (b) Purely random (opcode, flags, payload).
        let opcode = if rng.below(5) == 0 {
            rng.next() as u16
        } else {
            rng.below(0x70) as u16
        };
        let rflags = match rng.below(5) {
            0 => 1,
            1 => rng.next() as u16,
            _ => 0,
        };
        let rlen = rng.below(scratch.len() as u64 + 1) as usize;
        rng.fill(&mut scratch[..rlen]);
        assert_both_decoders_parity(
            opcode,
            rflags,
            &scratch[..rlen],
            &format!("fuzz-rand iter={iter} op={opcode:#x}"),
        );
    }
}

/// Explicit decode-parity, edge-value, flags, truncation, trailing-byte and trusted/untrusted
/// ring-wrap coverage for protocol 1.40 `Ext::PersistPass` (`op::PERSIST_PASS`).
#[test]
fn persist_pass_decode_parity_and_edges() {
    for &(flags, payload, label) in &[
        (0u16, &[][..], "truncated-0"),
        (0, &[0u8][..], "persist-false"),
        (0, &[1u8][..], "persist-true"),
        (0, &[2u8][..], "bad-value-2"),
        (0, &[0xffu8][..], "bad-value-ff"),
        (0, &[0u8, 0u8][..], "trailing-bytes-false"),
        (0, &[1u8, 0u8][..], "trailing-bytes-true"),
        (0, &[2u8, 0u8][..], "bad-value-before-trailing"),
        (1, &[0u8][..], "bad-flags-1"),
        (0xffff, &[1u8][..], "bad-flags-ffff"),
    ] {
        assert_both_decoders_parity(op::PERSIST_PASS, flags, payload, label);
    }
    assert_eq!(
        Ext::decode(op::PERSIST_PASS, 0, &[]),
        Err(DecodeError::Truncated {
            opcode: op::PERSIST_PASS,
        })
    );
    assert_eq!(
        Ext::decode(op::PERSIST_PASS, 0, &[0]),
        Ok(Ext::PersistPass { persist: false })
    );
    assert_eq!(
        Ext::decode(op::PERSIST_PASS, 0, &[1]),
        Ok(Ext::PersistPass { persist: true })
    );
    assert_eq!(
        Ext::decode(op::PERSIST_PASS, 0, &[2]),
        Err(DecodeError::BadValue {
            opcode: op::PERSIST_PASS,
            field: "persist",
        })
    );
    assert_eq!(
        Ext::decode(op::PERSIST_PASS, 0, &[1, 0]),
        Err(DecodeError::TrailingBytes {
            opcode: op::PERSIST_PASS,
        })
    );
    assert_eq!(
        Ext::decode(op::PERSIST_PASS, 1, &[1]),
        Err(DecodeError::BadFlags {
            opcode: op::PERSIST_PASS,
            flags: 1,
        })
    );
    // Trusted and untrusted ring wraparound with PersistPass records.
    for trusted in [false, true] {
        let mut ring = OwnedRing::new(4096).unwrap();
        // SAFETY: `ring` stays alive and unmoved for the lifetime of `p` and `c`.
        let mut p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above; single-threaded test drives SPSC ends sequentially.
        let mut c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        c.set_trusted(trusted);
        // Push enough PersistPass records to wrap the 4096-byte ring multiple times.
        for i in 0..600u32 {
            let cmd = Ext::PersistPass {
                persist: i % 2 == 1,
            };
            while p.try_push(&cmd).is_err() {
                p.commit();
                while c.next_any().is_some() {}
                c.release();
            }
        }
        p.commit();
        let mut count = 0u32;
        while let Some(res) = c.next_any() {
            let got = res.expect("valid PersistPass");
            assert!(matches!(got, Any::Ext(Ext::PersistPass { .. })));
            count += 1;
        }
        assert!(count > 0);
    }
}

/// Explicit decode-parity, truncation, trailing-byte, flags and trusted/untrusted ring-wrap
/// coverage for protocol 1.41 `Ext::CbSlab` (`op::CB_SLAB`).
#[test]
fn cb_slab_decode_parity_and_edges() {
    for &(flags, payload, label) in &[
        (0u16, &[][..], "truncated-0"),
        (0, &[1u8][..], "truncated-1"),
        (0, &[1u8, 2][..], "truncated-2"),
        (0, &[1u8, 2, 3][..], "truncated-3"),
        (0, &0u32.to_le_bytes()[..], "buffer-0"),
        (0, &42u32.to_le_bytes()[..], "buffer-42"),
        (0, &u32::MAX.to_le_bytes()[..], "buffer-max"),
        (0, &[42u8, 0, 0, 0, 0][..], "trailing-bytes"),
        (1, &42u32.to_le_bytes()[..], "bad-flags-1"),
        (0xffff, &42u32.to_le_bytes()[..], "bad-flags-ffff"),
    ] {
        assert_both_decoders_parity(op::CB_SLAB, flags, payload, label);
    }
    for short in [&[][..], &[1][..], &[1, 2][..], &[1, 2, 3][..]] {
        assert_eq!(
            Ext::decode(op::CB_SLAB, 0, short),
            Err(DecodeError::Truncated {
                opcode: op::CB_SLAB,
            })
        );
    }
    assert_eq!(
        Ext::decode(op::CB_SLAB, 0, &42u32.to_le_bytes()),
        Ok(Ext::CbSlab { buffer: 42 })
    );
    assert_eq!(
        Ext::decode(op::CB_SLAB, 0, &[42, 0, 0, 0, 0]),
        Err(DecodeError::TrailingBytes {
            opcode: op::CB_SLAB,
        })
    );
    assert_eq!(
        Ext::decode(op::CB_SLAB, 1, &42u32.to_le_bytes()),
        Err(DecodeError::BadFlags {
            opcode: op::CB_SLAB,
            flags: 1,
        })
    );
    for trusted in [false, true] {
        let mut ring = OwnedRing::new(4096).unwrap();
        // SAFETY: `ring` stays alive and unmoved for the lifetime of `p` and `c`.
        let mut p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above; single-threaded test drives SPSC ends sequentially.
        let mut c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        c.set_trusted(trusted);
        for i in 0..600u32 {
            let cmd = Ext::CbSlab { buffer: i + 1 };
            while p.try_push(&cmd).is_err() {
                p.commit();
                while c.next_any().is_some() {}
                c.release();
            }
        }
        p.commit();
        let mut count = 0u32;
        while let Some(res) = c.next_any() {
            let got = res.expect("valid CbSlab");
            assert!(matches!(got, Any::Ext(Ext::CbSlab { .. })));
            count += 1;
        }
        assert!(count > 0);
    }
}
