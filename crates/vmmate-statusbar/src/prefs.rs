//! What the app remembers between launches (1A first launch, update/app preferences). Stored
//! by the AppKit layer in the app's preferences (NSUserDefaults) as string keys.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

/// The person's "Offer DLSS in games" setting (docs/designs/perfmode.md
/// PM4): which game launches are shown an NVIDIA GPU. The controller keeps it (`nvidia_set`);
/// this mirrors it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NvidiaIdent {
    Off,
    /// Games that ship DLSS themselves.
    Auto,
    /// Every game.
    On,
}

impl NvidiaIdent {
    pub const ALL: [NvidiaIdent; 3] = [NvidiaIdent::Off, NvidiaIdent::Auto, NvidiaIdent::On];

    /// The controller's word (`nvidia_set {mode}`) and the stored value.
    pub fn word(self) -> &'static str {
        match self {
            NvidiaIdent::Off => "off",
            NvidiaIdent::Auto => "auto",
            NvidiaIdent::On => "on",
        }
    }

    pub fn parse(s: &str) -> Option<NvidiaIdent> {
        NvidiaIdent::ALL.into_iter().find(|m| m.word() == s)
    }
}

/// The setting until the person chooses: the controller's own default (VMMate
/// `runtime::DEFAULT_NVIDIA`, off); the two stay equal
/// (`the_nvidia_default_is_the_controllers`).
pub const DEFAULT_NVIDIA: NvidiaIdent = NvidiaIdent::Off;

/// The controller's file for the setting, in its home (VMMate `runtime::NVIDIA_FILE`).
pub const NVIDIA_FILE: &str = "nvidia-ident.json";

#[derive(Deserialize)]
struct NvidiaFile {
    mode: NvidiaIdent,
}

/// The most of the file read: the controller writes a few dozen bytes.
const NVIDIA_FILE_MAX: u64 = 4096;

/// The controller's file for the internet default, in its home (VMMate `runtime_net::DEFAULT_FILE`).
pub const NETWORK_FILE: &str = "network-default.json";

#[derive(Deserialize)]
struct NetworkFile {
    internet: bool,
}

/// The internet default as the controller reads it (VMMate `Runtime::network_default`): on unless
/// the file says off. Bounded and never blocking, like [`nvidia_from_home`].
pub fn network_from_home(home: &Path) -> bool {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(home.join(NETWORK_FILE))
        .ok()
        .filter(|f| f.metadata().is_ok_and(|m| m.is_file()))
        .and_then(|f| {
            let mut b = Vec::new();
            f.take(NVIDIA_FILE_MAX).read_to_end(&mut b).ok()?;
            serde_json::from_slice::<NetworkFile>(&b).ok()
        })
        .is_none_or(|f| f.internet)
}

/// The controller's setting as its launches read it (VMMate `Runtime::nvidia_setting`): no file
/// is no choice (None); a link, a file that is not a regular one, one over
/// [`NVIDIA_FILE_MAX`], or one that cannot be read or parsed is the person's off. Read on the
/// main thread at menu open, so it never blocks (no FIFO wait, no unbounded read).
pub fn nvidia_from_home(home: &Path) -> Option<NvidiaIdent> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(NVIDIA_FILE));
    let f = match file {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(NvidiaIdent::Off),
        Ok(f) => f,
    };
    let mut b = Vec::new();
    let read = f.metadata().is_ok_and(|m| m.is_file())
        && f.take(NVIDIA_FILE_MAX + 1).read_to_end(&mut b).is_ok()
        && b.len() as u64 <= NVIDIA_FILE_MAX;
    Some(
        serde_json::from_slice::<NvidiaFile>(&b)
            .ok()
            .filter(|_| read)
            .map_or(NvidiaIdent::Off, |f| f.mode),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefs {
    /// The app has been launched before (the task window opens by itself only the first time).
    pub launched: bool,
    /// Setup finished once (the "ready" notification is sent once).
    pub setup_done: bool,
    /// Check for updates at most daily by itself (the opt-out; on unless turned off).
    pub auto_update: bool,
    /// Unix seconds of the last update check that reached the feed.
    pub last_update_check: u64,
    /// New Windows environments get the internet (docs/designs/network.md; decision
    /// 2026-10-27: on unless turned off). The controller keeps the setting; this mirrors it.
    pub apps_internet: bool,
    /// The person's "Offer DLSS in games" choice ([`NvidiaIdent`]; None:
    /// none made, so the menu shows [`DEFAULT_NVIDIA`] and follows its flip with the controller's).
    pub nvidia_ident: Option<NvidiaIdent>,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            launched: false,
            setup_done: false,
            auto_update: true,
            last_update_check: 0,
            apps_internet: true,
            nvidia_ident: None,
        }
    }
}

