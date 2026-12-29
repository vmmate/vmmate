//! MetalFX upscalers (docs/designs/metalfx-upscale.md): `MTLFXSpatialScaler` (macOS 13+, every
//! Apple GPU) and `MTLFXTemporalScaler` (macOS 13+, `supportsDevice:` per GPU), driven through the
//! Objective-C runtime like the rest of this crate.
//!
//! MetalFX is loaded at run time (`dlopen` of the system framework on first use), not linked:
//! the executor (winemagic.so) keeps loading on a system or a GPU without it, and every newer
//! option (reactive mask 14.4, dynamic content scale 14, output-resolution and jittered motion
//! vectors 27, the denoised scaler and the frame interpolator 26) is asked for with
//! `respondsToSelector:` / `supportsDevice:` instead of assumed from the OS we build on.
//!
//! Conventions (MetalFX's, which the front ends in vmmate-upscale convert to):
//! - motion vectors, times `motion_scale`, are input pixels pointing from the current
//!   pixel to where it was in the previous frame, y down (an object moving +10 px has -10);
//! - `jitter` is the sample offset in input pixels, as MetalFX defines it
//!   ([`METALFX_JITTER_SIGN`] relates it to the offset the game applied);
//! - the output texture must be private storage with [`TemporalScaler::output_usage`].

use crate::{Device, Id, Pool, Sel, Texture, TextureUsage, release};
use std::ffi::{c_char, c_void};

/// MetalFX's `jitterOffset` is the game's applied sample offset times this. Pinned by the GPU
/// test `temporal_jitter_sign_is_pinned`, which renders a jittered scene and keeps the sign
/// that converges to the reference (the other ghosts by twice the jitter).
pub const METALFX_JITTER_SIGN: f32 = -1.0;

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
}

/// Loads MetalFX once; whether it is there (macOS 13+).
fn loaded() -> bool {
    static LOADED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LOADED.get_or_init(|| {
        const RTLD_LAZY: i32 = 1;
        // SAFETY: NUL-terminated path of a system framework; the handle is kept for the
        // process (never dlclosed: its classes register with the Objective-C runtime).
        let h = unsafe {
            dlopen(
                c"/System/Library/Frameworks/MetalFX.framework/MetalFX".as_ptr(),
                RTLD_LAZY,
            )
        };
        !h.is_null()
    })
}

/// An Objective-C class that may be missing (nil): MetalFX classes before the framework
/// loads, or classes newer than the running system.
fn optional_class(name: &str) -> Id {
    if !loaded() {
        return std::ptr::null_mut();
    }
    crate::class(name)
}

fn responds(obj: Id, selector: Sel) -> bool {
    if obj.is_null() {
        return false;
    }
    let f = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
    // SAFETY: -[NSObject respondsToSelector:] (also answers class methods on a class object).
    unsafe { f(obj, sel!("respondsToSelector:"), selector) }
}

fn instances_respond(cls: Id, selector: Sel) -> bool {
    if cls.is_null() {
        return false;
    }
    let f = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
    // SAFETY: +[NSObject instancesRespondToSelector:] on a live class.
    unsafe { f(cls, sel!("instancesRespondToSelector:"), selector) }
}

fn class_supports_device(cls: Id, device: &Device) -> bool {
    if cls.is_null() || !responds(cls, sel!("supportsDevice:")) {
        return false;
    }
    let f = msg!(unsafe extern "C" fn(Id, Sel, Id) -> bool);
    // SAFETY: +supportsDevice: (MetalFX descriptor classes) with a live MTLDevice.
    unsafe { f(cls, sel!("supportsDevice:"), device.raw()) }
}

/// What MetalFX offers on this system and GPU ([`Device::metalfx_caps`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FxCaps {
    pub spatial: bool,
    pub temporal: bool,
    /// The temporal scaler's supported output/input ratio range (`supportedInputContent*Scale`,
    /// macOS 14+; 1.0-2.0 assumed before).
    pub temporal_min_scale: f32,
    pub temporal_max_scale: f32,
    /// `reactiveMaskTexture` (macOS 14.4+).
    pub reactive_mask: bool,
    /// Motion vectors at output resolution (macOS 27+).
    pub output_res_motion: bool,
    /// Motion vectors that include the jitter (macOS 27+).
    pub jittered_motion: bool,
    /// `MTLFXTemporalDenoisedScaler` (macOS 26+; detected only).
    pub denoised: bool,
    /// `MTLFXFrameInterpolator` (macOS 26+; detected only).
    pub frame_interpolation: bool,
}

