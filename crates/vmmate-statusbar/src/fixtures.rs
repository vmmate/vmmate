//! Sample data and one `App` per state: the dev launch mode's "Dev ▸ Show state" menu and the
//! tests use the same list, so every state is reachable in a harness (T22).

use crate::backend::{
    AppRecord, Failure, FailureKind, InstallError, Issue, UpdateOffer, UpdateStep,
};
use crate::model::{App, AppBusy, Install, InstallStep, Pane, Setup};
use crate::prefs::Prefs;

/// The update the fake feed offers.
pub fn offer() -> UpdateOffer {
    UpdateOffer {
        version: "0.2.0".into(),
        build: 202611011200,
        size: 176_000_000,
        notes: "Fixes and a newer Windows engine.".into(),
        day: Some(20_758),
        security_fix: false,
        earlier: vec![],
    }
}

fn base() -> App {
    App::new(
        Prefs {
            launched: true,
            setup_done: true,
            ..Prefs::default()
        },
        std::path::Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
        '.',
        1_000_000,
    )
}

/// Sample open-source apps for fixtures and capture (no personal names or paths).
pub fn sample_apps() -> Vec<AppRecord> {
    vec![
        AppRecord {
            id: "einkscape-0".into(),
            name: "Inkscape".into(),
            env: "einkscape".into(),
            exe: "C:\\Program Files\\Inkscape\\bin\\inkscape.exe".into(),
            icon: None,
            launcher: None,
            anticheat: None,
            supported: true,
            store: None,
        },
        AppRecord {
            id: "egimp-0".into(),
            name: "GIMP".into(),
            env: "egimp".into(),
            exe: "C:\\Program Files\\GIMP 3\\bin\\gimp-3.exe".into(),
            icon: None,
            launcher: None,
            anticheat: None,
            supported: true,
            store: None,
        },
        AppRecord {
            id: "elibreoffice-0".into(),
            name: "LibreOffice".into(),
            env: "elibreoffice".into(),
            exe: "C:\\Program Files\\LibreOffice\\program\\soffice.exe".into(),
            icon: None,
            launcher: None,
            anticheat: None,
            supported: true,
            store: None,
        },
        AppRecord {
            id: "esupertux-0".into(),
            name: "SuperTux".into(),
            env: "esupertux".into(),
            exe: "C:\\Program Files\\SuperTux\\bin\\supertux2.exe".into(),
            icon: None,
            launcher: None,
            anticheat: None,
            supported: true,
            store: None,
        },
        AppRecord {
            id: "eendlesssky-0".into(),
            name: "Endless Sky".into(),
            env: "eendlesssky".into(),
            exe: "C:\\Program Files\\Endless Sky\\Endless Sky.exe".into(),
            icon: None,
            launcher: None,
            anticheat: None,
            supported: true,
            store: None,
        },
    ]
}

/// 14 open-source apps to exercise the scrollable app list (> 640 pt).
pub fn long_sample_apps() -> Vec<AppRecord> {
    let mut apps = sample_apps();
    let more = [
        ("e7zip", "7-Zip", "C:\\Program Files\\7-Zip\\7zFM.exe"),
        (
            "enpp",
            "Notepad++",
            "C:\\Program Files\\Notepad++\\notepad++.exe",
        ),
        (
            "eblender",
            "Blender",
            "C:\\Program Files\\Blender\\blender.exe",
        ),
        (
            "eaudacity",
            "Audacity",
            "C:\\Program Files\\Audacity\\Audacity.exe",
        ),
        ("evlc", "VLC", "C:\\Program Files\\VideoLAN\\VLC\\vlc.exe"),
        (
            "ekrita",
            "Krita",
            "C:\\Program Files\\Krita\\bin\\krita.exe",
        ),
        ("egodot", "Godot", "C:\\Program Files\\Godot\\godot.exe"),
        (
            "eopenttd",
            "OpenTTD",
            "C:\\Program Files\\OpenTTD\\openttd.exe",
        ),
        (
            "ekeepassxc",
            "KeePassXC",
            "C:\\Program Files\\KeePassXC\\KeePassXC.exe",
        ),
    ];
    for (env, name, exe) in more {
        apps.push(AppRecord {
            id: format!("{env}-0"),
            name: name.into(),
            env: env.into(),
            exe: exe.into(),
            icon: None,
            launcher: None,
            anticheat: None,
            supported: true,
            store: None,
        });
    }
    apps
}