const LAUNCHED: &str = "launched";
const SETUP_DONE: &str = "setupDone";
const AUTO_UPDATE: &str = "autoUpdateCheck";
const LAST_UPDATE_CHECK: &str = "lastUpdateCheck";
const APPS_INTERNET: &str = "appsInternet";
const NVIDIA_IDENT: &str = "nvidiaIdent";

impl Prefs {
    /// The "Offer DLSS in games" setting in force: the choice, else the
    /// default.
    pub fn nvidia(&self) -> NvidiaIdent {
        self.nvidia_ident.unwrap_or(DEFAULT_NVIDIA)
    }

    pub fn to_map(&self) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert(LAUNCHED.into(), bool_str(self.launched));
        m.insert(SETUP_DONE.into(), bool_str(self.setup_done));
        m.insert(AUTO_UPDATE.into(), bool_str(self.auto_update));
        m.insert(LAST_UPDATE_CHECK.into(), self.last_update_check.to_string());
        m.insert(APPS_INTERNET.into(), bool_str(self.apps_internet));
        if let Some(n) = self.nvidia_ident {
            m.insert(NVIDIA_IDENT.into(), n.word().into());
        }
        m
    }

    pub fn from_map(m: &BTreeMap<String, String>) -> Self {
        Prefs {
            launched: m.get(LAUNCHED).is_some_and(|s| s == "1"),
            setup_done: m.get(SETUP_DONE).is_some_and(|s| s == "1"),
            // missing = on: only an explicit "0" turns the daily check off
            auto_update: m.get(AUTO_UPDATE).is_none_or(|s| s != "0"),
            last_update_check: m
                .get(LAST_UPDATE_CHECK)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            // missing = on
            apps_internet: m.get(APPS_INTERNET).is_none_or(|s| s != "0"),
            // missing or unknown = no choice (the controller's default)
            nvidia_ident: m.get(NVIDIA_IDENT).and_then(|s| NvidiaIdent::parse(s)),
        }
    }

    pub fn keys() -> [&'static str; 6] {
        [
            LAUNCHED,
            SETUP_DONE,
            AUTO_UPDATE,
            LAST_UPDATE_CHECK,
            APPS_INTERNET,
            NVIDIA_IDENT,
        ]
    }
}