impl FxCaps {
    /// Nothing (no MetalFX).
    pub const NONE: FxCaps = FxCaps {
        spatial: false,
        temporal: false,
        temporal_min_scale: 1.0,
        temporal_max_scale: 1.0,
        reactive_mask: false,
        output_res_motion: false,
        jittered_motion: false,
        denoised: false,
        frame_interpolation: false,
    };
}

impl Device {
    /// MetalFX's capabilities here, asked at run time (M1 baseline: spatial everywhere MetalFX
    /// exists; temporal and its options per GPU and OS). A few class queries: keep the result.
    pub fn metalfx_caps(&self) -> FxCaps {
        let _pool = Pool::new();
        let spatial_cls = optional_class("MTLFXSpatialScalerDescriptor");
        let temporal_cls = optional_class("MTLFXTemporalScalerDescriptor");
        let spatial = class_supports_device(spatial_cls, self);
        let temporal = class_supports_device(temporal_cls, self);
        let (mut min, mut max) = (1.0f32, 2.0f32);
        if temporal
            && responds(
                temporal_cls,
                sel!("supportedInputContentMinScaleForDevice:"),
            )
        {
            let f = msg!(unsafe extern "C" fn(Id, Sel, Id) -> f32);
            // SAFETY: class methods returning float (macOS 14+, checked above), live device.
            unsafe {
                min = f(
                    temporal_cls,
                    sel!("supportedInputContentMinScaleForDevice:"),
                    self.raw(),
                );
                max = f(
                    temporal_cls,
                    sel!("supportedInputContentMaxScaleForDevice:"),
                    self.raw(),
                );
            }
            if !(min.is_finite() && max.is_finite() && min >= 1.0 && max >= min) {
                (min, max) = (1.0, 2.0);
            }
        }
        FxCaps {
            spatial,
            temporal,
            temporal_min_scale: min,
            temporal_max_scale: max,
            reactive_mask: temporal
                && instances_respond(temporal_cls, sel!("setReactiveMaskTextureEnabled:")),
            output_res_motion: temporal
                && instances_respond(
                    temporal_cls,
                    sel!("setOutputResolutionMotionVectorsEnabled:"),
                ),
            jittered_motion: temporal
                && instances_respond(temporal_cls, sel!("setJitteredMotionVectorsEnabled:")),
            denoised: class_supports_device(
                optional_class("MTLFXTemporalDenoisedScalerDescriptor"),
                self,
            ),
            frame_interpolation: class_supports_device(
                optional_class("MTLFXFrameInterpolatorDescriptor"),
                self,
            ),
        }
    }
}

/// `MTLFXSpatialScalerColorProcessingMode`: how the spatial scaler treats color values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorMode {
    /// sRGB-encoded or otherwise perceptual values (8-bit swap chains).
    Perceptual = 0,
    /// Linear light in [0, 1].
    Linear = 1,
    /// Linear light above 1 (HDR, float formats).
    Hdr = 2,
}

/// A spatial scaler's fixed settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpatialDesc {
    pub color: crate::PixelFormat,
    pub output: crate::PixelFormat,
    pub input: (u32, u32),
    pub output_size: (u32, u32),
    pub mode: ColorMode,
}

fn new_descriptor(cls: Id) -> Result<Id, String> {
    if cls.is_null() {
        return Err("MetalFX is not available on this system".into());
    }
    let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    // SAFETY: +new on a live NSObject subclass: a +1 instance or nil.
    let d = unsafe { new(cls, sel!("new")) };
    if d.is_null() {
        return Err("MetalFX descriptor allocation failed".into());
    }
    Ok(d)
}

fn set_usize(obj: Id, s: Sel, v: usize) {
    let f = msg!(unsafe extern "C" fn(Id, Sel, usize));
    // SAFETY: an NSUInteger / NSInteger / MTLPixelFormat property setter of a live object.
    unsafe { f(obj, s, v) }
}

fn set_bool(obj: Id, s: Sel, v: bool) {
    let f = msg!(unsafe extern "C" fn(Id, Sel, bool));
    // SAFETY: a BOOL property setter of a live object.
    unsafe { f(obj, s, v) }
}

fn set_f32(obj: Id, s: Sel, v: f32) {
    let f = msg!(unsafe extern "C" fn(Id, Sel, f32));
    // SAFETY: a float property setter of a live object (float arguments go in FP registers
    // on arm64 and x86_64 alike; objc_msgSend leaves them untouched).
    unsafe { f(obj, s, v) }
}

fn set_obj(obj: Id, s: Sel, v: Id) {
    let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
    // SAFETY: a retain property setter of a live object with nil or a live object.
    unsafe { f(obj, s, v) }
}

