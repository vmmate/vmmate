//! The Metal 4 compiler (`MTL4Compiler`, macOS 26 and later): MSL libraries, render pipelines
//! with every output state given, unspecialised render pipelines (colour formats, write masks
//! and blending left open) and their specialisation per output state.
//!
//! Detected at run time ([`Device::mtl4_unavailable`]): the OS version, the classes, the
//! device's `newCompilerWithDescriptor:error:` and its Metal 4 GPU family are all checked, so
//! an older system or GPU gets a reason instead of a crash. The first caller is the M-SP1 probe
//! (examples/sp1-probe.rs); block SP1 builds the executor's path on it behind
//! `VMMATE_MTL4_PIPELINES` on, the default.
//!
//! Metal 4 pipeline descriptors take no depth or stencil format, and name functions through
//! `MTL4LibraryFunctionDescriptor` (a library and a function name) rather than `MTLFunction`.

use crate::pipeline::{
    MAX_COLOR_ATTACHMENTS, check_vertex_input, pipeline_writes, vertex_descriptor,
};
use crate::{
    AttachmentBlend, Device, Id, Library, PixelFormat, Pool, RenderPipeline, Sel, VertexAttribute,
    VertexLayout, class, compile_options, description, ns_string, os_major_version, release,
};

/// MTLPixelFormatUnspecialized (macOS 26 SDK).
const PIXEL_FORMAT_UNSPECIALIZED: usize = 263;
/// MTLColorWriteMaskUnspecialized.
const WRITE_MASK_UNSPECIALIZED: usize = 1 << 4;
/// MTL4BlendState: Disabled 0, Enabled 1, Unspecialized 2.
const BLEND_DISABLED: isize = 0;
const BLEND_ENABLED: isize = 1;
const BLEND_UNSPECIALIZED: isize = 2;
/// MTLGPUFamilyMetal4.
const FAMILY_METAL4: isize = 5002;

/// A Metal 4 compiler instance ([`Device::new_mtl4_compiler`]).
pub struct Mtl4Compiler(Id, crate::TileLimits);
owned!(Mtl4Compiler);

/// A render pipeline for [`Mtl4Compiler`]: functions by library and name.
pub struct Mtl4PipelineDesc<'a> {
    pub vertex: (&'a Library, &'a str),
    /// None for depth-only pipelines.
    pub fragment: Option<(&'a Library, &'a str)>,
    /// Pixel format of colour attachment i (None = unused slot). An unspecialised build
    /// leaves every used slot's format, write mask and blending open.
    pub colors: &'a [Option<PixelFormat>],
    /// Blend of colour attachment i (missing entries: no blending, all channels written).
    pub blend: &'a [AttachmentBlend],
    /// 1, 2, 4 or 8.
    pub samples: u32,
    /// `MTL4AlphaToCoverageState` has no unspecialised value: fixed in the base pipeline.
    pub alpha_to_coverage: bool,
    /// As [`crate::PipelineDesc::input_primitive`] (layered rendering).
    pub input_primitive: Option<crate::Primitive>,
    pub attributes: &'a [VertexAttribute],
    pub layouts: &'a [VertexLayout],
}

impl Device {
    /// Why the Metal 4 compiler cannot be used on this system and GPU, or None when it can.
    pub fn mtl4_unavailable(&self) -> Option<String> {
        let os = os_major_version();
        if os < 26 {
            return Some(format!("macOS {os}: MTL4Compiler needs macOS 26"));
        }
        for name in [
            "MTL4CompilerDescriptor",
            "MTL4LibraryDescriptor",
            "MTL4LibraryFunctionDescriptor",
            "MTL4RenderPipelineDescriptor",
        ] {
            if class(name).is_null() {
                return Some(format!("class {name} missing"));
            }
        }
        let responds = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
        // SAFETY: -[NSObject respondsToSelector:] on the live device.
        let has_compiler = unsafe {
            responds(
                self.0,
                sel!("respondsToSelector:"),
                sel!("newCompilerWithDescriptor:error:"),
            )
        };
        if !has_compiler {
            return Some("the device has no newCompilerWithDescriptor:error:".into());
        }
        if !self.supports_family(FAMILY_METAL4) {
            return Some(format!(
                "GPU family Apple{} without MTLGPUFamilyMetal4",
                self.gpu_caps().apple_family
            ));
        }
        None
    }

