//! Depth/stencil states (MTLDepthStencilState): depth test and write, two-sided stencil.
//! The depth/stencil attachment itself is part of the render pass (see `draw.rs`).

use crate::{CompareFunction, Device, Id, Sel, release};

/// MTLStencilOperation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum StencilOp {
    Keep = 0,
    Zero = 1,
    Replace = 2,
    IncrementClamp = 3,
    DecrementClamp = 4,
    Invert = 5,
    IncrementWrap = 6,
    DecrementWrap = 7,
}

/// One face's stencil test and operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StencilFace {
    pub compare: CompareFunction,
    /// Stencil test failed.
    pub fail: StencilOp,
    /// Stencil passed, depth failed.
    pub depth_fail: StencilOp,
    /// Both passed.
    pub pass: StencilOp,
}

/// The stencil part of a depth/stencil state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Stencil {
    pub front: StencilFace,
    pub back: StencilFace,
    pub read_mask: u8,
    pub write_mask: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DepthStencilDesc {
    /// `Always` with `depth_write: false` = no depth test.
    pub depth_compare: CompareFunction,
    pub depth_write: bool,
    /// None = stencil test disabled.
    pub stencil: Option<Stencil>,
}

impl DepthStencilDesc {
    /// No depth test, no depth write, no stencil.
    pub const DISABLED: Self = DepthStencilDesc {
        depth_compare: CompareFunction::Always,
        depth_write: false,
        stencil: None,
    };
}

/// A depth/stencil state (immutable, thread-safe).
pub struct DepthStencilState(Id, DepthStencilDesc);
owned!(DepthStencilState);

impl DepthStencilState {
    /// The description it was made from.
    pub fn desc(&self) -> &DepthStencilDesc {
        &self.1
    }

    /// What a rasterized draw with this state can write: [`crate::writes::DEPTH`] when depth
    /// writes are on, [`crate::writes::STENCIL`] when the stencil test is on with a non-zero
    /// write mask and an operation other than Keep.
    pub fn writes(&self) -> u16 {
        self.1.writes()
    }
}

impl DepthStencilDesc {
    /// See [`DepthStencilState::writes`].
    pub fn writes(&self) -> u16 {
        let mut w = 0;
        if self.depth_write {
            w |= crate::writes::DEPTH;
        }
        if let Some(s) = &self.stencil {
            let ops = |f: &StencilFace| {
                [f.fail, f.depth_fail, f.pass]
                    .iter()
                    .any(|&o| o != StencilOp::Keep)
            };
            if s.write_mask != 0 && (ops(&s.front) || ops(&s.back)) {
                w |= crate::writes::STENCIL;
            }
        }
        w
    }

    /// Whether a draw with this state reads or writes the depth aspect (a test other than
    /// Always, or depth writes) and the stencil aspect (the stencil test is on).
    pub fn touches(&self) -> (bool, bool) {
        (
            self.depth_write || self.depth_compare != CompareFunction::Always,
            self.stencil.is_some(),
        )
    }
}