fn get_usage(obj: Id, s: Sel) -> TextureUsage {
    let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
    // SAFETY: a readonly MTLTextureUsage (NSUInteger) property of a live scaler.
    TextureUsage(unsafe { f(obj, s) })
}

/// Color and output formats the scalers are created with (review metalfx MED-2: MetalFX asserts
/// or raises an Objective-C exception on a format it refuses, which would end the GPU host every
/// process shares, so only formats MetalFX documents for color are passed to it): 8-bit unorm
/// (plain and sRGB), 10-bit, packed float, half and float RGBA.
pub fn color_format_ok(f: crate::PixelFormat) -> bool {
    use crate::PixelFormat::*;
    matches!(
        f,
        Rgba8Unorm
            | Rgba8UnormSrgb
            | Bgra8Unorm
            | Bgra8UnormSrgb
            | Rgb10a2Unorm
            | Bgr10a2Unorm
            | Rg11b10Float
            | Rgba16Float
            | Rgba32Float
    )
}

/// Depth formats the temporal scaler is created with.
pub fn depth_format_ok(f: crate::PixelFormat) -> bool {
    use crate::PixelFormat::*;
    matches!(
        f,
        Depth32Float | Depth16Unorm | Depth32FloatStencil8 | R32Float | R16Float
    )
}

/// Motion vector formats the temporal scaler is created with (two float channels).
pub fn motion_format_ok(f: crate::PixelFormat) -> bool {
    matches!(
        f,
        crate::PixelFormat::Rg16Float | crate::PixelFormat::Rg32Float
    )
}

/// Reactive mask formats the temporal scaler is created with.
pub fn reactive_format_ok(f: crate::PixelFormat) -> bool {
    matches!(
        f,
        crate::PixelFormat::R8Unorm | crate::PixelFormat::R16Float
    )
}

fn check_size((w, h): (u32, u32), what: &str) -> Result<(), String> {
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return Err(format!("MetalFX {what} size {w}x{h}"));
    }
    Ok(())
}

/// `MTLFXSpatialScaler`: color only, any Apple GPU.
pub struct SpatialScaler {
    raw: Id,
    desc: SpatialDesc,
}

// SAFETY: a MetalFX scaler is used from one thread at a time (`&mut self` to encode) and may
// move between threads, like a command buffer.
unsafe impl Send for SpatialScaler {}

impl Drop for SpatialScaler {
    fn drop(&mut self) {
        release(self.raw);
    }
}

impl SpatialScaler {
    pub fn new(device: &Device, d: &SpatialDesc) -> Result<SpatialScaler, String> {
        check_size(d.input, "input")?;
        check_size(d.output_size, "output")?;
        if !color_format_ok(d.color) || !color_format_ok(d.output) {
            return Err(format!(
                "MetalFX spatial formats {:?} -> {:?} not supported",
                d.color, d.output
            ));
        }
        let _pool = Pool::new();
        let desc = new_descriptor(optional_class("MTLFXSpatialScalerDescriptor"))?;
        set_usize(desc, sel!("setColorTextureFormat:"), d.color as usize);
        set_usize(desc, sel!("setOutputTextureFormat:"), d.output as usize);
        set_usize(desc, sel!("setInputWidth:"), d.input.0 as usize);
        set_usize(desc, sel!("setInputHeight:"), d.input.1 as usize);
        set_usize(desc, sel!("setOutputWidth:"), d.output_size.0 as usize);
        set_usize(desc, sel!("setOutputHeight:"), d.output_size.1 as usize);
        set_usize(desc, sel!("setColorProcessingMode:"), d.mode as usize);
        let make = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        // SAFETY: -newSpatialScalerWithDevice: returns a +1 scaler or nil.
        let raw = unsafe { make(desc, sel!("newSpatialScalerWithDevice:"), device.raw()) };
        release(desc);
        if raw.is_null() {
            return Err(format!("MetalFX refused a spatial scaler for {d:?}"));
        }
        Ok(SpatialScaler { raw, desc: *d })
    }

    pub fn desc(&self) -> &SpatialDesc {
        &self.desc
    }

    /// Usage bits the input texture needs.
    pub fn color_usage(&self) -> TextureUsage {
        get_usage(self.raw, sel!("colorTextureUsage"))
    }

    /// Usage bits the output texture needs (it must also be private storage).
    pub fn output_usage(&self) -> TextureUsage {
        get_usage(self.raw, sel!("outputTextureUsage"))
    }

