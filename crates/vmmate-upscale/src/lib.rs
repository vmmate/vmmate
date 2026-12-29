//! VMMate's upscaler front ends, platform-independent parts (docs/designs/metalfx-upscale.md).
//!
//! Three inputs, one output:
//! - [`ffx`]: the AMD FidelityFX API 3.1 (`amd_fidelityfx_dx12.dll`: `ffxCreateContext`,
//!   `ffxDispatch`, `ffxQuery`), struct layouts and the queries games ask before rendering;
//! - [`ngx`]: the NVIDIA NGX parameter block and DLSS feature (`_nvngx.dll`);
//! - [`profile`]: the per-title switch (`VMMATE_UPSCALE`) and the driver-level render scale;
//!
//! all normalized to [`Dispatch`], which [`Dispatch::wire`] turns into the executor's
//! `Ext::Upscale` settings in MetalFX's conventions.

pub mod ffx;
pub mod ngx;
pub mod profile;
pub mod quality;

use vmmate_gpucmd::cmd::{UpscaleParams, upscale_flags, upscale_kind};

/// MetalFX's `jitterOffset` is the sample offset (where each pixel sampled the scene,
/// relative to its centre, in input pixels, y down) times this. Pinned by vmmate-metal's GPU
/// test `temporal_jitter_sign_is_pinned`; vmmate-gpu checks the two constants agree.
pub const METALFX_JITTER_SIGN: f32 = -1.0;

/// The jitter FFX and DLSS take is the projection shift the game applied, in input pixels, y
/// down (the SDK samples translate clip space by `2 * jitter.x / width`, `-2 * jitter.y /
/// height`): geometry moves by the jitter, so each pixel samples the scene at minus it.
pub const GAME_JITTER_TO_SAMPLE: f32 = -1.0;

/// What one upscale asks for, in the front ends' common terms (FFX and DLSS agree on every
/// convention below).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dispatch {
    pub temporal: bool,
    /// The rendered top-left part of the inputs.
    pub render: (u32, u32),
    /// The game's sub-pixel jitter as FFX and DLSS take it ([`GAME_JITTER_TO_SAMPLE`]), input
    /// pixels, y down, in [-0.5, 0.5].
    pub jitter: (f32, f32),
    /// Multiplies the stored motion vectors into pixels (input pixels, or output pixels with
    /// `motion_output_res`), pointing from the current pixel to the previous frame's, y down.
    pub motion_scale: (f32, f32),
    pub pre_exposure: f32,
    pub reset: bool,
    pub depth_reversed: bool,
    pub auto_exposure: bool,
    pub hdr: bool,
    pub motion_output_res: bool,
    pub motion_jittered: bool,
    /// The render size may change per frame.
    pub dynamic: bool,
}

impl Default for Dispatch {
    fn default() -> Self {
        Dispatch {
            temporal: true,
            render: (0, 0),
            jitter: (0.0, 0.0),
            motion_scale: (1.0, 1.0),
            pre_exposure: 1.0,
            reset: false,
            depth_reversed: false,
            auto_exposure: false,
            hdr: false,
            motion_output_res: false,
            motion_jittered: false,
            dynamic: false,
        }
    }
}

fn finite_or(v: f32, d: f32) -> f32 {
    if v.is_finite() { v } else { d }
}

impl Dispatch {
    /// The executor's settings: MetalFX's jitter sign, sanitized floats (a NaN from the app
    /// becomes the neutral value; the executor still range-checks).
    pub fn wire(&self) -> UpscaleParams {
        let mut flags = 0;
        for (on, f) in [
            (self.reset, upscale_flags::RESET),
            (self.depth_reversed, upscale_flags::DEPTH_REVERSED),
            (self.auto_exposure, upscale_flags::AUTO_EXPOSURE),
            (self.hdr, upscale_flags::HDR),
            (self.motion_output_res, upscale_flags::MOTION_OUTPUT_RES),
            (self.motion_jittered, upscale_flags::MOTION_JITTERED),
            (self.dynamic, upscale_flags::DYNAMIC),
        ] {
            if on {
                flags |= f;
            }
        }
        let to_metalfx = GAME_JITTER_TO_SAMPLE * METALFX_JITTER_SIGN;
        let jitter = |v: f32| (finite_or(v, 0.0) * to_metalfx).clamp(-1.0, 1.0);
        let pre = finite_or(self.pre_exposure, 1.0);
        UpscaleParams {
            kind: if self.temporal {
                upscale_kind::TEMPORAL
            } else {
                upscale_kind::SPATIAL
            },
            render_width: self.render.0,
            render_height: self.render.1,
            jitter: [jitter(self.jitter.0), jitter(self.jitter.1)],
            motion_scale: [
                finite_or(self.motion_scale.0, 1.0),
                finite_or(self.motion_scale.1, 1.0),
            ],
            pre_exposure: if pre > 0.0 { pre } else { 1.0 },
            flags,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_uses_metalfx_conventions() {
        let d = Dispatch {
            render: (1280, 720),
            jitter: (0.25, -0.125),
            motion_scale: (1280.0, 720.0),
            reset: true,
            depth_reversed: true,
            ..Dispatch::default()
        };
        let w = d.wire();
        assert_eq!(w.kind, upscale_kind::TEMPORAL);
        assert_eq!((w.render_width, w.render_height), (1280, 720));
        let k = GAME_JITTER_TO_SAMPLE * METALFX_JITTER_SIGN;
        assert_eq!(w.jitter, [0.25 * k, -0.125 * k]);
        // motion vectors: FFX / DLSS and MetalFX share direction and axis: the scale passes
        assert_eq!(w.motion_scale, [1280.0, 720.0]);
        assert_eq!(
            w.flags,
            upscale_flags::RESET | upscale_flags::DEPTH_REVERSED
        );
    }

    #[test]
    fn wire_sanitizes_app_floats() {
        let d = Dispatch {
            jitter: (f32::NAN, 7.0),
            motion_scale: (f32::INFINITY, 2.0),
            pre_exposure: -3.0,
            temporal: false,
            ..Dispatch::default()
        };
        let w = d.wire();
        assert_eq!(w.kind, upscale_kind::SPATIAL);
        assert_eq!(w.jitter[0], 0.0);
        assert!(w.jitter[1].abs() <= 1.0);
        assert_eq!(w.motion_scale, [1.0, 2.0]);
        assert_eq!(w.pre_exposure, 1.0);
    }
}
