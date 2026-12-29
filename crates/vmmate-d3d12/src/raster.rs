//! D3D12 raster state the replay resolves before the executor sees it (docs/designs/d3d12-raster.md).
//!
//! Depth bounds (D3D12 DepthBoundsTest spec v1.3): the pipeline's DepthBoundsTestEnable and the
//! command list's OMSetDepthBounds range. The runtime reads NaN as 0, an implementation may
//! clamp to [0, 1], and an inverted range fails every pixel. Metal's
//! `setDepthTestMinBound:maxBound:` takes only 0 <= min <= max <= 1 and turns the test off at
//! exactly (0, 1), so an inverted range has no Metal form: the replay drops the draws instead.

/// What the draws of a command list get for the depth bounds test.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DepthBounds {
    /// No test (the pipeline disables it, or the range is the whole [0, 1]).
    Off,
    /// Fragments whose stored depth is outside `min..=max` are discarded (0 <= min <= max <= 1,
    /// not both 0 and 1).
    Range(f32, f32),
    /// The range is inverted: every pixel fails (draws with a depth buffer bound are dropped).
    Never,
}

impl DepthBounds {
    /// The (min, max) the executor is sent: (0, 1), its "off", for `Off` and `Never`.
    pub fn wire(self) -> (f32, f32) {
        match self {
            DepthBounds::Range(min, max) => (min, max),
            DepthBounds::Off | DepthBounds::Never => (0.0, 1.0),
        }
    }
}

/// The depth bounds test for a pipeline with DepthBoundsTestEnable `enable` and the list's
/// OMSetDepthBounds(`min`, `max`) (0 and 1 until the list sets them).
pub fn depth_bounds(enable: bool, min: f32, max: f32) -> DepthBounds {
    if !enable {
        return DepthBounds::Off;
    }
    let nan0 = |v: f32| if v.is_nan() { 0.0 } else { v };
    let (min, max) = (nan0(min), nan0(max));
    // inverted before clamping: (2, 1.5) is inverted although both clamp to 1
    if min > max {
        return DepthBounds::Never;
    }
    let (min, max) = (min.clamp(0.0, 1.0), max.clamp(0.0, 1.0));
    if min <= 0.0 && max >= 1.0 {
        return DepthBounds::Off;
    }
    // -0.0 compares equal to 0.0 but is sent as +0.0
    DepthBounds::Range(min + 0.0, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_or_whole_range_is_off() {
        assert_eq!(depth_bounds(false, 0.2, 0.4), DepthBounds::Off);
        assert_eq!(
            depth_bounds(false, 0.9, 0.1),
            DepthBounds::Off,
            "disabled wins"
        );
        assert_eq!(
            depth_bounds(true, 0.0, 1.0),
            DepthBounds::Off,
            "the defaults"
        );
        assert_eq!(
            depth_bounds(true, -5.0, 7.0),
            DepthBounds::Off,
            "clamped to [0, 1]"
        );
        assert_eq!(DepthBounds::Off.wire(), (0.0, 1.0));
    }

    #[test]
    fn ranges_are_clamped_into_zero_one() {
        assert_eq!(
            depth_bounds(true, 0.25, 0.75),
            DepthBounds::Range(0.25, 0.75)
        );
        assert_eq!(depth_bounds(true, -1.0, 0.5), DepthBounds::Range(0.0, 0.5));
        assert_eq!(depth_bounds(true, 0.5, 3.0), DepthBounds::Range(0.5, 1.0));
        assert_eq!(
            depth_bounds(true, 0.5, 0.5),
            DepthBounds::Range(0.5, 0.5),
            "a point"
        );
        assert_eq!(depth_bounds(true, 0.0, 0.0), DepthBounds::Range(0.0, 0.0));
        assert_eq!(depth_bounds(true, 1.0, 1.0), DepthBounds::Range(1.0, 1.0));
        let (min, _) = depth_bounds(true, -0.0, 0.5).wire();
        assert!(min.is_sign_positive(), "-0.0 is sent as +0.0");
        assert_eq!(
            depth_bounds(true, f32::NEG_INFINITY, 0.5),
            DepthBounds::Range(0.0, 0.5)
        );
        assert_eq!(
            depth_bounds(true, 0.5, f32::INFINITY),
            DepthBounds::Range(0.5, 1.0)
        );
    }

    /// The spec: NaN reads as 0 (the Windows runtime converts it for the driver).
    #[test]
    fn nan_reads_as_zero() {
        assert_eq!(
            depth_bounds(true, f32::NAN, 0.5),
            DepthBounds::Range(0.0, 0.5)
        );
        assert_eq!(
            depth_bounds(true, 0.5, f32::NAN),
            DepthBounds::Never,
            "(0.5, 0) is inverted"
        );
        assert_eq!(
            depth_bounds(true, f32::NAN, f32::NAN),
            DepthBounds::Range(0.0, 0.0)
        );
    }

    /// The spec: an inverted range fails every pixel. Metal has no such range, so the replay
    /// drops the draws; the wire value is Metal's "off".
    #[test]
    fn inverted_bounds_fail_every_pixel() {
        assert_eq!(depth_bounds(true, 0.75, 0.25), DepthBounds::Never);
        assert_eq!(
            depth_bounds(true, 2.0, 1.5),
            DepthBounds::Never,
            "inverted before clamping"
        );
        assert_eq!(depth_bounds(true, -1.0, -2.0), DepthBounds::Never);
        assert_eq!(DepthBounds::Never.wire(), (0.0, 1.0));
    }

    /// Whatever the app passes, a wire value is one the gpucmd decoder (and Metal) accepts.
    #[test]
    fn every_wire_value_is_valid_for_metal() {
        let vals = [
            f32::NAN,
            f32::NEG_INFINITY,
            -1.0,
            -0.0,
            0.0,
            1e-30,
            0.3,
            0.999_999,
            1.0,
            1.000_001,
            f32::INFINITY,
            f32::MAX,
            f32::MIN,
        ];
        for &a in &vals {
            for &b in &vals {
                for e in [false, true] {
                    let (min, max) = depth_bounds(e, a, b).wire();
                    assert!(
                        (0.0..=1.0).contains(&min) && (0.0..=1.0).contains(&max) && min <= max,
                        "({a}, {b}) -> ({min}, {max})"
                    );
                }
            }
        }
    }
}
