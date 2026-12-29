//! Protocol 1.22 `Ext::Upscale`: MetalFX upscaling of a game's frame (FSR 3.1 / DLSS front
//! ends in vmmate-d3d, docs/designs/metalfx-upscale.md).
//!
//! - One [`Ctx`] per front-end context id (an FFX context, an NGX feature): the temporal
//!   scaler's history belongs to it. A shape change (sizes, formats, flags) recreates the
//!   scaler with a reset; `Destroy` of the id drops it ([`Upscalers::forget`]).
//! - MetalFX writes private textures only; the game's output is usually shared storage, so
//!   the scaler writes the context's private image and a blit copies it into the output.
//! - The exposure (any float 1x1 texture, R channel) is copied into a 1x1 R16Float by a
//!   one-thread kernel: MetalFX reads only that format.
//! - Temporal unavailable (GPU, OS, an option this OS lacks, a format MetalFX refuses) falls
//!   back to the spatial scaler for that context, logged once: the game still gets an image.
//! - Every value is app-controlled: sizes, flags and floats are checked first (`BadValue`).

use crate::{ExecError, Executor};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use vmmate_gpucmd::cmd::{UpscaleParams, upscale_flags, upscale_kind};
use vmmate_metal::{
    ColorMode, ComputePipeline, FxCaps, PixelFormat, SpatialDesc, SpatialScaler, StorageMode,
    TemporalDesc, TemporalFrame, TemporalScaler, TexBox, Texture, TextureType, TextureUsage,
    fx_color_format_ok, fx_depth_format_ok, fx_motion_format_ok, fx_reactive_format_ok,
};

/// Contexts kept at most (a game creating contexts without destroying them).
const MAX_CONTEXTS: usize = 64;

/// Destroyed context ids remembered (oldest forgotten first): an upscale recorded before its
/// context's `Destroy` but executed after it is dropped instead of recreating the context
/// (review metalfx LOW-2: such leaks would fill [`MAX_CONTEXTS`]). Front-end ids come from
/// the recorder's never-reused object ids.
const MAX_DEAD: usize = 4096;

/// One front-end context's scalers and private output.
#[derive(Default)]
struct Ctx {
    temporal: Option<TemporalScaler>,
    spatial: Option<SpatialScaler>,
    /// The scaler's private output (format and size of the game's output).
    image: Option<Arc<Texture>>,
    /// Temporal failed for this context (logged once): spatial from now on.
    temporal_failed: bool,
}

/// The executor's upscalers.
#[derive(Default)]
pub(crate) struct Upscalers {
    contexts: HashMap<u32, Ctx>,
    caps: Option<FxCaps>,
    exposure_kernel: Option<ComputePipeline>,
    exposure: Option<Arc<Texture>>,
    /// Destroyed context ids ([`MAX_DEAD`]), as a set and in destruction order.
    dead: HashSet<u32>,
    dead_order: VecDeque<u32>,
    /// Upscales dropped because their context was destroyed.
    pub(crate) dropped: u64,
    /// Upscales encoded (temporal, spatial), for the stats line.
    pub(crate) temporal_frames: u64,
    pub(crate) spatial_frames: u64,
}

impl Upscalers {
    /// Drops context `id` (a `Destroy` of an id that is no object); whether it had scalers.
    /// The id is remembered as dead either way (a context destroyed before its first upscale
    /// executed has none yet).
    pub(crate) fn forget(&mut self, id: u32) -> bool {
        if id != 0 && self.dead.insert(id) {
            self.dead_order.push_back(id);
            while self.dead_order.len() > MAX_DEAD {
                if let Some(old) = self.dead_order.pop_front() {
                    self.dead.remove(&old);
                }
            }
        }
        self.contexts.remove(&id).is_some()
    }

    /// Whether context `id` was destroyed.
    pub(crate) fn is_dead(&self, id: u32) -> bool {
        self.dead.contains(&id)
    }

    fn caps(&mut self, device: &vmmate_metal::Device) -> FxCaps {
        *self.caps.get_or_insert_with(|| device.metalfx_caps())
    }
}

fn log_once(flag: &std::sync::atomic::AtomicBool, msg: &str) {
    if !flag.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!("vmmate-gpu: {msg}");
    }
}

/// Exposure formats the copy kernel reads (`texture2d<float>` needs a float color format).
fn exposure_format_ok(f: PixelFormat) -> bool {
    matches!(
        f,
        PixelFormat::R16Float
            | PixelFormat::R32Float
            | PixelFormat::Rg16Float
            | PixelFormat::Rg32Float
            | PixelFormat::Rgba16Float
            | PixelFormat::Rgba32Float
            | PixelFormat::Rg11b10Float
            | PixelFormat::Rgb9e5Float
    )
}

