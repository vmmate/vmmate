//! `vmmate-perfmode`: performance mode's switches and the display mode a session renders at
//! (docs/designs/perfmode.md). The controller, the GPU crates and vmmate-upscale (which re-exports
//! it) use it, and so does the LGPL desktop process (vmmate-desktop), which is why it is a crate of
//! its own and LGPL-2.1-or-later. No Wine code; it imports nothing.

pub mod fg;

/// `VMMATE_UPSCALE_SCALE`: the driver render scale in percent per axis (50-99, default 67).
pub const ENV_SCALE: &str = "VMMATE_UPSCALE_SCALE";
pub const DEFAULT_SCALE: u32 = 67;

/// The presets players know from FSR/DLSS and Mac ports (render scale per axis, percent):
/// `quality` 67, `balanced` 59, `performance` 50.
pub const PRESETS: [(&str, u32); 3] = [("quality", 67), ("balanced", 59), ("performance", 50)];

/// A render scale word: a preset name (any case) or a percent 50-99.
pub fn parse_scale(v: &str) -> Option<u32> {
    let v = v.trim();
    PRESETS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(v))
        .map(|&(_, p)| p)
        .or_else(|| v.parse::<u32>().ok().filter(|p| (50..=99).contains(p)))
}

/// The preset a render scale is, for labels (None for another percent).
pub fn preset_name(percent: u32) -> Option<&'static str> {
    PRESETS
        .iter()
        .find(|&&(_, p)| p == percent)
        .map(|&(n, _)| n)
}

/// The render scale per axis, percent, from [`ENV_SCALE`] ([`parse_scale`], else [`DEFAULT_SCALE`]).
pub fn scale_percent(get: &impl Fn(&str) -> Option<String>) -> u32 {
    get(ENV_SCALE)
        .and_then(|v| parse_scale(&v))
        .unwrap_or(DEFAULT_SCALE)
}

/// `VMMATE_PERFMODE`: performance mode (docs/designs/perfmode.md), off by default.
pub const ENV_PERFMODE: &str = "VMMATE_PERFMODE";
/// `VMMATE_PERFMODE_INTERP`: the frame generator, `auto` (default), `flow` or `metalfx`.
pub const ENV_PERFMODE_INTERP: &str = "VMMATE_PERFMODE_INTERP";
/// `VMMATE_PERFMODE_MIN_FPS`: no image is generated below this rendered rate (default
/// [`DEFAULT_MIN_FPS`], MetalFX's documented floor for its interpolator).
pub const ENV_PERFMODE_MIN_FPS: &str = "VMMATE_PERFMODE_MIN_FPS";
pub const DEFAULT_MIN_FPS: u32 = 30;
/// `VMMATE_PERFMODE_SCALER`: how a Present scaled up into a larger frame is drawn in spatial
/// mode ([`Scaler`]): `fused` (the default under a performance mode: on the frames route one
/// pass of Catmull-Rom plus RCAS sharpening straight into the frame's memory; on the hosted layer
/// route RCAS at the render size before Core Animation's stretch; docs/designs/perfmode.md
/// sections 2b and PM3), `metalfx` (MetalFX spatial into an image of the whole canvas, then the
/// gated copy and the red/blue swap; the hosted route unsharpened) or `ca` (the fused kernel on
/// the frames route, the hosted route unsharpened).
pub const ENV_PERFMODE_SCALER: &str = "VMMATE_PERFMODE_SCALER";
/// `VMMATE_PERFMODE_SHARPEN`: the RCAS sharpening of the fused scaler, `0`/`off` filters without
/// it, `1`/`on` (the default) sharpens by [`ENV_PERFMODE_SHARPEN_STOPS`].
pub const ENV_PERFMODE_SHARPEN: &str = "VMMATE_PERFMODE_SHARPEN";
/// `VMMATE_PERFMODE_SHARPEN_STOPS`: the sharpening's strength in stops as FSR's (0 strongest,
/// 2 weakest, default [`DEFAULT_SHARPEN_STOPS`]).
pub const ENV_PERFMODE_SHARPEN_STOPS: &str = "VMMATE_PERFMODE_SHARPEN_STOPS";
pub const DEFAULT_SHARPEN_STOPS: f32 = 0.25;

