//! The per-title switch (no-bottles profiles: the controller's `upscale` run option or
//! apps/compat/upscale.json sets `VMMATE_UPSCALE` for the program's process).
//!
//! - `off` (default): nothing changes; the FFX / NGX entry points report no upscaler.
//! - `spatial`: a Present scaled up into a larger frame (a display mode below the screen, a
//!   swap chain smaller than its window) uses MetalFX spatial instead of the default filter.
//!
//! Independent of the profile: the present filter ([`PresentFilter`], `VMMATE_PRESENT_FILTER`)
//! and the percentages of the Mac screen's own-aspect display modes ([`MAC_ASPECT_PERCENTS`],
//! listed by win32u for every process: engine patch 0255, docs/designs/display-modes.md).
//! Performance mode's switches and mode choice are vmmate-perfmode's (re-exported here).
//! - `temporal`: `spatial`, plus FSR 3.1 and DLSS evaluate on MetalFX temporal.
//!
//! The FSR 3.1 / DLSS front ends also serve without `temporal` when the controller marks the
//! launch as a game ([`ENV_FRONTENDS`]): the game's own DLSS / FSR menu entry is there and the
//! player turns it on in the game; nothing changes at present (no spatial upscale).

pub use vmmate_perfmode::{
    DEFAULT_MIN_FPS, DEFAULT_SCALE, DEFAULT_SHARPEN_STOPS, ENV_PERFMODE, ENV_PERFMODE_INTERP,
    ENV_PERFMODE_MIN_FPS, ENV_PERFMODE_SCALER, ENV_PERFMODE_SHARPEN, ENV_PERFMODE_SHARPEN_STOPS,
    ENV_SCALE, Interp, PRESETS, Perf, PerfMode, Scaler, fg, label_of, parse_scale, perfmode_mode,
    preset_name, scale_percent, scaled, sharpen_stops, sharpen_word, sharpness,
};

/// `VMMATE_UPSCALE`.
pub const ENV: &str = "VMMATE_UPSCALE";
/// `VMMATE_UPSCALE_NGX=0`: the kill switch of the NGX (DLSS) entry points and the NVIDIA identity
/// they need (nvapi64, the NGXCore key, DXGI vendor 0x10de); on whenever the front ends serve.
/// An x64-caller probe, a private test, pins the MSVC
/// vtable order and the callbacks.
pub const ENV_NGX: &str = "VMMATE_UPSCALE_NGX";
/// `VMMATE_UPSCALE_FRONTENDS=1`: the controller marks a game launch (crates/vmmate
/// `apply_upscale`); the FFX and NGX front ends serve MetalFX temporal without `temporal`, so
/// the game offers its DLSS / FSR option. An explicit `VMMATE_UPSCALE=off` wins. The
/// controller's own `VMMATE_UPSCALE_FRONTENDS=0` is the kill switch (it then never sets it).
pub const ENV_FRONTENDS: &str = "VMMATE_UPSCALE_FRONTENDS";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Off,
    Spatial,
    Temporal,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "off" | "none" => Some(Mode::Off),
            "spatial" => Some(Mode::Spatial),
            "1" | "on" | "temporal" => Some(Mode::Temporal),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Spatial => "spatial",
            Mode::Temporal => "temporal",
        }
    }

    /// Presents scaled up into a larger frame use MetalFX spatial.
    pub fn spatial_present(self) -> bool {
        self != Mode::Off
    }

    /// The FFX / NGX entry points offer an upscaler.
    pub fn temporal(self) -> bool {
        self == Mode::Temporal
    }
}

impl From<PerfMode> for Mode {
    /// The upscaling at present a performance mode implies.
    fn from(m: PerfMode) -> Mode {
        match m {
            PerfMode::Off => Mode::Off,
            PerfMode::Spatial | PerfMode::Interp => Mode::Spatial,
            PerfMode::Temporal => Mode::Temporal,
        }
    }
}

