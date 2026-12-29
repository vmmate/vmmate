//! Pixel-test rig shared by the translator and fixed-function tests: one draw call with
//! the given DXBC shaders, vertices, constant buffers and textures, executed by VMMate's
//! Metal executor (vmmate-gpu) through an in-process ring, read back as RGBA8.
#![allow(
    dead_code,
    reason = "shared by several test binaries (or included by #[path]); each uses only part of it"
)]

use std::sync::{Arc, Mutex};
use vmmate_gpu::{ExecError, Executor};
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Command, Consumer, Data, List, OwnedRing, Producer};

pub const DXGI_R32G32_FLOAT: u32 = 16;
pub const DXGI_R32G32B32_FLOAT: u32 = 6;
pub const DXGI_R32G32B32A32_FLOAT: u32 = 2;
pub const DXGI_R8G8B8A8_UNORM: u32 = 28;
pub const DXGI_B8G8R8A8_UNORM: u32 = 87;

/// One vertex input element: semantic, index, DXGI format, byte offset (slot 0).
#[derive(Clone, Copy, Debug)]
pub struct Elem(pub &'static str, pub u32, pub u32, pub u32);

/// A texture bound to pixel-stage slot `slot` (2D, one mip): BGRA8 or RGBA8 pixels.
pub struct Tex {
    pub slot: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    /// D3D11 filter (0 point, 0x15 linear) and address mode (1 wrap, 3 clamp).
    pub filter: u32,
    pub address: u32,
}

/// One draw: everything optional has a neutral default.
pub struct Draw {
    pub vs: Vec<u8>,
    pub ps: Vec<u8>,
    pub elems: Vec<Elem>,
    pub stride: u32,
    pub vertices: Vec<u8>,
    /// D3D11 topology (4 triangle list, 5 strip, 1 points, 2 lines).
    pub topology: u32,
    pub vertex_count: u32,
    /// (slot, bytes) per stage.
    pub vs_cbs: Vec<(u32, Vec<u8>)>,
    pub ps_cbs: Vec<(u32, Vec<u8>)>,
    pub textures: Vec<Tex>,
    pub size: u32,
    pub clear: [f32; 4],
    /// Blend state (None = opaque).
    pub blend: Option<BlendDesc>,
}

impl Draw {
    pub fn new(vs: Vec<u8>, ps: Vec<u8>) -> Draw {
        Draw {
            vs,
            ps,
            elems: Vec::new(),
            stride: 0,
            vertices: Vec::new(),
            topology: 4,
            vertex_count: 0,
            vs_cbs: Vec::new(),
            ps_cbs: Vec::new(),
            textures: Vec::new(),
            size: 16,
            clear: [0.0, 0.0, 0.0, 1.0],
            blend: None,
        }
    }

    /// A full-viewport quad (two triangles) with float4 POSITION (clip space, w = 1) and
    /// the given per-vertex float4 attributes after it (top-left, top-right, bottom-left,
    /// bottom-right corner values), each `Elem(name, index)` in order.
    pub fn quad(mut self, attrs: &[(&'static str, u32, [[f32; 4]; 4])]) -> Draw {
        let corners = [[-1.0f32, 1.0], [1.0, 1.0], [-1.0, -1.0], [1.0, -1.0]];
        let order = [0usize, 1, 2, 2, 1, 3];
        self.elems = vec![Elem("POSITION", 0, DXGI_R32G32B32A32_FLOAT, 0)];
        for (i, (name, idx, _)) in attrs.iter().enumerate() {
            self.elems.push(Elem(
                name,
                *idx,
                DXGI_R32G32B32A32_FLOAT,
                16 * (i as u32 + 1),
            ));
        }
        self.stride = 16 * (attrs.len() as u32 + 1);
        let mut v = Vec::new();
        for &c in &order {
            v.extend_from_slice(&[corners[c][0], corners[c][1], 0.5, 1.0]);
            for (_, _, vals) in attrs {
                v.extend_from_slice(&vals[c]);
            }
        }
        self.vertices = floats(&v);
        self.vertex_count = 6;
        self.topology = 4;
        self
    }

    /// Runs the draw; returns the RGBA8 render target (`size` x `size`) and executor errors.
    pub fn run(&self) -> (Image, Vec<ExecError>) {
        let mut rig = Rig::new();
        const VB: u32 = 1;
        const VS: u32 = 2;
        const PS: u32 = 3;
        const LAYOUT: u32 = 4;
        const RT: u32 = 5;
        const RTV: u32 = 6;
        const BLEND: u32 = 7;
        const RASTER: u32 = 8;
        let names: Vec<Vec<u8>> = self.elems.iter().map(|e| e.0.as_bytes().to_vec()).collect();
        let elements: Vec<InputElement<'_>> = self
            .elems
            .iter()
            .zip(&names)
            .map(|(e, n)| InputElement {
                semantic: n,
                semantic_index: e.1,
                format: e.2,
                input_slot: 0,
                aligned_byte_offset: e.3,
                per_instance: false,
                instance_step_rate: 0,
            })
            .collect();
        let mut setup = vec![
            Cmd::CreateShader {
                id: VS,
                stage: ShaderStage::Vertex,
                dxbc: Data::Inline(&self.vs),
            },
            Cmd::CreateShader {
                id: PS,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&self.ps),
            },
            Cmd::CreateTexture2D {
                id: RT,
                desc: Texture2DDesc {
                    width: self.size,
                    height: self.size,
                    mip_levels: 1,
                    array_size: 1,
                    format: DXGI_R8G8B8A8_UNORM,
                    sample_count: 1,
                    bind_flags: 0x20 | 0x8,
                    ..Default::default()
                },
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: RTV,
                kind: ViewKind::RenderTarget,
                desc: ViewDesc {
                    resource: RT,
                    format: 0,
                    dimension: 4,
                    mip_levels: 1,
                    slices: 1,
                    ..Default::default()
                },
            },
        ];
        if !self.vertices.is_empty() {
            setup.push(Cmd::CreateBuffer {
                id: VB,
                desc: BufferDesc {
                    size: self.vertices.len() as u32,
                    bind_flags: 1,
                    ..Default::default()
                },
                init: Data::Inline(&self.vertices),
            });
            setup.push(Cmd::CreateInputLayout {
                id: LAYOUT,
                elements: List::Slice(&elements),
                signature: Data::Inline(&self.vs),
            });
        }
        if let Some(b) = self.blend {
            setup.push(Cmd::CreateBlendState { id: BLEND, desc: b });
        }
        // D3D9 draws both windings unless told otherwise (the device maps D3DRS_CULLMODE).
        setup.push(Cmd::CreateRasterizerState {
            id: RASTER,
            desc: RasterizerDesc {
                fill: 3,
                cull: 1,
                depth_clip: true,
                ..Default::default()
            },
        });
        // textures: id 100 + 3 * i (texture, view, sampler)
        for (i, t) in self.textures.iter().enumerate() {
            let base = 100 + 3 * i as u32;
            setup.push(Cmd::CreateTexture2D {
                id: base,
                desc: Texture2DDesc {
                    width: t.width,
                    height: t.height,
                    mip_levels: 1,
                    array_size: 1,
                    format: t.format,
                    sample_count: 1,
                    bind_flags: 0x8,
                    ..Default::default()
                },
                row_pitch: t.width * 4,
                init: Data::Inline(&t.pixels),
            });
            setup.push(Cmd::CreateView {
                id: base + 1,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: base,
                    format: 0,
                    dimension: 4,
                    mip_levels: 1,
                    slices: 1,
                    ..Default::default()
                },
            });
            setup.push(Cmd::CreateSampler {
                id: base + 2,
                desc: SamplerDesc {
                    filter: t.filter,
                    address: [t.address; 3],
                    max_anisotropy: 1,
                    comparison: 1,
                    max_lod: f32::MAX,
                    ..Default::default()
                },
            });
        }
        rig.exec_cmds(&setup);
        let colors = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: self.clear,
        }];
        let vbs = [VertexBuffer {
            buffer: VB,
            stride: self.stride,
            offset: 0,
        }];
        let vp = [Viewport {
            x: 0.0,
            y: 0.0,
            width: self.size as f32,
            height: self.size as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let mut rt_formats = [0u32; 8];
        rt_formats[0] = DXGI_R8G8B8A8_UNORM;
        let mut frame = vec![
            Cmd::BeginPass {
                colors: List::Slice(&colors),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState {
                state: PipelineState {
                    vs: VS,
                    ps: PS,
                    input_layout: if self.vertices.is_empty() { 0 } else { LAYOUT },
                    blend: if self.blend.is_some() { BLEND } else { 0 },
                    rasterizer: RASTER,
                    topology: self.topology,
                    sample_mask: u32::MAX,
                    rt_formats,
                    ..Default::default()
                },
            },
            Cmd::SetViewports {
                viewports: List::Slice(&vp),
            },
        ];
        if !self.vertices.is_empty() {
            frame.push(Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vbs),
            });
        }
        for (slot, bytes) in &self.vs_cbs {
            frame.push(Cmd::SetConstantBytes {
                stage: ShaderStage::Vertex,
                slot: *slot,
                bytes,
            });
        }
        for (slot, bytes) in &self.ps_cbs {
            frame.push(Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: *slot,
                bytes,
            });
        }
        let views: Vec<[u32; 1]> = (0..self.textures.len())
            .map(|i| [100 + 3 * i as u32 + 1])
            .collect();
        let samplers: Vec<[u32; 1]> = (0..self.textures.len())
            .map(|i| [100 + 3 * i as u32 + 2])
            .collect();
        for (i, t) in self.textures.iter().enumerate() {
            frame.push(Cmd::SetShaderResources {
                stage: ShaderStage::Pixel,
                start_slot: t.slot,
                views: List::Slice(&views[i]),
            });
            frame.push(Cmd::SetSamplers {
                stage: ShaderStage::Pixel,
                start_slot: t.slot,
                samplers: List::Slice(&samplers[i]),
            });
        }
        frame.push(Cmd::Draw {
            vertex_count: self.vertex_count,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        });
        frame.push(Cmd::EndPass);
        frame.push(Cmd::Present {
            texture: RT,
            hwnd: 1,
            sync_interval: 0,
            flags: 0,
        });
        rig.exec_cmds(&frame);
        let errors = rig.take_errors();
        let img = match rig.frames.pop() {
            Some(f) => Image {
                width: f.width,
                height: f.height,
                // presented frames are BGRA: store RGBA
                pixels: f
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|p| [p[2], p[1], p[0], p[3]])
                    .collect(),
            },
            None => Image {
                width: 0,
                height: 0,
                pixels: Vec::new(),
            },
        };
        (img, errors)
    }
}