/// The present scaler of a spatial upscale ([`ENV_PERFMODE_SCALER`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scaler {
    /// The fused Catmull-Rom + RCAS pass on the frames route; RCAS before the stretch on the
    /// hosted route.
    Fused,
    /// MetalFX spatial on the frames route; the hosted route unsharpened.
    MetalFx,
    /// The fused pass on the frames route; the hosted route unsharpened.
    Ca,
}

impl Scaler {
    /// The scaler a spatial upscale uses: the switch's word, else [`Scaler::Fused`] under a
    /// performance mode and [`Scaler::MetalFx`] for an explicit `VMMATE_UPSCALE=spatial`
    /// alone (that switch asks for MetalFX by name).
    pub fn from_lookup(get: &impl Fn(&str) -> Option<String>, perfmode: bool) -> Scaler {
        match get(ENV_PERFMODE_SCALER)
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("fused") => Scaler::Fused,
            Some("metalfx") => Scaler::MetalFx,
            Some("ca") => Scaler::Ca,
            _ if perfmode => Scaler::Fused,
            _ => Scaler::MetalFx,
        }
    }

    /// The frames route filters with the fused kernel.
    pub fn fused_frames(self) -> bool {
        self != Scaler::MetalFx
    }

    /// The hosted layer route sharpens its image before Core Animation stretches it.
    pub fn sharpens_layer(self) -> bool {
        self == Scaler::Fused
    }
}

/// The words [`ENV_PERFMODE_SHARPEN`] accepts: `Some(false)` for `0`/`off`, `Some(true)` for
/// `1`/`on`.
pub fn sharpen_word(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "0" | "off" => Some(false),
        "1" | "on" => Some(true),
        _ => None,
    }
}

/// The stops [`ENV_PERFMODE_SHARPEN_STOPS`] accepts (0-2).
pub fn sharpen_stops(v: &str) -> Option<f32> {
    v.trim()
        .parse::<f32>()
        .ok()
        .filter(|s| (0.0..=2.0).contains(s))
}

/// The RCAS sharpness factor: 0 when [`ENV_PERFMODE_SHARPEN`] is `0`/`off`, else
/// `2^-stops` of [`ENV_PERFMODE_SHARPEN_STOPS`] (an unreadable value is the default).
pub fn sharpness(get: &impl Fn(&str) -> Option<String>) -> f32 {
    if get(ENV_PERFMODE_SHARPEN).and_then(|v| sharpen_word(&v)) == Some(false) {
        return 0.0;
    }
    let stops = get(ENV_PERFMODE_SHARPEN_STOPS)
        .and_then(|v| sharpen_stops(&v))
        .unwrap_or(DEFAULT_SHARPEN_STOPS);
    (-stops).exp2()
}

/// Performance mode: the game renders below the screen's size and is upscaled (`spatial`), or
/// upscaled through its own FSR/DLSS inputs where it has them (`temporal`, else as spatial),
/// and `interp` adds generated frames to spatial. Every FPS number of such a run carries
/// [`Perf::label`]: it is never native FPS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PerfMode {
    #[default]
    Off,
    Spatial,
    Temporal,
    Interp,
}

