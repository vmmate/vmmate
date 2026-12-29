//! HDR1 (docs/designs/hdr-edr.md): the rules of DXGI's HDR answers, portable (the COM glue is
//! com/hdr.rs). `VMMATE_HDR=1` turns them on (default off: every answer as before); the
//! controller passes the screen's potential EDR headroom as `VMMATE_HDR_HEADROOM`.

use std::sync::OnceLock;
use vmmate_gpucmd::hdr::{Hdr10, Space};

/// Below this headroom (EDR multiples of SDR white) a title's HDR grade looks worse than its
/// SDR one: the output stays SDR.
pub const MIN_HEADROOM: f32 = 1.5;

/// DXGI_COLOR_SPACE_TYPE values this block knows.
pub mod cs {
    pub const G22_NONE_P709: i32 = 0;
    pub const G10_NONE_P709: i32 = 1;
    pub const G2084_NONE_P2020: i32 = 12;
}

/// DXGI_FORMAT values of the HDR swap chains.
pub mod fmt {
    pub const R16G16B16A16_FLOAT: u32 = 10;
    pub const R10G10B10A2_UNORM: u32 = 24;
}

/// DXGI_SWAP_EFFECT values of the flip model (HDR colour spaces need it, as on Windows).
pub fn flip_model(swap_effect: i32) -> bool {
    matches!(swap_effect, 3 | 4)
}

pub(crate) fn switch_value(v: Option<&str>) -> bool {
    v == Some("1")
}

/// `VMMATE_HDR=1` (read once; exactly 1, a new feature that stays off by default).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch_value(std::env::var("VMMATE_HDR").ok().as_deref()))
}

/// A headroom value: finite, 1 to 64 (an XDR panel says 16).
pub(crate) fn parse_headroom(v: Option<&str>) -> Option<f32> {
    let h: f32 = v?.trim().parse().ok()?;
    (h.is_finite() && (1.0..=64.0).contains(&h)).then_some(h)
}

/// Whether performance mode (`VMMATE_PERFMODE` set to a mode) is on: its passes run on the
/// presenter's frames, which cannot show EDR yet.
pub(crate) fn blocked(perfmode: Option<&str>) -> bool {
    perfmode.is_some_and(|m| !m.is_empty() && m != "off" && m != "0")
}

/// PR1's in-process layer (`VMMATE_PRESENT_INPROC`, on unless `=0`): with the presenter as the
/// desktop (the default display route, whose frames are 8-bit), the one route besides winemac's
/// window layers that draws into a CAMetalLayer.
pub fn inproc() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_switches::PRESENT_INPROC.on())
}

/// The headroom an HDR output has, or None: SDR (switch off, no or too little headroom, or a
/// route that cannot show EDR).
pub(crate) fn hdr_headroom(on: bool, headroom: Option<f32>, blocked: bool) -> Option<f32> {
    headroom.filter(|h| on && !blocked && *h >= MIN_HEADROOM)
}

/// [`hdr_headroom`] of this process (read once).
pub fn output_headroom() -> Option<f32> {
    static H: OnceLock<Option<f32>> = OnceLock::new();
    *H.get_or_init(|| {
        let var = |k: &str| std::env::var(k).ok();
        hdr_headroom(
            enabled(),
            parse_headroom(var("VMMATE_HDR_HEADROOM").as_deref()),
            blocked(var("VMMATE_PERFMODE").as_deref()),
        )
    })
}

/// IDXGIOutput6::GetDesc1's HDR values for a screen with `headroom`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputDesc {
    pub red: [f32; 2],
    pub green: [f32; 2],
    pub blue: [f32; 2],
    pub white: [f32; 2],
    pub min_luminance: f32,
    pub max_luminance: f32,
    pub max_full_frame_luminance: f32,
}

/// The protocol minor of this process's executor (0: no device attached one yet), noted at
/// device creation with the switch on ([`note_executor_minor`]).
#[cfg(windows)]
static EXECUTOR_MINOR: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

#[cfg(windows)]
pub(crate) fn note_executor_minor(minor: u16) {
    EXECUTOR_MINOR.fetch_max(minor, std::sync::atomic::Ordering::Relaxed);
}

/// The headroom GetDesc1 reports an HDR output with: only once a device's executor
/// speaks [`vmmate_gpucmd::hdr::MINOR`]; before the first device, or with an older executor
/// (a lane snapshot on ref1's executor), the output is SDR, as CheckColorSpaceSupport answers.
#[cfg(any(windows, test))]
pub(crate) fn desc_headroom(headroom: Option<f32>, minor: u16) -> Option<f32> {
    headroom.filter(|_| minor >= vmmate_gpucmd::hdr::MINOR)
}

#[cfg(windows)]
pub(crate) fn executor_minor() -> u16 {
    EXECUTOR_MINOR.load(std::sync::atomic::Ordering::Relaxed)
}