    /// Upscales the top-left `content` of `color` into `output`. Ends the open encoder.
    pub fn encode(
        &mut self,
        cb: &mut crate::CommandBuffer,
        color: &Texture,
        output: &Texture,
        content: (u32, u32),
    ) -> Result<(), String> {
        let d = &self.desc;
        if color.format() != d.color || (color.width(), color.height()) != d.input {
            return Err("spatial scaler input does not match its descriptor".into());
        }
        if output.format() != d.output || (output.width(), output.height()) != d.output_size {
            return Err("spatial scaler output does not match its descriptor".into());
        }
        if output.storage() != crate::StorageMode::Private {
            return Err("spatial scaler output must be private storage".into());
        }
        if content.0 == 0 || content.1 == 0 || content.0 > d.input.0 || content.1 > d.input.1 {
            return Err(format!("spatial scaler content {content:?}"));
        }
        assert!(!cb.committed, "encoding into a committed command buffer");
        cb.end_encoding();
        cb.opaque_begin(&[color], &[output]);
        let _pool = Pool::new();
        set_usize(self.raw, sel!("setInputContentWidth:"), content.0 as usize);
        set_usize(self.raw, sel!("setInputContentHeight:"), content.1 as usize);
        set_obj(self.raw, sel!("setColorTexture:"), color.raw());
        set_obj(self.raw, sel!("setOutputTexture:"), output.raw());
        let enc = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -encodeToCommandBuffer: on a live scaler whose textures match its
        // descriptor (checked above), with a live uncommitted command buffer and no open
        // encoder.
        unsafe { enc(self.raw, sel!("encodeToCommandBuffer:"), cb.raw) };
        cb.opaque_end(&[color], &[output]);
        // the command buffer retains what it uses; the scaler need not keep the textures
        set_obj(self.raw, sel!("setColorTexture:"), std::ptr::null_mut());
        set_obj(self.raw, sel!("setOutputTexture:"), std::ptr::null_mut());
        Ok(())
    }
}

/// A temporal scaler's fixed settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TemporalDesc {
    pub color: crate::PixelFormat,
    pub depth: crate::PixelFormat,
    pub motion: crate::PixelFormat,
    pub output: crate::PixelFormat,
    /// The reactive mask's format (None: no mask; needs [`FxCaps::reactive_mask`]).
    pub reactive: Option<crate::PixelFormat>,
    pub input: (u32, u32),
    pub output_size: (u32, u32),
    pub auto_exposure: bool,
    /// Per-frame content sizes smaller than `input` (dynamic resolution).
    pub dynamic: bool,
    /// Motion vectors at output resolution (needs [`FxCaps::output_res_motion`]).
    pub output_res_motion: bool,
    /// Motion vectors include the jitter (needs [`FxCaps::jittered_motion`]).
    pub jittered_motion: bool,
}

/// One temporal upscale's inputs.
pub struct TemporalFrame<'a> {
    pub color: &'a Texture,
    pub depth: &'a Texture,
    pub motion: &'a Texture,
    pub output: &'a Texture,
    /// 1x1 R16Float, R channel = exposure (ignored with auto exposure).
    pub exposure: Option<&'a Texture>,
    pub reactive: Option<&'a Texture>,
    /// The rendered part of the input textures (top-left).
    pub content: (u32, u32),
    /// MetalFX's jitter offset in input pixels.
    pub jitter: (f32, f32),
    pub motion_scale: (f32, f32),
    pub pre_exposure: f32,
    pub reset: bool,
    pub depth_reversed: bool,
}

/// `MTLFXTemporalScaler`: color + depth + motion vectors, accumulated over frames.
pub struct TemporalScaler {
    raw: Id,
    desc: TemporalDesc,
    caps: FxCaps,
}

// SAFETY: as SpatialScaler.
unsafe impl Send for TemporalScaler {}

impl Drop for TemporalScaler {
    fn drop(&mut self) {
        release(self.raw);
    }
}