fn apps_app(f: impl FnOnce(&mut App)) -> App {
    let mut a = base();
    a.pane = Pane::Apps;
    a.setup = Setup::Ready;
    f(&mut a);
    a
}

/// One `App` per screen of the general-public app flow.
pub fn app_states() -> Vec<(&'static str, App)> {
    let install = |step: InstallStep| Install {
        name: "inkscape-1.4.4-x64.msi".into(),
        path: "/tmp/inkscape-1.4.4-x64.msi".into(),
        pick: 1,
        step,
        cancelling: false,
        will_run: None,
        store: None,
        signed_in: false,
        folder: None,
    };
    // "Add Steam" (block LS1)
    let steam = |step: InstallStep| Install {
        name: "Steam".into(),
        path: std::path::PathBuf::new(),
        pick: 1,
        step,
        cancelling: false,
        will_run: None,
        store: Some("steam".into()),
        signed_in: false,
        folder: None,
    };
    let steam_app = || AppRecord {
        id: "esteam-0".into(),
        name: "Steam".into(),
        env: "esteam".into(),
        exe: "C:\\Program Files (x86)\\Steam\\steam.exe".into(),
        icon: None,
        launcher: None,
        anticheat: None,
        supported: true,
        store: None,
    };
    vec![
        (
            "Apps: Add Steam offered",
            apps_app(|a| {
                a.apps = sample_apps();
                a.store_steam = true;
            }),
        ),
        (
            "Add Steam: downloading",
            apps_app(|a| {
                a.store_steam = true;
                a.install = Some(steam(InstallStep::Downloading));
            }),
        ),
        (
            "Add Steam: installing",
            apps_app(|a| {
                a.store_steam = true;
                a.install = Some(steam(InstallStep::SettingUp));
            }),
        ),
        (
            "Add Steam: first start",
            apps_app(|a| {
                a.store_steam = true;
                a.install = Some(steam(InstallStep::FirstStart));
            }),
        ),
        (
            "Add Steam: ready to sign in",
            apps_app(|a| {
                a.store_steam = true;
                a.apps = vec![steam_app()];
                a.running.insert("esteam".into());
                a.install = Some(steam(InstallStep::Done(vec!["esteam-0".into()])));
            }),
        ),
        (
            "Add Steam: ready, signed in already",
            apps_app(|a| {
                a.store_steam = true;
                a.apps = vec![steam_app()];
                a.running.insert("esteam".into());
                a.install = Some(Install {
                    signed_in: true,
                    ..steam(InstallStep::Done(vec!["esteam-0".into()]))
                });
            }),
        ),
        (
            "Add Steam: failed",
            apps_app(|a| {
                a.store_steam = true;
                a.install = Some(steam(InstallStep::Failed(InstallError::Other(
                    "first_run_failed: Steam closed during its first start".into(),
                ))));
            }),
        ),
        ("Apps: none yet", apps_app(|_| {})),
        (
            "Apps: two, one running",
            apps_app(|a| {
                a.apps = sample_apps();
                a.running.insert("egimp".into());
            }),
        ),
        (
            "Apps: long list",
            apps_app(|a| {
                a.apps = long_sample_apps();
                a.running.insert("einkscape".into());
                a.running.insert("esupertux".into());
            }),
        ),
        (
            "Apps: one opening, one asking",
            apps_app(|a| {
                a.apps = sample_apps();
                a.busy.insert("einkscape-0".into(), AppBusy::Opening);
                a.running.insert("egimp".into());
                a.asking.insert("egimp-0".into());
            }),
        ),
        (
            "Apps: opening, installing the VC++ runtime first",
            apps_app(|a| {
                a.apps = sample_apps();
                a.busy.insert("einkscape-0".into(), AppBusy::Opening);
                a.runtime_note.insert(
                    "einkscape-0".into(),
                    crate::backend::PendingRuntime {
                        id: "vcredist-x64".into(),
                        app: "Microsoft Visual C++ 2015-2022 Redistributable (x64)".into(),
                        bytes: Some(25_635_768),
                        unavailable: false,
                        not_now: false,
                    },
                );
            }),
        ),
        (
            "Apps: cancelling the VC++ runtime install",
            apps_app(|a| {
                a.apps = sample_apps();
                a.busy.insert("einkscape-0".into(), AppBusy::Opening);
                a.runtime_note.insert(
                    "einkscape-0".into(),
                    crate::backend::PendingRuntime {
                        id: "vcredist-x64".into(),
                        app: "Microsoft Visual C++ 2015-2022 Redistributable (x64)".into(),
                        bytes: Some(25_635_768),
                        unavailable: false,
                        not_now: false,
                    },
                );
                a.runtime_cancelling.insert("einkscape-0".into());
            }),
        ),
        (
            "Apps: opening, updating Windows files",
            apps_app(|a| {
                a.apps = sample_apps();
                a.busy.insert("e7zip-0".into(), AppBusy::Opening);
                a.runtime_note.insert(
                    "e7zip-0".into(),
                    crate::backend::PendingRuntime {
                        id: crate::backend::WINDOWS_UPDATE_ID.into(),
                        app: "Windows files".into(),
                        bytes: None,
                        unavailable: false,
                        not_now: false,
                    },
                );
            }),
        ),
        (
            "Install: getting ready",
            apps_app(|a| a.install = Some(install(InstallStep::Preparing))),
        ),
        (
            "Install: getting ready, a title VMMate sets up",
            apps_app(|a| {
                let mut i = install(InstallStep::Preparing);
                i.will_run = Some(crate::model::WillRun {
                    verdict: vmmate_compatdb::Verdict::Works,
                    label: "Works".into(),
                    tested: true,
                    listed: false,
                    date: Some("2026-11-03".into()),
                    notes: vec![],
                    setup: Some(vec!["vcredist-x64".into()]),
                });
                a.install = Some(i);
            }),
        ),
        (
            "Install: getting ready, a title with notes",
            apps_app(|a| {
                let mut i = install(InstallStep::Preparing);
                i.will_run = Some(crate::model::WillRun {
                    verdict: vmmate_compatdb::Verdict::WorksWithNotes,
                    label: "Works with notes".into(),
                    tested: true,
                    listed: false,
                    date: Some("2026-10-28".into()),
                    notes: vec!["it does not quit cleanly when closed".into()],
                    setup: None,
                });
                a.install = Some(i);
            }),
        ),
        (
            "Install: checking the file",
            apps_app(|a| a.install = Some(install(InstallStep::Checking))),
        ),
        (
            "Install: paused, problem found",
            apps_app(|a| {
                let mut i = install(InstallStep::Paused);
                i.will_run = Some(crate::model::WillRun {
                    verdict: vmmate_compatdb::Verdict::DoesntWorkYet,
                    label: "Problem found".into(),
                    tested: true,
                    listed: false,
                    date: Some("2026-10-28".into()),
                    notes: vec!["its installer fails".into()],
                    setup: None,
                });
                a.install = Some(i);
            }),
        ),
        (
            "Install: installer open (installed anyway), blocked by anti-cheat",
            apps_app(|a| {
                let mut i = install(InstallStep::InstallerOpen);
                i.will_run = Some(crate::model::WillRun {
                    verdict: vmmate_compatdb::Verdict::DoesntWorkYet,
                    label: "Blocked by anti-cheat".into(),
                    tested: false,
                    listed: false,
                    date: None,
                    notes: vec![
                        "it uses kernel anti-cheat, which needs a Windows kernel driver".into(),
                        "it uses Direct3D 11".into(),
                        "it is a .NET program".into(),
                        "never shown: three notes at most".into(),
                    ],
                    setup: None,
                });
                a.install = Some(i);
            }),
        ),
        (
            "Install: installer open",
            apps_app(|a| a.install = Some(install(InstallStep::InstallerOpen))),
        ),
        (
            "Install: done",
            apps_app(|a| {
                a.apps = sample_apps();
                a.install = Some(install(InstallStep::Done(vec!["einkscape-0".into()])));
            }),
        ),
        (
            "Install: failed",
            apps_app(|a| {
                a.install = Some(install(InstallStep::Failed(InstallError::InstallerFailed(
                    "installer_failed: The installer stopped before it showed a window. (app exited early with code 29)".into(),
                ))))
            }),
        ),
        (
            "Install: not a Windows program",
            apps_app(|a| {
                a.install = Some(install(InstallStep::Failed(InstallError::NotSupported(
                    "This is a .zip archive. Open it in Finder first, then choose the app's .exe file.".into(),
                ))))
            }),
        ),
        (
            "Consent: Visual C++ after setup",
            apps_app(|a| {
                a.consent = Some(crate::model::Consent {
                    component: vmmate_store::consent::Component::VisualCpp,
                    waiting: vec![],
                });
            }),
        ),
        (
            "Consent: Visual C++ for an app",
            apps_app(|a| {
                a.apps = sample_apps();
                a.consent = Some(crate::model::Consent {
                    component: vmmate_store::consent::Component::VisualCpp,
                    waiting: vec!["egimp-0".into()],
                });
            }),
        ),
        (
            "Consent: WebView2 for an app",
            apps_app(|a| {
                a.apps = sample_apps();
                a.consent = Some(crate::model::Consent {
                    component: vmmate_store::consent::Component::WebView2,
                    waiting: vec!["elibreoffice-0".into()],
                });
            }),
        ),
        (
            "Consent: DirectX for an app",
            apps_app(|a| {
                a.apps = sample_apps();
                a.consent = Some(crate::model::Consent {
                    component: vmmate_store::consent::Component::DirectX,
                    waiting: vec!["esupertux-0".into()],
                });
            }),
        ),
        (
            "DLSS: first launch of a game",
            apps_app(|a| {
                let game = AppRecord {
                    id: "econtrol-0".into(),
                    name: "Control".into(),
                    env: "econtrol".into(),
                    exe: "C:\\Games\\Control\\Control.exe".into(),
                    icon: None,
                    launcher: None,
                    anticheat: None,
                    supported: true,
                    store: None,
                };
                a.apps = vec![game.clone()];
                a.dlss_ask = Some(crate::model::DlssAsk {
                    id: game.id,
                    name: game.name,
                    env: game.env,
                    exe: game.exe,
                    launch_after: true,
                    lacks: vec![],
                    notes: vec![],
                });
            }),
        ),
        (
            "DLSS: after launcher exit",
            apps_app(|a| {
                let game = AppRecord {
                    id: "econtrol-0".into(),
                    name: "Control".into(),
                    env: "econtrol".into(),
                    exe: "C:\\Games\\Control\\Control.exe".into(),
                    icon: None,
                    launcher: None,
                    anticheat: None,
                    supported: true,
                    store: None,
                };
                a.apps = vec![game.clone()];
                a.dlss_ask = Some(crate::model::DlssAsk {
                    id: game.id,
                    name: game.name,
                    env: game.env,
                    exe: game.exe,
                    launch_after: false,
                    lacks: vec![],
                    notes: vec![],
                });
            }),
        ),
        (
            "Licence: trial ended",
            apps_app(|a| {
                const DAY: u64 = 86_400;
                let now = 20_900 * DAY;
                a.wall_s = now;
                a.licence = Some(vmmate_key::Licence {
                    key: vmmate_key::SavedKey::None,
                    trial_started: Some(now - (vmmate_key::TRIAL_DAYS + 1) * DAY),
                });
                a.licence_ask = Some(crate::model::LicenceAsk::Offer);
            }),
        ),
        (
            "Licence: 12 days left",
            apps_app(|a| {
                const DAY: u64 = 86_400;
                let now = 20_900 * DAY;
                a.wall_s = now;
                a.licence = Some(vmmate_key::Licence {
                    key: vmmate_key::SavedKey::None,
                    trial_started: Some(now - (vmmate_key::TRIAL_DAYS - 12) * DAY),
                });
                a.licence_ask = Some(crate::model::LicenceAsk::Offer);
            }),
        ),
        (
            "Licence: enter key",
            apps_app(|a| {
                const DAY: u64 = 86_400;
                let now = 20_900 * DAY;
                a.wall_s = now;
                a.licence = Some(vmmate_key::Licence {
                    key: vmmate_key::SavedKey::None,
                    trial_started: Some(now - (vmmate_key::TRIAL_DAYS + 1) * DAY),
                });
                a.licence_ask = Some(crate::model::LicenceAsk::Enter {
                    text: String::new(),
                    problem: None,
                    from_offer: true,
                });
            }),
        ),
        (
            "Licence: key not complete",
            apps_app(|a| {
                const DAY: u64 = 86_400;
                let now = 20_900 * DAY;
                a.wall_s = now;
                a.licence = Some(vmmate_key::Licence {
                    key: vmmate_key::SavedKey::None,
                    trial_started: Some(now - (vmmate_key::TRIAL_DAYS + 1) * DAY),
                });
                a.licence_ask = Some(crate::model::LicenceAsk::Enter {
                    text: "VMMATE-ABCD-1234".into(),
                    problem: Some(crate::model::LicenceProblem::Incomplete),
                    from_offer: true,
                });
            }),
        ),
        (
            "Licence: thank you, lifetime",
            apps_app(|a| {
                const DAY: u64 = 86_400;
                let key = vmmate_key::Key {
                    order: [0x39, 0x7d, 0x7b, 0x95, 0x94, 0xff, 0x50, 0x13, 0x5a, 0xea],
                    bought: 20_891,
                    versions: vmmate_key::Versions::Lifetime,
                };
                a.wall_s = 20_900 * DAY;
                a.licence = Some(vmmate_key::Licence {
                    key: vmmate_key::SavedKey::Good(key),
                    trial_started: None,
                });
                a.licence_ask = Some(crate::model::LicenceAsk::Thanks(key));
            }),
        ),
        (
            "Licence: thank you, 12 months",
            apps_app(|a| {
                const DAY: u64 = 86_400;
                let key = vmmate_key::Key {
                    order: [0x39, 0x7d, 0x7b, 0x95, 0x94, 0xff, 0x50, 0x13, 0x5a, 0xea],
                    bought: 20_891,
                    versions: vmmate_key::Versions::Until(21_257),
                };
                a.wall_s = 20_900 * DAY;
                a.licence = Some(vmmate_key::Licence {
                    key: vmmate_key::SavedKey::Good(key),
                    trial_started: None,
                });
                a.licence_ask = Some(crate::model::LicenceAsk::Thanks(key));
            }),
        ),
    ]
}