/// Display P3 primaries and D65 (Mac panels), the peak at reference white (100 nits) times the
/// headroom, the full-frame level at most 1000 nits.
pub fn output_desc(headroom: f32) -> OutputDesc {
    let peak = (vmmate_gpucmd::hdr::REFERENCE_WHITE_NITS * headroom).round();
    OutputDesc {
        red: [0.680, 0.320],
        green: [0.265, 0.690],
        blue: [0.150, 0.060],
        white: [0.3127, 0.3290],
        min_luminance: 0.1,
        max_luminance: peak,
        max_full_frame_luminance: peak.min(1000.0),
    }
}

/// The encoding a DXGI colour space names, for the spaces swap chains can take here.
pub fn space_of(color_space: i32) -> Option<Space> {
    match color_space {
        cs::G22_NONE_P709 => Some(Space::Sdr),
        cs::G2084_NONE_P2020 => Some(Space::Pq),
        cs::G10_NONE_P709 => Some(Space::ScRgb),
        _ => None,
    }
}

/// Whether a swap chain of `format` (flip model or not) may present in `space`: SDR always
/// (today's answer); PQ on R10G10B10A2_UNORM and scRGB on R16G16B16A16_FLOAT, flip model,
/// only where `hdr` (an HDR output that this swap chain's executor can show).
pub fn supported(space: Space, format: u32, flip: bool, hdr: bool) -> bool {
    match space {
        Space::Sdr => true,
        Space::Pq => hdr && flip && format == fmt::R10G10B10A2_UNORM,
        Space::ScRgb => hdr && flip && format == fmt::R16G16B16A16_FLOAT,
    }
}

/// The encoding a Present of a swap chain goes out in: the colour space the app set while
/// the format still allows it, else SDR; one that never set any is scRGB when it is FP16 and
/// may be (Windows' default for FP16 swap chains on an HDR output), else SDR.
pub fn effective(set: Option<Space>, format: u32, flip: bool, hdr: bool) -> Space {
    match set {
        Some(s) if supported(s, format, flip, hdr) => s,
        Some(_) => Space::Sdr,
        None if supported(Space::ScRgb, format, flip, hdr) => Space::ScRgb,
        None => Space::Sdr,
    }
}

/// DXGI_HDR_METADATA_TYPE values.
pub mod meta_type {
    pub const NONE: i32 = 0;
    pub const HDR10: i32 = 1;
    pub const HDR10PLUS: i32 = 2;
}

/// What SetHDRMetaData does with the switch on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaCall {
    /// Store this (None: clear).
    Set(Option<Hdr10>),
    /// Accepted, nothing kept (HDR10+ and unknown types, as before).
    Ignore,
    /// E_INVALIDARG.
    Invalid,
}

