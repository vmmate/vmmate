//! Quality modes and jitter sequences, as the games' SDK headers define them: a game renders
//! with the size and jitter our queries answer, so these must be the vendors' exact values.

/// FFX upscale quality modes (`FfxApiUpscaleQualityMode`) and their ratios (display / render
/// per axis).
pub mod ffx_quality {
    pub const NATIVE_AA: u32 = 0;
    pub const QUALITY: u32 = 1;
    pub const BALANCED: u32 = 2;
    pub const PERFORMANCE: u32 = 3;
    pub const ULTRA_PERFORMANCE: u32 = 4;
}

/// The FFX upscale ratio of `mode` (None: unknown mode).
pub fn ffx_ratio(mode: u32) -> Option<f32> {
    Some(match mode {
        ffx_quality::NATIVE_AA => 1.0,
        ffx_quality::QUALITY => 1.5,
        ffx_quality::BALANCED => 1.7,
        ffx_quality::PERFORMANCE => 2.0,
        ffx_quality::ULTRA_PERFORMANCE => 3.0,
        _ => return None,
    })
}

/// FFX's render size for a display size and quality mode (`displaySize / ratio`, truncated,
/// as ffxFsr2GetRenderResolutionFromQualityMode does).
pub fn ffx_render_size((w, h): (u32, u32), mode: u32) -> Option<(u32, u32)> {
    let r = ffx_ratio(mode)?;
    let s = |v: u32| ((v as f32 / r) as u32).max(1);
    Some((s(w), s(h)))
}

/// FFX's jitter phase count: `8 * (display / render)^2` (truncated), at least 1.
pub fn ffx_jitter_phase_count(render_width: u32, display_width: u32) -> i32 {
    if render_width == 0 {
        return 1;
    }
    let ratio = display_width as f32 / render_width as f32;
    ((8.0 * ratio * ratio) as i32).max(1)
}

/// Halton sequence element `index` (1-based) in `base`.
pub fn halton(mut index: i32, base: i32) -> f32 {
    let (mut f, mut r) = (1.0f32, 0.0f32);
    while index > 0 {
        f /= base as f32;
        r += f * (index % base) as f32;
        index /= base;
    }
    r
}

/// FFX's jitter offset for frame `index` of `phase_count` phases: Halton(2, 3) - 0.5 at
/// `(index % phase_count) + 1`, in render pixels (what ffxFsr2GetJitterOffset returns).
pub fn ffx_jitter_offset(index: i32, phase_count: i32) -> (f32, f32) {
    let n = phase_count.max(1);
    let i = index.rem_euclid(n) + 1;
    (halton(i, 2) - 0.5, halton(i, 3) - 0.5)
}

/// DLSS performance/quality values (`NVSDK_NGX_PerfQuality_Value`).
pub mod dlss_quality {
    pub const MAX_PERF: u32 = 0;
    pub const BALANCED: u32 = 1;
    pub const MAX_QUALITY: u32 = 2;
    pub const ULTRA_PERFORMANCE: u32 = 3;
    pub const ULTRA_QUALITY: u32 = 4;
    pub const DLAA: u32 = 5;
}

/// DLSS's render scale per axis for a quality value (the scales DLSS 2-3 report; the game
/// asks for them through the optimal settings callback).
pub fn dlss_scale(quality: u32) -> f32 {
    match quality {
        dlss_quality::MAX_PERF => 0.5,
        dlss_quality::BALANCED => 0.58,
        dlss_quality::MAX_QUALITY => 2.0 / 3.0,
        dlss_quality::ULTRA_PERFORMANCE => 1.0 / 3.0,
        dlss_quality::ULTRA_QUALITY => 0.77,
        dlss_quality::DLAA => 1.0,
        _ => 2.0 / 3.0,
    }
}

/// DLSS's optimal render size for `display` at `quality` (rounded, at least 1), clamped so
/// the upscale stays inside `max_scale` (MetalFX's temporal range on this GPU).
pub fn dlss_render_size((w, h): (u32, u32), quality: u32, max_scale: f32) -> (u32, u32) {
    let scale = dlss_scale(quality).max(1.0 / max_scale.max(1.0));
    let s = |v: u32| ((v as f32 * scale).round() as u32).max(1);
    (s(w), s(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffx_sizes_match_the_sdk() {
        assert_eq!(
            ffx_render_size((3840, 2160), ffx_quality::QUALITY),
            Some((2560, 1440))
        );
        assert_eq!(
            ffx_render_size((1920, 1080), ffx_quality::BALANCED),
            Some((1129, 635))
        );
        assert_eq!(
            ffx_render_size((1920, 1080), ffx_quality::PERFORMANCE),
            Some((960, 540))
        );
        assert_eq!(
            ffx_render_size((1920, 1080), ffx_quality::ULTRA_PERFORMANCE),
            Some((640, 360))
        );
        assert_eq!(ffx_render_size((1920, 1080), 9), None);
    }

    #[test]
    fn ffx_jitter_is_halton_2_3() {
        assert_eq!(ffx_jitter_phase_count(1280, 1920), 18);
        assert_eq!(ffx_jitter_phase_count(960, 1920), 32);
        assert_eq!(ffx_jitter_phase_count(0, 1920), 1);
        assert_eq!(ffx_jitter_offset(0, 8), (0.0, 1.0 / 3.0 - 0.5));
        assert_eq!(ffx_jitter_offset(1, 8), (0.25 - 0.5, 2.0 / 3.0 - 0.5));
        // the sequence repeats every phase_count frames, negative indices included
        assert_eq!(ffx_jitter_offset(8, 8), ffx_jitter_offset(0, 8));
        assert_eq!(ffx_jitter_offset(-1, 8), ffx_jitter_offset(7, 8));
        for i in 0..64 {
            let (x, y) = ffx_jitter_offset(i, 32);
            assert!((-0.5..0.5).contains(&x) && (-0.5..0.5).contains(&y));
        }
    }

    #[test]
    fn dlss_sizes() {
        assert_eq!(
            dlss_render_size((3840, 2160), dlss_quality::MAX_QUALITY, 3.0),
            (2560, 1440)
        );
        assert_eq!(
            dlss_render_size((3840, 2160), dlss_quality::MAX_PERF, 3.0),
            (1920, 1080)
        );
        assert_eq!(
            dlss_render_size((3840, 2160), dlss_quality::DLAA, 3.0),
            (3840, 2160)
        );
        // a GPU whose temporal range ends at 2x never gets ultra performance's 3x
        assert_eq!(
            dlss_render_size((3840, 2160), dlss_quality::ULTRA_PERFORMANCE, 2.0),
            (1920, 1080)
        );
    }
}