fn with_setup(s: Setup) -> App {
    let mut a = base();
    a.setup = s;
    a
}

/// (name, state) for every setup, update, failure and app-flow screen.
pub fn states() -> Vec<(&'static str, App)> {
    let mut v = vec![
        (
            "Preflight blocked",
            with_setup(Setup::Blocked(vec![
                Issue::Disk {
                    need: 2_100_000_000,
                    have: 800_000_000,
                },
                Issue::MacosTooOld {
                    have: "26.4".into(),
                    need: crate::cli::MACOS_FLOOR.into(),
                },
            ])),
        ),
        (
            "Rosetta missing",
            with_setup(Setup::NeedsRosetta { installing: false }),
        ),
        (
            "Downloading engine",
            with_setup(Setup::Downloading {
                done: 340_000_000,
                total: 798_000_000,
                eta_s: Some(110),
                offline: false,
            }),
        ),
        (
            "Downloading engine (offline)",
            with_setup(Setup::Downloading {
                done: 340_000_000,
                total: 798_000_000,
                eta_s: None,
                offline: true,
            }),
        ),
        ("Checking download", with_setup(Setup::CheckingDownload)),
        ("Preparing Windows support", with_setup(Setup::Preparing)),
        ("Self-test", with_setup(Setup::SelfTest)),
        (
            "Self-test failed",
            with_setup(Setup::SelfTestFailed {
                diagnostics: "{\"passed\":false,\"probes\":[{\"name\":\"write_outside_env\",\"expect_denied\":true,\"denied\":false}]}".into(),
            }),
        ),
        (
            "Update available",
            apps_app(|a| {
                a.update = Some(offer());
            }),
        ),
        (
            "Updating",
            apps_app(|a| {
                a.update = Some(offer());
                a.updating = Some(UpdateStep::Downloading {
                    done: 70_000_000,
                    total: 176_000_000,
                });
            }),
        ),
        (
            "Failure: download failed",
            with_setup(Setup::SetupFailed(Failure::new(
                FailureKind::DownloadFailed,
                "curl: (6) Could not resolve host",
            ))),
        ),
    ];
    v.extend(app_states());
    v
}
