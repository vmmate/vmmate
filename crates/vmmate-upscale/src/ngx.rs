//! NVIDIA NGX (the `_nvngx.dll` core a game's DLSS SDK loads), platform-independent parts:
//! the parameter block behind `NVSDK_NGX_Parameter`, result codes, the DLSS feature's
//! create and evaluate parameters and the optimal-settings callback.
//!
//! Names and values follow NVIDIA's `nvsdk_ngx_defs.h` and `nvsdk_ngx_helpers.h`, which are under
//! NVIDIA's own licence, not an open one. They are written again here, in Rust, so that games can
//! talk to our library. No NVIDIA code or files are included. VMMate is not affiliated with or
//! endorsed by NVIDIA.

use crate::{Dispatch, quality};

/// `NVSDK_NGX_Result` values.
pub mod result {
    pub const SUCCESS: u32 = 0x1;
    pub const FAIL: u32 = 0xBAD0_0000;
    pub const FEATURE_NOT_SUPPORTED: u32 = 0xBAD0_0001;
    pub const PLATFORM_ERROR: u32 = 0xBAD0_0002;
    pub const FEATURE_ALREADY_EXISTS: u32 = 0xBAD0_0003;
    pub const FEATURE_NOT_FOUND: u32 = 0xBAD0_0004;
    pub const INVALID_PARAMETER: u32 = 0xBAD0_0005;

    pub fn failed(r: u32) -> bool {
        r & 0xFFF0_0000 == 0xBAD0_0000
    }
}

/// `NVSDK_NGX_Feature`.
pub mod feature {
    pub const SUPER_SAMPLING: u32 = 1;
}

/// `NVSDK_NGX_DLSS_Feature_Flags`.
pub mod dlss_flags {
    pub const IS_HDR: u32 = 1 << 0;
    pub const MV_LOW_RES: u32 = 1 << 1;
    pub const MV_JITTERED: u32 = 1 << 2;
    pub const DEPTH_INVERTED: u32 = 1 << 3;
    pub const DO_SHARPENING: u32 = 1 << 5;
    pub const AUTO_EXPOSURE: u32 = 1 << 6;
}

/// Parameter names (`NVSDK_NGX_Parameter_*`).
pub mod names {
    pub const SUPER_SAMPLING_AVAILABLE: &str = "SuperSampling.Available";
    pub const SUPER_SAMPLING_NEEDS_UPDATED_DRIVER: &str = "SuperSampling.NeedsUpdatedDriver";
    pub const SUPER_SAMPLING_MIN_DRIVER_MAJOR: &str = "SuperSampling.MinDriverVersionMajor";
    pub const SUPER_SAMPLING_MIN_DRIVER_MINOR: &str = "SuperSampling.MinDriverVersionMinor";
    pub const SUPER_SAMPLING_FEATURE_INIT_RESULT: &str = "SuperSampling.FeatureInitResult";
    pub const OPTIMAL_SETTINGS_CALLBACK: &str = "DLSSOptimalSettingsCallback";
    pub const GET_STATS_CALLBACK: &str = "DLSSGetStatsCallback";
    pub const WIDTH: &str = "Width";
    pub const HEIGHT: &str = "Height";
    pub const OUT_WIDTH: &str = "OutWidth";
    pub const OUT_HEIGHT: &str = "OutHeight";
    pub const PERF_QUALITY_VALUE: &str = "PerfQualityValue";
    pub const SHARPNESS: &str = "Sharpness";
    pub const CREATE_FLAGS: &str = "DLSS.Feature.Create.Flags";
    pub const DYNAMIC_MAX_WIDTH: &str = "DLSS.Get.Dynamic.Max.Render.Width";
    pub const DYNAMIC_MAX_HEIGHT: &str = "DLSS.Get.Dynamic.Max.Render.Height";
    pub const DYNAMIC_MIN_WIDTH: &str = "DLSS.Get.Dynamic.Min.Render.Width";
    pub const DYNAMIC_MIN_HEIGHT: &str = "DLSS.Get.Dynamic.Min.Render.Height";
    pub const COLOR: &str = "Color";
    pub const OUTPUT: &str = "Output";
    pub const DEPTH: &str = "Depth";
    pub const MOTION_VECTORS: &str = "MotionVectors";
    pub const EXPOSURE_TEXTURE: &str = "ExposureTexture";
    pub const BIAS_CURRENT_COLOR_MASK: &str = "DLSS.Input.Bias.Current.Color.Mask";
    pub const JITTER_X: &str = "Jitter.Offset.X";
    pub const JITTER_Y: &str = "Jitter.Offset.Y";
    pub const MV_SCALE_X: &str = "MV.Scale.X";
    pub const MV_SCALE_Y: &str = "MV.Scale.Y";
    pub const RESET: &str = "Reset";
    pub const PRE_EXPOSURE: &str = "DLSS.Pre.Exposure";
    pub const SUBRECT_WIDTH: &str = "DLSS.Render.Subrect.Dimensions.Width";
    pub const SUBRECT_HEIGHT: &str = "DLSS.Render.Subrect.Dimensions.Height";
}