/// The process's upscaling profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile {
    pub mode: Mode,
    /// Render scale per axis for the extra display modes, percent.
    pub scale_percent: u32,
    /// [`ENV_NGX`]: the NGX entry points are not switched off.
    pub ngx: bool,
    /// [`ENV_NGX`] `1`: NGX asked for by name, so a temporal launch without the front ends'
    /// mark serves it too.
    pub ngx_asked: bool,
    /// [`ENV_PERFMODE_SCALER`] (`Scaler::fused_frames`): a Present scaled up is filtered straight
    /// into the frame's memory by one compute pass instead of MetalFX spatial plus a copy. The
    /// default under a performance mode.
    pub fused: bool,
    /// [`ENV_PERFMODE_SCALER`] (`Scaler::sharpens_layer`) under a performance mode that renders
    /// scaled: the hosted layer route draws its image with RCAS sharpening at the render size
    /// before Core Animation stretches it (docs/designs/perfmode.md PM3).
    pub sharpen_layer: bool,
    /// The RCAS sharpness factor in thousandths ([`ENV_PERFMODE_SHARPEN`]; 0 = none, always 0 without
    /// a performance mode that renders scaled, so an explicit fused scaler alone filters unsharpened;
    /// an integer so the profile stays `Eq`): [`Self::sharpness`].
    pub sharpness_milli: u16,
    /// [`ENV_FRONTENDS`]: the launch is a game, so the front ends serve whatever the mode.
    pub frontends: bool,
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            mode: Mode::Off,
            scale_percent: DEFAULT_SCALE,
            ngx: true,
            ngx_asked: false,
            fused: false,
            sharpen_layer: false,
            sharpness_milli: 0,
            frontends: false,
        }
    }
}

impl Profile {
    /// From the environment through `get` (an unknown value is `off`: never upscale by
    /// accident).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Profile {
        // an explicit VMMATE_UPSCALE wins; unset, the performance mode decides
        // (docs/designs/perfmode.md: spatial and interp upscale at present, temporal also serves
        // the FFX / NGX front ends)
        let explicit = get(ENV).map(|v| Mode::parse(&v).unwrap_or(Mode::Off));
        let mode = explicit.unwrap_or_else(|| Mode::from(PerfMode::from_lookup(&get)));
        let scale_percent = scale_percent(&get);
        let ngx = get(ENV_NGX).is_none_or(|v| v.trim() != "0");
        let ngx_asked = get(ENV_NGX).is_some_and(|v| v.trim() == "1");
        let perf = Perf::from_lookup(&get);
        let scaler = Scaler::from_lookup(&get, perf.renders_scaled());
        let frontends =
            explicit != Some(Mode::Off) && get(ENV_FRONTENDS).is_some_and(|v| v.trim() == "1");
        Profile {
            mode,
            scale_percent,
            ngx,
            ngx_asked,
            fused: scaler.fused_frames(),
            sharpen_layer: perf.renders_scaled() && scaler.sharpens_layer(),
            sharpness_milli: if perf.renders_scaled() {
                milli(sharpness(&get))
            } else {
                0
            },
            frontends,
        }
    }

    /// The RCAS sharpness factor (0: none).
    pub fn sharpness(&self) -> f32 {
        f32::from(self.sharpness_milli) / 1000.0
    }

    /// The FFX and NGX entry points offer an upscaler: temporal, or a game launch
    /// ([`ENV_FRONTENDS`]).
    pub fn frontends_served(&self) -> bool {
        self.mode.temporal() || self.frontends
    }

    /// The NGX (DLSS) entry points and the NVIDIA identity (DXGI vendor 0x10de, nvapi64, the
    /// NGXCore key) serve: a game launch's front ends ([`ENV_FRONTENDS`]) with NGX not switched
    /// off, or any served front end with NGX asked for by name ([`ENV_NGX`] `1`). Temporal alone
    /// (`VMMATE_UPSCALE=temporal`, the temporal preset) keeps the real vendor.
    pub fn ngx_served(&self) -> bool {
        (self.frontends && self.ngx) || (self.frontends_served() && self.ngx_asked)
    }

    /// The process's profile (read once).
    pub fn current() -> Profile {
        static P: std::sync::OnceLock<Profile> = std::sync::OnceLock::new();
        *P.get_or_init(|| Profile::from_lookup(|k| std::env::var(k).ok()))
    }
}

