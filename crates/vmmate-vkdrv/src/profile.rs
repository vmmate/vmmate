//! The switches, read once from the environment: `VMMATE_VK_FEATURES` (the fakes), `VMMATE_VK_REFUSE`
//! (how a refused pipeline looks), `VMMATE_VK_PV` (provoking vertex policy), `VMMATE_VK_DRIVER` (which
//! driver), `VMMATE_VK_STENCIL_VIEWS` and `VMMATE_VK_ELECTED_WRITES` (default-on MoltenVK
//! workarounds), and, on non-macOS builds only, `VMMATE_VK_HIDE` (make a test driver look like
//! MoltenVK).

/// A set of the features this crate can fake.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Fakes(pub u8);

impl Fakes {
    pub const NONE: Fakes = Fakes(0);
    pub const GEOMETRY: Fakes = Fakes(1);
    pub const LOGIC_OP: Fakes = Fakes(2);
    pub const PROVOKING: Fakes = Fakes(4);
    pub const ALL: Fakes = Fakes(7);

    pub fn has(self, f: Fakes) -> bool {
        self.0 & f.0 == f.0 && f.0 != 0
    }
    pub fn any(self) -> bool {
        self.0 != 0
    }
    pub fn or(self, f: Fakes) -> Fakes {
        Fakes(self.0 | f.0)
    }
    pub fn and(self, f: Fakes) -> Fakes {
        Fakes(self.0 & f.0)
    }
    pub fn without(self, f: Fakes) -> Fakes {
        Fakes(self.0 & !f.0)
    }
    /// The log's names: `geometry_shader logic_op provoking_vertex`.
    pub fn names(self) -> String {
        let mut v = vec![];
        if self.has(Fakes::GEOMETRY) {
            v.push("geometry_shader");
        }
        if self.has(Fakes::LOGIC_OP) {
            v.push("logic_op");
        }
        if self.has(Fakes::PROVOKING) {
            v.push("provoking_vertex");
        }
        v.join(" ")
    }
}