/// One parameter, as the setter that stored it typed it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    U64(u64),
    F32(f32),
    F64(f64),
    U32(u32),
    I32(i32),
    /// A pointer (`void*`, `ID3D11Resource*`, `ID3D12Resource*`, a callback).
    Ptr(usize),
}

/// The parameter block. Getters convert between numeric types (games set a value with one
/// overload and NVIDIA's code reads it with another); pointers are only read as pointers.
#[derive(Clone, Debug, Default)]
pub struct Params {
    map: std::collections::HashMap<Box<str>, Value>,
}

/// Most entries one block keeps (a game looping over new names must not grow it for ever).
pub const MAX_PARAMS: usize = 1024;

impl Params {
    pub fn set(&mut self, name: &str, v: Value) {
        if let Some(slot) = self.map.get_mut(name) {
            *slot = v;
        } else if self.map.len() < MAX_PARAMS {
            self.map.insert(name.into(), v);
        }
    }

    pub fn get(&self, name: &str) -> Option<Value> {
        self.map.get(name).copied()
    }

    pub fn reset(&mut self) {
        self.map.clear();
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn num(&self, name: &str) -> Option<f64> {
        Some(match self.get(name)? {
            Value::U64(v) => v as f64,
            Value::F32(v) => f64::from(v),
            Value::F64(v) => v,
            Value::U32(v) => f64::from(v),
            Value::I32(v) => f64::from(v),
            Value::Ptr(_) => return None,
        })
    }

    pub fn f32(&self, name: &str) -> Option<f32> {
        self.num(name).map(|v| v as f32)
    }

    pub fn f64(&self, name: &str) -> Option<f64> {
        self.num(name)
    }

    pub fn u32(&self, name: &str) -> Option<u32> {
        match self.get(name)? {
            Value::U32(v) => Some(v),
            Value::I32(v) => Some(v as u32),
            Value::U64(v) => u32::try_from(v).ok(),
            Value::F32(_) | Value::F64(_) => self.num(name).map(|v| v as u32),
            Value::Ptr(_) => None,
        }
    }

    pub fn i32(&self, name: &str) -> Option<i32> {
        self.u32(name).map(|v| v as i32)
    }

    pub fn u64(&self, name: &str) -> Option<u64> {
        match self.get(name)? {
            Value::U64(v) => Some(v),
            Value::U32(v) => Some(u64::from(v)),
            Value::I32(v) => Some(v as u64),
            Value::F32(_) | Value::F64(_) => self.num(name).map(|v| v as u64),
            Value::Ptr(p) => Some(p as u64),
        }
    }

    /// A pointer parameter (resources, callbacks); 0 when unset.
    pub fn ptr(&self, name: &str) -> usize {
        match self.get(name) {
            Some(Value::Ptr(p)) => p,
            Some(Value::U64(v)) => v as usize,
            _ => 0,
        }
    }
}

/// Fills a capability block: DLSS available (or not) with no driver update needed, and the
/// two callbacks the SDK helpers fetch (`optimal` and `stats` are function addresses).
pub fn capability_params(p: &mut Params, available: bool, optimal: usize, stats: usize) {
    use names::*;
    p.set(SUPER_SAMPLING_AVAILABLE, Value::I32(i32::from(available)));
    p.set(SUPER_SAMPLING_NEEDS_UPDATED_DRIVER, Value::I32(0));
    p.set(SUPER_SAMPLING_MIN_DRIVER_MAJOR, Value::U32(0));
    p.set(SUPER_SAMPLING_MIN_DRIVER_MINOR, Value::U32(0));
    p.set(
        SUPER_SAMPLING_FEATURE_INIT_RESULT,
        Value::I32(if available {
            result::SUCCESS as i32
        } else {
            result::FEATURE_NOT_SUPPORTED as i32
        }),
    );
    p.set(OPTIMAL_SETTINGS_CALLBACK, Value::Ptr(optimal));
    p.set(GET_STATS_CALLBACK, Value::Ptr(stats));
}

/// The DLSS optimal-settings callback: reads `Width`, `Height` and `PerfQualityValue` (the
/// display size and the quality the game asks about), writes the render size, its dynamic
/// range and a sharpness of 0. `max_scale` is MetalFX temporal's largest ratio here.
pub fn optimal_settings(p: &mut Params, max_scale: f32) -> u32 {
    use names::*;
    let (Some(w), Some(h)) = (p.u32(WIDTH), p.u32(HEIGHT)) else {
        return result::INVALID_PARAMETER;
    };
    if w == 0 || h == 0 {
        return result::INVALID_PARAMETER;
    }
    let q = p
        .u32(PERF_QUALITY_VALUE)
        .unwrap_or(quality::dlss_quality::MAX_QUALITY);
    let (rw, rh) = quality::dlss_render_size((w, h), q, max_scale);
    let (minw, minh) =
        quality::dlss_render_size((w, h), quality::dlss_quality::ULTRA_PERFORMANCE, max_scale);
    p.set(OUT_WIDTH, Value::U32(rw));
    p.set(OUT_HEIGHT, Value::U32(rh));
    p.set(DYNAMIC_MAX_WIDTH, Value::U32(w));
    p.set(DYNAMIC_MAX_HEIGHT, Value::U32(h));
    p.set(DYNAMIC_MIN_WIDTH, Value::U32(minw));
    p.set(DYNAMIC_MIN_HEIGHT, Value::U32(minh));
    p.set(SHARPNESS, Value::F32(0.0));
    result::SUCCESS
}

/// A DLSS feature's creation settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DlssCreate {
    pub render: (u32, u32),
    pub output: (u32, u32),
    pub flags: u32,
    pub quality: u32,
}