impl Device {
    pub fn new_depth_stencil_state(
        &self,
        d: &DepthStencilDesc,
    ) -> Result<DepthStencilState, String> {
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let set_u32 = msg!(unsafe extern "C" fn(Id, Sel, u32));
        let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let set_bool = msg!(unsafe extern "C" fn(Id, Sel, bool));
        let new_state = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        let face = |f: &StencilFace, s: &Stencil| {
            // SAFETY: `new` returns a +1 MTLStencilDescriptor; the setters take enum
            // values / masks; the caller copies it into the depth descriptor and releases.
            unsafe {
                let sd = get(class!("MTLStencilDescriptor"), sel!("new"));
                set(sd, sel!("setStencilCompareFunction:"), f.compare as usize);
                set(sd, sel!("setStencilFailureOperation:"), f.fail as usize);
                set(sd, sel!("setDepthFailureOperation:"), f.depth_fail as usize);
                set(sd, sel!("setDepthStencilPassOperation:"), f.pass as usize);
                set_u32(sd, sel!("setReadMask:"), u32::from(s.read_mask));
                set_u32(sd, sel!("setWriteMask:"), u32::from(s.write_mask));
                sd
            }
        };
        // SAFETY: `new` returns a +1 descriptor released below; the stencil descriptors
        // are copied by the (copying) properties and released after; the state is +1 or
        // nil.
        let s = unsafe {
            let desc = get(class!("MTLDepthStencilDescriptor"), sel!("new"));
            set(
                desc,
                sel!("setDepthCompareFunction:"),
                d.depth_compare as usize,
            );
            set_bool(desc, sel!("setDepthWriteEnabled:"), d.depth_write);
            if let Some(st) = &d.stencil {
                for (f, s) in [
                    (&st.front, sel!("setFrontFaceStencil:")),
                    (&st.back, sel!("setBackFaceStencil:")),
                ] {
                    let sd = face(f, st);
                    set_obj(desc, s, sd);
                    release(sd);
                }
            }
            let s = new_state(
                self.raw(),
                sel!("newDepthStencilStateWithDescriptor:"),
                desc,
            );
            release(desc);
            s
        };
        if s.is_null() {
            return Err("newDepthStencilStateWithDescriptor failed".into());
        }
        Ok(DepthStencilState(s, *d))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{ColorTarget, DepthTarget, Load, PipelineDesc, PixelFormat, Pool, Primitive};
    use crate::{Queue, RenderEncoder, RenderPass, RenderPipeline, StorageMode, Texture};
    use crate::{TextureUsage, sampler::CompareFunction as C};

    /// A quad from x0 to x1 (NDC), full height, at depth z, in a solid colour:
    /// cb(16) = { (z, x0, x1, 0), rgba }.
    pub(crate) const MSL: &str = "#include <metal_stdlib>
using namespace metal;
struct P { float4 a; float4 color; };
vertex float4 vs_main(uint vid [[vertex_id]], constant P &p [[buffer(16)]]) {
    const float2 c[6] = { float2(0, 0), float2(1, 0), float2(0, 1),
                          float2(1, 0), float2(1, 1), float2(0, 1) };
    float2 q = c[vid];
    return float4(mix(p.a.y, p.a.z, q.x), q.y * 2 - 1, p.a.x, 1);
}
fragment float4 ps_main(constant P &p [[buffer(16)]]) { return p.color; }
";

    pub(crate) fn quad(e: &mut RenderEncoder, z: f32, x0: f32, x1: f32, rgba: [f32; 4]) {
        let p: Vec<u8> = [z, x0, x1, 0.0]
            .iter()
            .chain(&rgba)
            .flat_map(|f| f.to_le_bytes())
            .collect();
        e.set_vertex_bytes(16, &p);
        e.set_fragment_bytes(16, &p);
        e.draw(Primitive::Triangle, 0, 6, 1, 0);
    }

    pub(crate) struct Rig {
        pub dev: Device,
        pub queue: Queue,
        pub color: Texture,
        pub depth: Texture,
        pub pipe: RenderPipeline,
    }

    /// 4x4 RGBA8 colour + private depth target of `fmt`, and a pipeline for both.
    pub(crate) fn rig(fmt: PixelFormat) -> Rig {
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let lib = dev.compile(MSL).unwrap();
        let (vs, ps) = (
            lib.function("vs_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        let pipe = dev
            .new_render_pipeline(&PipelineDesc {
                vertex: &vs,
                fragment: Some(&ps),
                colors: &[Some(PixelFormat::Rgba8Unorm)],
                depth: Some(fmt),
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            })
            .unwrap();
        let color = dev
            .new_texture_2d(
                PixelFormat::Rgba8Unorm,
                4,
                4,
                TextureUsage::RENDER_TARGET,
                StorageMode::Shared,
            )
            .unwrap();
        let depth = dev
            .new_texture_2d(fmt, 4, 4, TextureUsage::RENDER_TARGET, StorageMode::Private)
            .unwrap();
        Rig {
            dev,
            queue,
            color,
            depth,
            pipe,
        }
    }

    pub(crate) fn px(t: &Texture, x: u32) -> [u8; 4] {
        let mut p = [0u8; 4];
        t.read((x, 1, 1, 1), &mut p, 4).unwrap();
        p
    }

    const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
    const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
    const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

    fn state(dev: &Device, depth_compare: C, depth_write: bool) -> DepthStencilState {
        dev.new_depth_stencil_state(&DepthStencilDesc {
            depth_compare,
            depth_write,
            stencil: None,
        })
        .unwrap()
    }

    #[test]
    fn depth_test_occludes_and_write_mask_and_clear_apply() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        for fmt in [
            PixelFormat::Depth32Float,
            PixelFormat::Depth16Unorm,
            PixelFormat::Depth32FloatStencil8,
        ] {
            let r = rig(fmt);
            let less = state(&r.dev, C::Less, true);
            let less_no_write = state(&r.dev, C::Less, false);
            let mut cb = r.queue.command_buffer();
            let e = cb.render_pass(&RenderPass {
                colors: &[Some(ColorTarget {
                    texture: &r.color,
                    load: Load::Clear([0.0, 0.0, 0.0, 1.0]),
                    layers: crate::Layers::SINGLE,
                })],
                depth: Some(DepthTarget {
                    texture: &r.depth,
                    depth: Load::Clear(1.0),
                    stencil: Load::Clear(0),
                    layers: crate::Layers::SINGLE,
                }),
                empty_size: None,
            });
            e.set_pipeline(&r.pipe);
            e.set_depth_stencil_state(&less);
            // column 0: near red, then far green behind it -> red
            quad(e, 0.25, -1.0, -0.5, RED);
            quad(e, 0.75, -1.0, -0.5, GREEN);
            // column 1: far green, then near red in front -> red
            quad(e, 0.75, -0.5, 0.0, GREEN);
            quad(e, 0.25, -0.5, 0.0, RED);
            // column 2: near blue without depth write, then far green -> green
            e.set_depth_stencil_state(&less_no_write);
            quad(e, 0.25, 0.0, 0.5, BLUE);
            e.set_depth_stencil_state(&less);
            quad(e, 0.75, 0.0, 0.5, GREEN);
            cb.commit();
            cb.wait().unwrap();
            assert_eq!(px(&r.color, 0), [255, 0, 0, 255], "{fmt:?} occluded");
            assert_eq!(px(&r.color, 1), [255, 0, 0, 255], "{fmt:?} in front");
            assert_eq!(px(&r.color, 2), [0, 255, 0, 255], "{fmt:?} no write");
            assert_eq!(px(&r.color, 3), [0, 0, 0, 255], "{fmt:?} untouched");

            // A second pass loads the stored depth: z = 0.5 fails in columns 0/1 (0.25
            // stored), passes in column 2 (0.75 stored). Clearing to 0.6 instead lets it
            // pass only where z < 0.6.
            let mut cb = r.queue.command_buffer();
            let e = cb.render_pass(&RenderPass {
                colors: &[Some(ColorTarget {
                    texture: &r.color,
                    load: Load::Load,
                    layers: crate::Layers::SINGLE,
                })],
                depth: Some(DepthTarget {
                    texture: &r.depth,
                    depth: Load::Load,
                    stencil: Load::Load,
                    layers: crate::Layers::SINGLE,
                }),
                empty_size: None,
            });
            e.set_pipeline(&r.pipe);
            e.set_depth_stencil_state(&less);
            quad(e, 0.5, -1.0, 0.5, BLUE);
            cb.commit();
            cb.wait().unwrap();
            assert_eq!(px(&r.color, 0), [255, 0, 0, 255], "{fmt:?} loaded depth");
            assert_eq!(px(&r.color, 2), [0, 0, 255, 255], "{fmt:?} loaded depth");
        }
    }

    #[test]
    fn stencil_replace_then_equal_masks_drawing() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let r = rig(PixelFormat::Depth32FloatStencil8);
        let face = |compare, pass| StencilFace {
            compare,
            fail: StencilOp::Keep,
            depth_fail: StencilOp::Keep,
            pass,
        };
        let stencil = |f: StencilFace| DepthStencilDesc {
            depth_compare: C::Always,
            depth_write: false,
            stencil: Some(Stencil {
                front: f,
                back: f,
                read_mask: 0xff,
                write_mask: 0xff,
            }),
        };
        let write = r
            .dev
            .new_depth_stencil_state(&stencil(face(C::Always, StencilOp::Replace)))
            .unwrap();
        let test = r
            .dev
            .new_depth_stencil_state(&stencil(face(C::Equal, StencilOp::Keep)))
            .unwrap();
        let mut cb = r.queue.command_buffer();
        let e = cb.render_pass(&RenderPass {
            colors: &[Some(ColorTarget {
                texture: &r.color,
                load: Load::Clear([0.0, 0.0, 0.0, 1.0]),
                layers: crate::Layers::SINGLE,
            })],
            depth: Some(DepthTarget {
                texture: &r.depth,
                depth: Load::Clear(1.0),
                stencil: Load::Clear(3),
                layers: crate::Layers::SINGLE,
            }),
            empty_size: None,
        });
        e.set_pipeline(&r.pipe);
        e.set_depth_stencil_state(&write);
        e.set_stencil_reference(5);
        quad(e, 0.5, -1.0, 0.0, RED); // columns 0, 1: stencil 5
        e.set_depth_stencil_state(&test);
        quad(e, 0.5, -1.0, 1.0, GREEN); // ref 5: only columns 0, 1
        e.set_stencil_reference(3);
        quad(e, 0.5, -1.0, 1.0, BLUE); // ref 3 (the clear value): columns 2, 3
        cb.commit();
        cb.wait().unwrap();
        assert_eq!(px(&r.color, 0), [0, 255, 0, 255]);
        assert_eq!(px(&r.color, 1), [0, 255, 0, 255]);
        assert_eq!(px(&r.color, 2), [0, 0, 255, 255]);
        assert_eq!(px(&r.color, 3), [0, 0, 255, 255]);
    }

    /// Cull mode + winding, wireframe fill, depth bias and depth clamp.
    #[test]
    fn rasterizer_state_culls_fills_biases_and_clamps() {
        vmmate_gpulock::gpu_test_guard!();
        use crate::{CullMode, DepthClip, FillMode, Winding};
        let _pool = Pool::new();
        let r = rig(PixelFormat::Depth32Float);
        let less = state(&r.dev, C::Less, true);
        let always = state(&r.dev, C::Always, false);
        let pass = |f: &dyn Fn(&mut RenderEncoder)| {
            let mut cb = r.queue.command_buffer();
            let e = cb.render_pass(&RenderPass {
                colors: &[Some(ColorTarget {
                    texture: &r.color,
                    load: Load::Clear([0.0, 0.0, 0.0, 1.0]),
                    layers: crate::Layers::SINGLE,
                })],
                depth: Some(DepthTarget {
                    texture: &r.depth,
                    depth: Load::Clear(1.0),
                    stencil: Load::DontCare,
                    layers: crate::Layers::SINGLE,
                }),
                empty_size: None,
            });
            e.set_pipeline(&r.pipe);
            f(e);
            cb.commit();
            cb.wait().unwrap();
            [0, 1, 2, 3].map(|x| px(&r.color, x))
        };
        const BLACK: [u8; 4] = [0, 0, 0, 255];
        // quad(x0 < x1) is counter-clockwise in NDC (y up), clockwise on screen (y
        // down); swapping x0/x1 reverses it.
        for (winding, ccw_ndc_kept) in [
            (Winding::CounterClockwise, true),
            (Winding::Clockwise, false),
        ] {
            let got = pass(&|e| {
                e.set_depth_stencil_state(&always);
                e.set_cull_mode(CullMode::Back);
                e.set_front_facing_winding(winding);
                quad(e, 0.5, -1.0, -0.5, RED); // column 0, NDC counter-clockwise
                quad(e, 0.5, 0.0, -0.5, GREEN); // column 1, reversed
            });
            let (front, back) = if ccw_ndc_kept {
                ([255, 0, 0, 255], BLACK)
            } else {
                (BLACK, [0, 255, 0, 255])
            };
            assert_eq!((got[0], got[1]), (front, back), "{winding:?}");
        }
        let got = pass(&|e| {
            e.set_depth_stencil_state(&always);
            e.set_cull_mode(CullMode::None);
            quad(e, 0.5, 0.0, -0.5, GREEN);
            quad(e, 0.5, 0.5, 1.0, GREEN);
        });
        assert_eq!(got[1], [0, 255, 0, 255], "no culling");

        // Wireframe: a quad over columns 0..3 (16 px) leaves interior pixels alone.
        let got = pass(&|e| {
            e.set_depth_stencil_state(&always);
            e.set_triangle_fill_mode(FillMode::Lines);
            quad(e, 0.5, -1.0, 1.0, RED);
        });
        assert!(got.contains(&BLACK), "wireframe leaves gaps: {got:?}");

        // Depth bias: an equal-depth quad fails LESS, passes with a negative bias.
        let got = pass(&|e| {
            e.set_depth_stencil_state(&less);
            quad(e, 0.5, -1.0, 0.0, RED);
            quad(e, 0.5, -1.0, -0.5, GREEN); // column 0: equal depth, rejected
            e.set_depth_bias(-100_000.0, 0.0, 0.0);
            quad(e, 0.5, -0.5, 0.0, GREEN); // column 1: biased nearer, drawn
        });
        assert_eq!(got[0], [255, 0, 0, 255], "no bias");
        assert_eq!(got[1], [0, 255, 0, 255], "biased");

        // Depth clip: z = 1.5 is clipped, unless clamped.
        let got = pass(&|e| {
            e.set_depth_stencil_state(&always);
            quad(e, 1.5, -1.0, -0.5, RED);
            e.set_depth_clip_mode(DepthClip::Clamp);
            quad(e, 1.5, -0.5, 0.0, RED);
        });
        assert_eq!((got[0], got[1]), (BLACK, [255, 0, 0, 255]), "clip / clamp");
    }

    #[test]
    fn depth_formats_are_checked_against_attachments() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let r = rig(PixelFormat::Depth32Float);
        let lib = r.dev.compile(MSL).unwrap();
        let vs = lib.function("vs_main").unwrap();
        let bad = |colors: &[Option<PixelFormat>], depth| {
            r.dev
                .new_render_pipeline(&PipelineDesc {
                    vertex: &vs,
                    fragment: None,
                    colors,
                    depth,
                    blend: &[],
                    alpha_to_coverage: false,
                    samples: 1,
                    input_primitive: None,
                    attributes: &[],
                    layouts: &[],
                })
                .is_err()
        };
        assert!(bad(&[Some(PixelFormat::Depth32Float)], None));
        assert!(bad(&[], Some(PixelFormat::Rgba8Unorm)));
        assert!(!bad(&[], Some(PixelFormat::Depth32Float)), "depth-only");
        assert!(r.depth.read_all().is_err(), "private depth: no CPU reads");
    }
}