/// SetHDRMetaData(`ty`, `size`, `data`): NONE clears; HDR10 needs a non-null 28-byte struct,
/// and values out of range ([`Hdr10::valid`]) are kept as none (S_OK, the system's defaults).
pub fn meta_call(ty: i32, size: u32, data: Option<&[u8]>) -> MetaCall {
    match ty {
        meta_type::NONE => MetaCall::Set(None),
        meta_type::HDR10 => match data {
            Some(b) if size as usize == Hdr10::BYTES && b.len() == Hdr10::BYTES => {
                let mut a = [0u8; Hdr10::BYTES];
                a.copy_from_slice(b);
                MetaCall::Set(Some(Hdr10::from_bytes(&a)).filter(Hdr10::valid))
            }
            _ => MetaCall::Invalid,
        },
        _ => MetaCall::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_is_exactly_one() {
        assert!(switch_value(Some("1")));
        for v in [None, Some(""), Some("0"), Some("2"), Some(" 1"), Some("on")] {
            assert!(!switch_value(v), "{v:?}");
        }
    }

    #[test]
    fn headroom_parses_and_gates_the_output() {
        assert_eq!(parse_headroom(Some("2")), Some(2.0));
        assert_eq!(parse_headroom(Some(" 16.0 ")), Some(16.0));
        for bad in [
            None,
            Some(""),
            Some("x"),
            Some("NaN"),
            Some("inf"),
            Some("0.5"),
            Some("65"),
        ] {
            assert_eq!(parse_headroom(bad), None, "{bad:?}");
        }
        assert_eq!(hdr_headroom(true, Some(2.0), false), Some(2.0));
        assert_eq!(hdr_headroom(true, Some(1.5), false), Some(1.5));
        assert_eq!(
            hdr_headroom(true, Some(1.4), false),
            None,
            "too little headroom"
        );
        assert_eq!(hdr_headroom(false, Some(16.0), false), None, "switch off");
        assert_eq!(
            hdr_headroom(true, None, false),
            None,
            "no headroom passed in"
        );
        assert_eq!(hdr_headroom(true, Some(16.0), true), None, "blocked route");
    }

    #[test]
    fn performance_mode_blocks_hdr() {
        assert!(!blocked(None));
        assert!(blocked(Some("interp")));
        assert!(blocked(Some("1")));
        for off in [Some(""), Some("off"), Some("0")] {
            assert!(!blocked(off), "{off:?}");
        }
    }

    #[test]
    fn output_desc_follows_the_headroom() {
        let air = output_desc(2.0);
        assert_eq!(
            (air.max_luminance, air.max_full_frame_luminance),
            (200.0, 200.0)
        );
        let xdr = output_desc(16.0);
        assert_eq!(
            (xdr.max_luminance, xdr.max_full_frame_luminance),
            (1600.0, 1000.0)
        );
        assert!(xdr.min_luminance > 0.0 && xdr.min_luminance < 1.0);
        assert_eq!(air.white, [0.3127, 0.3290]);
    }

    #[test]
    fn support_follows_format_flip_and_output() {
        use fmt::{R10G10B10A2_UNORM as R10, R16G16B16A16_FLOAT as F16};
        const BGRA8: u32 = 87;
        for f in [BGRA8, R10, F16] {
            for flip in [false, true] {
                for hdr in [false, true] {
                    assert!(supported(Space::Sdr, f, flip, hdr), "G22 always");
                }
            }
        }
        assert!(supported(Space::Pq, R10, true, true));
        assert!(supported(Space::ScRgb, F16, true, true));
        assert!(!supported(Space::Pq, F16, true, true));
        assert!(!supported(Space::Pq, BGRA8, true, true));
        assert!(!supported(Space::ScRgb, R10, true, true));
        assert!(!supported(Space::Pq, R10, false, true), "bitblt model");
        assert!(!supported(Space::Pq, R10, true, false), "SDR output");
        assert!(!supported(Space::ScRgb, F16, true, false), "SDR output");
        assert_eq!(space_of(cs::G2084_NONE_P2020), Some(Space::Pq));
        assert_eq!(space_of(cs::G10_NONE_P709), Some(Space::ScRgb));
        assert_eq!(space_of(cs::G22_NONE_P709), Some(Space::Sdr));
        assert_eq!(space_of(2), None, "studio range");
        assert!(flip_model(3) && flip_model(4) && !flip_model(0) && !flip_model(1));
    }

    #[test]
    fn effective_space_at_present() {
        use fmt::{R10G10B10A2_UNORM as R10, R16G16B16A16_FLOAT as F16};
        assert_eq!(
            effective(None, F16, true, true),
            Space::ScRgb,
            "Windows' FP16 default"
        );
        assert_eq!(effective(None, F16, true, false), Space::Sdr, "SDR output");
        assert_eq!(effective(None, R10, true, true), Space::Sdr);
        assert_eq!(
            effective(Some(Space::Sdr), F16, true, true),
            Space::Sdr,
            "explicit G22"
        );
        assert_eq!(effective(Some(Space::Pq), R10, true, true), Space::Pq);
        assert_eq!(
            effective(Some(Space::Pq), 87, true, true),
            Space::Sdr,
            "resized to 8 bits"
        );
    }

    #[test]
    fn desc_reports_hdr_only_to_an_hdr_executor() {
        let m = vmmate_gpucmd::hdr::MINOR;
        assert_eq!(desc_headroom(Some(2.0), m), Some(2.0));
        assert_eq!(desc_headroom(Some(2.0), m + 1), Some(2.0));
        assert_eq!(desc_headroom(Some(2.0), m - 1), None, "older executor");
        assert_eq!(desc_headroom(Some(2.0), 0), None, "no device yet");
        assert_eq!(desc_headroom(None, m), None);
    }

    #[test]
    fn metadata_calls() {
        let mut b = [0u8; 28];
        b[16..20].copy_from_slice(&1000u32.to_le_bytes());
        match meta_call(meta_type::HDR10, 28, Some(&b)) {
            MetaCall::Set(Some(m)) => assert_eq!(m.max_mastering, 1000),
            other => panic!("{other:?}"),
        }
        assert_eq!(meta_call(meta_type::NONE, 0, None), MetaCall::Set(None));
        assert_eq!(
            meta_call(meta_type::HDR10, 28, Some(&[0xFF; 28])),
            MetaCall::Set(None),
            "out of range: none"
        );
        assert_eq!(
            meta_call(meta_type::HDR10, 27, Some(&b[..27])),
            MetaCall::Invalid
        );
        assert_eq!(meta_call(meta_type::HDR10, 28, None), MetaCall::Invalid);
        assert_eq!(meta_call(meta_type::HDR10, 32, Some(&b)), MetaCall::Invalid);
        assert_eq!(meta_call(meta_type::HDR10PLUS, 0, None), MetaCall::Ignore);
        assert_eq!(meta_call(7, 0, None), MetaCall::Ignore);
    }

    #[test]
    fn inproc_switch_defaults_on_and_kills_on_zero() {
        let env_of = |pairs: &[(&str, &str)]| {
            vmmate_switches::PRESENT_INPROC.on_in(|k| {
                pairs
                    .iter()
                    .find(|&&(pk, _)| pk == k)
                    .map(|&(_, v)| v.to_string())
            })
        };
        assert!(env_of(&[]));
        assert!(env_of(&[("VMMATE_PRESENT_INPROC", "1")]));
        assert!(!env_of(&[("VMMATE_PRESENT_INPROC", "0")]));
    }
}
