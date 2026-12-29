//! vmmate-media: VMMate's own Media Foundation codec layer (docs/designs/mfplat-rust.md,
//! Option B). Our own code (GPL-3.0-or-later). Sources: ITU-T H.264,
//! Microsoft's Media Foundation documentation and Apple's SDK headers.
//!
//! - [`bits`], [`h264`]: Annex B byte streams into access units (parameter sets, picture
//!   boundaries, picture order counts). Platform-independent, host-tested.
//! - [`reorder`]: decoding order to display order.
//! - [`decoder`]: the backend-independent H.264 decoder front an `IMFTransform` drives.
//! - `vt` (macOS): the VideoToolbox backend (the native side, inside the engine's unix library).

pub mod aac;
pub mod abi;
pub mod avi;
pub mod bits;
pub mod color;
pub mod convert;
pub mod decoder;
pub mod h264;
pub mod mkv;
pub mod mp4;
pub mod mp4mux;
pub mod mpeg2dec;
pub mod mpegvideo;
pub mod opus;
pub mod reorder;
pub mod resample;
pub mod splitter;
pub mod vfwcodec;
pub mod vidcodec;
pub mod vorbis;
pub mod vp8dec;

/// The A5 cutscene-codec paths (docs/designs/mfplat-rust.md 10c: the built-in MPEG-2, VP8 and
/// MPEG-4 Part 2 decoders, MPEG-2 in the MPEG splitter and DirectShow decoder, WMV-in-AVI through
/// the decoding parser): `VMMATE_MEDIA_GAPS=1`. Off by default: whether the built-in decoders
/// join the shipped set is decided separately (docs/release/all-on-switches.md);
/// the flip is [`gaps_value`]'s one line. Unset, `0` or any other value keeps every path as it
/// was before A5.
pub fn gaps() -> bool {
    static G: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *G.get_or_init(|| gaps_value(std::env::var("VMMATE_MEDIA_GAPS").ok().as_deref()))
}

/// [`gaps`] for a value of the switch: on only when it is exactly `1`.
#[must_use]
pub fn gaps_value(v: Option<&str>) -> bool {
    v == Some("1")
}

#[cfg(target_os = "macos")]
pub mod at;
#[cfg(windows)]
mod com;
#[cfg(target_os = "macos")]
pub mod dmo;
#[cfg(target_os = "macos")]
pub mod imageio;
#[cfg(target_os = "macos")]
pub mod unix;
#[cfg(target_os = "macos")]
pub mod vt;
#[cfg(target_os = "macos")]
pub mod vtenc;
#[cfg(target_os = "macos")]
pub mod vtmpegdec;
#[cfg(target_os = "macos")]
pub mod vtvideo;

#[cfg(test)]
mod gaps_switch_tests {
    #[test]
    fn on_only_when_exactly_one() {
        assert!(!super::gaps_value(None));
        assert!(super::gaps_value(Some("1")));
        assert!(!super::gaps_value(Some("")));
        assert!(!super::gaps_value(Some("0")));
        assert!(!super::gaps_value(Some(" 1")));
    }
}