/// The percentages of the physical size win32u adds to its emulated mode list when no fixed
/// size has the physical size's aspect (a Mac panel, about 1.54:1). Engine patch 0255
/// (`win32u: emulated modes`) holds the same numbers and the rule that uses them.
pub const MAC_ASPECT_PERCENTS: [u32; 4] = [75, 67, 59, 50];

/// `VMMATE_PRESENT_FILTER`: how a Present is scaled into a frame of another size.
pub const ENV_FILTER: &str = "VMMATE_PRESENT_FILTER";

/// The present filter (docs/designs/display-modes.md "Integer vs bilinear vs bicubic").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PresentFilter {
    /// Nearest for an exact integer ratio, linear when shrinking, bicubic otherwise.
    #[default]
    Auto,
    Nearest,
    Linear,
    /// Catmull-Rom (5 taps).
    Bicubic,
}

impl PresentFilter {
    pub fn parse(s: &str) -> Option<PresentFilter> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" | "default" => Some(PresentFilter::Auto),
            "nearest" | "point" | "integer" | "pixel" => Some(PresentFilter::Nearest),
            "linear" | "bilinear" => Some(PresentFilter::Linear),
            "bicubic" | "cubic" | "catmull-rom" => Some(PresentFilter::Bicubic),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            PresentFilter::Auto => "auto",
            PresentFilter::Nearest => "nearest",
            PresentFilter::Linear => "linear",
            PresentFilter::Bicubic => "bicubic",
        }
    }

    /// The process's filter (read once; an unknown value is `auto`).
    pub fn current() -> PresentFilter {
        static F: std::sync::OnceLock<PresentFilter> = std::sync::OnceLock::new();
        *F.get_or_init(|| {
            std::env::var(ENV_FILTER)
                .ok()
                .and_then(|v| PresentFilter::parse(&v))
                .unwrap_or_default()
        })
    }

    /// The filter for an image of `src` size drawn at `dst` size (never `Auto`): the same
    /// size or one integer factor on both axes -> nearest (exact), smaller on an axis ->
    /// linear, else bicubic; a fixed choice stays.
    pub fn resolve(self, src: (u32, u32), dst: (u32, u32)) -> PresentFilter {
        if self != PresentFilter::Auto {
            return self;
        }
        let (sw, sh) = (src.0.max(1), src.1.max(1));
        if dst.0 < sw || dst.1 < sh {
            return PresentFilter::Linear;
        }
        if dst.0.is_multiple_of(sw) && dst.1.is_multiple_of(sh) && dst.0 / sw == dst.1 / sh {
            return PresentFilter::Nearest;
        }
        PresentFilter::Bicubic
    }
}