impl TemporalScaler {
    pub fn new(device: &Device, d: &TemporalDesc) -> Result<TemporalScaler, String> {
        check_size(d.input, "input")?;
        check_size(d.output_size, "output")?;
        if !color_format_ok(d.color)
            || !color_format_ok(d.output)
            || !depth_format_ok(d.depth)
            || !motion_format_ok(d.motion)
            || d.reactive.is_some_and(|f| !reactive_format_ok(f))
        {
            return Err(format!(
                "MetalFX temporal formats not supported: color {:?}, depth {:?}, motion {:?}, \
                 output {:?}, reactive {:?}",
                d.color, d.depth, d.motion, d.output, d.reactive
            ));
        }
        let caps = device.metalfx_caps();
        if !caps.temporal {
            return Err("MetalFX temporal scaling is not supported on this GPU or system".into());
        }
        if d.reactive.is_some() && !caps.reactive_mask {
            return Err("MetalFX reactive masks need macOS 14.4".into());
        }
        if d.output_res_motion && !caps.output_res_motion {
            return Err("output-resolution motion vectors need macOS 27".into());
        }
        let _pool = Pool::new();
        let desc = new_descriptor(optional_class("MTLFXTemporalScalerDescriptor"))?;
        set_usize(desc, sel!("setColorTextureFormat:"), d.color as usize);
        set_usize(desc, sel!("setDepthTextureFormat:"), d.depth as usize);
        set_usize(desc, sel!("setMotionTextureFormat:"), d.motion as usize);
        set_usize(desc, sel!("setOutputTextureFormat:"), d.output as usize);
        set_usize(desc, sel!("setInputWidth:"), d.input.0 as usize);
        set_usize(desc, sel!("setInputHeight:"), d.input.1 as usize);
        set_usize(desc, sel!("setOutputWidth:"), d.output_size.0 as usize);
        set_usize(desc, sel!("setOutputHeight:"), d.output_size.1 as usize);
        set_bool(desc, sel!("setAutoExposureEnabled:"), d.auto_exposure);
        if d.dynamic {
            set_bool(desc, sel!("setInputContentPropertiesEnabled:"), true);
            set_f32(
                desc,
                sel!("setInputContentMinScale:"),
                caps.temporal_min_scale,
            );
            set_f32(
                desc,
                sel!("setInputContentMaxScale:"),
                caps.temporal_max_scale,
            );
        }
        if let Some(f) = d.reactive {
            set_bool(desc, sel!("setReactiveMaskTextureEnabled:"), true);
            set_usize(desc, sel!("setReactiveMaskTextureFormat:"), f as usize);
        }
        if d.output_res_motion {
            set_bool(desc, sel!("setOutputResolutionMotionVectorsEnabled:"), true);
        }
        if d.jittered_motion && caps.jittered_motion {
            set_bool(desc, sel!("setJitteredMotionVectorsEnabled:"), true);
        }
        let make = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        // SAFETY: -newTemporalScalerWithDevice: returns a +1 scaler or nil.
        let raw = unsafe { make(desc, sel!("newTemporalScalerWithDevice:"), device.raw()) };
        release(desc);
        if raw.is_null() {
            return Err(format!("MetalFX refused a temporal scaler for {d:?}"));
        }
        Ok(TemporalScaler {
            raw,
            desc: *d,
            caps,
        })
    }

    pub fn desc(&self) -> &TemporalDesc {
        &self.desc
    }

    /// Whether the jitter is subtracted from the motion vectors by MetalFX itself.
    pub fn cancels_jitter(&self) -> bool {
        self.desc.jittered_motion && self.caps.jittered_motion
    }

    pub fn color_usage(&self) -> TextureUsage {
        get_usage(self.raw, sel!("colorTextureUsage"))
    }

    pub fn depth_usage(&self) -> TextureUsage {
        get_usage(self.raw, sel!("depthTextureUsage"))
    }

    pub fn motion_usage(&self) -> TextureUsage {
        get_usage(self.raw, sel!("motionTextureUsage"))
    }

    /// Usage bits the output texture needs (it must also be private storage).
    pub fn output_usage(&self) -> TextureUsage {
        get_usage(self.raw, sel!("outputTextureUsage"))
    }