fn bool_str(b: bool) -> String {
    if b { "1" } else { "0" }.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_ignores_legacy_keys() {
        let p = Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            last_update_check: 1_792_000_000,
            apps_internet: false,
            nvidia_ident: Some(NvidiaIdent::On),
        };
        let mut m = p.to_map();
        assert_eq!(Prefs::from_map(&m), p);
        // Preferences saved by an older version still carry these keys: loading keeps every
        // other value intact.
        m.insert("lastFile".into(), "/Users/x/old.dat".into());
        m.insert("lastSetting".into(), "example_setting".into());
        m.insert(
            "recents".into(),
            r#"[{"output":"/Users/x/old-out.dat","setting":"Example setting"}]"#.into(),
        );
        assert_eq!(Prefs::from_map(&m), p);
    }

    #[test]
    fn update_opt_out_round_trips_and_defaults_on() {
        assert!(Prefs::default().auto_update);
        let p = Prefs {
            auto_update: false,
            last_update_check: 1_792_000_000,
            ..Prefs::default()
        };
        assert_eq!(Prefs::from_map(&p.to_map()), p);
        let mut m = BTreeMap::new();
        m.insert("autoUpdateCheck".to_string(), "garbage".to_string());
        assert!(Prefs::from_map(&m).auto_update);
    }

    /// PM4: the choice round trips; missing or unknown is the default, which is the controller's.
    #[test]
    fn the_nvidia_default_is_the_controllers() {
        for m in NvidiaIdent::ALL {
            let p = Prefs {
                nvidia_ident: Some(m),
                ..Prefs::default()
            };
            assert_eq!(Prefs::from_map(&p.to_map()), p);
            assert_eq!(p.nvidia(), m);
        }
        // no choice is never saved as one: the default stays the controller's after a flip
        let none = Prefs::default();
        assert!(!none.to_map().contains_key("nvidiaIdent"));
        assert_eq!(none.nvidia(), DEFAULT_NVIDIA);
        let mut m = BTreeMap::new();
        m.insert("nvidiaIdent".to_string(), "turbo".to_string());
        assert_eq!(Prefs::from_map(&m).nvidia_ident, None);
        let controller = include_str!("../../vmmate/src/runtime_nvidia.rs");
        let want =
            format!("pub const DEFAULT_NVIDIA: NvidiaMode = NvidiaMode::{DEFAULT_NVIDIA:?};");
        assert!(controller.contains(&want), "{want}");
    }

    #[test]
    fn the_network_file_reads_as_the_controller_reads_it() {
        let controller = include_str!("../../vmmate/src/runtime_net.rs");
        let want = format!("pub const DEFAULT_FILE: &str = \"{NETWORK_FILE}\";");
        assert!(controller.contains(&want), "{want}");
        let home = std::env::temp_dir().join(format!("sb-network-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        assert!(network_from_home(&home), "no file: on");
        for (text, on) in [
            ("{\"internet\":false}", false),
            ("{\"internet\":true}", true),
            ("broken", true),
        ] {
            std::fs::write(home.join(NETWORK_FILE), text).unwrap();
            assert_eq!(network_from_home(&home), on, "{text}");
        }
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// PM4: the menu reads the controller's file the way its launches do: none is no choice,
    /// the controller's own writes round trip, and a damaged one is off (880 row 437 N2).
    #[test]
    fn the_nvidia_file_reads_as_the_controller_reads_it() {
        let controller = include_str!("../../vmmate/src/runtime_nvidia.rs");
        let want = format!("pub const NVIDIA_FILE: &str = \"{NVIDIA_FILE}\";");
        assert!(controller.contains(&want), "{want}");
        let home = std::env::temp_dir().join(format!("sb-nvidia-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let file = home.join(NVIDIA_FILE);
        assert_eq!(nvidia_from_home(&home), None);
        for m in NvidiaIdent::ALL {
            let v = serde_json::json!({"mode": m.word()});
            std::fs::write(&file, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
            assert_eq!(nvidia_from_home(&home), Some(m));
        }
        for bad in [&b"{\"mode\": \"turbo\"}"[..], b"{not json", b"", b"{}"] {
            std::fs::write(&file, bad).unwrap();
            assert_eq!(nvidia_from_home(&home), Some(NvidiaIdent::Off));
        }
        // too big, even when it parses
        let mut big = br#"{"mode": "on"}"#.to_vec();
        big.resize(NVIDIA_FILE_MAX as usize + 1, b' ');
        std::fs::write(&file, &big).unwrap();
        assert_eq!(nvidia_from_home(&home), Some(NvidiaIdent::Off));
        big.truncate(NVIDIA_FILE_MAX as usize);
        std::fs::write(&file, &big).unwrap();
        assert_eq!(nvidia_from_home(&home), Some(NvidiaIdent::On), "at the cap");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_eq!(nvidia_from_home(&home), Some(NvidiaIdent::Off));
        std::fs::remove_dir(&file).unwrap();
        // a link to a valid "on" file, and a dangling one, are damaged, as the controller has it
        let on = home.join("on.json");
        std::fs::write(&on, br#"{"mode": "on"}"#).unwrap();
        std::os::unix::fs::symlink(&on, &file).unwrap();
        assert_eq!(nvidia_from_home(&home), Some(NvidiaIdent::Off));
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(home.join("gone"), &file).unwrap();
        assert_eq!(nvidia_from_home(&home), Some(NvidiaIdent::Off));
        std::fs::remove_file(&file).unwrap();
        // a FIFO with no writer: no wait, off
        let c = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert_eq!(nvidia_from_home(&home), Some(NvidiaIdent::Off));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn empty_map_is_default_and_garbage_is_ignored() {
        assert_eq!(Prefs::from_map(&BTreeMap::new()), Prefs::default());
        let mut m = BTreeMap::new();
        m.insert("lastUpdateCheck".to_string(), "{not a number".to_string());
        assert_eq!(Prefs::from_map(&m).last_update_check, 0);
    }

    #[test]
    fn to_map_uses_known_keys_only() {
        let p = Prefs {
            launched: true,
            setup_done: true,
            nvidia_ident: Some(NvidiaIdent::On),
            ..Prefs::default()
        };
        let m = p.to_map();
        let keys: Vec<&str> = m.keys().map(String::as_str).collect();
        for k in &keys {
            assert!(Prefs::keys().contains(k), "unexpected key {k}");
        }
    }
}