impl PerfMode {
    /// `0`, `off`, `none` and empty are off; None for any other unknown word.
    pub fn parse(s: &str) -> Option<PerfMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "off" | "none" => Some(PerfMode::Off),
            "spatial" => Some(PerfMode::Spatial),
            "temporal" => Some(PerfMode::Temporal),
            "interp" => Some(PerfMode::Interp),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            PerfMode::Off => "off",
            PerfMode::Spatial => "spatial",
            PerfMode::Temporal => "temporal",
            PerfMode::Interp => "interp",
        }
    }

    /// The record's mode code (perf record v2: 0 off, 1 spatial, 2 temporal, 3 interp).
    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn from_code(c: u8) -> Option<PerfMode> {
        [
            PerfMode::Off,
            PerfMode::Spatial,
            PerfMode::Temporal,
            PerfMode::Interp,
        ]
        .get(usize::from(c))
        .copied()
    }

    /// The HUD's one-letter tag.
    pub fn tag(self) -> char {
        match self {
            PerfMode::Off => '-',
            PerfMode::Spatial => 'S',
            PerfMode::Temporal => 'T',
            PerfMode::Interp => 'I',
        }
    }

    /// Frames are generated between rendered ones.
    pub fn generates(self) -> bool {
        self == PerfMode::Interp
    }

    /// From the environment through `get` (an unknown word is off).
    pub fn from_lookup(get: &impl Fn(&str) -> Option<String>) -> PerfMode {
        get(ENV_PERFMODE)
            .and_then(|v| PerfMode::parse(&v))
            .unwrap_or(PerfMode::Off)
    }
}

/// Which generator makes the in-between images ([`ENV_PERFMODE_INTERP`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Interp {
    /// [`Interp::Flow`] (decided by the lane's GPU test, docs/designs/perfmode.md).
    #[default]
    Auto,
    /// Block-matching motion and a warped blend (any Apple GPU).
    Flow,
    /// MetalFX's frame interpolator with the block-matching motion (macOS 26+).
    MetalFx,
}

impl Interp {
    pub fn parse(s: &str) -> Option<Interp> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Interp::Auto),
            "flow" => Some(Interp::Flow),
            "metalfx" => Some(Interp::MetalFx),
            _ => None,
        }
    }
}

/// The process's performance mode (read once; [`Perf::current`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Perf {
    pub mode: PerfMode,
    /// Render size per axis, percent (`VMMATE_UPSCALE_SCALE`, 50-99, default 67).
    pub scale_percent: u32,
    pub interp: Interp,
    pub min_fps: u32,
}

impl Default for Perf {
    fn default() -> Self {
        Perf {
            mode: PerfMode::Off,
            scale_percent: DEFAULT_SCALE,
            interp: Interp::Auto,
            min_fps: DEFAULT_MIN_FPS,
        }
    }
}

impl Perf {
    /// From the environment through `get`; an unknown mode is off (never by accident).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Perf {
        Perf {
            mode: PerfMode::from_lookup(&get),
            scale_percent: scale_percent(&get),
            interp: get(ENV_PERFMODE_INTERP)
                .and_then(|v| Interp::parse(&v))
                .unwrap_or(Interp::Auto),
            min_fps: get(ENV_PERFMODE_MIN_FPS)
                .and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|f| (1..=240).contains(f))
                .unwrap_or(DEFAULT_MIN_FPS),
        }
    }

    pub fn current() -> Perf {
        static P: std::sync::OnceLock<Perf> = std::sync::OnceLock::new();
        *P.get_or_init(|| Perf::from_lookup(|k| std::env::var(k).ok()))
    }

    /// The game is made to render at [`Self::scale_percent`] (spatial, interp; temporal only
    /// when the game brings no FFX inputs, decided by vmmate-d3d).
    pub fn renders_scaled(&self) -> bool {
        self.mode != PerfMode::Off
    }

    /// The record's `perf` word: mode | scale << 8 (0 when off).
    pub fn word(&self) -> u32 {
        if self.mode == PerfMode::Off {
            return 0;
        }
        u32::from(self.mode.code()) | (self.scale_percent << 8)
    }

    /// The one label every FPS number of a performance-mode run carries.
    pub fn label(&self) -> String {
        label_of(self.word())
    }

    /// The words a person reads (launch log, status): `native`, or the upscaled render scale
    /// with its preset, e.g. `upscaled (spatial, render 67 %, quality)`.
    pub fn describe(&self) -> String {
        if self.mode == PerfMode::Off {
            return "native".into();
        }
        let preset = preset_name(self.scale_percent).map_or(String::new(), |p| format!(", {p}"));
        let generated = if self.mode.generates() {
            ", generated frames shown, not counted as FPS"
        } else {
            ""
        };
        format!(
            "upscaled ({}, render {} %{preset}{generated})",
            self.mode.name(),
            self.scale_percent
        )
    }
}