/// A word list of `VMMATE_VK_FEATURES` / `VMMATE_VK_HIDE`: `geometry`, `logicop`, `provoking`,
/// `blender` (all three); empty, `off` or `0` is none. An unknown word is an error.
pub fn parse_fakes(s: &str) -> Result<Fakes, String> {
    let s = s.trim();
    if s.is_empty() || s == "off" || s == "0" {
        return Ok(Fakes::NONE);
    }
    let mut f = Fakes::NONE;
    for w in s.split(',') {
        f = f.or(match w.trim() {
            "geometry" => Fakes::GEOMETRY,
            "logicop" => Fakes::LOGIC_OP,
            "provoking" => Fakes::PROVOKING,
            "blender" => Fakes::ALL,
            other => {
                return Err(format!(
                    "unknown word {:?} (geometry, logicop, provoking, blender)",
                    other.escape_debug().to_string()
                ));
            }
        });
    }
    Ok(f)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refuse {
    /// Created with rasterization discarded: draws nothing (the default; for apps that ignore the result).
    Discard,
    /// `VK_NULL_HANDLE` and `VK_ERROR_FEATURE_NOT_PRESENT`.
    Error,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PvPolicy {
    /// `VMMATE_VK_PV=prove`, the strict arm: create a last-vertex pipeline only when first and last
    /// provably draw the same; refuse the rest.
    Prove,
    /// The default: the proved ones exactly, the unproved ones with first-vertex flat shading, each
    /// logged and counted (Blender's own macOS behaviour; gl43-plan.md §5.1a point 3).
    First,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Driver {
    MoltenVk,
    KosmicKrisp,
    /// An absolute path (non-macOS builds only: Linux tests point at lavapipe).
    Path(String),
}

impl Driver {
    /// The file name next to this library (macOS), or the path.
    pub fn file(&self) -> &str {
        match self {
            Driver::MoltenVk => "libMoltenVK.dylib",
            Driver::KosmicKrisp => "libvulkan_kosmickrisp.dylib",
            Driver::Path(p) => p,
        }
    }
}

/// MoltenVK workarounds enabled by default without a feature profile.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Fixes {
    pub stencil_views: bool,
    pub elected_writes: bool,
}

impl Fixes {
    pub fn any(self) -> bool {
        self.stencil_views || self.elected_writes
    }

    /// The log's names: `stencil_views elected_writes`.
    pub fn names(self) -> String {
        let mut v = vec![];
        if self.stencil_views {
            v.push("stencil_views");
        }
        if self.elected_writes {
            v.push("elected_writes");
        }
        v.join(" ")
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Profile {
    pub fakes: Fakes,
    pub hide: Fakes,
    pub refuse: Refuse,
    pub pv: PvPolicy,
    pub driver: Driver,
    pub fixes: Fixes,
}

impl Profile {
    pub fn on(&self) -> bool {
        self.fakes.any() || self.hide.any()
    }

    pub fn active(&self) -> bool {
        self.on() || self.fixes.any()
    }
}

/// The profile from the environment (`get` reads one variable), and the lines to log about it.
pub fn from_env(get: impl Fn(&str) -> Option<String>) -> (Profile, Vec<String>) {
    let mut log = vec![];
    let fakes = match parse_fakes(&get("VMMATE_VK_FEATURES").unwrap_or_default()) {
        Ok(f) => f,
        Err(e) => {
            log.push(format!(
                "VMMATE_VK_FEATURES: {e}: profile off (no feature is faked)"
            ));
            Fakes::NONE
        }
    };
    let hide = if cfg!(target_os = "macos") {
        Fakes::NONE
    } else {
        match parse_fakes(&get("VMMATE_VK_HIDE").unwrap_or_default()) {
            Ok(h) => h,
            Err(e) => {
                log.push(format!("VMMATE_VK_HIDE: {e}: ignored"));
                Fakes::NONE
            }
        }
    };
    let refuse = match get("VMMATE_VK_REFUSE").as_deref() {
        None | Some("") | Some("discard") => Refuse::Discard,
        Some("error") => Refuse::Error,
        Some(o) => {
            log.push(format!(
                "VMMATE_VK_REFUSE={:?}: not discard or error; discard",
                o.escape_debug().to_string()
            ));
            Refuse::Discard
        }
    };
    let pv = match get("VMMATE_VK_PV").as_deref() {
        None | Some("") | Some("first") => PvPolicy::First,
        Some("prove") => PvPolicy::Prove,
        Some(o) => {
            log.push(format!(
                "VMMATE_VK_PV={:?}: not prove or first; first",
                o.escape_debug().to_string()
            ));
            PvPolicy::First
        }
    };
    let driver = match get("VMMATE_VK_DRIVER").as_deref() {
        None | Some("") | Some("moltenvk") => Driver::MoltenVk,
        Some("kosmickrisp") => Driver::KosmicKrisp,
        Some(p) if !cfg!(target_os = "macos") && p.starts_with('/') => Driver::Path(p.to_string()),
        Some(o) => {
            log.push(format!(
                "VMMATE_VK_DRIVER={:?}: not moltenvk or kosmickrisp; moltenvk",
                o.escape_debug().to_string()
            ));
            Driver::MoltenVk
        }
    };
    let fix_on = |name: &str, log: &mut Vec<String>| match get(name).as_deref() {
        None | Some("") | Some("1") | Some("on") => true,
        Some("0") | Some("off") => false,
        Some(o) => {
            log.push(format!(
                "{name}={:?}: not 0, off, 1 or on; on",
                o.escape_debug().to_string()
            ));
            true
        }
    };
    let fixes = if driver == Driver::MoltenVk {
        Fixes {
            stencil_views: fix_on("VMMATE_VK_STENCIL_VIEWS", &mut log),
            elected_writes: fix_on("VMMATE_VK_ELECTED_WRITES", &mut log),
        }
    } else {
        Fixes::default()
    };
    (
        Profile {
            fakes,
            hide,
            refuse,
            pv,
            driver,
            fixes,
        },
        log,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn unset_is_pass_through_on_moltenvk() {
        let (p, log) = from_env(env(&[]));
        assert!(!p.on());
        assert_eq!(p.driver, Driver::MoltenVk);
        assert_eq!((p.refuse, p.pv), (Refuse::Discard, PvPolicy::First));
        assert!(log.is_empty());
        let (p, _) = from_env(env(&[
            ("VMMATE_VK_FEATURES", "off"),
            ("VMMATE_VK_DRIVER", "kosmickrisp"),
        ]));
        assert!(!p.on());
        assert_eq!(p.driver, Driver::KosmicKrisp);
    }

    #[test]
    fn blender_is_the_three_fakes_and_words_combine() {
        assert_eq!(parse_fakes("blender"), Ok(Fakes::ALL));
        assert_eq!(parse_fakes("geometry"), Ok(Fakes::GEOMETRY));
        assert_eq!(parse_fakes("logicop,provoking"), Ok(Fakes(6)));
        assert_eq!(
            Fakes::ALL.names(),
            "geometry_shader logic_op provoking_vertex"
        );
    }

    #[test]
    fn an_unknown_word_turns_the_profile_off_with_a_line() {
        let (p, log) = from_env(env(&[("VMMATE_VK_FEATURES", "blender,tessellation")]));
        assert!(!p.on());
        assert!(
            log[0].contains("\"tessellation\"") && log[0].contains("profile off"),
            "{log:?}"
        );
    }

    #[test]
    fn a_driver_path_and_hide_exist_only_off_macos() {
        let (p, _) = from_env(env(&[
            ("VMMATE_VK_DRIVER", "/usr/lib/libvulkan_lvp.so"),
            ("VMMATE_VK_HIDE", "blender"),
        ]));
        if cfg!(target_os = "macos") {
            assert_eq!(p.driver, Driver::MoltenVk);
            assert_eq!(p.hide, Fakes::NONE);
        } else {
            assert_eq!(p.driver, Driver::Path("/usr/lib/libvulkan_lvp.so".into()));
            assert_eq!(p.hide, Fakes::ALL);
        }
        let (p, log) = from_env(env(&[("VMMATE_VK_DRIVER", "../evil.dylib")]));
        assert_eq!(p.driver, Driver::MoltenVk);
        assert_eq!(log.len(), 1);
    }

    #[test]
    fn refuse_and_pv_words() {
        let (p, _) = from_env(env(&[
            ("VMMATE_VK_REFUSE", "error"),
            ("VMMATE_VK_PV", "first"),
        ]));
        assert_eq!((p.refuse, p.pv), (Refuse::Error, PvPolicy::First));
        let (p, log) = from_env(env(&[("VMMATE_VK_REFUSE", "skip")]));
        assert_eq!(p.refuse, Refuse::Discard);
        assert_eq!(log.len(), 1);
    }

    #[test]
    fn fixes_default_on_moltenvk_and_off_on_other_drivers() {
        let (p, log) = from_env(env(&[]));
        assert!(!p.on());
        assert!(p.active());
        assert_eq!(
            p.fixes,
            Fixes {
                stencil_views: true,
                elected_writes: true,
            }
        );
        assert!(p.fixes.any());
        assert_eq!(p.fixes.names(), "stencil_views elected_writes");
        assert!(log.is_empty());

        let (p, log) = from_env(env(&[("VMMATE_VK_STENCIL_VIEWS", "off")]));
        assert!(p.active());
        assert!(!p.fixes.stencil_views && p.fixes.elected_writes);
        assert_eq!(p.fixes.names(), "elected_writes");
        assert!(log.is_empty());

        let (p, log) = from_env(env(&[("VMMATE_VK_ELECTED_WRITES", "0")]));
        assert!(p.active());
        assert!(p.fixes.stencil_views && !p.fixes.elected_writes);
        assert_eq!(p.fixes.names(), "stencil_views");
        assert!(log.is_empty());

        let (p, log) = from_env(env(&[
            ("VMMATE_VK_STENCIL_VIEWS", "0"),
            ("VMMATE_VK_ELECTED_WRITES", "off"),
        ]));
        assert!(!p.on() && !p.active() && !p.fixes.any());
        assert_eq!(p.fixes.names(), "");
        assert!(log.is_empty());

        let (p, log) = from_env(env(&[
            ("VMMATE_VK_STENCIL_VIEWS", "on"),
            ("VMMATE_VK_ELECTED_WRITES", "1"),
        ]));
        assert!(p.fixes.stencil_views && p.fixes.elected_writes);
        assert!(log.is_empty());

        let (p, log) = from_env(env(&[("VMMATE_VK_STENCIL_VIEWS", "yes")]));
        assert!(p.fixes.stencil_views);
        assert_eq!(log.len(), 1);
        assert!(log[0].contains("VMMATE_VK_STENCIL_VIEWS"), "{log:?}");

        let (p, log) = from_env(env(&[("VMMATE_VK_ELECTED_WRITES", "maybe")]));
        assert!(p.fixes.elected_writes);
        assert_eq!(log.len(), 1);
        assert!(log[0].contains("VMMATE_VK_ELECTED_WRITES"), "{log:?}");

        let (p, log) = from_env(env(&[("VMMATE_VK_DRIVER", "kosmickrisp")]));
        assert!(!p.on() && !p.active() && !p.fixes.any());
        assert_eq!(
            p.fixes,
            Fixes {
                stencil_views: false,
                elected_writes: false,
            }
        );
        assert!(log.is_empty());
    }
}