/// A sharpness factor (0..=1) in thousandths.
fn milli(f: f32) -> u16 {
    (f.clamp(0.0, 1.0) * 1000.0).round() as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Engine patch 0255 lists the same percentages win32u adds (a preset whose mode is missing
    /// would fall back to a smaller one while its label names the preset).
    #[test]
    fn mac_aspect_percents_match_patch_0255() {
        let patch = include_str!(
            "../../../engine/patches/0255-win32u-emulated-modes-mac-aspect-and-dpi.patch"
        );
        let line = patch
            .lines()
            .find(|l| l.contains("static const UINT mac_aspect_percents[] = {"))
            .expect("the percent list in patch 0255");
        let list = &line[line.find('{').unwrap() + 1..line.find('}').unwrap()];
        let got: Vec<u32> = list.split(',').map(|v| v.trim().parse().unwrap()).collect();
        assert_eq!(got, MAC_ASPECT_PERCENTS);
        for (_, p) in PRESETS {
            assert!(MAC_ASPECT_PERCENTS.contains(&p), "preset {p} % is listed");
        }
    }

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn upscale_follows_perfmode_unless_set() {
        let up = |pairs: &[(&str, &str)]| Profile::from_lookup(lookup(pairs)).mode;
        assert_eq!(up(&[(ENV_PERFMODE, "spatial")]), Mode::Spatial);
        assert_eq!(up(&[(ENV_PERFMODE, "interp")]), Mode::Spatial);
        assert_eq!(up(&[(ENV_PERFMODE, "temporal")]), Mode::Temporal);
        assert_eq!(up(&[(ENV_PERFMODE, "0")]), Mode::Off);
        assert_eq!(
            up(&[(ENV_PERFMODE, "interp"), (ENV, "off")]),
            Mode::Off,
            "an explicit VMMATE_UPSCALE wins"
        );
        assert_eq!(
            up(&[(ENV_PERFMODE, "spatial"), (ENV, "temporal")]),
            Mode::Temporal
        );
    }

    #[test]
    fn frontends_serve_game_launches_without_spatial_present() {
        let p = |pairs: &[(&str, &str)]| Profile::from_lookup(lookup(pairs));
        let game = p(&[(ENV_FRONTENDS, "1")]);
        assert!(game.frontends_served() && game.ngx_served());
        assert_eq!(game.mode, Mode::Off, "no MetalFX spatial at present");
        assert!(!game.mode.spatial_present());
        let no_ngx = p(&[(ENV_FRONTENDS, "1"), (ENV_NGX, "0")]);
        assert!(no_ngx.frontends_served() && !no_ngx.ngx_served());
        assert!(
            !p(&[(ENV_FRONTENDS, "1"), (ENV, "off")]).frontends_served(),
            "an explicit off wins"
        );
        assert!(
            !p(&[(ENV_FRONTENDS, "1"), (ENV, "bogus")]).frontends_served(),
            "an unknown mode is off"
        );
        let sp = p(&[(ENV_FRONTENDS, "1"), (ENV, "spatial")]);
        assert!(sp.frontends_served() && sp.mode.spatial_present());
        let pm = p(&[(ENV_FRONTENDS, "1"), (ENV_PERFMODE, "spatial")]);
        assert!(pm.frontends_served() && pm.mode == Mode::Spatial);
        for v in ["0", "", "yes"] {
            assert!(!p(&[(ENV_FRONTENDS, v)]).frontends_served(), "{v:?}");
        }
        assert!(
            !p(&[]).frontends_served(),
            "off without the controller's mark"
        );
    }

    #[test]
    fn fused_scaler_is_the_perfmode_default_and_metalfx_stays_on_request() {
        let p = |pairs: &[(&str, &str)]| Profile::from_lookup(lookup(pairs));
        // PM3: the fused Catmull-Rom + RCAS pass is performance mode's scaler
        let s = p(&[(ENV_PERFMODE, "spatial")]);
        assert!(s.fused && s.sharpen_layer);
        assert!(p(&[(ENV_PERFMODE, "spatial"), (ENV_PERFMODE_SCALER, " Fused ")]).fused);
        let m = p(&[(ENV_PERFMODE, "spatial"), (ENV_PERFMODE_SCALER, "metalfx")]);
        assert!(!m.fused && !m.sharpen_layer);
        let c = p(&[(ENV_PERFMODE, "interp"), (ENV_PERFMODE_SCALER, "ca")]);
        assert!(c.fused && !c.sharpen_layer);
        assert!(p(&[(ENV_PERFMODE, "spatial"), (ENV_PERFMODE_SCALER, "fsr")]).fused);
        // an explicit VMMATE_UPSCALE=spatial without a performance mode keeps MetalFX
        let u = p(&[(ENV, "spatial")]);
        assert!(!u.fused && !u.sharpen_layer);
        let f = p(&[(ENV, "spatial"), (ENV_PERFMODE_SCALER, "fused")]);
        assert!(
            f.fused,
            "the fused scaler on request (main's tests/present_fused.rs)"
        );
        assert_eq!(
            f.sharpness(),
            0.0,
            "RCAS only when a performance mode renders scaled"
        );
        // sharpening: stops, off
        assert_eq!(p(&[(ENV_PERFMODE_SHARPEN, "off")]).sharpness(), 0.0);
        assert_eq!(p(&[(ENV_PERFMODE_SHARPEN, "0")]).sharpness(), 0.0);
        let pm = (ENV_PERFMODE, "spatial");
        assert_eq!(p(&[pm, (ENV_PERFMODE_SHARPEN, "0")]).sharpness(), 0.0);
        assert_eq!(p(&[pm, (ENV_PERFMODE_SHARPEN_STOPS, "0")]).sharpness(), 1.0);
        assert!((p(&[pm]).sharpness() - (-DEFAULT_SHARPEN_STOPS).exp2()).abs() < 1e-3);
    }

    #[test]
    fn profile_defaults_off_and_refuses_unknown_values() {
        assert_eq!(Profile::from_lookup(lookup(&[])), Profile::default());
        let p = Profile::from_lookup(lookup(&[(ENV, "fsr9000")]));
        assert_eq!(p.mode, Mode::Off);
        let p = Profile::from_lookup(lookup(&[(ENV, " Temporal "), (ENV_SCALE, "50")]));
        assert_eq!(
            p,
            Profile {
                mode: Mode::Temporal,
                scale_percent: 50,
                ngx: true,
                ngx_asked: false,
                fused: false,
                sharpen_layer: false,
                sharpness_milli: 0,
                frontends: false,
            }
        );
        // temporal alone serves the front ends but keeps the real vendor (no NVIDIA identity)
        assert!(!p.ngx_served() && p.frontends_served());
        let pm = Profile::from_lookup(lookup(&[(ENV_PERFMODE, "temporal")]));
        assert!(
            !pm.ngx_served() && pm.frontends_served(),
            "the temporal preset alone"
        );
        let p = Profile::from_lookup(lookup(&[(ENV, "temporal"), (ENV_NGX, "1")]));
        assert!(p.ngx_served(), "NGX asked for by name");
        let p = Profile::from_lookup(lookup(&[(ENV, "temporal"), (ENV_NGX, "0")]));
        assert!(!p.ngx_served() && p.frontends_served());
        let p = Profile::from_lookup(lookup(&[(ENV, "spatial"), (ENV_NGX, "1")]));
        assert!(!p.ngx_served() && !p.frontends_served());
        assert!(!Profile::default().frontends_served());
        // out of range scales fall back to the default
        for bad in ["10", "100", "x", "-5"] {
            let p = Profile::from_lookup(lookup(&[(ENV, "spatial"), (ENV_SCALE, bad)]));
            assert_eq!(p.scale_percent, DEFAULT_SCALE, "{bad}");
        }
        assert!(Mode::Spatial.spatial_present() && !Mode::Spatial.temporal());
        assert!(Mode::Temporal.spatial_present() && Mode::Temporal.temporal());
        assert!(!Mode::Off.spatial_present());
        for m in [Mode::Off, Mode::Spatial, Mode::Temporal] {
            assert_eq!(Mode::parse(m.name()), Some(m));
        }
    }

    #[test]
    fn present_filter_parse_and_auto_choice() {
        for f in [
            PresentFilter::Auto,
            PresentFilter::Nearest,
            PresentFilter::Linear,
            PresentFilter::Bicubic,
        ] {
            assert_eq!(PresentFilter::parse(f.name()), Some(f));
        }
        assert_eq!(
            PresentFilter::parse(" Bilinear "),
            Some(PresentFilter::Linear)
        );
        assert_eq!(PresentFilter::parse("lanczos"), None);
        let a = PresentFilter::Auto;
        // the same size and exact integer factors: nearest
        assert_eq!(a.resolve((1280, 720), (1280, 720)), PresentFilter::Nearest);
        assert_eq!(a.resolve((1280, 720), (2560, 1440)), PresentFilter::Nearest);
        assert_eq!(a.resolve((640, 480), (1920, 1440)), PresentFilter::Nearest);
        // different factors per axis, or not integer: bicubic
        assert_eq!(a.resolve((640, 480), (1920, 960)), PresentFilter::Bicubic);
        assert_eq!(a.resolve((1280, 720), (1920, 1080)), PresentFilter::Bicubic);
        // shrinking on either axis: linear
        assert_eq!(a.resolve((1920, 1080), (1280, 720)), PresentFilter::Linear);
        assert_eq!(a.resolve((1280, 720), (2560, 700)), PresentFilter::Linear);
        // zero source sizes do not divide by zero
        assert_eq!(a.resolve((0, 0), (4, 4)), PresentFilter::Nearest);
        // a fixed choice stays
        assert_eq!(
            PresentFilter::Bicubic.resolve((10, 10), (20, 20)),
            PresentFilter::Bicubic
        );
    }
}