/// [`Perf::label`] of a record's `perf` word (`perfmode=off` for 0 or an unknown code).
pub fn label_of(word: u32) -> String {
    match PerfMode::from_code((word & 0xff) as u8) {
        Some(PerfMode::Off) | None => "perfmode=off".into(),
        Some(m) => format!("perfmode={} scale={}", m.name(), word >> 8),
    }
}

/// `size` scaled by `percent` per axis, rounded down to even (video modes and MetalFX both
/// like even sizes), at least 2.
pub fn scaled((w, h): (u32, u32), percent: u32) -> (u32, u32) {
    let s = |v: u32| ((u64::from(v) * u64::from(percent) / 100) as u32 & !1).max(2);
    (s(w), s(h))
}

/// The display mode a performance-mode session renders at (docs/designs/perfmode.md): among
/// `modes` (the listed sizes), the largest of `native`'s aspect (within 1 %) whose width is at most
/// `percent` of the native width plus 2 % (1920x1080 at 67 % -> 1280x720) and at least 640x480,
/// smaller than native. None when the list has no such mode (the session stays native).
pub fn perfmode_mode(modes: &[(u32, u32)], native: (u32, u32), percent: u32) -> Option<(u32, u32)> {
    let (nw, nh) = (u64::from(native.0), u64::from(native.1));
    if nw == 0 || nh == 0 {
        return None;
    }
    let limit = nw * (u64::from(percent) + 2);
    modes
        .iter()
        .copied()
        .filter(|&(w, h)| {
            let (w, h) = (u64::from(w), u64::from(h));
            let (long, short) = (w.max(h), w.min(h));
            // aspect within 1 %: |w * nh - h * nw| <= 1 % of h * nw
            let same = (w * nh).abs_diff(h * nw) * 100 <= h * nw;
            same && long >= 640 && short >= 480 && w < nw && w * 100 <= limit
        })
        .max_by_key(|&(w, h)| (w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn perfmode_parses_and_is_off_by_default() {
        assert_eq!(Perf::from_lookup(lookup(&[])), Perf::default());
        assert_eq!(
            Perf::current().mode,
            PerfMode::Off,
            "the test process sets none"
        );
        for (v, m) in [
            ("0", PerfMode::Off),
            ("off", PerfMode::Off),
            ("", PerfMode::Off),
            (" Spatial ", PerfMode::Spatial),
            ("temporal", PerfMode::Temporal),
            ("INTERP", PerfMode::Interp),
            ("1", PerfMode::Off),
            ("fast", PerfMode::Off),
        ] {
            let p = Perf::from_lookup(lookup(&[(ENV_PERFMODE, v)]));
            assert_eq!(p.mode, m, "{v:?}");
        }
        let p = Perf::from_lookup(lookup(&[
            (ENV_PERFMODE, "interp"),
            (ENV_SCALE, "50"),
            (ENV_PERFMODE_INTERP, "metalfx"),
            (ENV_PERFMODE_MIN_FPS, "40"),
        ]));
        assert_eq!(
            p,
            Perf {
                mode: PerfMode::Interp,
                scale_percent: 50,
                interp: Interp::MetalFx,
                min_fps: 40
            }
        );
        let bad = Perf::from_lookup(lookup(&[
            (ENV_PERFMODE, "spatial"),
            (ENV_SCALE, "120"),
            (ENV_PERFMODE_INTERP, "magic"),
            (ENV_PERFMODE_MIN_FPS, "0"),
        ]));
        assert_eq!(bad.scale_percent, DEFAULT_SCALE);
        assert_eq!(bad.interp, Interp::Auto);
        assert_eq!(bad.min_fps, DEFAULT_MIN_FPS);
    }

    #[test]
    fn perfmode_label_names_mode_and_scale() {
        let p = |m: &str| Perf::from_lookup(lookup(&[(ENV_PERFMODE, m)]));
        assert_eq!(p("off").label(), "perfmode=off");
        assert_eq!(p("off").word(), 0);
        assert_eq!(p("spatial").label(), "perfmode=spatial scale=67");
        assert_eq!(p("interp").word(), 3 | (67 << 8));
        assert_eq!(label_of(p("temporal").word()), "perfmode=temporal scale=67");
        assert_eq!(label_of(0xff), "perfmode=off", "unknown code");
        for m in [
            PerfMode::Off,
            PerfMode::Spatial,
            PerfMode::Temporal,
            PerfMode::Interp,
        ] {
            assert_eq!(PerfMode::from_code(m.code()), Some(m));
            assert_eq!(PerfMode::parse(m.name()), Some(m));
        }
        assert!(p("interp").mode.generates() && !p("spatial").mode.generates());
        assert!(!p("off").renders_scaled() && p("temporal").renders_scaled());
    }

    #[test]
    fn presets_scaler_and_sharpness() {
        assert_eq!(parse_scale("Quality"), Some(67));
        assert_eq!(parse_scale(" balanced "), Some(59));
        assert_eq!(parse_scale("PERFORMANCE"), Some(50));
        assert_eq!(parse_scale("75"), Some(75));
        assert_eq!(parse_scale("49"), None);
        assert_eq!(parse_scale("ultra"), None);
        assert_eq!(scale_percent(&lookup(&[(ENV_SCALE, "balanced")])), 59);
        assert_eq!(
            scale_percent(&lookup(&[(ENV_SCALE, "ultra")])),
            DEFAULT_SCALE
        );
        assert_eq!(preset_name(59), Some("balanced"));
        assert_eq!(preset_name(75), None);

        let s = |v: Option<&str>, perf| {
            let pairs: Vec<(&str, &str)> =
                v.map(|v| (ENV_PERFMODE_SCALER, v)).into_iter().collect();
            Scaler::from_lookup(&lookup(&pairs), perf)
        };
        assert_eq!(s(None, true), Scaler::Fused);
        assert_eq!(
            s(None, false),
            Scaler::MetalFx,
            "VMMATE_UPSCALE=spatial alone asks for MetalFX"
        );
        assert_eq!(s(Some("Fused"), false), Scaler::Fused);
        assert_eq!(s(Some("metalfx"), true), Scaler::MetalFx);
        assert_eq!(s(Some("ca"), true), Scaler::Ca);
        assert_eq!(s(Some("magic"), true), Scaler::Fused);
        assert!(Scaler::Ca.fused_frames() && !Scaler::Ca.sharpens_layer());
        assert!(!Scaler::MetalFx.fused_frames() && !Scaler::MetalFx.sharpens_layer());
        assert!(Scaler::Fused.fused_frames() && Scaler::Fused.sharpens_layer());

        let sh = |v: &str| sharpness(&lookup(&[(ENV_PERFMODE_SHARPEN, v)]));
        let st = |v: &str| sharpness(&lookup(&[(ENV_PERFMODE_SHARPEN_STOPS, v)]));
        let default = (-DEFAULT_SHARPEN_STOPS).exp2();
        assert!((sharpness(&lookup(&[])) - default).abs() < 1e-6);
        assert_eq!(sh("0"), 0.0, "0 is off");
        assert_eq!(sh(" OFF "), 0.0);
        assert!((sh("1") - default).abs() < 1e-6);
        assert!((sh("9") - default).abs() < 1e-6);
        assert_eq!(st("0"), 1.0, "0 stops is the strongest");
        assert!((st("2") - 0.25).abs() < 1e-6);
        assert!((st("9") - default).abs() < 1e-6);
        let both = lookup(&[
            (ENV_PERFMODE_SHARPEN, "0"),
            (ENV_PERFMODE_SHARPEN_STOPS, "1"),
        ]);
        assert_eq!(sharpness(&both), 0.0);
    }

    #[test]
    fn describe_names_the_upscale_and_never_calls_generated_frames_fps() {
        let p = |pairs: &[(&str, &str)]| Perf::from_lookup(lookup(pairs)).describe();
        assert_eq!(p(&[]), "native");
        assert_eq!(
            p(&[(ENV_PERFMODE, "spatial")]),
            "upscaled (spatial, render 67 %, quality)"
        );
        assert_eq!(
            p(&[(ENV_PERFMODE, "spatial"), (ENV_SCALE, "72")]),
            "upscaled (spatial, render 72 %)"
        );
        assert!(
            p(&[(ENV_PERFMODE, "interp"), (ENV_SCALE, "performance")])
                .ends_with("render 50 %, performance, generated frames shown, not counted as FPS)")
        );
    }

    /// A mode list of our own for the tests: common sizes of the 4:3, 16:9 and 16:10 aspects
    /// (VESA DMT and CTA-861 timings, plus 960x540), the shape of an engine's list.
    const LISTED: [(u32, u32); 11] = [
        (640, 480),
        (1024, 768),
        (1600, 1200),
        (960, 540),
        (1280, 720),
        (1920, 1080),
        (2560, 1440),
        (1280, 800),
        (1680, 1050),
        (1920, 1200),
        (2560, 1600),
    ];

    #[test]
    fn perfmode_mode_picks_the_scaled_mode_of_the_native_aspect() {
        let fixed: Vec<(u32, u32)> = LISTED.to_vec();
        assert_eq!(perfmode_mode(&fixed, (1920, 1080), 67), Some((1280, 720)));
        assert_eq!(perfmode_mode(&fixed, (1920, 1080), 50), Some((960, 540)));
        assert_eq!(perfmode_mode(&fixed, (2560, 1600), 67), Some((1680, 1050)));
        // a Mac panel: the engine lists 75/67/59/50 % of it (patch 0255)
        let native = (2560, 1664);
        let mut mac = fixed.clone();
        mac.extend([75, 67, 59, 50].map(|p| scaled(native, p)));
        let m = perfmode_mode(&mac, native, 67).expect("the 67 % Mac-aspect mode");
        assert_eq!(m, scaled(native, 67));
        assert_eq!(perfmode_mode(&mac, native, 75), Some(scaled(native, 75)));
        for (_, p) in PRESETS {
            assert_eq!(
                perfmode_mode(&mac, native, p),
                Some(scaled(native, p)),
                "preset {p} %"
            );
        }
        // the presented screen of the M2 Air (pixels): the probe's 2290x1482 at 67 %
        let air = (3420, 2214);
        let mut list = fixed.clone();
        list.extend([75, 67, 59, 50].map(|p| scaled(air, p)));
        assert_eq!(perfmode_mode(&list, air, 67), Some((2290, 1482)));
        // nothing of the aspect below the limit: native
        assert_eq!(
            perfmode_mode(&[(1024, 768), (800, 600)], (1920, 1080), 67),
            None
        );
        // never native itself, never below 640x480, never a zero screen
        assert_eq!(perfmode_mode(&[(1920, 1080)], (1920, 1080), 99), None);
        assert_eq!(perfmode_mode(&[(640, 360)], (1280, 720), 50), None);
        assert_eq!(perfmode_mode(&fixed, (0, 0), 67), None);
    }
}