    /// A Metal 4 compiler, or the reason this system has none ([`Device::mtl4_unavailable`]).
    pub fn new_mtl4_compiler(&self) -> Result<Mtl4Compiler, String> {
        if let Some(why) = self.mtl4_unavailable() {
            return Err(why);
        }
        let _pool = Pool::new();
        let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let create = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        // SAFETY: the class exists (checked above); `new` returns a +1 descriptor released
        // below; newCompilerWithDescriptor:error: returns a +1 compiler or nil with an
        // autoreleased NSError.
        let compiler = unsafe {
            let desc = new(class("MTL4CompilerDescriptor"), sel!("new"));
            let c = create(
                self.0,
                sel!("newCompilerWithDescriptor:error:"),
                desc,
                &mut err,
            );
            release(desc);
            c
        };
        if compiler.is_null() {
            return Err(description(err));
        }
        Ok(Mtl4Compiler(compiler, self.tile_limits()))
    }
}

impl Mtl4Compiler {
    /// Compile MSL `source` (`newLibraryWithDescriptor:error:`), with the language version
    /// [`Device::compile`] would ask for.
    pub fn compile(&self, source: &str) -> Result<Library, String> {
        let _pool = Pool::new();
        let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let create = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        let options = compile_options(source);
        let tc = crate::timing::start();
        // SAFETY: `new` returns a +1 descriptor released below; the setters copy or retain a
        // live NSString and live options; newLibraryWithDescriptor:error: returns a +1 library
        // or nil with an autoreleased NSError.
        let lib = unsafe {
            let desc = new(class("MTL4LibraryDescriptor"), sel!("new"));
            set_obj(desc, sel!("setSource:"), ns_string(source));
            if !options.is_null() {
                set_obj(desc, sel!("setOptions:"), options);
            }
            let l = create(
                self.0,
                sel!("newLibraryWithDescriptor:error:"),
                desc,
                &mut err,
            );
            release(desc);
            l
        };
        crate::timing::compiled(tc);
        release(options);
        if lib.is_null() {
            return Err(description(err));
        }
        Ok(Library(lib))
    }

    /// A render pipeline with every output state given (the Metal 4 counterpart of
    /// [`Device::new_render_pipeline`]).
    pub fn new_render_pipeline(&self, d: &Mtl4PipelineDesc<'_>) -> Result<RenderPipeline, String> {
        self.build(d, Build::Full)
    }

    /// A render pipeline whose used colour attachments have no format, write mask or blending
    /// yet; [`Mtl4Compiler::specialize`] fills them in. `d`'s formats only mark the used slots.
    pub fn new_unspecialized_pipeline(
        &self,
        d: &Mtl4PipelineDesc<'_>,
    ) -> Result<RenderPipeline, String> {
        self.build(d, Build::Unspecialized)
    }

    /// `unspecialized` (from [`Mtl4Compiler::new_unspecialized_pipeline`] with the same
    /// functions and vertex input) with `d`'s formats, write masks and blending
    /// (`newRenderPipelineStateBySpecializationWithDescriptor:pipeline:error:`).
    pub fn specialize(
        &self,
        d: &Mtl4PipelineDesc<'_>,
        unspecialized: &RenderPipeline,
    ) -> Result<RenderPipeline, String> {
        self.build(d, Build::Specialize(unspecialized))
    }