/// The spatial scaler's color handling for a format: float formats hold linear light.
fn color_mode(f: PixelFormat, hdr: bool) -> ColorMode {
    let float = matches!(
        f,
        PixelFormat::Rgba16Float
            | PixelFormat::Rgba32Float
            | PixelFormat::Rg11b10Float
            | PixelFormat::Rgb9e5Float
    );
    match (float, hdr) {
        (true, true) => ColorMode::Hdr,
        (true, false) => ColorMode::Linear,
        (false, _) => ColorMode::Perceptual,
    }
}

/// Checks the settings that do not need the textures; the render size (0 = the color
/// texture's) once the color size is known.
pub(crate) fn check_params(
    p: &UpscaleParams,
    color: (u32, u32),
) -> Result<(u32, u32), &'static str> {
    if p.kind != upscale_kind::SPATIAL && p.kind != upscale_kind::TEMPORAL {
        return Err("upscale kind");
    }
    if p.flags & !upscale_flags::ALL != 0 {
        return Err("upscale flags");
    }
    let floats = [
        p.jitter[0],
        p.jitter[1],
        p.motion_scale[0],
        p.motion_scale[1],
        p.pre_exposure,
    ];
    if floats.iter().any(|v| !v.is_finite())
        || p.jitter.iter().any(|v| v.abs() > 1.0)
        || p.pre_exposure <= 0.0
    {
        return Err("upscale jitter, motion scale or pre-exposure");
    }
    let render = match (p.render_width, p.render_height) {
        (0, 0) => color,
        (w, h) => (w, h),
    };
    if render.0 == 0 || render.1 == 0 || render.0 > color.0 || render.1 > color.1 {
        return Err("upscale render size");
    }
    Ok(render)
}

const EXPOSURE_MSL: &str = "#include <metal_stdlib>
using namespace metal;
kernel void exposure_copy(texture2d<float, access::read> src [[texture(0)]],
                          texture2d<half, access::write> dst [[texture(1)]]) {
    dst.write(half4(half(src.read(uint2(0, 0)).r), 0.0h, 0.0h, 1.0h), uint2(0, 0));
}
";

impl Executor {
    /// A 2D, single-sampled texture of an upscale (level 0 is used).
    fn upscale_texture(&self, op: u16, id: u32) -> Result<Arc<Texture>, ExecError> {
        let (t, _) = self.texture(op, id)?;
        if t.texture_type() != TextureType::D2 || t.samples() != 1 {
            return Err(ExecError::BadValue {
                op,
                what: "upscale textures must be 2D and single-sampled",
            });
        }
        Ok(t)
    }

