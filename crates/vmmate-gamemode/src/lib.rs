//! Game Mode for Windows games (APPLE-TECH §5.1, docs/designs/gm1-game-mode.md).
//!
//! macOS gives Game Mode (CPU and GPU first, background work aside, doubled Bluetooth sampling) to an
//! app whose LaunchServices record carries the games category while one of its windows is in a native
//! fullscreen Space. Three pieces get a Windows game there, all behind [`SWITCH`] (default off):
//! the controller starts the game from the loader bundle with the games category (`wine-game.app`,
//! vmmate-ntmem `gameloader` for its children); [`space`] decides when a winemac window that covers
//! the screen enters or leaves a Space (winemac's lane glue reports, this crate decides, [`mac`]
//! applies); and [`mac::start`] hands the controller Home button to the game while it is front-most.
//! No per-frame work: everything here runs once per process, per fullscreen change or per controller
//! connection, on the AppKit main thread.

use std::ffi::OsStr;

pub mod space;

#[cfg(target_os = "macos")]
pub mod mac;

/// The switch. On the controller ([`controller_on`]): on unless `0` since the platform-defaults
/// block (ship-all-ON; MISMATCH-OS M9, FUNDAMENTALS-FIXES G27), `VMMATE_GAMEMODE=0` the kill
/// switch. The controller then sets it to `1` in the run's environment (the sandbox passes none
/// of its own variables), and every process of the run reads that ([`switch_on`]: exactly `1`),
/// so a run the controller did not turn on stays off in every process.
pub const SWITCH: &str = "VMMATE_GAMEMODE";

/// Whether [`SWITCH`]'s value in a run's process turns Game Mode support on: exactly `1`, which
/// only the controller writes.
#[must_use]
pub fn switch_on(v: Option<&OsStr>) -> bool {
    v.is_some_and(|v| v == "1")
}

/// Whether the controller's own [`SWITCH`] turns Game Mode on for its launches: on unless it is
/// exactly `0`.
#[must_use]
pub fn controller_on(v: Option<&OsStr>) -> bool {
    v.is_none_or(|v| v != "0")
}

/// The games category a bundle's Info.plist names for Game Mode.
pub const GAMES_CATEGORY: &str = "public.app-category.games";

/// What a process found at start, for its `gamemode:` start line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Start {
    pub pid: u32,
    /// The main bundle's path (the unbundled loader when started through the `wine` symlink).
    pub bundle: String,
    /// Its `LSApplicationCategoryType`, if any.
    pub category: Option<String>,
    /// Home buttons set to hand the press to the game at start.
    pub home: usize,
    /// macOS 27's Home button settings (system action, in-app action), when readable.
    pub settings: Option<(i64, i64)>,
}

impl Start {
    /// The start line (stderr, the run log): one per process with the switch on.
    #[must_use]
    pub fn line(&self) -> String {
        let cat = self.category.as_deref().unwrap_or("none");
        let game = if self.category.as_deref() == Some(GAMES_CATEGORY) {
            "yes"
        } else {
            "no"
        };
        let settings = match self.settings {
            Some((s, a)) => format!("{}/{}", system_action(s), in_app_action(a)),
            None => "unavailable".into(),
        };
        format!(
            "gamemode: pid={} bundle={} category={cat} game={game} home={} settings={settings}",
            self.pid, self.bundle, self.home
        )
    }
}

/// `GCControllerHomeButtonSettingSystemAction` by name (macOS 27).
#[must_use]
pub fn system_action(v: i64) -> &'static str {
    match v {
        -1 => "unavailable",
        0 => "other",
        1 => "open-current-app",
        i64::MAX => "disabled",
        _ => "unknown",
    }
}

/// `GCControllerHomeButtonSettingInAppAction` by name (macOS 27).
#[must_use]
pub fn in_app_action(v: i64) -> &'static str {
    match v {
        -1 => "unavailable",
        0 => "system-default",
        1 => "defer",
        i64::MAX => "disabled",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn the_controller_switch_is_on_unless_zero() {
        assert!(controller_on(None));
        for on in ["1", "", "yes", " 0"] {
            assert!(controller_on(Some(&OsString::from(on))), "{on:?}");
        }
        assert!(!controller_on(Some(&OsString::from("0"))));
    }

    #[test]
    fn the_switch_is_exactly_one() {
        assert!(switch_on(Some(&OsString::from("1"))));
        for off in ["", "0", "true", "on", " 1", "1 "] {
            assert!(!switch_on(Some(&OsString::from(off))), "{off:?}");
        }
        assert!(!switch_on(None));
    }

    #[test]
    fn the_start_line_names_what_the_process_found() {
        let s = Start {
            pid: 42,
            bundle: "/e/aarch64-unix/wine-game.app".into(),
            category: Some(GAMES_CATEGORY.into()),
            home: 2,
            settings: Some((1, 1)),
        };
        assert_eq!(
            s.line(),
            "gamemode: pid=42 bundle=/e/aarch64-unix/wine-game.app \
             category=public.app-category.games game=yes home=2 settings=open-current-app/defer"
        );
        let s = Start {
            pid: 7,
            bundle: "/e/aarch64-unix".into(),
            ..Start::default()
        };
        assert_eq!(
            s.line(),
            "gamemode: pid=7 bundle=/e/aarch64-unix category=none game=no home=0 settings=unavailable"
        );
    }

    #[test]
    fn home_settings_values_have_names() {
        assert_eq!(system_action(i64::MAX), "disabled");
        assert_eq!(system_action(-1), "unavailable");
        assert_eq!(system_action(7), "unknown");
        assert_eq!(in_app_action(0), "system-default");
        assert_eq!(in_app_action(i64::MAX), "disabled");
        assert_eq!(in_app_action(3), "unknown");
    }
}