    fn build(&self, d: &Mtl4PipelineDesc<'_>, how: Build<'_>) -> Result<RenderPipeline, String> {
        if d.colors.len() > MAX_COLOR_ATTACHMENTS {
            return Err(format!("{} color attachments", d.colors.len()));
        }
        if let Some(f) = d.colors.iter().flatten().find(|f| f.is_depth()) {
            return Err(format!("depth format {f:?} as a color attachment"));
        }
        check_vertex_input(d.attributes, d.layouts)?;
        if ![1, 2, 4, 8].contains(&d.samples) {
            return Err(format!("{} samples", d.samples));
        }
        let _pool = Pool::new();
        let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let make = msg!(unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        let tc = crate::timing::start();
        // SAFETY: `new` returns +1 descriptors, each released once the pipeline descriptor
        // (which retains it) holds it; the colour attachment array is descriptor-owned and its
        // indexes are below 8 (checked above); the vertex descriptor is autoreleased into
        // `_pool`; both factory methods return a +1 pipeline state or nil with an autoreleased
        // NSError; `unspecialized` is a live pipeline state.
        let state = unsafe {
            let desc = new(class("MTL4RenderPipelineDescriptor"), sel!("new"));
            let functions = [
                (Some(d.vertex), sel!("setVertexFunctionDescriptor:")),
                (d.fragment, sel!("setFragmentFunctionDescriptor:")),
            ];
            for (function, setter) in functions {
                let Some((lib, name)) = function else {
                    continue;
                };
                let f = new(class("MTL4LibraryFunctionDescriptor"), sel!("new"));
                set_obj(f, sel!("setName:"), ns_string(name));
                set_obj(f, sel!("setLibrary:"), lib.0);
                set_obj(desc, setter, f);
                release(f);
            }
            color_attachments(
                get(desc, sel!("colorAttachments")),
                d.colors,
                d.blend,
                matches!(how, Build::Unspecialized),
            );
            if d.samples > 1 {
                set(desc, sel!("setRasterSampleCount:"), d.samples as usize);
            }
            if let Some(p) = d.input_primitive {
                // MTLPrimitiveTopologyClass: Point 1, Line 2, Triangle 3
                let class = match p {
                    crate::Primitive::Point => 1,
                    crate::Primitive::Line | crate::Primitive::LineStrip => 2,
                    crate::Primitive::Triangle | crate::Primitive::TriangleStrip => 3,
                };
                set(desc, sel!("setInputPrimitiveTopology:"), class);
            }
            if d.alpha_to_coverage {
                // MTL4AlphaToCoverageState: Disabled 0, Enabled 1
                set(desc, sel!("setAlphaToCoverageState:"), 1);
            }
            let vd = vertex_descriptor(d.attributes, d.layouts);
            if !vd.is_null() {
                set_obj(desc, sel!("setVertexDescriptor:"), vd);
            }
            let s = match how {
                Build::Specialize(base) => make(
                    self.0,
                    sel!("newRenderPipelineStateBySpecializationWithDescriptor:pipeline:error:"),
                    desc,
                    base.0,
                    &mut err,
                ),
                Build::Full | Build::Unspecialized => make(
                    self.0,
                    sel!("newRenderPipelineStateWithDescriptor:compilerTaskOptions:error:"),
                    desc,
                    std::ptr::null_mut(),
                    &mut err,
                ),
            };
            release(desc);
            s
        };
        crate::timing::compiled(tc);
        if state.is_null() {
            let msg = description(err);
            if matches!(how, Build::Full | Build::Specialize(_)) {
                let cost = self.1.pass_color_cost(d.colors, d.samples);
                return Err(self.1.enrich_error(msg, cost));
            }
            return Err(msg);
        }
        // an unspecialised pipeline's write masks are still open: every used slot may write
        let writes = match how {
            Build::Unspecialized => pipeline_writes(d.fragment.is_some(), true, d.colors, &[]),
            Build::Full | Build::Specialize(_) => {
                pipeline_writes(d.fragment.is_some(), true, d.colors, d.blend)
            }
        };
        Ok(RenderPipeline(
            state,
            writes,
            std::sync::atomic::AtomicU8::new(crate::untracked::stores::ALL),
        ))
    }
}

enum Build<'a> {
    Full,
    Unspecialized,
    Specialize(&'a RenderPipeline),
}

/// Formats, write masks and blending of an `MTL4RenderPipelineColorAttachmentDescriptorArray`
/// (Metal 4 sets blending through `MTL4BlendState`, not a BOOL).
///
/// # Safety
/// `colors` is a live colour attachment array; `formats` has at most 8 entries.
unsafe fn color_attachments(
    colors: Id,
    formats: &[Option<PixelFormat>],
    blend: &[AttachmentBlend],
    unspecialized: bool,
) {
    let at = msg!(unsafe extern "C" fn(Id, Sel, usize) -> Id);
    let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
    let set_state = msg!(unsafe extern "C" fn(Id, Sel, isize));
    for (i, fmt) in formats.iter().enumerate() {
        let Some(fmt) = fmt else { continue };
        // SAFETY: the caller's array; index < 8 (the caller's contract); NSUInteger and
        // NSInteger setters of a live attachment descriptor.
        unsafe {
            let c = at(colors, sel!("objectAtIndexedSubscript:"), i);
            if unspecialized {
                set(c, sel!("setPixelFormat:"), PIXEL_FORMAT_UNSPECIALIZED);
                set(c, sel!("setWriteMask:"), WRITE_MASK_UNSPECIALIZED);
                set_state(c, sel!("setBlendingState:"), BLEND_UNSPECIALIZED);
                continue;
            }
            set(c, sel!("setPixelFormat:"), *fmt as usize);
            let b = blend.get(i).copied().unwrap_or_default();
            set(c, sel!("setWriteMask:"), usize::from(b.write_mask & 15));
            let Some(b) = b.blend else {
                set_state(c, sel!("setBlendingState:"), BLEND_DISABLED);
                continue;
            };
            set_state(c, sel!("setBlendingState:"), BLEND_ENABLED);
            set(c, sel!("setSourceRGBBlendFactor:"), b.src as usize);
            set(c, sel!("setDestinationRGBBlendFactor:"), b.dst as usize);
            set(c, sel!("setRgbBlendOperation:"), b.op as usize);
            set(c, sel!("setSourceAlphaBlendFactor:"), b.src_alpha as usize);
            set(
                c,
                sel!("setDestinationAlphaBlendFactor:"),
                b.dst_alpha as usize,
            );
            set(c, sel!("setAlphaBlendOperation:"), b.op_alpha as usize);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Blend, BlendFactor, BlendOp, VertexFormat, write_mask};

    const MSL: &str = "#include <metal_stdlib>
using namespace metal;
struct In { float4 pos [[attribute(0)]]; };
vertex float4 vs_main(In in [[stage_in]]) { return in.pos; }
fragment float4 ps_main() { return float4(1, 0, 0, 1); }
";

    const ATTRS: [VertexAttribute; 1] = [VertexAttribute {
        location: 0,
        format: VertexFormat::FLOAT4,
        buffer: 0,
        offset: 0,
    }];
    const LAYOUTS: [VertexLayout; 1] = [VertexLayout {
        buffer: 0,
        stride: 16,
        instance_step_rate: 0,
    }];

    fn desc<'a>(
        lib: &'a Library,
        colors: &'a [Option<PixelFormat>],
        blend: &'a [AttachmentBlend],
    ) -> Mtl4PipelineDesc<'a> {
        Mtl4PipelineDesc {
            vertex: (lib, "vs_main"),
            fragment: Some((lib, "ps_main")),
            colors,
            blend,
            samples: 1,
            alpha_to_coverage: false,
            input_primitive: None,
            attributes: &ATTRS,
            layouts: &LAYOUTS,
        }
    }