    /// `Ext::Upscale`.
    pub(crate) fn upscale(
        &mut self,
        op: u16,
        context: u32,
        (color, depth, motion): (u32, u32, u32),
        (exposure, reactive, output): (u32, u32, u32),
        p: UpscaleParams,
    ) -> Result<(), ExecError> {
        static NO_TEMPORAL: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        let bad = |what| ExecError::BadValue { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        if context == 0 {
            return Err(bad("upscale context 0"));
        }
        if self.objects.contains_key(&context) {
            return Err(bad("upscale context names an object"));
        }
        // recorded before the context's Destroy, executed after it: nothing to upscale for
        if self.upscale.is_dead(context) {
            self.upscale.dropped += 1;
            return Ok(());
        }
        let color_t = self.upscale_texture(op, color)?;
        let out_t = self.upscale_texture(op, output)?;
        let input = (color_t.width(), color_t.height());
        let out_size = (out_t.width(), out_t.height());
        let render = check_params(&p, input).map_err(bad)?;
        let caps = self.upscale.caps(&self.device);
        if !self.upscale.contexts.contains_key(&context)
            && self.upscale.contexts.len() >= MAX_CONTEXTS
        {
            return Err(bad("too many upscale contexts"));
        }
        let flags = p.flags;
        let has = |f| flags & f != 0;
        let want_temporal = p.kind == upscale_kind::TEMPORAL && depth != 0 && motion != 0;
        // the GPU's temporal scale range (M1: about 1-2x; outside it, e.g. FSR's 3x Ultra
        // Performance, the spatial scaler serves the frame)
        let scale = out_size.0 as f32 / render.0.max(1) as f32;
        let in_range =
            scale >= caps.temporal_min_scale - 1.0e-3 && scale <= caps.temporal_max_scale + 1.0e-3;
        let temporal_ok = want_temporal
            && caps.temporal
            && in_range
            && (!has(upscale_flags::MOTION_OUTPUT_RES) || caps.output_res_motion)
            && !self
                .upscale
                .contexts
                .get(&context)
                .is_some_and(|c| c.temporal_failed);
        // the context's private image: the scaler's output, copied into the game's
        let format = out_t.format();
        let device = self.device.clone();
        let mut temporal_inputs = None;
        if temporal_ok {
            let depth_t = self.upscale_texture(op, depth)?;
            let motion_t = self.upscale_texture(op, motion)?;
            let reactive_t = if reactive != 0 && caps.reactive_mask {
                let r = self.upscale_texture(op, reactive)?;
                fx_reactive_format_ok(r.format()).then_some(r)
            } else {
                None
            };
            // an exposure the copy kernel cannot read as float is left out (MetalFX's 1.0)
            let exposure_t = if exposure != 0 && !has(upscale_flags::AUTO_EXPOSURE) {
                let e = self.upscale_texture(op, exposure)?;
                exposure_format_ok(e.format()).then_some(e)
            } else {
                None
            };
            // formats MetalFX refuses never reach a descriptor (an assert or an Objective-C
            // exception there would end the shared GPU host): spatial instead
            if fx_color_format_ok(color_t.format())
                && fx_color_format_ok(format)
                && fx_depth_format_ok(depth_t.format())
                && fx_motion_format_ok(motion_t.format())
            {
                temporal_inputs = Some((depth_t, motion_t, reactive_t, exposure_t));
            }
        }
        if want_temporal && temporal_inputs.is_none() {
            log_once(
                &NO_TEMPORAL,
                "MetalFX temporal upscaling unavailable for this input here: spatial upscaling instead",
            );
        }
        let mut encoded_temporal = false;
        if let Some((depth_t, motion_t, reactive_t, exposure_t)) = temporal_inputs {
            let desc = TemporalDesc {
                color: color_t.format(),
                depth: depth_t.format(),
                motion: motion_t.format(),
                output: format,
                reactive: reactive_t.as_ref().map(|r| r.format()),
                input,
                output_size: out_size,
                auto_exposure: has(upscale_flags::AUTO_EXPOSURE),
                dynamic: has(upscale_flags::DYNAMIC) || render != input,
                output_res_motion: has(upscale_flags::MOTION_OUTPUT_RES),
                jittered_motion: has(upscale_flags::MOTION_JITTERED),
            };
            let ctx = self.upscale.contexts.entry(context).or_default();
            let mut reset = has(upscale_flags::RESET);
            if ctx.temporal.as_ref().is_none_or(|s| *s.desc() != desc) {
                ctx.temporal = None;
                match TemporalScaler::new(&device, &desc) {
                    Ok(s) => ctx.temporal = Some(s),
                    Err(e) => {
                        eprintln!("vmmate-gpu: upscale context {context}: {e}; spatial instead");
                        ctx.temporal_failed = true;
                    }
                }
                reset = true;
            }
            if let Some(mut scaler) = ctx.temporal.take() {
                let usage = scaler.output_usage() | TextureUsage::SHADER_READ;
                let r = self.encode_temporal(
                    &mut scaler,
                    context,
                    (&color_t, &depth_t, &motion_t, reactive_t.as_deref()),
                    exposure_t.as_deref(),
                    (&out_t, usage),
                    (render, reset, &p),
                );
                if let Some(c) = self.upscale.contexts.get_mut(&context) {
                    c.temporal = Some(scaler);
                }
                r?;
                self.upscale.temporal_frames += 1;
                encoded_temporal = true;
            }
        }
        if !encoded_temporal {
            if !caps.spatial {
                return Err(ExecError::Unsupported {
                    op,
                    what: "MetalFX upscaling (not on this system)",
                });
            }
            if !fx_color_format_ok(color_t.format()) || !fx_color_format_ok(format) {
                return Err(bad("upscale color or output format"));
            }
            let desc = SpatialDesc {
                color: color_t.format(),
                output: format,
                input,
                output_size: out_size,
                mode: color_mode(color_t.format(), has(upscale_flags::HDR)),
            };
            let ctx = self.upscale.contexts.entry(context).or_default();
            if ctx.spatial.as_ref().is_none_or(|s| *s.desc() != desc) {
                ctx.spatial = Some(SpatialScaler::new(&device, &desc).map_err(metal)?);
            }
            let Some(mut scaler) = ctx.spatial.take() else {
                return Err(bad("upscale context"));
            };
            let usage = scaler.output_usage() | TextureUsage::SHADER_READ;
            let image = private_image(&device, &mut ctx.image, format, out_size, usage);
            let r = image.and_then(|image| {
                self.note_break(crate::tbdr::BreakCause::Other);
                scaler.encode(self.command_buffer(), &color_t, &image, render)?;
                Ok(image)
            });
            if let Some(c) = self.upscale.contexts.get_mut(&context) {
                c.spatial = Some(scaler);
            }
            let image = r.map_err(metal)?;
            self.copy_upscaled(op, &image, &out_t)?;
            self.upscale.spatial_frames += 1;
        }
        self.bind.encoder_changed();
        Ok(())
    }

    /// One temporal upscale with `scaler` (taken out of its context while it encodes).
    #[allow(
        clippy::too_many_arguments,
        reason = "the scaler's inputs, grouped as MetalFX takes them"
    )]
    fn encode_temporal(
        &mut self,
        scaler: &mut TemporalScaler,
        context: u32,
        (color, depth, motion, reactive): (&Texture, &Texture, &Texture, Option<&Texture>),
        exposure: Option<&Texture>,
        (out, usage): (&Texture, TextureUsage),
        (render, reset, p): ((u32, u32), bool, &UpscaleParams),
    ) -> Result<(), ExecError> {
        let op = vmmate_gpucmd::cmd::op::UPSCALE;
        let metal = |msg| ExecError::Metal { op, msg };
        let device = self.device.clone();
        let image = {
            let Some(ctx) = self.upscale.contexts.get_mut(&context) else {
                return Err(ExecError::BadValue {
                    op,
                    what: "upscale context",
                });
            };
            private_image(
                &device,
                &mut ctx.image,
                out.format(),
                (out.width(), out.height()),
                usage,
            )
            .map_err(metal)?
        };
        // exposure: texel (0, 0)'s R into the 1x1 R16Float MetalFX reads
        let exposure_r16 = match exposure {
            Some(e) if e.format() == PixelFormat::R16Float => None,
            Some(e) if exposure_format_ok(e.format()) => {
                Some(self.exposure_copy(e).map_err(metal)?)
            }
            Some(_) => None,
            None => None,
        };
        let exposure = match exposure {
            Some(e) if e.format() == PixelFormat::R16Float => Some(e),
            Some(_) => exposure_r16.as_deref(),
            None => None,
        };
        let has = |f| p.flags & f != 0;
        let frame = TemporalFrame {
            color,
            depth,
            motion,
            output: &image,
            exposure,
            reactive,
            content: render,
            jitter: (p.jitter[0], p.jitter[1]),
            motion_scale: (p.motion_scale[0], p.motion_scale[1]),
            pre_exposure: p.pre_exposure,
            reset,
            depth_reversed: has(upscale_flags::DEPTH_REVERSED),
        };
        scaler.check(&frame).map_err(metal)?;
        self.note_break(crate::tbdr::BreakCause::Other);
        scaler
            .encode(self.command_buffer(), &frame)
            .map_err(metal)?;
        self.copy_upscaled(op, &image, out)
    }

    /// Copies the scaler's private image into the game's output (same format and size).
    fn copy_upscaled(&mut self, op: u16, image: &Texture, out: &Texture) -> Result<(), ExecError> {
        let (w, h) = (image.width(), image.height());
        let b: TexBox = ((0, 0, 0), (w, h, 1));
        self.note_break(crate::tbdr::BreakCause::CopyBlit);
        self.command_buffer()
            .blit()
            .copy_texture(image, (0, 0), b, out, (0, 0), (0, 0, 0))
            .map_err(|msg| ExecError::Metal { op, msg })
    }

    /// The exposure's R (texel 0, 0) in the executor's 1x1 R16Float; `src` must be a float
    /// color format ([`exposure_format_ok`]: the kernel binds it as `texture2d<float>`).
    fn exposure_copy(&mut self, src: &Texture) -> Result<Arc<Texture>, String> {
        if !exposure_format_ok(src.format()) {
            return Err(format!("upscale exposure format {:?}", src.format()));
        }
        if self.upscale.exposure_kernel.is_none() {
            let lib = self.device.compile(EXPOSURE_MSL)?;
            let k = self
                .device
                .new_compute_pipeline(&lib.function("exposure_copy")?)?;
            self.upscale.exposure_kernel = Some(k);
        }
        if self.upscale.exposure.is_none() {
            let t = self.device.new_texture_2d(
                PixelFormat::R16Float,
                1,
                1,
                TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE,
                StorageMode::Private,
            )?;
            self.upscale.exposure = Some(Arc::new(t));
        }
        let (Some(k), Some(dst)) = (
            self.upscale.exposure_kernel.take(),
            self.upscale.exposure.clone(),
        ) else {
            return Err("exposure kernel".into());
        };
        self.note_break(crate::tbdr::BreakCause::Compute);
        let e = self.command_buffer().compute();
        e.set_pipeline(&k);
        e.set_texture(0, src);
        e.set_texture(1, &dst);
        e.dispatch((1, 1, 1), (1, 1, 1));
        self.upscale.exposure_kernel = Some(k);
        self.bind.encoder_changed();
        Ok(dst)
    }
}

