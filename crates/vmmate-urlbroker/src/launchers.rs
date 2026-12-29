//! The launchers the broker knows, pinned by install path (an allow list is
//! keyed by install paths the controller knows, never by bare names or a list an agent writes).
//!
//! A launcher's profile applies to an environment only when the controller recorded the
//! environment's egress mode as that vendor (at `env_create`; no guest can change it) **and** the
//! vendor's executable exists at one of its pinned paths (a regular file, no symlink on the way).
//! The vendor names are the egress modes' (`egress::Mode::name`); the hosts come from that mode's
//! list, which the controller passes in. The egress mode is what makes the profile trustworthy (the
//! guest can write `drive_c`, so the path check is a consistency check: no launcher profile for an
//! environment its launcher was never installed in).

/// One launcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Launcher {
    /// The profile's name on the broker's command line (one per entry of [`LAUNCHERS`]).
    pub id: &'static str,
    /// The egress mode name of its vendor.
    pub vendor: &'static str,
    /// Its name as the person knows it (prompt copy).
    pub display: &'static str,
    /// Its executable's default install paths, relative to the environment's `drive_c`, with `/`.
    /// [`USER`] stands for the Mac user's name, which the controller supplies (Wine names the
    /// profile folder after it); never a name read from the guest's `users` folder.
    pub pinned: &'static [&'static str],
    /// Names besides 127.0.0.1, localhost and [::1] that its sign-in page uses for the loopback
    /// callback (public DNS names that resolve to 127.0.0.1).
    pub loopback_aliases: &'static [&'static str],
    /// Path prefixes of its loopback sign-in callback. A loopback URL is relayed only when its
    /// path starts with one, and a browser request reaches the guest only for one of them (review
    /// 2026-11-05, M2). None: no relay.
    pub callback_paths: &'static [&'static str],
    /// The exact hosts that open without asking: the vendor's account, sign-in, store and help
    /// pages, each also under the mode's egress list. Never a whole domain, so an open redirect
    /// on some other subdomain of the vendor still asks. Everything else,
    /// the rest of the egress list included (CDNs, user content, other companies' sign-in and
    /// CAPTCHA hosts), asks first.
    pub pages: &'static [&'static str],
}

/// The placeholder for the Mac user's name in [`Launcher::pinned`].
pub const USER: &str = "{user}";