/// Reads `NGX_D3D1x_CREATE_DLSS_EXT`'s parameters.
pub fn dlss_create(p: &Params) -> Result<DlssCreate, u32> {
    use names::*;
    let get = |n| p.u32(n).filter(|v| (1..=16384).contains(v));
    let (Some(w), Some(h), Some(ow), Some(oh)) =
        (get(WIDTH), get(HEIGHT), get(OUT_WIDTH), get(OUT_HEIGHT))
    else {
        return Err(result::INVALID_PARAMETER);
    };
    Ok(DlssCreate {
        render: (w, h),
        output: (ow, oh),
        flags: p.u32(CREATE_FLAGS).unwrap_or(0),
        quality: p
            .u32(PERF_QUALITY_VALUE)
            .unwrap_or(quality::dlss_quality::MAX_QUALITY),
    })
}

/// One DLSS evaluate: native resources (pointers; 0 = none) and the normalized settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DlssEvaluate {
    pub color: usize,
    pub output: usize,
    pub depth: usize,
    pub motion: usize,
    pub exposure: usize,
    pub reactive: usize,
    pub dispatch: Dispatch,
}

/// Reads `NGX_D3D1x_EVALUATE_DLSS_EXT`'s parameters for a feature created with `c`.
pub fn dlss_evaluate(p: &Params, c: &DlssCreate) -> Result<DlssEvaluate, u32> {
    use names::*;
    let color = p.ptr(COLOR);
    let output = p.ptr(OUTPUT);
    let depth = p.ptr(DEPTH);
    let motion = p.ptr(MOTION_VECTORS);
    if color == 0 || output == 0 || depth == 0 || motion == 0 {
        return Err(result::INVALID_PARAMETER);
    }
    let sub = |n, d: u32| p.u32(n).filter(|v| *v != 0).unwrap_or(d);
    let render = (
        sub(SUBRECT_WIDTH, c.render.0),
        sub(SUBRECT_HEIGHT, c.render.1),
    );
    if render.0 > c.render.0.max(c.output.0) || render.1 > c.render.1.max(c.output.1) {
        return Err(result::INVALID_PARAMETER);
    }
    let f = c.flags;
    Ok(DlssEvaluate {
        color,
        output,
        depth,
        motion,
        exposure: p.ptr(EXPOSURE_TEXTURE),
        reactive: p.ptr(BIAS_CURRENT_COLOR_MASK),
        dispatch: Dispatch {
            temporal: true,
            render,
            jitter: (
                p.f32(JITTER_X).unwrap_or(0.0),
                p.f32(JITTER_Y).unwrap_or(0.0),
            ),
            motion_scale: (
                p.f32(MV_SCALE_X).unwrap_or(1.0),
                p.f32(MV_SCALE_Y).unwrap_or(1.0),
            ),
            pre_exposure: p.f32(PRE_EXPOSURE).filter(|v| *v > 0.0).unwrap_or(1.0),
            reset: p.i32(RESET).unwrap_or(0) != 0,
            depth_reversed: f & dlss_flags::DEPTH_INVERTED != 0,
            auto_exposure: f & dlss_flags::AUTO_EXPOSURE != 0,
            hdr: f & dlss_flags::IS_HDR != 0,
            // without MVLowRes the vectors are at display resolution
            motion_output_res: f & dlss_flags::MV_LOW_RES == 0,
            motion_jittered: f & dlss_flags::MV_JITTERED != 0,
            dynamic: render != c.render,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use names::*;

    #[test]
    fn params_convert_between_numeric_overloads() {
        let mut p = Params::default();
        p.set(WIDTH, Value::I32(1920));
        p.set(JITTER_X, Value::F64(-0.25));
        p.set(COLOR, Value::Ptr(0x1234));
        p.set(RESET, Value::U64(1));
        assert_eq!(p.u32(WIDTH), Some(1920));
        assert_eq!(p.f32(WIDTH), Some(1920.0));
        assert_eq!(p.f32(JITTER_X), Some(-0.25));
        assert_eq!(p.ptr(COLOR), 0x1234);
        // a pointer is not a number
        assert_eq!(p.f32(COLOR), None);
        assert_eq!(p.u32(COLOR), None);
        assert_eq!(p.i32(RESET), Some(1));
        assert_eq!(p.ptr("missing"), 0);
        p.set(WIDTH, Value::U32(7));
        assert_eq!(p.len(), 4);
        assert_eq!(p.u32(WIDTH), Some(7));
        p.reset();
        assert!(p.is_empty());
    }

    #[test]
    fn params_are_bounded() {
        let mut p = Params::default();
        for i in 0..MAX_PARAMS + 10 {
            p.set(&format!("k{i}"), Value::U32(1));
        }
        assert_eq!(p.len(), MAX_PARAMS);
        // existing names still update
        p.set("k0", Value::U32(2));
        assert_eq!(p.u32("k0"), Some(2));
    }

    #[test]
    fn capability_and_optimal_settings() {
        let mut p = Params::default();
        capability_params(&mut p, true, 0x1000, 0x2000);
        assert_eq!(p.i32(SUPER_SAMPLING_AVAILABLE), Some(1));
        assert_eq!(p.i32(SUPER_SAMPLING_NEEDS_UPDATED_DRIVER), Some(0));
        assert_eq!(p.ptr(OPTIMAL_SETTINGS_CALLBACK), 0x1000);
        assert_eq!(p.ptr(GET_STATS_CALLBACK), 0x2000);
        let mut q = Params::default();
        capability_params(&mut q, false, 0, 0);
        assert_eq!(q.i32(SUPER_SAMPLING_AVAILABLE), Some(0));
        assert!(result::failed(
            q.u32(SUPER_SAMPLING_FEATURE_INIT_RESULT).unwrap_or(0)
        ));
        p.set(WIDTH, Value::U32(2560));
        p.set(HEIGHT, Value::U32(1440));
        p.set(
            PERF_QUALITY_VALUE,
            Value::I32(quality::dlss_quality::MAX_PERF as i32),
        );
        assert_eq!(optimal_settings(&mut p, 3.0), result::SUCCESS);
        assert_eq!(
            (p.u32(OUT_WIDTH), p.u32(OUT_HEIGHT)),
            (Some(1280), Some(720))
        );
        assert_eq!(p.u32(DYNAMIC_MAX_WIDTH), Some(2560));
        assert_eq!(p.u32(DYNAMIC_MIN_WIDTH), Some(853));
        assert_eq!(p.f32(SHARPNESS), Some(0.0));
        let mut empty = Params::default();
        assert_eq!(optimal_settings(&mut empty, 3.0), result::INVALID_PARAMETER);
    }

    fn created(flags: u32) -> (Params, DlssCreate) {
        let mut p = Params::default();
        p.set(WIDTH, Value::U32(1280));
        p.set(HEIGHT, Value::U32(720));
        p.set(OUT_WIDTH, Value::U32(1920));
        p.set(OUT_HEIGHT, Value::U32(1080));
        p.set(CREATE_FLAGS, Value::I32(flags as i32));
        let c = dlss_create(&p).expect("create");
        (p, c)
    }

    #[test]
    fn dlss_create_and_evaluate_map_every_input() {
        let (_, c) = created(dlss_flags::MV_LOW_RES | dlss_flags::DEPTH_INVERTED);
        assert_eq!(c.render, (1280, 720));
        assert_eq!(c.output, (1920, 1080));
        let mut e = Params::default();
        for (n, v) in [
            (COLOR, 1),
            (OUTPUT, 2),
            (DEPTH, 3),
            (MOTION_VECTORS, 4),
            (EXPOSURE_TEXTURE, 5),
        ] {
            e.set(n, Value::Ptr(v));
        }
        e.set(JITTER_X, Value::F32(0.3));
        e.set(JITTER_Y, Value::F32(-0.2));
        e.set(MV_SCALE_X, Value::F32(-1280.0));
        e.set(MV_SCALE_Y, Value::F32(720.0));
        e.set(RESET, Value::I32(1));
        let x = dlss_evaluate(&e, &c).expect("evaluate");
        assert_eq!(
            (x.color, x.output, x.depth, x.motion, x.exposure, x.reactive),
            (1, 2, 3, 4, 5, 0)
        );
        let d = x.dispatch;
        assert!(d.temporal && d.reset && d.depth_reversed && !d.motion_output_res && !d.dynamic);
        assert_eq!(d.jitter, (0.3, -0.2));
        assert_eq!(d.motion_scale, (-1280.0, 720.0));
        assert_eq!(d.render, (1280, 720));
        // a render subrect smaller than the creation size is dynamic resolution
        e.set(SUBRECT_WIDTH, Value::U32(1000));
        e.set(SUBRECT_HEIGHT, Value::U32(600));
        let d = dlss_evaluate(&e, &c).expect("evaluate").dispatch;
        assert_eq!(d.render, (1000, 600));
        assert!(d.dynamic);
        // larger than both sizes: refused
        e.set(SUBRECT_WIDTH, Value::U32(4000));
        assert_eq!(dlss_evaluate(&e, &c), Err(result::INVALID_PARAMETER));
        // display-resolution motion vectors without MVLowRes
        let (_, c) = created(dlss_flags::MV_JITTERED | dlss_flags::AUTO_EXPOSURE);
        e.set(SUBRECT_WIDTH, Value::U32(0));
        let d = dlss_evaluate(&e, &c).expect("evaluate").dispatch;
        assert!(d.motion_output_res && d.motion_jittered && d.auto_exposure);
        // missing inputs
        let mut m = e.clone();
        m.set(DEPTH, Value::Ptr(0));
        assert_eq!(dlss_evaluate(&m, &c), Err(result::INVALID_PARAMETER));
        let mut bad = Params::default();
        bad.set(WIDTH, Value::U32(0));
        assert_eq!(dlss_create(&bad), Err(result::INVALID_PARAMETER));
    }
}