/// `slot`'s private image, (re)made for `format` / `size` / `usage`.
fn private_image(
    device: &vmmate_metal::Device,
    slot: &mut Option<Arc<Texture>>,
    format: PixelFormat,
    size: (u32, u32),
    usage: TextureUsage,
) -> Result<Arc<Texture>, String> {
    if let Some(t) = slot.as_ref()
        && t.format() == format
        && (t.width(), t.height()) == size
        && t.usage().contains(usage)
    {
        return Ok(t.clone());
    }
    let t = Arc::new(device.new_texture_2d(format, size.0, size.1, usage, StorageMode::Private)?);
    *slot = Some(t.clone());
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> UpscaleParams {
        UpscaleParams {
            kind: upscale_kind::TEMPORAL,
            render_width: 0,
            render_height: 0,
            jitter: [0.25, -0.25],
            motion_scale: [1.0, 1.0],
            pre_exposure: 1.0,
            flags: upscale_flags::RESET,
        }
    }

    #[test]
    fn app_values_are_checked() {
        assert_eq!(check_params(&params(), (1280, 720)), Ok((1280, 720)));
        let mut p = params();
        p.render_width = 1000;
        p.render_height = 500;
        assert_eq!(check_params(&p, (1280, 720)), Ok((1000, 500)));
        p.render_width = 1281;
        assert!(check_params(&p, (1280, 720)).is_err());
        p.render_width = 0;
        p.render_height = 10;
        assert!(
            check_params(&p, (1280, 720)).is_err(),
            "half-zero render size"
        );
        let mut p = params();
        p.kind = 7;
        assert!(check_params(&p, (8, 8)).is_err());
        let mut p = params();
        p.flags = 1 << 30;
        assert!(check_params(&p, (8, 8)).is_err());
        for (j, m, e) in [
            ([f32::NAN, 0.0], [1.0, 1.0], 1.0),
            ([2.0, 0.0], [1.0, 1.0], 1.0),
            ([0.0, 0.0], [f32::INFINITY, 1.0], 1.0),
            ([0.0, 0.0], [1.0, 1.0], 0.0),
        ] {
            let mut p = params();
            p.jitter = j;
            p.motion_scale = m;
            p.pre_exposure = e;
            assert!(check_params(&p, (8, 8)).is_err(), "{j:?} {m:?} {e}");
        }
    }

    #[test]
    fn destroyed_contexts_stay_dead() {
        let mut u = Upscalers::default();
        u.contexts.insert(5, Ctx::default());
        assert!(u.forget(5) && u.is_dead(5));
        // destroyed before its first upscale ran: no scalers, still dead
        assert!(!u.forget(6) && u.is_dead(6));
        assert!(!u.is_dead(7));
        // bounded: the oldest ids are forgotten first
        for id in 100..100 + MAX_DEAD as u32 {
            u.forget(id);
        }
        assert!(!u.is_dead(5) && u.is_dead(100) && u.dead.len() == MAX_DEAD);
        assert_eq!(u.dead_order.len(), MAX_DEAD);
    }

    #[test]
    fn exposure_reads_float_formats_only() {
        assert!(exposure_format_ok(PixelFormat::R32Float));
        assert!(exposure_format_ok(PixelFormat::Rgba16Float));
        for f in [
            PixelFormat::R32Uint,
            PixelFormat::R8Unorm,
            PixelFormat::Depth32Float,
            PixelFormat::Bc6hRgbFloat,
        ] {
            assert!(!exposure_format_ok(f), "{f:?}");
        }
    }

    #[test]
    fn jitter_conventions_agree_with_the_metal_crate() {
        assert_eq!(
            vmmate_upscale::METALFX_JITTER_SIGN,
            vmmate_metal::METALFX_JITTER_SIGN
        );
    }

    #[test]
    fn float_formats_filter_in_linear_light() {
        assert_eq!(
            color_mode(PixelFormat::Rgba16Float, false),
            ColorMode::Linear
        );
        assert_eq!(color_mode(PixelFormat::Rgba16Float, true), ColorMode::Hdr);
        assert_eq!(
            color_mode(PixelFormat::Bgra8Unorm, true),
            ColorMode::Perceptual
        );
    }
}