/// Vendor default install paths (the Mac pass checks them against the launcher bases). A vendor
/// with two entries takes the first one installed.
pub const LAUNCHERS: &[Launcher] = &[
    Launcher {
        id: "battlenet",
        vendor: "battlenet",
        display: "Battle.net",
        pinned: &[
            "Program Files (x86)/Battle.net/Battle.net.exe",
            "Program Files (x86)/Battle.net/Battle.net Launcher.exe",
        ],
        // Battle.net's sign-in page calls https://localbattle.net:<port>/login-callback first
        // (Blizzard forums t/58760, t/59613).
        loopback_aliases: &["localbattle.net"],
        callback_paths: &["/login-callback/"],
        pages: &[
            "account.battle.net",
            "us.account.battle.net",
            "eu.account.battle.net",
            "kr.account.battle.net",
            "tw.account.battle.net",
            "battle.net",
            "us.battle.net",
            "eu.battle.net",
            "shop.battle.net",
            "us.support.blizzard.com",
            "eu.support.blizzard.com",
            "www.blizzard.com",
        ],
    },
    // Epic Games Launcher v2 (Tauri, preview since 2026-10-14): every sign-in goes through the
    // system browser with a loopback redirect to /launcher/authorized (OAuth code + PKCE), and
    // account linking returns to /launcher/account-linked, on 127.0.0.1:<OS port> or [::1]
    // (url-broker.md §0, §16). Per-user install: its setup's own config says
    // `windows_default = "Epic Games\\Launcher"` under %LOCALAPPDATA% with one
    // EpicGamesLauncher.exe at the root (EpicGamesLauncherSetup.exe 0.95.2, sha256 d6055895…,
    // read with strings, never run; LS4 2026-11-09). Before v1 so a prefix holding both gets the
    // callbacks; v1 keeps its in-client sign-in.
    Launcher {
        id: "epic-v2",
        vendor: "epic",
        display: "Epic Games Launcher",
        pinned: &["users/{user}/AppData/Local/Epic Games/Launcher/EpicGamesLauncher.exe"],
        loopback_aliases: &[],
        callback_paths: &["/launcher/authorized", "/launcher/account-linked"],
        pages: &["www.epicgames.com", "store.epicgames.com"],
    },
    Launcher {
        id: "epic",
        vendor: "epic",
        display: "Epic Games Launcher",
        pinned: &[
            "Program Files (x86)/Epic Games/Launcher/Portal/Binaries/Win64/EpicGamesLauncher.exe",
            "Program Files/Epic Games/Launcher/Portal/Binaries/Win64/EpicGamesLauncher.exe",
        ],
        loopback_aliases: &[],
        // None for v1: it signs in in-client (url-broker.md §0), so a relay would be a Mac
        // listener nobody needs. v2 is the entry above.
        callback_paths: &[],
        pages: &["www.epicgames.com", "store.epicgames.com"],
    },
    Launcher {
        id: "gog",
        vendor: "gog",
        display: "GOG GALAXY",
        pinned: &["Program Files (x86)/GOG Galaxy/GalaxyClient.exe"],
        loopback_aliases: &[],
        // Social logins open external-accounts.gog.com and return to an https page on
        // login.gog.com, not to a loopback port (url-broker.md §9): no relay.
        callback_paths: &[],
        pages: &[
            "external-accounts.gog.com",
            "login.gog.com",
            "www.gog.com",
            "support.gog.com",
        ],
    },
    Launcher {
        id: "ea",
        vendor: "ea",
        display: "EA app",
        pinned: &["Program Files/Electronic Arts/EA Desktop/EA Desktop/EADesktop.exe"],
        loopback_aliases: &[],
        callback_paths: &[],
        pages: &[
            "www.ea.com",
            "help.ea.com",
            "myaccount.ea.com",
            "signin.ea.com",
        ],
    },
    Launcher {
        id: "ubisoft",
        vendor: "ubisoft",
        display: "Ubisoft Connect",
        pinned: &["Program Files (x86)/Ubisoft/Ubisoft Game Launcher/UbisoftConnect.exe"],
        loopback_aliases: &[],
        callback_paths: &[],
        pages: &[
            "account.ubisoft.com",
            "www.ubisoft.com",
            "store.ubisoft.com",
        ],
    },
    Launcher {
        id: "rockstar",
        vendor: "rockstar",
        display: "Rockstar Games Launcher",
        pinned: &["Program Files/Rockstar Games/Launcher/Launcher.exe"],
        loopback_aliases: &[],
        callback_paths: &[],
        pages: &[
            "socialclub.rockstargames.com",
            "signin.rockstargames.com",
            "support.rockstargames.com",
            "www.rockstargames.com",
        ],
    },
    Launcher {
        id: "steam",
        vendor: "steam",
        display: "Steam",
        pinned: &["Program Files (x86)/Steam/steam.exe"],
        loopback_aliases: &[],
        callback_paths: &[],
        pages: &[
            "store.steampowered.com",
            "help.steampowered.com",
            "checkout.steampowered.com",
        ],
    },
];

/// The first launcher of egress mode `vendor`.
pub fn by_vendor(vendor: &str) -> Option<&'static Launcher> {
    LAUNCHERS.iter().find(|l| l.vendor == vendor)
}

/// The launcher whose [`Launcher::id`] is `id`.
pub fn by_id(id: &str) -> Option<&'static Launcher> {
    LAUNCHERS.iter().find(|l| l.id == id)
}

/// True when `rel` (one of [`Launcher::pinned`]) is a regular file under `drive_c` with no
/// symlink in any component below `drive_c` (lstat on each; the guest can write `drive_c`, so a
/// link could point the check anywhere).
pub fn pinned_exists(drive_c: &std::path::Path, rel: &str) -> bool {
    let mut p = drive_c.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || *part == "." || *part == ".." {
            return false;
        }
        p.push(part);
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            return false;
        };
        let last = i + 1 == parts.len();
        if m.file_type().is_symlink() || (last && !m.is_file()) || (!last && !m.is_dir()) {
            return false;
        }
    }
    true
}