    /// The probe's path on this Mac: without Metal 4 a reason (macOS before 26, a GPU without
    /// the Metal 4 family); with it full, unspecialised and specialised pipelines.
    #[test]
    fn unspecialized_pipelines_specialize_or_report_unavailable() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let compiler = match dev.new_mtl4_compiler() {
            Ok(c) => c,
            Err(why) => {
                assert!(dev.mtl4_unavailable().is_some(), "{why}");
                eprintln!("MTL4Compiler unavailable: {why}");
                return;
            }
        };
        let lib = compiler.compile(MSL).expect("MSL compiles");
        let alpha = [AttachmentBlend {
            blend: Some(Blend {
                src: BlendFactor::SourceAlpha,
                dst: BlendFactor::OneMinusSourceAlpha,
                op: BlendOp::Add,
                src_alpha: BlendFactor::One,
                dst_alpha: BlendFactor::OneMinusSourceAlpha,
                op_alpha: BlendOp::Add,
            }),
            write_mask: write_mask::ALL,
        }];
        let bgra = [Some(PixelFormat::Bgra8Unorm)];
        let half = [Some(PixelFormat::Rgba16Float)];
        compiler
            .new_render_pipeline(&desc(&lib, &bgra, &alpha))
            .expect("full pipeline");
        let base = compiler
            .new_unspecialized_pipeline(&desc(&lib, &bgra, &[]))
            .expect("unspecialized pipeline");
        for colors in [&bgra, &half] {
            for blend in [&[][..], &alpha[..]] {
                compiler
                    .specialize(&desc(&lib, colors, blend), &base)
                    .unwrap_or_else(|e| panic!("{colors:?} blended {}: {e}", !blend.is_empty()));
            }
        }
    }
    /// M-SP1b step 0: a base built on one thread and specialised on another, drawn on the classic
    /// encoder into a pass with a depth attachment (Metal 4 pipelines carry no depth format),
    /// gives the classic pipelines' pixels: depth test, alpha blending and a write mask.
    #[test]
    fn specialized_pipelines_draw_like_classic_ones_on_a_classic_encoder() {
        vmmate_gpulock::gpu_test_guard!();
        use crate::depth::tests::{MSL as QUAD, px, quad};
        use crate::sampler::CompareFunction;
        use crate::{
            ColorTarget, DepthStencilDesc, DepthTarget, Layers, Load, PipelineDesc, RenderPass,
            StorageMode, TextureUsage,
        };
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let compiler = match dev.new_mtl4_compiler() {
            Ok(c) => c,
            Err(why) => {
                assert!(dev.mtl4_unavailable().is_some(), "{why}");
                eprintln!("MTL4Compiler unavailable: {why}");
                return;
            }
        };
        let queue = dev.new_queue().unwrap();
        // a classic library, as the executor's shaders have
        let lib = dev.compile(QUAD).unwrap();
        let (vs, ps) = (
            lib.function("vs_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        let fmt = PixelFormat::Rgba8Unorm;
        let dfmt = PixelFormat::Depth32Float;
        let colors = [Some(fmt)];
        let vname = vs.name();
        let fname = ps.name();
        assert_eq!((vname.as_str(), fname.as_str()), ("vs_main", "ps_main"));
        let mdesc = |blend: &'static [AttachmentBlend]| Mtl4PipelineDesc {
            vertex: (&lib, "vs_main"),
            fragment: Some((&lib, "ps_main")),
            colors: &colors,
            blend,
            samples: 1,
            alpha_to_coverage: false,
            input_primitive: None,
            attributes: &[],
            layouts: &[],
        };
        static ALPHA: [AttachmentBlend; 1] = [AttachmentBlend {
            blend: Some(Blend {
                src: BlendFactor::SourceAlpha,
                dst: BlendFactor::OneMinusSourceAlpha,
                op: BlendOp::Add,
                src_alpha: BlendFactor::One,
                dst_alpha: BlendFactor::OneMinusSourceAlpha,
                op_alpha: BlendOp::Add,
            }),
            write_mask: write_mask::ALL,
        }];
        static MASKED: [AttachmentBlend; 1] = [AttachmentBlend {
            blend: None,
            write_mask: write_mask::RED | write_mask::ALPHA,
        }];
        let base = std::thread::scope(|s| {
            s.spawn(|| compiler.new_unspecialized_pipeline(&mdesc(&[])))
                .join()
                .unwrap()
        })
        .expect("base pipeline");
        let t = std::time::Instant::now();
        let specs = std::thread::scope(|s| {
            s.spawn(|| {
                [&ALPHA, &MASKED].map(|b| {
                    compiler
                        .specialize(&mdesc(b), &base)
                        .unwrap_or_else(|e| panic!("specialise {b:?}: {e}"))
                })
            })
            .join()
            .unwrap()
        });
        eprintln!("2 specialisations on a second thread: {:?}", t.elapsed());
        let classic = [ALPHA[0], MASKED[0]].map(|b| {
            dev.new_render_pipeline(&PipelineDesc {
                vertex: &vs,
                fragment: Some(&ps),
                colors: &colors,
                depth: Some(dfmt),
                blend: &[b],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            })
            .unwrap()
        });
        let less = dev
            .new_depth_stencil_state(&DepthStencilDesc {
                depth_compare: CompareFunction::Less,
                depth_write: true,
                stencil: None,
            })
            .unwrap();
        let color = dev
            .new_texture_2d(fmt, 4, 4, TextureUsage::RENDER_TARGET, StorageMode::Shared)
            .unwrap();
        let depth = dev
            .new_texture_2d(
                dfmt,
                4,
                4,
                TextureUsage::RENDER_TARGET,
                StorageMode::Private,
            )
            .unwrap();
        let run = |pipes: [&RenderPipeline; 2]| {
            let mut cb = queue.command_buffer();
            let e = cb.render_pass(&RenderPass {
                colors: &[Some(ColorTarget {
                    texture: &color,
                    // (0.4, 0.2, 0.2, 1) = (102, 51, 51, 255)
                    load: Load::Clear([0.4, 0.2, 0.2, 1.0]),
                    layers: Layers::SINGLE,
                })],
                depth: Some(DepthTarget {
                    texture: &depth,
                    depth: Load::Clear(1.0),
                    stencil: Load::Clear(0),
                    layers: Layers::SINGLE,
                }),
                empty_size: None,
            });
            e.set_depth_stencil_state(&less);
            // column 0: a near blended quad, then a far one it occludes
            e.set_pipeline(pipes[0]);
            quad(e, 0.25, -1.0, -0.5, [1.0, 0.0, 0.2, 0.25]);
            quad(e, 0.75, -1.0, -0.5, [0.0, 1.0, 0.0, 1.0]);
            // column 1: red and alpha written only
            e.set_pipeline(pipes[1]);
            quad(e, 0.5, -0.5, 0.0, [1.0, 1.0, 1.0, 0.0]);
            // column 2: far blended, then near masked in front of it
            e.set_pipeline(pipes[0]);
            quad(e, 0.75, 0.0, 0.5, [0.0, 0.0, 1.0, 0.5]);
            e.set_pipeline(pipes[1]);
            quad(e, 0.25, 0.0, 0.5, [1.0, 1.0, 1.0, 1.0]);
            cb.commit();
            cb.wait().unwrap();
            [0, 1, 2, 3].map(|x| px(&color, x))
        };
        let t = std::time::Instant::now();
        let got = run([&specs[0], &specs[1]]);
        eprintln!(
            "first pass with the specialised pipelines: {:?}",
            t.elapsed()
        );
        let want = run([&classic[0], &classic[1]]);
        assert_eq!(want[0], [140, 38, 51, 255], "classic alpha blend");
        assert_eq!(want[1], [255, 51, 51, 0], "classic write mask");
        assert_eq!(want[3], [102, 51, 51, 255], "untouched");
        assert_eq!(got, want, "specialised pipelines on a classic encoder");
    }
}