/// An RGBA8 image.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Image {
    pub fn px(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        self.pixels[i..i + 4].try_into().unwrap()
    }
}

/// Approximate comparison of RGBA8 values (`tol` levels per channel).
pub fn near(a: [u8; 4], b: [u8; 4], tol: u8) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= tol)
}

/// float -> RGBA8 the way the GPU rounds unorm.
pub fn unorm(c: [f32; 4]) -> [u8; 4] {
    c.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
}

pub fn floats(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Producer + consumer on one in-process ring, and an executor.
pub struct Rig {
    pub p: Producer,
    pub c: Consumer,
    pub exec: Executor,
    pub frames: Vec<Frame>,
    pub errors: Arc<Mutex<Vec<ExecError>>>,
    pub heap: Vec<u8>,
    pub ring: OwnedRing,
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Rig {
    pub fn new() -> Rig {
        let mut ring = OwnedRing::new(1 << 20).unwrap();
        // SAFETY: the ring's memory outlives both ends (owned by the Rig).
        let p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above.
        let c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        let mut exec = Executor::system_default().expect("Metal device");
        let errors = Arc::new(Mutex::new(Vec::new()));
        let sink = errors.clone();
        exec.set_error_hook(Box::new(move |e| sink.lock().unwrap().push(e.clone())));
        Rig {
            p,
            c,
            exec,
            frames: Vec::new(),
            errors,
            heap: Vec::new(),
            ring,
        }
    }

    pub fn exec_cmds<C: Command>(&mut self, cmds: &[C]) -> u64 {
        for c in cmds {
            self.p.try_push(c).expect("ring has room");
        }
        self.p.commit();
        let frames = &mut self.frames;
        self.exec
            .drain_mut(&mut self.c, &mut self.heap, &mut |f| {
                frames.push(Frame {
                    width: f.width,
                    height: f.height,
                    pixels: f.pixels.to_vec(),
                })
            })
            .expect("no ring error")
    }

    pub fn take_errors(&self) -> Vec<ExecError> {
        std::mem::take(&mut *self.errors.lock().unwrap())
    }
}