/// The launcher whose profile applies to an environment of egress mode `vendor` with this
/// `drive_c`, if any: the first of the vendor's entries with a pinned path present. `user` is
/// the Mac user's name for [`USER`] (the controller's own `USER`); without one, or with one
/// that is not a plain file name, a path holding the placeholder never matches.
pub fn installed(
    vendor: &str,
    drive_c: &std::path::Path,
    user: Option<&str>,
) -> Option<&'static Launcher> {
    let user = user.filter(|u| {
        !u.is_empty() && *u != "." && *u != ".." && !u.contains(['/', '\\', '\0', '{', '}'])
    });
    LAUNCHERS.iter().filter(|l| l.vendor == vendor).find(|l| {
        l.pinned.iter().any(|p| match (p.contains(USER), user) {
            (false, _) => pinned_exists(drive_c, p),
            (true, Some(u)) => pinned_exists(drive_c, &p.replace(USER, u)),
            (true, None) => false,
        })
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The egress host list of `vendor`'s mode, read as text from VMMate's egress/mod.rs (the
    /// crate holds no host list and does not link VMMate).
    pub(crate) fn egress_hosts(vendor: &str) -> Vec<String> {
        let p =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../vmmate/src/egress/mod.rs");
        let src = std::fs::read_to_string(&p).expect("VMMate's egress/mod.rs");
        let head = format!(
            "pub const {}_HOSTS: &[&str] = &[",
            vendor.to_ascii_uppercase()
        );
        let start = src.find(&head).unwrap_or_else(|| panic!("{head} moved")) + head.len();
        let body = &src[start..start + src[start..].find("];").expect("end of the list")];
        let hosts: Vec<String> = body
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with("//"))
            .flat_map(|l| l.split('"').skip(1).step_by(2))
            .map(String::from)
            .collect();
        assert!(!hosts.is_empty(), "{vendor}: no hosts read");
        hosts
    }

    /// Every page host is one exact host name under the vendor's own egress list (never a bare
    /// domain an open redirect could hide under, never another company's), so the egress proxy
    /// reaches it and nothing else opens without asking.
    #[test]
    fn page_hosts_are_exact_vendor_hosts() {
        let third_party = [
            "steamcommunity.com",
            "steamstatic.com",
            "steampowered.com",
            "recaptcha.net",
            "gstatic.com",
            "hcaptcha.com",
            "akamaihd.net",
            "akamaized.net",
            "rsg.sc",
            "gog-statics.com",
            "blzstatic.cn",
        ];
        for l in LAUNCHERS {
            let hosts = egress_hosts(l.vendor);
            assert!(!l.pages.is_empty(), "{}", l.vendor);
            for p in l.pages {
                assert!(
                    hosts.iter().any(|h| crate::url::label_suffix(p, h)),
                    "{}: {p} is not under its egress list",
                    l.vendor
                );
                // exact names: lowercase LDH, no wildcard, and a bare domain only where the
                // vendor's site lives at it (battle.net)
                assert!(
                    p.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b == b'.'
                        || b == b'-'),
                    "{p}"
                );
                if l.vendor == "steam" {
                    continue;
                }
                assert!(
                    !third_party.iter().any(|t| crate::url::label_suffix(p, t)),
                    "{}: {p} is another company's",
                    l.vendor
                );
            }
        }
        for (vendor, bare) in [
            ("epic", "epicgames.com"),
            ("gog", "gog.com"),
            ("ea", "ea.com"),
            ("ubisoft", "ubisoft.com"),
            ("steam", "steampowered.com"),
        ] {
            assert!(!by_vendor(vendor).unwrap().pages.contains(&bare), "{bare}");
        }
    }

    #[test]
    fn vendors_are_egress_modes() {
        for v in [
            "steam",
            "epic",
            "rockstar",
            "ea",
            "battlenet",
            "gog",
            "ubisoft",
        ] {
            assert!(by_vendor(v).is_some(), "{v}");
        }
        assert!(by_vendor("internet").is_none());
        for l in LAUNCHERS {
            for p in l.pinned {
                assert!(
                    !p.contains('\\') && !p.starts_with('/') && p.ends_with(".exe"),
                    "{p}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn pinned_needs_a_real_file() {
        let d = std::env::temp_dir().join(format!("urlbroker-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let c = d.join("drive_c");
        let dir = c.join("Program Files (x86)/Battle.net");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(installed("battlenet", &c, Some("me")).is_none());
        std::fs::write(dir.join("Battle.net.exe"), b"MZ").unwrap();
        assert_eq!(
            installed("battlenet", &c, Some("me")).map(|l| l.vendor),
            Some("battlenet")
        );
        assert!(
            installed("epic", &c, Some("me")).is_none(),
            "another vendor's mode"
        );
        // a symlinked directory on the way does not count
        std::fs::remove_dir_all(c.join("Program Files (x86)")).unwrap();
        let elsewhere = d.join("elsewhere/Battle.net");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("Battle.net.exe"), b"MZ").unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere"), c.join("Program Files (x86)")).unwrap();
        assert!(installed("battlenet", &c, Some("me")).is_none());
        // nor a symlinked exe, nor a directory named like it
        std::fs::remove_file(c.join("Program Files (x86)")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("Battle.net.exe"), dir.join("Battle.net.exe"))
            .unwrap();
        assert!(installed("battlenet", &c, Some("me")).is_none());
        std::fs::remove_file(dir.join("Battle.net.exe")).unwrap();
        std::fs::create_dir(dir.join("Battle.net.exe")).unwrap();
        assert!(installed("battlenet", &c, Some("me")).is_none());
        assert!(!pinned_exists(&c, "../x.exe"));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// LS4: Epic v2's per-user path is pinned under the Mac user's name, which the controller
    /// supplies; v2 wins over v1 in one prefix, and no other user folder counts.
    #[cfg(unix)]
    #[test]
    fn epic_v2_is_pinned_under_the_mac_user() {
        let d = std::env::temp_dir().join(format!("urlbroker-pin2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let c = d.join("drive_c");
        let v1 = c.join("Program Files (x86)/Epic Games/Launcher/Portal/Binaries/Win64");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::write(v1.join("EpicGamesLauncher.exe"), b"MZ").unwrap();
        let id = |user| installed("epic", &c, user).map(|l| l.id);
        assert_eq!(id(Some("me")), Some("epic"));
        let v2 = c.join("users/me/AppData/Local/Epic Games/Launcher");
        std::fs::create_dir_all(&v2).unwrap();
        std::fs::write(v2.join("EpicGamesLauncher.exe"), b"MZ").unwrap();
        assert_eq!(id(Some("me")), Some("epic-v2"));
        // another user's folder, no user, or a user name that is a path: v1 only
        for u in [
            Some("you"),
            None,
            Some(""),
            Some(".."),
            Some("me/../me"),
            Some("{user}"),
        ] {
            assert_eq!(id(u), Some("epic"), "{u:?}");
        }
        std::fs::remove_dir_all(c.join("Program Files (x86)")).unwrap();
        assert_eq!(id(Some("me")), Some("epic-v2"));
        assert_eq!(id(None), None);
        let l = by_id("epic-v2").unwrap();
        assert_eq!(
            l.callback_paths,
            &["/launcher/authorized", "/launcher/account-linked"]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn ids_are_unique_and_vendors_keep_one_display_name() {
        for (i, a) in LAUNCHERS.iter().enumerate() {
            assert_eq!(by_id(a.id), Some(a));
            for b in &LAUNCHERS[i + 1..] {
                assert_ne!(a.id, b.id);
                if a.vendor == b.vendor {
                    assert_eq!(a.display, b.display);
                }
            }
            for p in a.pinned {
                assert!(!p.contains('{') || p.matches(USER).count() == 1, "{p}");
            }
        }
    }
}