    /// Checks `f` against the descriptor (formats, sizes, content, storage, finite floats).
    pub fn check(&self, f: &TemporalFrame<'_>) -> Result<(), String> {
        let d = &self.desc;
        let size = |t: &Texture| (t.width(), t.height());
        if f.color.format() != d.color || size(f.color) != d.input {
            return Err("temporal color does not match the scaler".into());
        }
        if f.depth.format() != d.depth || size(f.depth) != d.input {
            return Err("temporal depth does not match the scaler".into());
        }
        let motion_size = if d.output_res_motion {
            d.output_size
        } else {
            d.input
        };
        if f.motion.format() != d.motion || size(f.motion) != motion_size {
            return Err("temporal motion vectors do not match the scaler".into());
        }
        if f.output.format() != d.output || size(f.output) != d.output_size {
            return Err("temporal output does not match the scaler".into());
        }
        if f.output.storage() != crate::StorageMode::Private {
            return Err("temporal output must be private storage".into());
        }
        match (d.reactive, f.reactive) {
            (Some(fmt), Some(r)) if r.format() == fmt && size(r) == d.input => {}
            (None, None) | (Some(_), None) => {}
            _ => return Err("temporal reactive mask does not match the scaler".into()),
        }
        if let Some(e) = f.exposure
            && e.format() != crate::PixelFormat::R16Float
        {
            return Err("temporal exposure must be R16Float".into());
        }
        let (cw, ch) = f.content;
        if cw == 0 || ch == 0 || cw > d.input.0 || ch > d.input.1 {
            return Err(format!("temporal content {:?}", f.content));
        }
        if !d.dynamic && f.content != d.input {
            return Err("temporal content smaller than the input needs a dynamic scaler".into());
        }
        if d.dynamic {
            let scale = d.output_size.0 as f32 / cw as f32;
            let slack = 1.0e-3;
            if scale < self.caps.temporal_min_scale - slack
                || scale > self.caps.temporal_max_scale + slack
            {
                return Err(format!("temporal scale {scale} outside the GPU's range"));
            }
        }
        let floats = [
            f.jitter.0,
            f.jitter.1,
            f.motion_scale.0,
            f.motion_scale.1,
            f.pre_exposure,
        ];
        if floats.iter().any(|v| !v.is_finite())
            || f.jitter.0.abs() > 1.0
            || f.jitter.1.abs() > 1.0
            || f.pre_exposure <= 0.0
        {
            return Err("temporal jitter, motion scale or pre-exposure out of range".into());
        }
        Ok(())
    }

    /// Upscales one frame into `f.output`. Ends the open encoder.
    pub fn encode(
        &mut self,
        cb: &mut crate::CommandBuffer,
        f: &TemporalFrame<'_>,
    ) -> Result<(), String> {
        self.check(f)?;
        assert!(!cb.committed, "encoding into a committed command buffer");
        cb.end_encoding();
        cb.opaque_begin(&[f.color, f.depth, f.motion], &[f.output]);
        let _pool = Pool::new();
        let s = self.raw;
        set_obj(s, sel!("setColorTexture:"), f.color.raw());
        set_obj(s, sel!("setDepthTexture:"), f.depth.raw());
        set_obj(s, sel!("setMotionTexture:"), f.motion.raw());
        set_obj(s, sel!("setOutputTexture:"), f.output.raw());
        set_obj(
            s,
            sel!("setExposureTexture:"),
            f.exposure.map_or(std::ptr::null_mut(), Texture::raw),
        );
        if self.desc.reactive.is_some() {
            set_obj(
                s,
                sel!("setReactiveMaskTexture:"),
                f.reactive.map_or(std::ptr::null_mut(), Texture::raw),
            );
        }
        set_usize(s, sel!("setInputContentWidth:"), f.content.0 as usize);
        set_usize(s, sel!("setInputContentHeight:"), f.content.1 as usize);
        set_f32(s, sel!("setJitterOffsetX:"), f.jitter.0);
        set_f32(s, sel!("setJitterOffsetY:"), f.jitter.1);
        set_f32(s, sel!("setMotionVectorScaleX:"), f.motion_scale.0);
        set_f32(s, sel!("setMotionVectorScaleY:"), f.motion_scale.1);
        set_f32(s, sel!("setPreExposure:"), f.pre_exposure);
        set_bool(s, sel!("setReset:"), f.reset);
        set_bool(s, sel!("setDepthReversed:"), f.depth_reversed);
        let enc = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -encodeToCommandBuffer: on a live scaler whose inputs were checked against
        // its descriptor, with a live uncommitted command buffer and no open encoder.
        unsafe { enc(s, sel!("encodeToCommandBuffer:"), cb.raw) };
        cb.opaque_end(&[f.color, f.depth, f.motion], &[f.output]);
        for p in [
            sel!("setColorTexture:"),
            sel!("setDepthTexture:"),
            sel!("setMotionTexture:"),
            sel!("setOutputTexture:"),
            sel!("setExposureTexture:"),
        ] {
            set_obj(s, p, std::ptr::null_mut());
        }
        if self.desc.reactive.is_some() {
            set_obj(s, sel!("setReactiveMaskTexture:"), std::ptr::null_mut());
        }
        Ok(())
    }
}

/// A frame interpolator's fixed settings (`MTLFXFrameInterpolator`, macOS 26+; no scaler:
/// color, motion and depth at the output size).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameInterpolatorDesc {
    pub color: crate::PixelFormat,
    pub output: crate::PixelFormat,
    pub depth: crate::PixelFormat,
    pub motion: crate::PixelFormat,
    pub size: (u32, u32),
}

/// One interpolation's inputs: the image between `prev` and `color` goes to `output`.
pub struct InterpolatorFrame<'a> {
    pub color: &'a Texture,
    pub prev: &'a Texture,
    pub depth: &'a Texture,
    /// Current -> previous, in pixels (MetalFX's convention, as the temporal scaler's).
    pub motion: &'a Texture,
    pub output: &'a Texture,
    /// Seconds between the two rendered images.
    pub delta_time: f32,
    pub reset: bool,
    /// `depth` holds near at 1 and far at 0 (reversed Z).
    pub depth_reversed: bool,
}

/// `MTLFXFrameInterpolator` (macOS 26+, [`FxCaps::frame_interpolation`]): an image between
/// two rendered ones from their color, motion and depth. No game camera is known here, so a
/// 60 degree camera with near 0.1 and far 1000 is described.
pub struct FrameInterpolator {
    raw: Id,
    desc: FrameInterpolatorDesc,
}

// SAFETY: as SpatialScaler.
unsafe impl Send for FrameInterpolator {}

impl Drop for FrameInterpolator {
    fn drop(&mut self) {
        release(self.raw);
    }
}

impl FrameInterpolator {
    pub fn new(device: &Device, d: &FrameInterpolatorDesc) -> Result<FrameInterpolator, String> {
        check_size(d.size, "interpolator")?;
        if !color_format_ok(d.color)
            || !color_format_ok(d.output)
            || !depth_format_ok(d.depth)
            || !motion_format_ok(d.motion)
        {
            return Err(format!("MetalFX interpolator formats not supported: {d:?}"));
        }
        if !device.metalfx_caps().frame_interpolation {
            return Err(
                "MetalFX frame interpolation is not supported on this GPU or system".into(),
            );
        }
        let _pool = Pool::new();
        let cls = optional_class("MTLFXFrameInterpolatorDescriptor");
        let setters = [
            sel!("setColorTextureFormat:"),
            sel!("setOutputTextureFormat:"),
            sel!("setDepthTextureFormat:"),
            sel!("setMotionTextureFormat:"),
            sel!("setInputWidth:"),
            sel!("setInputHeight:"),
            sel!("setOutputWidth:"),
            sel!("setOutputHeight:"),
            sel!("newFrameInterpolatorWithDevice:"),
        ];
        if !setters.into_iter().all(|s| instances_respond(cls, s)) {
            return Err(
                "MetalFX frame interpolator descriptor lacks a property this build sets".into(),
            );
        }
        let desc = new_descriptor(cls)?;
        set_usize(desc, sel!("setColorTextureFormat:"), d.color as usize);
        set_usize(desc, sel!("setOutputTextureFormat:"), d.output as usize);
        set_usize(desc, sel!("setDepthTextureFormat:"), d.depth as usize);
        set_usize(desc, sel!("setMotionTextureFormat:"), d.motion as usize);
        set_usize(desc, sel!("setInputWidth:"), d.size.0 as usize);
        set_usize(desc, sel!("setInputHeight:"), d.size.1 as usize);
        set_usize(desc, sel!("setOutputWidth:"), d.size.0 as usize);
        set_usize(desc, sel!("setOutputHeight:"), d.size.1 as usize);
        if instances_respond(cls, sel!("setRequiresPrevColorTexture:")) {
            set_bool(desc, sel!("setRequiresPrevColorTexture:"), true);
        }
        let make = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        // SAFETY: -newFrameInterpolatorWithDevice: returns a +1 interpolator or nil.
        let raw = unsafe { make(desc, sel!("newFrameInterpolatorWithDevice:"), device.raw()) };
        release(desc);
        if raw.is_null() {
            return Err(format!("MetalFX refused a frame interpolator for {d:?}"));
        }
        // every selector new and encode send: one missing on a macOS 26.x would abort the
        // calling thread, so such a system gets no interpolator instead
        let used = [
            sel!("setMotionVectorScaleX:"),
            sel!("setMotionVectorScaleY:"),
            sel!("setDepthReversed:"),
            sel!("colorTextureUsage"),
            sel!("depthTextureUsage"),
            sel!("motionTextureUsage"),
            sel!("outputTextureUsage"),
            sel!("setColorTexture:"),
            sel!("setPrevColorTexture:"),
            sel!("setDepthTexture:"),
            sel!("setMotionTexture:"),
            sel!("setOutputTexture:"),
            sel!("setDeltaTime:"),
            sel!("setNearPlane:"),
            sel!("setFarPlane:"),
            sel!("setFieldOfView:"),
            sel!("setAspectRatio:"),
            sel!("setJitterOffsetX:"),
            sel!("setJitterOffsetY:"),
            sel!("setShouldResetHistory:"),
            sel!("encodeToCommandBuffer:"),
        ];
        if let Some(i) = used.iter().position(|&s| !responds(raw, s)) {
            release(raw);
            return Err(format!(
                "MetalFX frame interpolator lacks selector #{i} this build sends"
            ));
        }
        set_f32(raw, sel!("setMotionVectorScaleX:"), 1.0);
        set_f32(raw, sel!("setMotionVectorScaleY:"), 1.0);
        set_bool(raw, sel!("setDepthReversed:"), false);
        Ok(FrameInterpolator { raw, desc: *d })
    }

    pub fn desc(&self) -> &FrameInterpolatorDesc {
        &self.desc
    }

    pub fn color_usage(&self) -> TextureUsage {
        get_usage(self.raw, sel!("colorTextureUsage"))
    }

    pub fn depth_usage(&self) -> TextureUsage {
        get_usage(self.raw, sel!("depthTextureUsage"))
    }

    pub fn motion_usage(&self) -> TextureUsage {
        get_usage(self.raw, sel!("motionTextureUsage"))
    }

    /// Usage bits the output texture needs (it must also be private storage).
    pub fn output_usage(&self) -> TextureUsage {
        get_usage(self.raw, sel!("outputTextureUsage"))
    }

    /// Checks `f` against the descriptor (formats, sizes, storage, a finite delta).
    pub fn check(&self, f: &InterpolatorFrame<'_>) -> Result<(), String> {
        let d = &self.desc;
        let fits = |t: &Texture, fmt| t.format() == fmt && (t.width(), t.height()) == d.size;
        if !fits(f.color, d.color) || !fits(f.prev, d.color) {
            return Err("interpolator color does not match its descriptor".into());
        }
        if !fits(f.depth, d.depth) || !fits(f.motion, d.motion) || !fits(f.output, d.output) {
            return Err(
                "interpolator depth, motion or output does not match its descriptor".into(),
            );
        }
        if f.output.storage() != crate::StorageMode::Private {
            return Err("interpolator output must be private storage".into());
        }
        if !f.delta_time.is_finite() || f.delta_time <= 0.0 || f.delta_time > 1.0 {
            return Err(format!("interpolator delta time {}", f.delta_time));
        }
        Ok(())
    }

    /// Encodes the interpolation into `cb`. Ends the open encoder.
    pub fn encode(
        &mut self,
        cb: &mut crate::CommandBuffer,
        f: &InterpolatorFrame<'_>,
    ) -> Result<(), String> {
        self.check(f)?;
        assert!(!cb.committed, "encoding into a committed command buffer");
        cb.end_encoding();
        cb.opaque_begin(&[f.color, f.prev, f.depth, f.motion], &[f.output]);
        let _pool = Pool::new();
        let s = self.raw;
        set_obj(s, sel!("setColorTexture:"), f.color.raw());
        set_obj(s, sel!("setPrevColorTexture:"), f.prev.raw());
        set_obj(s, sel!("setDepthTexture:"), f.depth.raw());
        set_obj(s, sel!("setMotionTexture:"), f.motion.raw());
        set_obj(s, sel!("setOutputTexture:"), f.output.raw());
        set_f32(s, sel!("setDeltaTime:"), f.delta_time);
        set_f32(s, sel!("setNearPlane:"), 0.1);
        set_f32(s, sel!("setFarPlane:"), 1000.0);
        set_f32(s, sel!("setFieldOfView:"), 60.0);
        set_f32(
            s,
            sel!("setAspectRatio:"),
            self.desc.size.0 as f32 / self.desc.size.1 as f32,
        );
        set_f32(s, sel!("setJitterOffsetX:"), 0.0);
        set_f32(s, sel!("setJitterOffsetY:"), 0.0);
        set_bool(s, sel!("setShouldResetHistory:"), f.reset);
        set_bool(s, sel!("setDepthReversed:"), f.depth_reversed);
        let enc = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -encodeToCommandBuffer: on a live interpolator whose inputs were checked
        // against its descriptor, with a live uncommitted command buffer and no open encoder.
        unsafe { enc(s, sel!("encodeToCommandBuffer:"), cb.raw) };
        cb.opaque_end(&[f.color, f.prev, f.depth, f.motion], &[f.output]);
        for p in [
            sel!("setColorTexture:"),
            sel!("setPrevColorTexture:"),
            sel!("setDepthTexture:"),
            sel!("setMotionTexture:"),
            sel!("setOutputTexture:"),
        ] {
            set_obj(s, p, std::ptr::null_mut());
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "metalfx_tests.rs"]
mod tests;
