//! The general-public app flow: install, the app list, Open,
//! Stop, Remove, launchers, the running state, and the copy rules (no jargon).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::backend::*;
use crate::copy;
use crate::drive::{Headless, Script};
use crate::fake::{FakeBackend, Scenario};
use crate::fixtures;
use crate::model::*;
use crate::prefs::Prefs;
use crate::view::{self, El, Icon, MenuId};

fn setup_passed() -> Msg {
    Msg::SetupDone(Ok(SelfTest {
        passed: true,
        diagnostics: String::new(),
    }))
}

fn ready() -> App {
    let mut a = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
        '.',
        1_000,
    );
    a.update(Msg::Launched);
    a.update(Msg::Preflight(Preflight::default()));
    a.update(Msg::SetupDone(Ok(SelfTest {
        passed: true,
        diagnostics: String::new(),
    })));
    a
}

fn rec(id: &str, name: &str) -> AppRecord {
    AppRecord {
        id: id.into(),
        name: name.into(),
        env: id.split('-').next().unwrap().into(),
        exe: "C:\\a.exe".into(),
        icon: None,
        launcher: None,
        anticheat: None,
        supported: true,
        store: None,
    }
}

/// Pick a file and let its "Will it run?" check come back with no verdict (the install starts).
fn pick_checked(a: &mut App, p: std::path::PathBuf) -> Vec<Effect> {
    let mut fx = a.update(Msg::InstallFile(p.clone()));
    fx.extend(a.update(Msg::InstallVerdict {
        pick: a.install_pick,
        path: p,
        will_run: None,
    }));
    fx
}

fn texts(a: &App) -> String {
    view::screen(a).texts()
}

#[test]
fn install_a_plain_program_opens_it() {
    let mut a = ready();
    assert_eq!(
        a.update(Msg::Act(Action::InstallApp)),
        vec![Effect::PickInstaller]
    );
    let fx = pick_checked(&mut a, "/Users/p/Downloads/putty.exe".into());
    assert!(fx.contains(&Effect::StartInstall("/Users/p/Downloads/putty.exe".into())));
    assert!(fx.contains(&Effect::OpenWindow));
    assert_eq!(view::status_line(&a), "Installing putty.exe…");
    assert_eq!(view::icon(&a), Icon::Progress(None));
    assert!(texts(&a).contains("Installing putty"));
    assert!(!texts(&a).contains("Installing putty.exe"));
    assert!(texts(&a).contains(copy::INSTALL_PREPARING));
    // the menu item shows the install and opens the window
    let install_item = view::menu(&a)
        .into_iter()
        .find(|e| e.id == MenuId::InstallApp)
        .unwrap();
    assert_eq!(install_item.title, "Installing putty.exe…");
    assert_eq!(
        a.update(Msg::Act(Action::InstallApp)),
        vec![Effect::OpenWindow]
    );
    // a second install waits
    assert_eq!(
        a.update(Msg::InstallFile("/x/other.exe".into())),
        vec![Effect::Alert(copy::INSTALL_BUSY.into())]
    );
    let putty = rec("e1-0", "PuTTY");
    let fx = a.update(Msg::InstallDone(Ok(Installed {
        apps: vec![putty.clone()],
        program: true,
        signed_in: false,
    })));
    assert!(fx.contains(&Effect::SaveApps));
    assert!(fx.contains(&Effect::OpenApp(putty.clone())));
    assert_eq!(a.apps, vec![putty.clone()]);
    assert_eq!(a.busy.get("e1-0"), Some(&AppBusy::Opening));
    assert!(texts(&a).contains("PuTTY is installed"));
    a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Ok(AppOpDone::Opened(vec![])),
    });
    assert!(a.app_running(&putty));
    assert!(a.next_wake().is_some(), "the running state is read again");
    // the menu: a checkmark, Stop enabled
    let m = view::menu(&a);
    let e = m.iter().find(|e| e.id == MenuId::App(0)).unwrap();
    assert!(e.checked);
    assert_eq!(e.title, "PuTTY");
    let stop = e
        .children
        .iter()
        .find(|c| c.id == MenuId::AppOp(0, AppOp::Stop))
        .unwrap();
    assert!(stop.enabled);
    a.update(Msg::Act(Action::CloseInstall));
    assert!(a.install.is_none());
    assert!(texts(&a).contains("PuTTY"));
    assert!(texts(&a).contains(copy::APP_RUNNING));
}

#[test]
fn an_installer_ends_with_open_or_a_plain_failure() {
    let mut a = ready();
    pick_checked(&mut a, "/d/npp.Installer.x64.exe".into());
    a.update(Msg::Install(InstallEvent::InstallerOpen));
    assert!(texts(&a).contains(copy::INSTALL_INSTALLER_OPEN));
    let npp = rec("e2-0", "Notepad++");
    let fx = a.update(Msg::InstallDone(Ok(Installed {
        apps: vec![npp.clone()],
        program: false,
        signed_in: false,
    })));
    assert!(!fx.iter().any(|e| matches!(e, Effect::OpenApp(_))));
    let s = view::screen(&a);
    assert_eq!(s.primary().unwrap().title, "Open Notepad++");
    assert_eq!(
        a.update(Msg::Act(Action::OpenInstalled)),
        vec![Effect::OpenApp(npp)]
    );
    assert!(a.install.is_none());

    // failure: plain headline, Done and Choose Another File…
    pick_checked(&mut a, "/d/setup.exe".into());
    a.update(Msg::InstallDone(Err(InstallError::InstallerFailed(
        "app exited early with code 29".into(),
    ))));
    let t = texts(&a);
    assert!(
        t.contains("The installer stopped before it finished"),
        "{t}"
    );
    assert!(t.contains(copy::INSTALL_ANOTHER));
    assert!(!t.contains("code 29"), "details stay collapsed");
    a.details_open = true;
    assert!(texts(&a).contains("code 29"));
    a.update(Msg::Act(Action::CloseInstall));
    assert!(a.install.is_none());
}

#[test]
fn cancel_and_quit_during_an_install() {
    let mut a = ready();
    pick_checked(&mut a, "/d/setup.exe".into());
    assert_eq!(
        a.update(Msg::Act(Action::CancelInstall)),
        vec![Effect::CancelInstall]
    );
    assert!(a.update(Msg::Act(Action::CancelInstall)).is_empty(), "once");
    assert!(texts(&a).contains(copy::INSTALL_CANCELLING));
    a.update(Msg::InstallDone(Err(InstallError::Cancelled)));
    assert!(a.install.is_none());
    // Quit asks, then cancels and quits when the install has ended.
    pick_checked(&mut a, "/d/setup.exe".into());
    assert_eq!(
        a.update(Msg::Act(Action::Quit)),
        vec![Effect::ConfirmQuitInstall]
    );
    assert_eq!(a.update(Msg::QuitConfirmed), vec![Effect::CancelInstall]);
    assert!(
        a.update(Msg::InstallDone(Err(InstallError::Cancelled)))
            .contains(&Effect::Terminate)
    );
    // no data removal while installing
    let mut b = ready();
    pick_checked(&mut b, "/d/setup.exe".into());
    assert_eq!(
        b.update(Msg::Act(Action::RemoveData)),
        vec![Effect::Alert(copy::REMOVE_INSTALLING.into())]
    );
}

#[test]
fn install_waits_for_setup() {
    let mut a = App::new(Prefs::default(), Path::new("/v"), '.', 0);
    a.update(Msg::Launched);
    assert_eq!(
        a.update(Msg::Act(Action::InstallApp)),
        vec![Effect::Alert(copy::INSTALL_NOT_READY.into())]
    );
    assert_eq!(
        a.update(Msg::InstallFile("/x.exe".into())),
        vec![Effect::Alert(copy::INSTALL_NOT_READY.into())]
    );
    assert!(
        !view::menu(&a)
            .into_iter()
            .find(|e| e.id == MenuId::InstallApp)
            .unwrap()
            .enabled
    );
}

#[test]
fn stop_asks_then_force_stop() {
    let mut a = ready();
    a.update(Msg::AppsLoaded(vec![rec("e1-0", "Pidgin")]));
    a.update(Msg::Running(Some(vec!["e1".into(), "other".into()])));
    assert_eq!(a.running.len(), 1, "only our apps' environments");
    let fx = a.update(Msg::Act(Action::App(0, AppOp::Stop)));
    assert_eq!(
        fx,
        vec![Effect::StopApp {
            app: rec("e1-0", "Pidgin"),
            force: false
        }]
    );
    assert!(
        a.update(Msg::Act(Action::App(0, AppOp::Stop))).is_empty(),
        "busy"
    );
    assert!(texts(&a).contains(copy::APP_STOPPING));
    a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Stop,
        result: Ok(AppOpDone::Stopped(Stopped::Asking)),
    });
    assert!(texts(&a).contains(copy::APP_ASKING));
    let ops: Vec<AppOp> = view::app_ops(&a, 0).iter().map(|o| o.0).collect();
    assert!(ops.contains(&AppOp::ForceStop));
    let title = &view::app_ops(&a, 0)[2].1;
    assert_eq!(title, "Force Quit Pidgin…");
    // Force Quit asks first (unsaved changes); nothing is stopped by a timer.
    assert_eq!(
        a.update(Msg::Act(Action::App(0, AppOp::ForceStop))),
        vec![Effect::ConfirmForceQuit(rec("e1-0", "Pidgin"))]
    );
    assert_eq!(copy::FORCE_QUIT_BODY, "Unsaved changes will be lost.");
    assert_eq!(
        a.update(Msg::ForceQuitConfirmed("e1-0".into())),
        vec![Effect::StopApp {
            app: rec("e1-0", "Pidgin"),
            force: true
        }]
    );
    a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::ForceStop,
        result: Ok(AppOpDone::Stopped(Stopped::Stopped)),
    });
    assert!(!a.app_running(&a.apps[0].clone()));
    assert!(a.asking.is_empty());
    // a failure is said plainly
    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err("app exited early with code 29".into()),
    });
    assert_eq!(
        fx,
        vec![
            Effect::AlertDetails {
                text: "Pidgin couldn’t open\nTry again. If it still doesn’t open, check that your Mac has free disk space. If it came from a ZIP or a folder, it may need the files beside it. Choose Install Windows App… again, pick the program in its folder, then choose Copy Folder if VMMate asks. If there’s an installer for it, use that."
                    .into(),
                details: "app exited early with code 29".into(),
                report: Some("Pidgin".into()),
            },
            Effect::ReadLicence,
        ]
    );
    // the plain text never carries the controller's message
    assert!(!copy::app_stop_failed("Pidgin").contains("code"));
}

#[test]
fn open_a_running_app_brings_it_forward() {
    let mut a = ready();
    a.update(Msg::AppsLoaded(vec![rec("e1-0", "PuTTY")]));
    a.update(Msg::Running(Some(vec!["e1".into()])));
    assert_eq!(
        a.update(Msg::Act(Action::App(0, AppOp::Open))),
        vec![Effect::ShowApp(rec("e1-0", "PuTTY"))]
    );
}

#[test]
fn remove_confirms_and_takes_the_apps_installed_together() {
    let mut a = ready();
    a.update(Msg::AppsLoaded(vec![
        rec("e1-0", "LibreOffice Writer"),
        rec("e1-1", "LibreOffice Calc"),
        rec("e2-0", "PuTTY"),
    ]));
    let fx = a.update(Msg::Act(Action::App(0, AppOp::Remove)));
    assert_eq!(
        fx,
        vec![Effect::ConfirmRemoveApp {
            app: rec("e1-0", "LibreOffice Writer"),
            also: vec!["LibreOffice Calc".into()]
        }]
    );
    assert!(
        copy::remove_app_body("LibreOffice Writer", &["LibreOffice Calc".into()])
            .contains("LibreOffice Calc was installed with it")
    );
    let fx = a.update(Msg::RemoveAppConfirmed("e1-0".into()));
    assert_eq!(
        fx,
        vec![Effect::RemoveApp(vec![
            rec("e1-0", "LibreOffice Writer"),
            rec("e1-1", "LibreOffice Calc")
        ])]
    );
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Remove,
        result: Ok(AppOpDone::Removed),
    });
    assert!(fx.contains(&Effect::SaveApps));
    assert_eq!(a.apps, vec![rec("e2-0", "PuTTY")]);
    assert!(a.busy.is_empty());
    // the confirm's wording follows the HIG: a question, a destructive button
    assert_eq!(copy::remove_app_title("PuTTY"), "Remove “PuTTY”?");
}

#[test]
fn launcher_is_made_then_shown() {
    let mut a = ready();
    a.update(Msg::AppsLoaded(vec![rec("e1-0", "7-Zip")]));
    assert_eq!(
        a.update(Msg::Act(Action::App(0, AppOp::AddLauncher))),
        vec![Effect::MakeLauncher(rec("e1-0", "7-Zip"))]
    );
    let p = PathBuf::from("/Users/p/Applications/vmmate/7-Zip.app");
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::AddLauncher,
        result: Ok(AppOpDone::Launcher(p.clone())),
    });
    assert!(fx.contains(&Effect::SaveApps));
    assert!(fx.contains(&Effect::ShowInFinder(p.clone())));
    assert_eq!(a.apps[0].launcher.as_ref(), Some(&p));
    let ops: Vec<AppOp> = view::app_ops(&a, 0).iter().map(|o| o.0).collect();
    assert!(ops.contains(&AppOp::ShowLauncher) && !ops.contains(&AppOp::AddLauncher));
    assert_eq!(
        a.update(Msg::Act(Action::App(0, AppOp::ShowLauncher))),
        vec![Effect::ShowInFinder(p)]
    );
}

/// An install that finished before the saved list came back keeps its record, and the merged
/// list is saved.
#[test]
fn a_late_app_list_load_keeps_records_installed_meanwhile() {
    let mut a = ready();
    a.apps.push(rec("e2-0", "npp"));
    a.apps.push(rec("e1-0", "PuTTY 2"));
    let fx = a.update(Msg::AppsLoaded(vec![
        rec("e1-0", "PuTTY"),
        rec("e3-0", "7-Zip"),
    ]));
    let names: Vec<&str> = a.apps.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["7-Zip", "npp", "PuTTY 2"]);
    assert!(fx.contains(&Effect::SaveApps), "{fx:?}");
    let fx = a.update(Msg::AppsLoaded(vec![]));
    assert_eq!(a.apps.len(), 3);
    assert!(fx.contains(&Effect::SaveApps));
}

#[test]
fn running_state_is_polled_only_while_needed() {
    let mut a = ready();
    // no apps: nothing to poll, no timer (NVIDIA, consent and DLSS are read at every open)
    assert_eq!(
        a.update(Msg::MenuOpened),
        vec![
            Effect::ReadNvidia,
            Effect::ReadConsent,
            Effect::ReadDlss,
            Effect::ReadLicence,
        ]
    );
    assert_eq!(a.next_wake(), None);
    let fx = a.update(Msg::AppsLoaded(vec![rec("e1-0", "PuTTY")]));
    assert_eq!(fx, vec![Effect::PollRunning]);
    assert_eq!(
        a.update(Msg::MenuOpened),
        vec![
            Effect::ReadNvidia,
            Effect::ReadConsent,
            Effect::ReadDlss,
            Effect::ReadLicence,
        ],
        "one poll at a time"
    );
    a.update(Msg::Running(Some(vec![])));
    assert_eq!(a.next_wake(), None, "nothing runs: idle");
    assert_eq!(
        a.update(Msg::MenuOpened),
        vec![
            Effect::ReadNvidia,
            Effect::ReadConsent,
            Effect::ReadDlss,
            Effect::ReadLicence,
            Effect::PollRunning,
        ]
    );
    a.update(Msg::Running(Some(vec!["e1".into()])));
    assert_eq!(a.next_wake(), Some(POLL_MS));
    let now = a.now_ms + POLL_MS;
    assert_eq!(a.update(Msg::Tick(now)), vec![Effect::PollRunning]);
    // an unknown answer keeps what is known
    a.update(Msg::Running(None));
    assert!(a.app_running(&rec("e1-0", "PuTTY")));
}

#[test]
fn tags_round_trip() {
    for i in [0u16, 1, 9] {
        for op in AppOp::ALL {
            let a = Action::App(i, op);
            assert_eq!(Action::from_tag(a.tag()), Some(a));
            let m = MenuId::AppOp(i as usize, op);
            assert_eq!(MenuId::from_tag(m.tag()), Some(m));
        }
        let m = MenuId::App(i as usize);
        assert_eq!(MenuId::from_tag(m.tag()), Some(m));
    }
    for a in Action::ALL {
        assert_eq!(Action::from_tag(a.tag()), Some(a));
    }
    for m in [MenuId::InstallApp, MenuId::AllApps] {
        assert_eq!(MenuId::from_tag(m.tag()), Some(m));
    }
}

fn menu_text(e: &[view::MenuEntry], out: &mut String) {
    for x in e {
        out.push_str(&x.title);
        out.push('\n');
        menu_text(&x.children, out);
    }
}

/// No jargon in the app flow.
#[test]
fn app_flow_copy_has_no_jargon() {
    const JARGON: [&str; 4] = ["environment", "prefix", "wine", "sandbox"];
    for (name, a) in fixtures::app_states() {
        let mut t = texts(&a);
        menu_text(&view::menu(&a), &mut t);
        t.push_str(&view::status_line(&a));
        let lower = t.to_lowercase();
        for w in JARGON {
            assert!(!lower.contains(w), "{name}: {w:?} in\n{t}");
        }
    }
    // the URL broker's prompt and notices (U1, docs/designs/url-broker.md)
    for t in vmmate_urlbroker::copy::all_samples() {
        let lower = t.to_lowercase();
        for w in JARGON {
            assert!(!lower.contains(w), "URL broker: {w:?} in\n{t}");
        }
    }
    // the first-ready notification and the data removal question too
    for t in [
        copy::READY_NOTIFICATION.to_string(),
        copy::remove_confirm(1, "/Users/p/.vmmate"),
    ] {
        let lower = t.to_lowercase();
        for w in JARGON {
            assert!(!lower.contains(w), "{w:?} in\n{t}");
        }
    }
    // settings window rows too
    for g in view::settings(&ready(), false) {
        let mut t = g.title.clone();
        for r in g.rows {
            t.push(' ');
            t.push_str(&r.label);
            if let Some(d) = r.detail {
                t.push(' ');
                t.push_str(&d);
            }
        }
        let lower = t.to_lowercase();
        for w in JARGON {
            assert!(!lower.contains(w), "settings: {w:?} in\n{t}");
        }
    }
    // menu items: title case, an ellipsis only where more is asked
    for t in [
        copy::MENU_INSTALL_APP,
        copy::MENU_CONNECT_AGENT,
        copy::MENU_SETTINGS,
        copy::APP_REMOVE,
    ] {
        assert!(t.ends_with('…'), "{t}");
    }
    for t in [
        copy::MENU_ALL_APPS,
        copy::APP_OPEN,
        copy::APP_STOP,
        copy::APP_FORCE_STOP,
        copy::APP_ADD_LAUNCHER,
        copy::APP_SHOW_FILES,
    ] {
        assert!(!t.ends_with('…'), "{t}");
    }
}

#[test]
fn app_rows_name_their_buttons() {
    let (_, a) = fixtures::app_states()
        .into_iter()
        .find(|s| s.0 == "Apps: two, one running")
        .unwrap();
    let screen = view::screen(&a);
    assert_eq!(screen.title, copy::APPS_TITLE);
    assert!(screen.toolbar.is_some());
    let rows = screen
        .els
        .iter()
        .find_map(|e| match e {
            El::AppList(rows) => Some(rows),
            _ => None,
        })
        .expect("El::AppList present");
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0].name, "Inkscape");
    assert!(!rows[0].running);
    assert_eq!(rows[0].primary.title, copy::APP_OPEN);
    let more0: Vec<&str> = rows[0].more.iter().map(|b| b.title.as_str()).collect();
    assert_eq!(
        more0,
        vec![
            copy::APP_STOP,
            copy::APP_ADD_LAUNCHER,
            copy::APP_SHOW_FILES,
            copy::APP_REMOVE
        ]
    );
    assert!(!rows[0].more[0].enabled, "Quit disabled when not running");

    assert_eq!(rows[1].name, "GIMP");
    assert!(rows[1].running);
    assert_eq!(rows[1].state, copy::APP_RUNNING);
    assert_eq!(rows[1].primary.title, copy::APP_STOP);
    let more1: Vec<&str> = rows[1].more.iter().map(|b| b.title.as_str()).collect();
    assert_eq!(
        more1,
        vec![
            copy::APP_OPEN,
            copy::APP_ADD_LAUNCHER,
            copy::APP_SHOW_FILES,
            copy::APP_REMOVE
        ]
    );
    assert!(rows[1].more[0].enabled, "Open stays reachable in pull-down");

    // Empty state: centred app.dashed + default Install button + toolbar
    let (_, empty) = fixtures::app_states()
        .into_iter()
        .find(|s| s.0 == "Apps: none yet")
        .unwrap();
    let es = view::screen(&empty);
    assert_eq!(es.title, copy::APPS_TITLE);
    assert!(es.toolbar.is_some());
    assert!(matches!(
        es.els.first(),
        Some(El::EmptyState {
            symbol: "app.dashed",
            title,
            button,
            ..
        }) if title == copy::APPS_EMPTY_TITLE && button.primary && button.title == copy::INSTALL_BUTTON
    ));

    // Long list: 14 open-source apps
    let (_, long) = fixtures::app_states()
        .into_iter()
        .find(|s| s.0 == "Apps: long list")
        .unwrap();
    let ls = view::screen(&long);
    let long_rows = ls
        .els
        .iter()
        .find_map(|e| match e {
            El::AppList(r) => Some(r),
            _ => None,
        })
        .unwrap();
    assert_eq!(long_rows.len(), 14);
}

/// The whole flow end to end on the scripted backend, as drive mode runs it.
#[test]
fn drive_script_installs_opens_stops_and_removes() {
    let home = std::env::temp_dir().join(format!("vmm-sb-flow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let backend = Arc::new(FakeBackend::new(home.clone(), Scenario::parse("fast")));
    let app = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/v"),
        '.',
        0,
    );
    let mut h = Headless::new(app, backend);
    h.send(Msg::Launched);
    let mut s = Script::parse(
        "wait:appsready;install:/d/npp-setup.exe;wait:installed;closeinstall;\
         install:/d/putty.exe;wait:installed;wait:running:1;closeinstall;\
         app:0:open;wait:running:0;app:0:stop;wait:stopped:0;\
         app:1:remove;wait:apps:1",
    )
    .unwrap();
    assert!(
        h.run(&mut s, Duration::from_secs(20), |a| a.apps.len() == 1),
        "ended in {:?} with {:?}",
        h.app.install,
        h.app.apps
    );
    assert_eq!(h.app.apps[0].name, "npp");
    // the list was saved and loads back
    assert_eq!(crate::apps::load(&home), h.app.apps);
    let keys: Vec<&str> = h.states.iter().map(|s| s.1.as_str()).collect();
    assert!(keys.contains(&"install-done"), "{keys:?}");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn bring_forward_coalesces_and_rate_limits_per_app() {
    use crate::apps::{FORWARD_EVERY, ForwardGate};
    let t0 = std::time::Instant::now();
    let mut g = ForwardGate::default();
    assert!(g.begin("a", t0));
    // a flood while the call runs: coalesced
    for i in 1..50 {
        assert!(!g.begin("a", t0 + Duration::from_millis(i)));
    }
    // another app is not held up
    assert!(g.begin("b", t0));
    g.end("a");
    // ended, but within the second: still one a second
    assert!(!g.begin("a", t0 + FORWARD_EVERY / 2));
    assert!(g.begin("a", t0 + FORWARD_EVERY));
    // in flight again: no second call even after the second has passed
    assert!(!g.begin("a", t0 + FORWARD_EVERY * 3));
    g.end("a");
    assert!(g.begin("a", t0 + FORWARD_EVERY * 3));
    // a waiting Open's look runs alone too, but the click after it is served at once
    assert!(!g.look("a"));
    g.end("a");
    let t = t0 + FORWARD_EVERY * 5;
    assert!(g.look("a"));
    assert!(!g.begin("a", t));
    g.end("a");
    assert!(g.begin("a", t));
}

#[test]
fn a_corrupt_list_is_moved_aside_never_over_another() {
    let home = std::env::temp_dir().join(format!("mvsb-aside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let p = crate::apps::list_path(&home);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    for _ in 0..2 {
        std::fs::write(&p, b"{not json").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(crate::apps::load(&home).is_empty());
    }
    let asides: Vec<_> = std::fs::read_dir(p.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("apps.json.corrupt-")
        })
        .collect();
    assert_eq!(asides.len(), 2, "both corrupt lists kept");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_zprofile_keeps_its_flags_and_xattrs_on_rewrite() {
    use std::os::darwin::fs::MetadataExt as _;
    let home = std::env::temp_dir().join(format!("mvsb-zp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let zp = home.join(".zprofile");
    std::fs::write(&zp, "export A=1\n").unwrap();
    let c = std::ffi::CString::new(zp.to_str().unwrap()).unwrap();
    let name = c"app.vmmate.test";
    // SAFETY: valid strings and a 1-byte value.
    unsafe {
        assert_eq!(
            libc::setxattr(c.as_ptr(), name.as_ptr(), b"x".as_ptr().cast(), 1, 0, 0),
            0
        );
        assert_eq!(libc::chflags(c.as_ptr(), libc::UF_HIDDEN), 0);
    }
    assert!(crate::apps::add_path_line(&home).unwrap());
    let text = std::fs::read_to_string(&zp).unwrap();
    assert!(
        text.contains("export A=1") && text.contains(crate::apps::MARK),
        "{text}"
    );
    assert_ne!(
        std::fs::metadata(&zp).unwrap().st_flags() & libc::UF_HIDDEN,
        0
    );
    let mut buf = [0u8; 4];
    // SAFETY: valid strings and buffer.
    let n = unsafe {
        libc::getxattr(
            c.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        )
    };
    assert_eq!(n, 1, "the extended attribute was kept");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_quit_folder_comes_from_the_install_record() {
    use std::os::unix::fs::PermissionsExt;
    let home = std::env::temp_dir().join(format!("mvsb-rec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let p = crate::apps::record_path(&home, "e1");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(
        &p,
        r#"{"env":"e1","apps":[{"name":"Pidgin","exe":"C:\\Program Files (x86)\\Pidgin\\pidgin.exe"}]}"#,
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut app = AppRecord {
        id: "e1-0".into(),
        name: "Pidgin".into(),
        env: "e1".into(),
        // a list changed behind vmmate's back names a shared folder
        exe: "C:\\Program Files (x86)\\Common Files\\x.exe".into(),
        icon: None,
        launcher: None,
        anticheat: None,
        supported: true,
        store: None,
    };
    assert_eq!(
        crate::apps::record_exe(&home, &app).as_deref(),
        Some("C:\\Program Files (x86)\\Pidgin\\pidgin.exe")
    );
    app.name = "Other".into();
    assert_eq!(
        crate::apps::record_exe(&home, &app),
        None,
        "not the record's app"
    );
    app.name = "Pidgin".into();
    app.id = "e1-1".into();
    assert_eq!(crate::apps::record_exe(&home, &app), None);
    app.env = "../x".into();
    assert_eq!(crate::apps::record_exe(&home, &app), None);
    let _ = std::fs::remove_dir_all(&home);
}

/// "Will it run?": the picked file is checked before anything is installed;
/// a "Problem found" pauses with Install Anyway / Cancel; a late answer for another pick (even
/// of the same file) is dropped.
#[test]
fn install_checks_first_and_pauses_on_doesnt_work_yet() {
    use crate::model::{Effect, InstallStep, WillRun};
    let w = |v| WillRun {
        verdict: v,
        label: v.label().into(),
        tested: true,
        listed: false,
        date: Some("2026-10-28".into()),
        notes: vec!["its installer fails".into()],
        setup: None,
    };
    let path: std::path::PathBuf = "/d/npp.Installer.x64.exe".into();
    let mut a = ready();
    let fx = a.update(Msg::InstallFile(path.clone()));
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::CheckWillRun { pick: 1, .. }))
    );
    assert!(!fx.iter().any(|e| matches!(e, Effect::StartInstall(_))));
    assert_eq!(a.install.as_ref().unwrap().step, InstallStep::Checking);
    // an answer for another pick or another file changes nothing
    for (pick, p) in [(0, path.clone()), (1, "/d/other.exe".into())] {
        let fx = a.update(Msg::InstallVerdict {
            pick,
            path: p,
            will_run: Some(w(vmmate_compatdb::Verdict::Works)),
        });
        assert!(fx.is_empty());
    }
    // problem found: paused, nothing started
    let fx = a.update(Msg::InstallVerdict {
        pick: 1,
        path: path.clone(),
        will_run: Some(w(vmmate_compatdb::Verdict::DoesntWorkYet)),
    });
    assert!(!fx.iter().any(|e| matches!(e, Effect::StartInstall(_))));
    assert_eq!(a.install.as_ref().unwrap().step, InstallStep::Paused);
    assert_eq!(crate::view::icon(&a), crate::view::Icon::Attention);
    let t = texts(&a);
    assert!(
        t.contains("npp.Installer.x64.exe has a known problem"),
        "{t}"
    );
    assert!(
        t.contains("Its installer fails. Nothing has been installed yet. You can still try."),
        "{t}"
    );
    assert!(t.contains("Install Anyway"), "{t}");
    let ps = view::screen(&a);
    assert!(matches!(
        ps.els.first(),
        Some(El::Status {
            symbol: "exclamationmark.triangle.fill",
            tone: view::Tone::Warning,
            ..
        })
    ));
    // Install Anyway starts it
    let fx = a.update(Msg::Act(crate::model::Action::InstallAnyway));
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::StartInstall(p) if *p == path))
    );
    assert_eq!(a.install.as_ref().unwrap().step, InstallStep::Preparing);
    assert!(texts(&a).contains("Known problem: its installer fails."));

    // a working verdict starts the install at once
    let mut a = ready();
    a.update(Msg::InstallFile(path.clone()));
    let fx = a.update(Msg::InstallVerdict {
        pick: 1,
        path: path.clone(),
        will_run: Some(w(vmmate_compatdb::Verdict::WorksWithNotes)),
    });
    assert!(fx.iter().any(|e| matches!(e, Effect::StartInstall(_))));
    // a file that could not be checked installs too
    let mut a = ready();
    a.update(Msg::InstallFile(path.clone()));
    let fx = a.update(Msg::InstallVerdict {
        pick: 1,
        path: path.clone(),
        will_run: None,
    });
    assert!(fx.iter().any(|e| matches!(e, Effect::StartInstall(_))));

    // cancelled while paused, then the same file picked again: the first pick's late answer is
    // not the second's
    let mut a = ready();
    a.update(Msg::InstallFile(path.clone()));
    // cancelled while checking: the check itself is stopped (it does not hash on for nothing)
    assert_eq!(
        a.update(Msg::Act(crate::model::Action::CancelInstall)),
        vec![Effect::CancelWillRun]
    );
    assert!(a.install.is_none());
    a.update(Msg::InstallFile(path.clone()));
    let fx = a.update(Msg::InstallVerdict {
        pick: 1,
        path: path.clone(),
        will_run: Some(w(vmmate_compatdb::Verdict::Works)),
    });
    assert!(fx.is_empty());
    assert_eq!(a.install.as_ref().unwrap().step, InstallStep::Checking);
    assert_eq!(a.install.as_ref().unwrap().pick, 2);
}

#[test]
fn install_note_and_paused_text_stay_plain_and_omit_verdict_meta() {
    use crate::model::{Install, InstallStep, WillRun};
    use vmmate_compatdb::{ANTI_CHEAT_LABEL, Verdict};

    fn make(verdict: Verdict, label: &str, notes: &[&str]) -> WillRun {
        WillRun {
            verdict,
            label: label.into(),
            tested: true,
            listed: false,
            date: Some("2026-10-28".into()),
            notes: notes.iter().map(|s| (*s).to_string()).collect(),
            setup: None,
        }
    }

    let works = make(Verdict::Works, Verdict::Works.label(), &["runs cleanly"]);
    let works_notes = make(
        Verdict::WorksWithNotes,
        Verdict::WorksWithNotes.label(),
        &["it does not quit cleanly when closed"],
    );
    assert_eq!(copy::install_note(&works), "");
    assert_eq!(copy::install_note(&works_notes), "");

    let mut a = ready();
    a.install = Some(Install {
        name: "app.exe".into(),
        path: "/d/app.exe".into(),
        pick: 1,
        step: InstallStep::Preparing,
        cancelling: false,
        will_run: Some(works_notes.clone()),
        store: None,
        signed_in: false,
        folder: None,
    });
    assert!(
        view::screen(&a)
            .els
            .iter()
            .all(|e| !matches!(e, El::Muted(_))),
        "empty install_note adds no Muted row"
    );

    let tested_bad = make(
        Verdict::DoesntWorkYet,
        Verdict::DoesntWorkYet.label(),
        &["VMMate has not tested this yet", "a", "b", "c", "d"],
    );
    assert_eq!(copy::install_note(&tested_bad), "Known problem: a; b; c.");
    assert_eq!(
        copy::paused_text(&tested_bad),
        "A; b; c. Nothing has been installed yet. You can still try."
    );

    let listed_ac = WillRun {
        tested: false,
        listed: true,
        date: None,
        ..make(Verdict::DoesntWorkYet, ANTI_CHEAT_LABEL, &["uses BattlEye"])
    };
    assert_eq!(
        copy::install_note(&listed_ac),
        "Blocked by anti-cheat: uses BattlEye."
    );
    assert_eq!(
        copy::paused_text(&listed_ac),
        "Uses BattlEye. Source: AreWeAntiCheatYet’s anti-cheat list. Nothing has been installed."
    );

    let predicted = WillRun {
        tested: false,
        date: None,
        ..make(
            Verdict::DoesntWorkYet,
            Verdict::DoesntWorkYet.label(),
            &["VMMate has not tested this yet"],
        )
    };
    assert_eq!(copy::install_note(&predicted), "");
    assert_eq!(
        copy::paused_text(&predicted),
        "Nothing has been installed yet. You can still try."
    );

    let with_setup = WillRun {
        date: Some("2026-11-03".into()),
        setup: Some(vec![]),
        ..make(
            Verdict::DoesntWorkYet,
            Verdict::DoesntWorkYet.label(),
            &["its installer fails"],
        )
    };
    assert_eq!(
        copy::install_note(&with_setup),
        "Known problem: its installer fails. Set up automatically for this title."
    );

    for w in [
        &works,
        &works_notes,
        &tested_bad,
        &listed_ac,
        &predicted,
        &with_setup,
    ] {
        for text in [copy::install_note(w), copy::paused_text(w)] {
            let lower = text.to_lowercase();
            assert!(!lower.contains("tested"), "{text}");
            assert!(!lower.contains("will it run"), "{text}");
            assert!(!text.contains("2026"), "{text}");
        }
    }
}

/// "Collect Diagnostics…" as drive mode runs it: preview, Save, the zip revealed; the backend
/// saves once. With `diag-fail`, the failure is shown and nothing is saved.
#[test]
fn drive_script_collects_diagnostics() {
    for (flags, ok) in [("fast", true), ("fast,diag-fail", false)] {
        let home =
            std::env::temp_dir().join(format!("vmm-sb-diagflow-{}-{ok}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let backend = Arc::new(FakeBackend::new(home.clone(), Scenario::parse(flags)));
        let app = App::new(
            Prefs {
                launched: true,
                setup_done: true,
                auto_update: false,
                ..Prefs::default()
            },
            Path::new("/v"),
            '.',
            0,
        );
        let mut h = Headless::new(app, backend.clone());
        h.send(Msg::Launched);
        let mut s = Script::parse("wait:appsready;menu:collectdiag").unwrap();
        let done = h.run(&mut s, Duration::from_secs(20), |a| {
            a.diag_collect.is_none() && (a.last_diag_zip.is_some() || !ok)
        });
        assert!(done, "{flags}: {:?}", h.app.diag_collect);
        if ok {
            let zip = h.app.last_diag_zip.clone().unwrap();
            assert!(zip.starts_with(home.join("diagnostics")));
            assert!(
                h.outside
                    .contains(&crate::drive::Outside::ShowInFinder(zip))
            );
            assert_eq!(backend.diag_saves(), 1);
        } else {
            assert_eq!(h.app.last_diag_zip, None);
            assert_eq!(backend.diag_saves(), 0);
            assert!(
                h.outside
                    .iter()
                    .any(|o| matches!(o, crate::drive::Outside::Other(t) if t.contains("collect its diagnostics")))
            );
        }
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// Apps with kernel anti-cheat (the install result's `anticheat` / `supported`): kept, labelled
/// in the list and on the install-finished screen, and Open stays available.
#[test]
fn anticheat_apps_are_labelled_and_still_open() {
    let v = serde_json::json!({"result": {"env": "e1", "kind": "installer", "apps": [
        {"name": "Fortnite", "exe": "C:\\f.exe", "anticheat": "Easy Anti-Cheat", "supported": false},
        {"name": "Notes", "exe": "C:\\n.exe"}
    ]}});
    let i = crate::cli::parse_install(&v).unwrap();
    assert_eq!(i.apps[0].anticheat.as_deref(), Some("Easy Anti-Cheat"));
    assert!(!i.apps[0].supported);
    assert_eq!(
        (i.apps[1].anticheat.as_deref(), i.apps[1].supported),
        (None, true)
    );
    // the app list (apps.json) keeps them; an older list without them reads as supported
    let back: AppRecord =
        serde_json::from_str(&serde_json::to_string(&i.apps[0]).unwrap()).unwrap();
    assert_eq!(back, i.apps[0]);
    let old: AppRecord =
        serde_json::from_str(r#"{"id":"e-0","name":"x","env":"e","exe":"C:\\x.exe"}"#).unwrap();
    assert!(old.supported && old.anticheat.is_none() && old.not_supported_label().is_none());

    // the fake backend's install, end to end
    let home = std::env::temp_dir().join(format!("vmm-sb-anticheat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let backend = Arc::new(FakeBackend::new(home.clone(), Scenario::parse("fast")));
    let app = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/v"),
        '.',
        0,
    );
    let mut h = Headless::new(app, backend);
    h.send(Msg::Launched);
    let mut s =
        Script::parse("wait:appsready;install:/d/game-anticheat-setup.exe;wait:installed").unwrap();
    assert!(h.run(&mut s, Duration::from_secs(20), |a| a.apps.len() == 1));
    let label = copy::not_supported_anticheat("Easy Anti-Cheat");
    assert_eq!(label, "Blocked by Easy Anti-Cheat anti-cheat");
    // the install-finished screen says it; Open is offered
    let t = view::screen(&h.app).texts();
    assert!(t.contains(&label), "{t}");
    assert!(view::screen(&h.app).els.iter().any(
        |e| matches!(e, El::Buttons(b) if b.iter().any(|b| b.action == Action::OpenInstalled))
    ));
    // the list row and the menu say it while idle; Open stays enabled
    assert_eq!(view::app_state(&h.app, 0), label);
    let ops = view::app_ops(&h.app, 0);
    assert!(ops.iter().any(|(op, _, on)| *op == AppOp::Open && *on));
    let _ = std::fs::remove_dir_all(&home);
}

/// no-bottles M7 (§3.9): an Open that installs a runtime first says which, while it runs; the
/// note ends with the Open, and a late note after it is dropped.
#[test]
fn open_says_which_runtime_it_installs_first() {
    let mut a = ready();
    a.apps = vec![rec("e1-0", "PuTTY")];
    a.busy.insert("e1-0".into(), AppBusy::Opening);
    assert_eq!(view::app_state(&a, 0), copy::APP_OPENING);
    let vc = vc_runtime();
    a.update(Msg::AppRuntime {
        id: "e1-0".into(),
        runtime: vc.clone(),
    });
    assert_eq!(
        view::app_state(&a, 0),
        "Installing Microsoft Visual C++ runtime (25 MB, once)…"
    );
    a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Ok(AppOpDone::Opened(vec![])),
    });
    assert!(a.runtime_note.is_empty());
    a.update(Msg::AppRuntime {
        id: "e1-0".into(),
        runtime: vc,
    });
    assert!(a.runtime_note.is_empty(), "no Open runs: dropped");
}

#[test]
fn runtime_copy_names_runtimes_as_a_person_reads_them() {
    assert_eq!(
        copy::app_installing_runtime("webview2", "", Some(214_090_448)),
        "Installing Microsoft Edge WebView2 Runtime (214 MB, once)…"
    );
    assert_eq!(
        copy::app_installing_runtime("dotnet48", "Microsoft .NET Framework 4.8", None),
        "Installing Microsoft .NET Framework 4.8 (once)…"
    );
    assert_eq!(
        copy::app_installing_runtime("x", " ", None),
        "Installing Windows runtime (once)…"
    );
    assert_eq!(
        copy::setup_line(&[]),
        "Set up automatically for this title."
    );
    // the x64 and x86 bundles are one runtime to the person, said once per size
    assert_eq!(
        copy::setup_line(&[
            "vcredist-x64".into(),
            "vcredist-x64".into(),
            "webview2".into()
        ]),
        "Set up automatically for this title. Needs Microsoft Visual C++ runtime (25 MB, once) \
         and Microsoft Edge WebView2 Runtime (214 MB, once)."
    );
    let w = WillRun {
        verdict: vmmate_compatdb::Verdict::Works,
        label: "Works".into(),
        tested: true,
        listed: false,
        date: Some("2026-11-03".into()),
        notes: vec![],
        setup: Some(vec![]),
    };
    assert_eq!(
        copy::install_note(&w),
        "Set up automatically for this title."
    );
    for t in [
        copy::install_note(&w),
        copy::app_installing_runtime("vcredist-x86", "", None),
    ] {
        for word in ["Wine", "bottle", "prefix", "Environment"] {
            assert!(!t.contains(word), "{t}");
        }
    }
}

/// The fake backend's `runtime` scenario (drive mode: `fast,runtime`) pends the VC++ runtime.
#[test]
fn fake_runtime_scenario_pends_vcredist() {
    let home = std::env::temp_dir().join(format!("vmm-sb-rt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let backend = Arc::new(FakeBackend::new(
        home.clone(),
        Scenario::parse("fast,runtime"),
    ));
    let p = backend.runtimes_pending(&rec("e1-0", "PuTTY"));
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].id, "vcredist-x64");
    let _ = std::fs::remove_dir_all(&home);
}

fn vc_runtime() -> PendingRuntime {
    PendingRuntime {
        id: "vcredist-x64".into(),
        app: "Microsoft Visual C++ 2015-2022 Redistributable (x64)".into(),
        bytes: Some(25_635_768),
        unavailable: false,
        not_now: false,
    }
}

fn opening_with_runtime() -> App {
    let mut a = ready();
    a.apps = vec![rec("e1-0", "PuTTY")];
    a.busy.insert("e1-0".into(), AppBusy::Opening);
    a.update(Msg::AppRuntime {
        id: "e1-0".into(),
        runtime: vc_runtime(),
    });
    a
}

/// §3.9: Cancel exists only while a runtime installs, is sent once, and the row says so.
#[test]
fn cancel_is_offered_only_while_a_runtime_installs() {
    let mut a = ready();
    a.apps = vec![rec("e1-0", "PuTTY")];
    a.busy.insert("e1-0".into(), AppBusy::Opening);
    assert!(
        !view::app_ops(&a, 0)
            .iter()
            .any(|o| o.0 == AppOp::CancelSetup),
        "plain Open: no Cancel"
    );
    let fx = a.update(Msg::Act(Action::App(0, AppOp::CancelSetup)));
    assert!(fx.is_empty(), "nothing to cancel");

    let mut a = opening_with_runtime();
    let cancel = |a: &App| {
        view::app_ops(a, 0)
            .into_iter()
            .find(|o| o.0 == AppOp::CancelSetup)
    };
    assert!(cancel(&a).is_some_and(|c| c.1 == "Cancel" && c.2));
    let fx = a.update(Msg::Act(Action::App(0, AppOp::CancelSetup)));
    assert!(matches!(fx.as_slice(), [Effect::CancelOpen(x)] if x.id == "e1-0"));
    assert_eq!(view::app_state(&a, 0), copy::APP_CANCELLING_SETUP);
    assert!(cancel(&a).is_some_and(|c| !c.2), "no second Cancel");
    assert!(
        a.update(Msg::Act(Action::App(0, AppOp::CancelSetup)))
            .is_empty()
    );
}

/// A Cancel that came before the install began (the Open queued behind the environment's gate)
/// is asked again while the Open runs, and stops when it ends, however it ends.
#[test]
fn a_cancel_before_the_install_began_is_asked_again_until_open_ends() {
    let mut a = opening_with_runtime();
    a.update(Msg::Act(Action::App(0, AppOp::CancelSetup)));
    let missed = || Msg::CancelOpenMissed("e1-0".into());
    for _ in 0..3 {
        let fx = a.update(missed());
        assert!(matches!(fx.as_slice(), [Effect::CancelOpen(x)] if x.id == "e1-0"));
        assert_eq!(view::app_state(&a, 0), copy::APP_CANCELLING_SETUP);
    }
    // the plan never came: the app opened; a late answer starts nothing
    a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Ok(crate::model::AppOpDone::Opened(vec![])),
    });
    assert!(a.runtime_cancelling.is_empty());
    assert!(a.update(missed()).is_empty());
    // nor for an Open the person did not cancel, or an app that is gone
    let mut a = opening_with_runtime();
    assert!(a.update(missed()).is_empty());
    a.update(Msg::Act(Action::App(0, AppOp::CancelSetup)));
    a.apps.clear();
    assert!(a.update(missed()).is_empty());
}

/// A cancelled Open is no failure: no alert, the row is idle and can Open again.
#[test]
fn a_cancelled_open_shows_no_failure() {
    let mut a = opening_with_runtime();
    a.update(Msg::Act(Action::App(0, AppOp::CancelSetup)));
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err(crate::backend::OPEN_CANCELLED.into()),
    });
    assert!(
        !fx.iter()
            .any(|e| matches!(e, Effect::AlertDetails { .. } | Effect::Alert(_))),
        "{fx:?}"
    );
    assert!(fx.contains(&Effect::Announce(
        "PuTTY wasn’t opened. The install was cancelled.".into()
    )));
    assert_eq!(view::app_state(&a, 0), "");
    assert!(a.runtime_note.is_empty() && a.runtime_cancelling.is_empty());
    assert!(
        view::app_ops(&a, 0)
            .iter()
            .any(|o| o.0 == AppOp::Open && o.2)
    );
}

/// R3: an Open that updates Windows files shows its own row copy, state key, and cancel notice.
#[test]
fn windows_update_row_copy_state_key_and_cancel_text() {
    assert_eq!(
        copy::app_installing_runtime(crate::backend::WINDOWS_UPDATE_ID, "Windows files", None),
        copy::APP_UPDATING_WINDOWS
    );
    assert_eq!(
        copy::APP_UPDATING_WINDOWS,
        "Updating Windows files, about 30 seconds…"
    );
    let mut a = ready();
    a.apps = vec![rec("e1-0", "PuTTY")];
    a.busy.insert("e1-0".into(), AppBusy::Opening);
    a.update(Msg::AppRuntime {
        id: "e1-0".into(),
        runtime: PendingRuntime {
            id: crate::backend::WINDOWS_UPDATE_ID.into(),
            app: "Windows files".into(),
            bytes: None,
            unavailable: false,
            not_now: false,
        },
    });
    assert_eq!(view::app_state(&a, 0), copy::APP_UPDATING_WINDOWS);
    assert!(
        view::app_ops(&a, 0)
            .iter()
            .any(|o| o.0 == AppOp::CancelSetup && o.2)
    );
    assert!(
        crate::drive::state_key(&a).ends_with("-windows-update"),
        "{}",
        crate::drive::state_key(&a)
    );
    a.update(Msg::Act(Action::App(0, AppOp::CancelSetup)));
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err(crate::backend::OPEN_UPDATE_STOPPED.into()),
    });
    assert!(fx.contains(&Effect::Announce(
        "PuTTY wasn't opened. The update of its Windows files was stopped; it starts again when you open it.".into()
    )));
    assert!(
        fixtures::app_states()
            .iter()
            .any(|(name, _)| *name == "Apps: opening, updating Windows files")
    );
}

/// A failed Windows update is told in the controller's words, never as "install it again".
#[test]
fn a_failed_windows_update_never_advises_a_reinstall() {
    let mut a = ready();
    a.apps = vec![rec("e1-0", "PuTTY")];
    a.busy.insert("e1-0".into(), AppBusy::Opening);
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err("app unresponsive: VMMate couldn't finish updating this app's Windows files (try 1 of 3). Nothing is lost. Open it again to try once more. Cause: app exited early with code 1".into()),
    });
    assert!(
        fx.iter().any(|f| matches!(f, Effect::AlertDetails { text, .. }
            if text == "VMMate couldn't finish updating this app's Windows files (try 1 of 3). Nothing is lost. Open it again to try once more.")),
        "{fx:?}"
    );
    assert!(copy::windows_update_failed("app exited early").is_none());
}

/// A failed rollback after Cancel is not "cancelled": the person is told, in plain words.
#[test]
fn a_failure_after_cancel_is_still_reported_in_plain_words() {
    let mut a = opening_with_runtime();
    a.update(Msg::Act(Action::App(0, AppOp::CancelSetup)));
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err("putting the environment back to snapshot s1 failed".into()),
    });
    assert!(fx.iter().any(|e| matches!(e,
        Effect::AlertDetails { details, .. } if details == "putting the app back to snapshot s1 failed")));
}

/// A runtime this build can't install: no "Installing" row and no Cancel; a failed Open names
/// it instead of "try again", a working Open says nothing.
#[test]
fn a_runtime_vmmate_cannot_install_is_named_only_if_open_fails() {
    let net = PendingRuntime {
        id: "dotnet48".into(),
        app: String::new(),
        bytes: None,
        unavailable: true,
        not_now: false,
    };
    let open = |a: &mut App| {
        a.apps = vec![rec("e1-0", "Paint.NET")];
        a.busy.insert("e1-0".into(), AppBusy::Opening);
        a.update(Msg::AppRuntime {
            id: "e1-0".into(),
            runtime: net.clone(),
        });
    };
    let mut a = ready();
    open(&mut a);
    assert_eq!(view::app_state(&a, 0), copy::APP_OPENING);
    assert!(
        !view::app_ops(&a, 0)
            .iter()
            .any(|o| o.0 == AppOp::CancelSetup)
    );
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err("exited".into()),
    });
    assert!(fx.iter().any(|e| matches!(e,
        Effect::AlertDetails { text, .. } if text == "Paint.NET needs .NET Framework\nVMMate can’t install it.")));
    assert!(a.runtime_missing.is_empty());

    let mut a = ready();
    open(&mut a);
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Ok(AppOpDone::Opened(vec![])),
    });
    assert!(!fx.iter().any(|e| matches!(e, Effect::AlertDetails { .. })));
}

#[test]
fn runtime_notes_keep_one_to_install_and_one_missing() {
    let r = |id: &str, unavailable| PendingRuntime {
        id: id.into(),
        app: String::new(),
        bytes: None,
        unavailable,
        not_now: false,
    };
    let kept = crate::model::runtime_notes(vec![
        r("dotnet48", true),
        r("vcredist-x64", false),
        r("vcredist-x86", false),
        r("xna40", true),
    ]);
    let ids: Vec<&str> = kept.iter().map(|k| k.id.as_str()).collect();
    assert_eq!(ids, ["vcredist-x64", "dotnet48"]);
}

/// Controller wording under "Technical details": vmmate's words, paths left whole.
#[test]
fn technical_details_use_plain_words() {
    let p = copy::plain_details;
    assert_eq!(p("environment e1 is not running"), "app e1 is not running");
    assert_eq!(p("The Environment was removed."), "The app was removed.");
    assert_eq!(
        p("no bottles or prefixes; Wine stopped"),
        "no apps or app folders; Windows engine stopped"
    );
    assert_eq!(p("wineserver: gone"), "Windows engine: gone");
    // inside a name or a path it stays, or the path would be wrong
    let path = "/data/envs/e1/prefix/drive_c/wine.log and Wine.app, wine-arm64x";
    assert_eq!(p(path), path);
    assert_eq!(p("prefixed winery"), "prefixed winery");
    assert_eq!(p("Größe: environment – ok"), "Größe: app – ok");
    assert_eq!(p(""), "");
}

/// §3.9 as a guard: no string a person can read names a bottle, a prefix, an environment or
/// Wine. Scans the sources, so a new string on any screen is covered without a fixture.
#[test]
fn no_string_literal_in_the_ui_names_the_internals() {
    let sources = [
        ("copy.rs", include_str!("copy.rs")),
        ("view.rs", include_str!("view.rs")),
        ("model.rs", include_str!("model.rs")),
        ("app/render.rs", include_str!("app/render.rs")),
        ("app/settings.rs", include_str!("app/settings.rs")),
        ("app/sys.rs", include_str!("app/sys.rs")),
        ("app/mod.rs", include_str!("app/mod.rs")),
    ];
    // the licence notice must name the LGPL work it covers; plain_details' own table
    let allowed = [
        "VMMate's Windows engine is Wine (LGPL",
        "(\"environments\", \"apps\")",
        "(\"environment\", \"app\")",
        "(\"prefixes\", \"app folders\")",
        "(\"prefix\", \"app folder\")",
        "(\"bottles\", \"apps\")",
        "(\"bottle\", \"app\")",
        "(\"wineserver\", \"Windows engine\")",
        "(\"wine\", \"Windows engine\")",
    ];
    for (name, text) in sources {
        // the UI code ends where its unit tests start
        let code = text.split("#[cfg(test)]").next().unwrap_or(text);
        for line in code.lines() {
            let t = line.trim_start();
            if t.starts_with("//") || allowed.iter().any(|a| t.contains(a)) {
                continue;
            }
            for lit in t.split('"').skip(1).step_by(2) {
                let lower = lit.to_lowercase();
                for w in ["bottle", "prefix", "environment", "wine"] {
                    assert!(!lower.contains(w), "{name}: {w:?} in {line:?}");
                }
            }
        }
    }
}

/// The fake backend's Open ends cancelled after `cancel_open`, once.
#[test]
fn fake_open_ends_cancelled_after_cancel_open() {
    let home = std::env::temp_dir().join(format!("vmm-sb-co-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let b = FakeBackend::new(home.clone(), Scenario::parse("fast"));
    let app = rec("e1-0", "PuTTY");
    assert!(b.cancel_open(&app));
    assert_eq!(
        b.open_app(&app),
        Err(crate::backend::OPEN_CANCELLED.to_string())
    );
    assert_eq!(b.open_app(&app), Ok(vec![]));
    let _ = std::fs::remove_dir_all(&home);
}

/// A launch whose runtime plan accepted a licence for the person posts its notice.
#[test]
fn a_crash_notice_shows_once_per_launch_and_is_read_one_at_a_time() {
    let mut a = App::new(Prefs::default(), Path::new("/v"), '.', 0);
    let tg = rec("e1-0", "Telegram");
    a.apps = vec![tg.clone()];
    let crash = |fx: Vec<Effect>| -> Vec<Effect> {
        fx.into_iter()
            .filter(|e| {
                matches!(
                    e,
                    Effect::FetchCrashNotice(_) | Effect::NotifyCrash { .. } | Effect::Notify(_)
                )
            })
            .collect()
    };
    let fetch = Effect::FetchCrashNotice(tg.env.clone());
    // a wake-up for an environment that is not in the list: nothing is read
    assert!(crash(a.update(Msg::CrashNoticePosted("other".into()))).is_empty());
    assert_eq!(
        crash(a.update(Msg::CrashNoticePosted(tg.env.clone()))),
        vec![fetch.clone()]
    );
    // a second wake-up while the read runs: no second read now, one more when it is back
    assert!(crash(a.update(Msg::CrashNoticePosted(tg.env.clone()))).is_empty());
    let n = CrashNotice {
        run: "r1".into(),
        program: "Telegram.exe".into(),
        details: "/h/runs/r1/record/engine.log".into(),
        at_ms: 5,
    };
    let text = copy::crash_notice("Telegram", "/h/runs/r1/record/engine.log");
    assert!(text.contains("Telegram") && text.contains("/h/runs/r1/record/engine.log"));
    let fx = crash(a.update(Msg::CrashNotice {
        env: tg.env.clone(),
        notice: Some(n.clone()),
    }));
    assert_eq!(
        fx,
        vec![
            fetch.clone(),
            Effect::NotifyCrash {
                run: "r1".into(),
                text
            }
        ]
    );
    // the same launch's notice again (the second read): nothing shows
    let fx = crash(a.update(Msg::CrashNotice {
        env: tg.env.clone(),
        notice: Some(n.clone()),
    }));
    assert!(fx.is_empty(), "{fx:?}");
    assert!(a.crash_fetching.is_empty());
    // the controller holds no notice: nothing shows
    a.update(Msg::CrashNoticePosted(tg.env.clone()));
    let fx = crash(a.update(Msg::CrashNotice {
        env: tg.env.clone(),
        notice: None,
    }));
    assert!(fx.is_empty(), "{fx:?}");
    // the next launch has its own; an environment the list does not name shows the program
    a.update(Msg::CrashNoticePosted(tg.env.clone()));
    let fx = crash(a.update(Msg::CrashNotice {
        env: tg.env.clone(),
        notice: Some(CrashNotice {
            run: "r2".into(),
            ..n.clone()
        }),
    }));
    assert!(
        matches!(fx.as_slice(), [Effect::NotifyCrash { run, .. }] if run == "r2"),
        "{fx:?}"
    );
    let fx = crash(a.update(Msg::CrashNotice {
        env: "gone".into(),
        notice: Some(CrashNotice {
            run: "r3".into(),
            ..n.clone()
        }),
    }));
    assert!(
        matches!(fx.as_slice(), [Effect::NotifyCrash { text, .. }] if text.starts_with("Telegram.exe closed")),
        "{fx:?}"
    );
    // after a restart of this app: the controller's last notice (decided before) stays unshown
    let mut b = App::new(Prefs::default(), Path::new("/v"), '.', 0);
    b.apps = vec![tg.clone()];
    b.crash_since_ms = 100;
    b.update(Msg::CrashNoticePosted(tg.env.clone()));
    let fx = crash(b.update(Msg::CrashNotice {
        env: tg.env.clone(),
        notice: Some(CrashNotice {
            run: "r4".into(),
            ..n.clone()
        }),
    }));
    assert!(fx.is_empty(), "{fx:?}");
    // one decided after it starts shows, once
    for shown in [true, false] {
        b.update(Msg::CrashNoticePosted(tg.env.clone()));
        let fx = crash(b.update(Msg::CrashNotice {
            env: tg.env.clone(),
            notice: Some(CrashNotice {
                run: "r5".into(),
                at_ms: 150,
                ..n.clone()
            }),
        }));
        assert_eq!(!fx.is_empty(), shown, "{fx:?}");
    }
}

#[test]
fn an_open_with_a_runtime_notice_notifies_it() {
    let (mut a, putty) = {
        let mut a = App::new(Prefs::default(), Path::new("/v"), '.', 0);
        let putty = rec("e1-0", "PuTTY");
        a.apps = vec![putty.clone()];
        (a, putty)
    };
    a.busy.insert(putty.id.clone(), AppBusy::Opening);
    let n = "VMMate installed DirectX 9 runtime (Microsoft license)".to_string();
    let fx = a.update(Msg::AppDone {
        id: putty.id.clone(),
        op: AppOp::Open,
        result: Ok(AppOpDone::Opened(vec![n.clone()])),
    });
    assert!(fx.contains(&Effect::Notify(n)), "{fx:?}");
    assert!(a.app_running(&putty));
}

/// "Add Steam" (block LS1): the menu row exists only with the store switch and while the list has
/// no Steam; it starts the store flow, its steps show, and the end screen leaves the sign-in to the
/// person in Steam's own window.
#[test]
fn add_steam_is_offered_only_with_its_switch_and_without_a_steam() {
    let has = |a: &App| {
        view::menu(a)
            .iter()
            .find(|e| e.id == MenuId::AddSteam)
            .map(|e| e.enabled)
    };
    let mut a = ready();
    assert_eq!(has(&a), None, "default off");
    assert!(
        a.update(Msg::Act(Action::AddSteam)).is_empty(),
        "off: nothing starts"
    );
    a.store_steam = true;
    assert_eq!(has(&a), Some(true));
    a.apps.push(AppRecord {
        exe: "C:\\Program Files (x86)\\Steam\\steam.exe".into(),
        ..rec("e9", "My Steam")
    });
    assert!(a.has_steam());
    assert_eq!(has(&a), None, "a Steam is in the list already");
    assert!(a.update(Msg::Act(Action::AddSteam)).is_empty());
    assert_eq!(
        MenuId::from_tag(MenuId::AddSteam.tag()),
        Some(MenuId::AddSteam)
    );
    assert_eq!(
        Action::from_tag(Action::AddSteam.tag()),
        Some(Action::AddSteam)
    );
    assert_eq!(MenuId::AddSteam.msg(), Some(Msg::Act(Action::AddSteam)));
}

#[test]
fn add_steam_runs_the_store_flow_and_leaves_sign_in_to_the_person() {
    let mut a = ready();
    a.store_steam = true;
    let fx = a.update(Msg::Act(Action::AddSteam));
    assert!(fx.contains(&Effect::StartStore("steam".into())), "{fx:?}");
    assert!(a.installing());
    assert_eq!(
        view::menu(&a)
            .iter()
            .find(|e| e.id == MenuId::AddSteam)
            .map(|e| e.enabled),
        Some(false),
        "busy while it runs"
    );
    // a second click only shows the window
    assert!(
        !a.update(Msg::Act(Action::AddSteam))
            .iter()
            .any(|e| matches!(e, Effect::StartStore(_)))
    );
    for (ev, step, label) in [
        (
            InstallEvent::Downloading,
            InstallStep::Downloading,
            copy::STORE_DOWNLOADING,
        ),
        (
            InstallEvent::SettingUp,
            InstallStep::SettingUp,
            copy::STORE_SETTING_UP,
        ),
        (
            InstallEvent::FirstStart,
            InstallStep::FirstStart,
            copy::STORE_FIRST_START,
        ),
    ] {
        a.update(Msg::Install(ev));
        assert_eq!(a.install.as_ref().unwrap().step, step);
        assert!(texts(&a).contains(label), "{label}");
    }
    let steam = AppRecord {
        exe: "C:\\Program Files (x86)\\Steam\\steam.exe".into(),
        ..rec("es", "Steam")
    };
    let fx = a.update(Msg::InstallDone(Ok(Installed {
        apps: vec![steam.clone()],
        program: false,
        signed_in: false,
    })));
    assert!(fx.contains(&Effect::SaveApps));
    assert!(
        !fx.iter().any(|e| matches!(e, Effect::OpenApp(_))),
        "Steam is open already: {fx:?}"
    );
    assert!(a.apps.contains(&steam));
    let t = texts(&a);
    assert!(
        t.contains(copy::STORE_READY) && t.contains(copy::STORE_SIGN_IN_HINT),
        "{t}"
    );
    assert!(!view::menu(&a).iter().any(|e| e.id == MenuId::AddSteam));
}

#[test]
fn a_failed_add_steam_offers_to_try_again() {
    let mut a = ready();
    a.store_steam = true;
    a.update(Msg::Act(Action::AddSteam));
    a.update(Msg::InstallDone(Err(InstallError::Other(
        "first_run_failed: Steam closed during its first start".into(),
    ))));
    let s = view::screen(&a);
    let buttons: Vec<(Action, String)> = s
        .els
        .iter()
        .filter_map(|e| match e {
            El::Buttons(b) => Some(
                b.iter()
                    .map(|b| (b.action, b.title.clone()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        buttons.contains(&(Action::AddSteam, copy::STORE_TRY_AGAIN.to_string())),
        "{buttons:?}"
    );
    assert!(!buttons.iter().any(|b| b.0 == Action::InstallApp));
    // cancelled: nothing kept, nothing shown
    a.update(Msg::Act(Action::CloseInstall));
    a.update(Msg::Act(Action::AddSteam));
    assert_eq!(
        a.update(Msg::Act(Action::CancelInstall)),
        vec![Effect::CancelInstall]
    );
    a.update(Msg::InstallDone(Err(InstallError::Cancelled)));
    assert!(a.install.is_none());
}

#[test]
fn store_add_lines_read_as_install_steps() {
    use crate::cli::{install_step, parse_install};
    use serde_json::json;
    for (step, ev) in [
        ("environment", InstallEvent::Preparing),
        ("fetching", InstallEvent::Downloading),
        ("fetched", InstallEvent::Downloading),
        ("installing", InstallEvent::SettingUp),
        ("settings", InstallEvent::SettingUp),
        ("first_run", InstallEvent::FirstStart),
        ("updating", InstallEvent::FirstStart),
        ("sign_in", InstallEvent::FirstStart),
    ] {
        assert_eq!(
            install_step(&json!({"step": step}), true),
            Some(ev),
            "{step}"
        );
    }
    // an `apps install` never shows Steam's labels for its own generic steps
    for step in [
        "fetching",
        "fetched",
        "installing",
        "settings",
        "first_run",
        "updating",
    ] {
        assert_eq!(install_step(&json!({"step": step}), false), None, "{step}");
    }
    let r = parse_install(&json!({"result": {"env": "e5", "kind": "store", "store": "steam",
        "apps": [{"name": "Steam", "exe": "C:\\Program Files (x86)\\Steam\\steam.exe", "icon": null}]}}))
    .unwrap();
    assert!(!r.program, "the store client is open already");
    assert!(!r.signed_in);
    assert_eq!(r.apps[0].id, "e5-0");
    assert_eq!(r.apps[0].name, "Steam");
    assert_eq!(
        parse_install(&json!({"error": {"kind": "not_supported", "message": "no store"}})),
        Err(InstallError::NotSupported("no store".into()))
    );
    let home = parse_install(
        &json!({"result": {"env": "e6", "kind": "store", "store": "steam",
        "first_run": {"reached": "home", "cef": "nogpu"},
        "apps": [{"name": "Steam", "exe": "C:\\Program Files (x86)\\Steam\\steam.exe"}]}}),
    )
    .unwrap();
    assert!(home.signed_in, "Steam came up signed in");
}

#[test]
fn a_steam_that_comes_up_signed_in_is_just_ready() {
    let mut a = ready();
    a.store_steam = true;
    a.update(Msg::Act(Action::AddSteam));
    let steam = AppRecord {
        exe: "C:\\Program Files (x86)\\Steam\\steam.exe".into(),
        ..rec("es", "Steam")
    };
    a.update(Msg::InstallDone(Ok(Installed {
        apps: vec![steam],
        program: false,
        signed_in: true,
    })));
    let t = texts(&a);
    assert!(t.contains(copy::STORE_SIGNED_IN), "{t}");
    assert!(!t.contains(copy::STORE_READY), "no sign-in to ask for: {t}");
    assert!(!t.contains(copy::STORE_SIGN_IN_HINT), "{t}");
}

#[test]
fn consent_setup_owed_asks_once_and_agree_builds_layer() {
    use std::collections::BTreeMap;
    use vmmate_store::consent::{Answer, Component};

    let mut a = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
        '.',
        1_000,
    );
    let fx = a.update(Msg::Launched);
    assert!(fx.contains(&Effect::ReadConsent));
    a.update(Msg::ConsentRead(BTreeMap::new()));
    a.update(Msg::Preflight(Preflight::default()));
    a.update(Msg::Setup(SetupEvent::SelfTest));
    a.update(Msg::Setup(SetupEvent::ConsentNeeded(Component::VisualCpp)));
    assert_eq!(a.setup, Setup::SelfTest, "ConsentNeeded never sets setup");
    assert_eq!(a.consent_owed, Some(Component::VisualCpp));

    let fx = a.update(Msg::SetupDone(Ok(SelfTest {
        passed: true,
        diagnostics: String::new(),
    })));
    assert_eq!(a.consent_owed, None);
    assert_eq!(
        a.consent,
        Some(Consent {
            component: Component::VisualCpp,
            waiting: vec![],
        })
    );
    assert!(fx.contains(&Effect::AskConsent(Component::VisualCpp)));
    assert!(fx.contains(&Effect::OpenWindow));
    assert_eq!(crate::drive::state_key(&a), "consent-visual-cpp");
    let t = texts(&a);
    assert!(t.contains(copy::CONSENT_TITLE), "{t}");
    assert!(!t.contains("needs the"), "no waiting app: {t}");
    assert_eq!(
        a.update(Msg::Act(Action::ConsentTerms)),
        vec![Effect::OpenUrl(Component::VisualCpp.terms_url())]
    );
    assert_eq!(
        a.update(Msg::Act(Action::ConsentAgree)),
        vec![Effect::RecordConsent {
            component: Component::VisualCpp,
            answer: Answer::Agreed,
        }]
    );
    let fx = a.update(Msg::ConsentRecorded {
        component: Component::VisualCpp,
        result: Ok(Answer::Agreed),
    });
    assert!(a.consent.is_none());
    assert_eq!(
        a.consent_answers.get(&Component::VisualCpp),
        Some(&Answer::Agreed)
    );
    assert!(fx.contains(&Effect::BuildVcLayer), "{fx:?}");

    // Asked only once: a later SetupDone does not ask again.
    a.update(Msg::Setup(SetupEvent::ConsentNeeded(Component::VisualCpp)));
    let fx = a.update(Msg::SetupDone(Ok(SelfTest {
        passed: true,
        diagnostics: String::new(),
    })));
    assert!(a.consent.is_none());
    assert!(!fx.iter().any(|e| matches!(e, Effect::AskConsent(_))));
}

#[test]
fn consent_not_now_leaves_apps_usable_and_is_not_asked_at_next_setup() {
    use vmmate_store::consent::{Answer, Component};

    let mut a = ready();
    a.apps = vec![rec("e1-0", "PuTTY")];
    a.update(Msg::Setup(SetupEvent::ConsentNeeded(Component::VisualCpp)));
    a.update(Msg::SetupDone(Ok(SelfTest {
        passed: true,
        diagnostics: String::new(),
    })));
    assert!(a.consent.is_some());
    assert_eq!(
        a.update(Msg::Act(Action::ConsentNotNow)),
        vec![Effect::RecordConsent {
            component: Component::VisualCpp,
            answer: Answer::NotNow,
        }]
    );
    let fx = a.update(Msg::ConsentRecorded {
        component: Component::VisualCpp,
        result: Ok(Answer::NotNow),
    });
    assert!(a.consent.is_none());
    assert!(!fx.contains(&Effect::BuildVcLayer));
    // Apps stay usable.
    assert_eq!(
        a.update(Msg::Act(Action::App(0, AppOp::Open))),
        vec![Effect::OpenApp(rec("e1-0", "PuTTY"))]
    );
    // Next SetupDone does not ask again for NotNow.
    a.update(Msg::Setup(SetupEvent::ConsentNeeded(Component::VisualCpp)));
    let fx = a.update(Msg::SetupDone(Ok(SelfTest {
        passed: true,
        diagnostics: String::new(),
    })));
    assert!(a.consent.is_none());
    assert!(!fx.iter().any(|e| matches!(e, Effect::AskConsent(_))));
}

#[test]
fn consent_open_waits_then_agree_or_not_now_continues_and_notifies_once() {
    use std::collections::{BTreeMap, BTreeSet};
    use vmmate_store::consent::{Answer, Component};

    let putty = rec("e1-0", "PuTTY");

    // Open with no answer -> waits; Agree -> OpenApp + BuildVcLayer.
    let mut a = ready();
    a.apps = vec![putty.clone()];
    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    let fx = a.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: Some(putty.id.clone()),
    });
    assert!(!a.busy.contains_key(&putty.id));
    assert_eq!(view::app_state(&a, 0), copy::APP_WAITING_CONSENT);
    assert!(fx.contains(&Effect::AskConsent(Component::VisualCpp)));
    assert!(fx.contains(&Effect::OpenWindow));
    assert!(texts(&a).contains("PuTTY needs the Microsoft Visual C++ Runtime."));
    // Clicking Open while waiting only brings the window forward.
    assert_eq!(
        a.update(Msg::Act(Action::App(0, AppOp::Open))),
        vec![Effect::OpenWindow]
    );
    a.update(Msg::Act(Action::ConsentAgree));
    let fx = a.update(Msg::ConsentRecorded {
        component: Component::VisualCpp,
        result: Ok(Answer::Agreed),
    });
    assert!(fx.contains(&Effect::BuildVcLayer));
    assert!(fx.contains(&Effect::OpenApp(putty.clone())));
    assert_eq!(a.busy.get(&putty.id), Some(&AppBusy::Opening));

    // Not Now -> OpenApp, then AppLacks notifies once per app, component and session.
    let mut b = ready();
    b.apps = vec![putty.clone()];
    b.update(Msg::Act(Action::App(0, AppOp::Open)));
    b.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: Some(putty.id.clone()),
    });
    let fx = b.update(Msg::ConsentRecorded {
        component: Component::VisualCpp,
        result: Ok(Answer::NotNow),
    });
    assert!(!fx.contains(&Effect::BuildVcLayer));
    assert!(fx.contains(&Effect::OpenApp(putty.clone())));
    b.update(Msg::AppLacks {
        id: putty.id.clone(),
        component: Component::VisualCpp,
    });
    let fx = b.update(Msg::AppDone {
        id: putty.id.clone(),
        op: AppOp::Open,
        result: Ok(AppOpDone::Opened(vec![])),
    });
    let notice = copy::app_lacks("PuTTY", Component::VisualCpp);
    assert!(fx.contains(&Effect::Notify(notice.clone())), "{fx:?}");
    // Second successful Open in the same session does not notify again.
    b.busy.insert(putty.id.clone(), AppBusy::Opening);
    let fx = b.update(Msg::AppDone {
        id: putty.id.clone(),
        op: AppOp::Open,
        result: Ok(AppOpDone::Opened(vec![])),
    });
    assert!(!fx.contains(&Effect::Notify(notice.clone())), "{fx:?}");
    // A failed Open while lacking uses app_lacks as the alert text.
    b.busy.insert(putty.id.clone(), AppBusy::Opening);
    let fx = b.update(Msg::AppDone {
        id: putty.id.clone(),
        op: AppOp::Open,
        result: Err("exited".into()),
    });
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::AlertDetails { text, .. } if *text == notice)),
        "{fx:?}"
    );

    // Pure Open worker plan covers no answer, NotNow, skipped, and Agreed.
    let pending = vec![vc_runtime()];
    let empty = BTreeMap::new();
    let no_skip = BTreeSet::new();
    assert_eq!(
        plan_open(pending.clone(), &empty, &no_skip),
        OpenPlan::NeedConsent(Component::VisualCpp)
    );
    let mut not_now = BTreeMap::new();
    not_now.insert(Component::VisualCpp, Answer::NotNow);
    assert_eq!(
        plan_open(pending.clone(), &not_now, &no_skip),
        OpenPlan::Proceed {
            lacks: vec![Component::VisualCpp],
            notes: vec![],
        }
    );
    let mut skipped = BTreeSet::new();
    skipped.insert(Component::VisualCpp);
    assert_eq!(
        plan_open(pending.clone(), &empty, &skipped),
        OpenPlan::Proceed {
            lacks: vec![Component::VisualCpp],
            notes: vec![],
        }
    );
    let mut agreed = BTreeMap::new();
    agreed.insert(Component::VisualCpp, Answer::Agreed);
    assert_eq!(
        plan_open(pending.clone(), &agreed, &no_skip),
        OpenPlan::Proceed {
            lacks: vec![],
            notes: pending,
        }
    );
}

#[test]
fn consent_two_apps_waiting_on_one_component_share_one_screen() {
    use vmmate_store::consent::{Answer, Component};

    let app1 = rec("e1-0", "App One");
    let app2 = rec("e2-0", "App Two");
    let mut a = ready();
    a.apps = vec![app1.clone(), app2.clone()];

    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    a.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: Some(app1.id.clone()),
    });
    a.update(Msg::Act(Action::App(1, AppOp::Open)));
    a.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: Some(app2.id.clone()),
    });

    assert_eq!(
        a.consent,
        Some(Consent {
            component: Component::VisualCpp,
            waiting: vec![app1.id.clone(), app2.id.clone()],
        })
    );
    assert!(a.consent_queue.is_empty());

    let fx = a.update(Msg::ConsentRecorded {
        component: Component::VisualCpp,
        result: Ok(Answer::Agreed),
    });
    assert!(fx.contains(&Effect::OpenApp(app1.clone())));
    assert!(fx.contains(&Effect::OpenApp(app2.clone())));

    // RemoveAppConfirmed drops an app from waiting.
    let mut b = ready();
    b.apps = vec![app1.clone(), app2.clone()];
    b.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: Some(app1.id.clone()),
    });
    b.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: Some(app2.id.clone()),
    });
    b.update(Msg::RemoveAppConfirmed(app2.id.clone()));
    assert_eq!(b.consent.as_ref().unwrap().waiting, vec![app1.id]);
}

#[test]
fn consent_failed_record_agrees_to_nothing() {
    use vmmate_store::consent::Component;

    let putty = rec("e1-0", "PuTTY");
    let mut a = ready();
    a.apps = vec![putty.clone()];
    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    a.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: Some(putty.id.clone()),
    });
    let fx = a.update(Msg::ConsentRecorded {
        component: Component::VisualCpp,
        result: Err("permission denied".into()),
    });
    assert!(a.consent.is_none());
    assert!(a.consent_answers.is_empty());
    assert!(!a.waiting_on_consent(&putty.id));
    assert!(a.busy.is_empty());
    assert!(!fx.contains(&Effect::BuildVcLayer));
    assert!(!fx.iter().any(|e| matches!(e, Effect::OpenApp(_))));
    assert!(
        fx.iter().any(|e| matches!(
            e,
            Effect::AlertDetails { text, .. } if text == copy::CONSENT_SAVE_FAILED
        )),
        "{fx:?}"
    );
}

#[test]
fn consent_screens_have_no_primary_button_and_no_focus() {
    let states = fixtures::app_states();
    for name in [
        "Consent: Visual C++ after setup",
        "Consent: Visual C++ for an app",
        "Consent: WebView2 for an app",
        "Consent: DirectX for an app",
    ] {
        let (_, a) = states.iter().find(|(n, _)| *n == name).unwrap();
        let s = view::screen(a);
        assert!(s.primary().is_none(), "{name} must have no primary button");
        assert!(s.focus.is_none(), "{name} must have focus None");
        let t = s.texts();
        assert!(t.contains(copy::CONSENT_TITLE), "{name}: {t}");
        assert!(t.contains(copy::CONSENT_TERMS), "{name}: {t}");
        assert!(t.contains(copy::CONSENT_NOT_NOW), "{name}: {t}");
        assert!(t.contains(copy::CONSENT_AGREE), "{name}: {t}");
        if name.contains("WebView2") {
            assert!(t.contains("214 MB"), "{name}: {t}");
            assert!(t.contains(copy::CONSENT_WEBVIEW2_TERMS_NOTE), "{name}: {t}");
        } else if name.contains("DirectX") {
            assert!(t.contains("100 MB"), "{name}: {t}");
            assert!(t.contains(copy::CONSENT_DIRECTX_TERMS_NOTE), "{name}: {t}");
            assert!(
                !t.contains(copy::CONSENT_WEBVIEW2_TERMS_NOTE),
                "{name}: {t}"
            );
        } else {
            assert!(t.contains("40 MB"), "{name}: {t}");
            assert!(
                !t.contains(copy::CONSENT_WEBVIEW2_TERMS_NOTE),
                "{name}: {t}"
            );
        }
    }
}

#[test]
fn consent_scripted_run_never_records() {
    use vmmate_store::consent::Component;

    let home = std::env::temp_dir().join(format!("vmm-sb-consent-drv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let backend = Arc::new(FakeBackend::new(
        home.clone(),
        Scenario::parse("fast,runtime"),
    ));
    let app = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/v"),
        '.',
        0,
    );
    let mut h = Headless::new(app, backend);
    h.send(Msg::Launched);
    let mut s = Script::parse(
        "wait:appsready;install:/d/npp-setup.exe;wait:installed;closeinstall;\
         app:0:open;wait:running:0",
    )
    .unwrap();
    assert!(
        h.run(&mut s, Duration::from_secs(20), |a| {
            a.apps.len() == 1 && a.app_running(&a.apps[0])
        }),
        "ended with consent={:?} busy={:?}",
        h.app.consent,
        h.app.busy
    );
    assert!(
        !home.join(vmmate_store::consent::FILE).exists(),
        "scripted run must never write consent file"
    );
    assert!(h.app.consent_answers.is_empty());
    assert!(h.app.consent_skipped.contains(&Component::VisualCpp));

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn consent_menu_item_shows_only_after_not_now() {
    use vmmate_store::consent::{Answer, Component};

    let mut a = ready();
    let has = |a: &App| view::menu(a).iter().any(|e| e.id == MenuId::Components);
    // Shown whenever engine_ready() and an offered component has no answer or NotNow.
    assert!(has(&a));

    a.consent_answers
        .insert(Component::VisualCpp, Answer::Agreed);
    assert!(has(&a), "DirectX is still unagreed");
    a.consent_answers.insert(Component::DirectX, Answer::Agreed);
    assert!(!has(&a));

    a.consent_answers
        .insert(Component::VisualCpp, Answer::NotNow);
    a.consent_answers.remove(&Component::DirectX);
    assert!(has(&a));
    let m = view::menu(&a);
    let comp_pos = m.iter().position(|e| e.id == MenuId::Components).unwrap();
    let upd_pos = m.iter().position(|e| e.id == MenuId::CheckUpdates).unwrap();
    assert!(comp_pos < upd_pos, "before Check for Updates");
    assert_eq!(m[comp_pos].title, copy::MENU_COMPONENTS);

    // Hidden when engine is not ready.
    let mut starting = App::new(Prefs::default(), Path::new("/v"), '.', 0);
    starting
        .consent_answers
        .insert(Component::VisualCpp, Answer::NotNow);
    assert!(!has(&starting));

    // Tag & action round-trips.
    assert_eq!(MenuId::Components.tag(), 28);
    assert_eq!(MenuId::from_tag(28), Some(MenuId::Components));
    assert_eq!(MenuId::Components.msg(), Some(Msg::Act(Action::Components)));

    // Clicking Microsoft Components… asks only offered components not yet agreed (VisualCpp, then
    // DirectX; never WebView2).
    a.consent_answers
        .insert(Component::WebView2, Answer::NotNow);
    let fx = a.update(Msg::Act(Action::Components));
    assert!(fx.contains(&Effect::AskConsent(Component::VisualCpp)));
    assert_eq!(a.consent.as_ref().unwrap().component, Component::VisualCpp);
    assert_eq!(a.consent_queue.len(), 1);
    assert_eq!(a.consent_queue[0].component, Component::DirectX);
    let fx = a.update(Msg::ConsentRecorded {
        component: Component::VisualCpp,
        result: Ok(Answer::Agreed),
    });
    assert!(!fx.contains(&Effect::AskConsent(Component::WebView2)));
    assert!(fx.contains(&Effect::AskConsent(Component::DirectX)));
    assert_eq!(a.consent.as_ref().unwrap().component, Component::DirectX);
    assert!(has(&a));
    let fx = a.update(Msg::ConsentRecorded {
        component: Component::DirectX,
        result: Ok(Answer::Agreed),
    });
    assert!(!fx.contains(&Effect::AskConsent(Component::WebView2)));
    assert!(a.consent.is_none());
    assert!(!has(&a));
}

#[test]
fn corrected_about_and_steam_password_texts() {
    let about_src = include_str!("app/mod.rs");
    assert!(
        about_src
            .contains("It sends no usage data. It checks for updates unless you turn that off.")
    );
    assert!(!about_src.contains("It uploads nothing."));

    assert!(copy::STORE_SIGN_IN_HINT.contains("VMMate doesn’t record or store your password"));
    assert!(!copy::STORE_SIGN_IN_HINT.contains("never sees or keeps your password"));
    assert!(
        vmmate_store::flow::SIGN_IN_MESSAGE
            .contains("VMMate doesn't record or store your password")
    );
    assert!(!vmmate_store::flow::SIGN_IN_MESSAGE.contains("never sees or keeps your password"));
}

#[test]
fn dlss_ask_screen_copy_buttons_and_fixtures() {
    let states = fixtures::app_states();
    let (_, first) = states
        .iter()
        .find(|(n, _)| *n == "DLSS: first launch of a game")
        .unwrap();
    assert_eq!(crate::drive::state_key(first), "dlss-ask");
    let s = view::screen(first);
    assert_eq!(s.focus, Some(view::Focus::Primary));
    assert_eq!(
        s.primary().map(|b| (b.action, b.title.as_str())),
        Some((Action::DlssAll, copy::DLSS_ALL))
    );
    let t = s.texts();
    assert!(t.contains("Control\n"), "{t}");
    assert!(
        t.contains(
            "This game can use Apple's upscaling through its DLSS option. VMMate will report an NVIDIA graphics card to this game."
        ),
        "{t}"
    );
    assert!(!t.contains(copy::DLSS_ASK_NEXT_TIME), "{t}");
    assert!(t.contains(copy::DLSS_ALL), "{t}");
    assert!(t.contains(copy::DLSS_THIS_GAME), "{t}");
    assert!(t.contains(copy::DLSS_NOT_NOW), "{t}");

    let (_, next) = states
        .iter()
        .find(|(n, _)| *n == "DLSS: after launcher exit")
        .unwrap();
    assert_eq!(crate::drive::state_key(next), "dlss-ask-next");
    let t = view::screen(next).texts();
    assert!(t.contains(copy::DLSS_ASK_BODY), "{t}");
    assert!(t.contains(copy::DLSS_ASK_NEXT_TIME), "{t}");
}

#[test]
fn dlss_ask_asked_once_and_each_button_starts_the_game() {
    use vmmate_store::dlssask::{self, Answer as DlssAnswer};

    // 1. "Only This Game": saves On, starts immediately, not asked a second time.
    let home = std::env::temp_dir().join(format!("vmm-sb-dlss-this-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let backend = Arc::new(FakeBackend::new(home.clone(), Scenario::parse("fast,dlss")));
    let app = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/v"),
        '.',
        0,
    );
    let mut h = Headless::new(app, backend);
    h.send(Msg::Launched);
    let mut s = Script::parse(
        "wait:appsready;install:/d/game-setup.exe;wait:installed;closeinstall;\
         app:0:open;wait:dlssask;dlss:this;wait:running:0;\
         app:0:stop;wait:stopped:0;app:0:open;wait:running:0",
    )
    .unwrap();
    assert!(
        h.run(&mut s, Duration::from_secs(20), |a| {
            a.apps.len() == 1 && a.app_running(&a.apps[0]) && a.dlss_ask.is_none()
        }),
        "states={:?}",
        h.states
    );
    let g = &h.app.apps[0];
    assert_eq!(dlssask::get(&home, &g.env, &g.exe), Some(DlssAnswer::On));
    assert_eq!(
        h.states.iter().filter(|(_, k)| k == "dlss-ask").count(),
        1,
        "asked once: {:?}",
        h.states
    );
    let _ = std::fs::remove_dir_all(&home);

    // 2. "Not Now": saves NotNow, starts immediately, not asked a second time.
    let home = std::env::temp_dir().join(format!("vmm-sb-dlss-notnow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let backend = Arc::new(FakeBackend::new(home.clone(), Scenario::parse("fast,dlss")));
    let app = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/v"),
        '.',
        0,
    );
    let mut h = Headless::new(app, backend);
    h.send(Msg::Launched);
    let mut s = Script::parse(
        "wait:appsready;install:/d/game-setup.exe;wait:installed;closeinstall;\
         app:0:open;wait:dlssask;dlss:notnow;wait:running:0;\
         app:0:stop;wait:stopped:0;app:0:open;wait:running:0",
    )
    .unwrap();
    assert!(h.run(&mut s, Duration::from_secs(20), |a| {
        a.apps.len() == 1 && a.app_running(&a.apps[0]) && a.dlss_ask.is_none()
    }));
    let g = &h.app.apps[0];
    assert_eq!(
        dlssask::get(&home, &g.env, &g.exe),
        Some(DlssAnswer::NotNow)
    );
    assert_eq!(h.states.iter().filter(|(_, k)| k == "dlss-ask").count(), 1);
    let _ = std::fs::remove_dir_all(&home);

    // 3. "Turn On for All DLSS Games": sets Auto BEFORE launch, and a second DLSS game is not asked.
    let home = std::env::temp_dir().join(format!("vmm-sb-dlss-all-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let backend = Arc::new(FakeBackend::new(home.clone(), Scenario::parse("fast,dlss")));
    let app = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/v"),
        '.',
        0,
    );
    let mut h = Headless::new(app, backend.clone());
    h.send(Msg::Launched);
    let mut s = Script::parse(
        "wait:appsready;install:/d/game1-setup.exe;wait:installed;closeinstall;\
         install:/d/game2-setup.exe;wait:installed;closeinstall;\
         app:0:open;wait:dlssask;dlss:all;wait:running:0;\
         app:1:open;wait:running:1",
    )
    .unwrap();
    assert!(h.run(&mut s, Duration::from_secs(20), |a| {
        a.apps.len() == 2
            && a.app_running(&a.apps[0])
            && a.app_running(&a.apps[1])
            && a.dlss_ask.is_none()
    }));
    assert_eq!(
        h.app.prefs.nvidia_ident,
        Some(crate::prefs::NvidiaIdent::Auto)
    );
    assert_eq!(backend.nvidia_mode(), Some(crate::prefs::NvidiaIdent::Auto));
    let events = backend.events();
    let set_pos = events.iter().position(|e| e == "nvidia_set:auto").unwrap();
    let open0_pos = events
        .iter()
        .position(|e| e == &format!("open:{}", h.app.apps[0].id))
        .unwrap();
    assert!(
        set_pos < open0_pos,
        "nvidia_set(Auto) must finish before launch: {events:?}"
    );
    assert_eq!(
        h.states.iter().filter(|(_, k)| k == "dlss-ask").count(),
        1,
        "second DLSS game must not be asked: {:?}",
        h.states
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn dlss_ask_global_auto_ends_waiting_question_for_another_game() {
    let g1 = rec("e1-0", "Game One");
    let g2 = rec("e2-0", "Game Two");
    let g3 = rec("e3-0", "Game Three");
    let mut a = ready();
    a.apps = vec![g1.clone(), g2.clone(), g3.clone()];

    a.update(Msg::DlssNeeded {
        id: g1.id.clone(),
        lacks: vec![],
        notes: vec![],
    });
    a.update(Msg::DlssNeeded {
        id: g2.id.clone(),
        lacks: vec![],
        notes: vec![],
    });
    a.update(Msg::DlssOfferPosted(g3.id.clone()));
    assert_eq!(a.dlss_ask.as_ref().map(|d| d.id.as_str()), Some("e1-0"));
    assert_eq!(a.dlss_queue.len(), 1);
    assert!(a.dlss_deferred.contains_key(&g3.id));

    let fx = a.update(Msg::Act(Action::DlssAll));
    assert!(a.dlss_ask.is_none());
    assert!(a.dlss_queue.is_empty());
    assert!(a.dlss_deferred.is_empty());
    assert!(fx.contains(&Effect::SetNvidiaIdent {
        mode: crate::prefs::NvidiaIdent::Auto,
        previous: None,
    }));
    // Neither game launches until NvidiaDone arrives.
    assert!(!fx.iter().any(|e| matches!(e, Effect::LaunchApp(_))));

    let fx = a.update(Msg::NvidiaDone);
    assert!(fx.contains(&Effect::LaunchApp(g1)));
    assert!(fx.contains(&Effect::LaunchApp(g2)));
    assert!(!fx.contains(&Effect::LaunchApp(g3)));
}

#[test]
fn dlss_ask_refused_nvidia_set_and_failed_save_still_start_and_notify() {
    use vmmate_store::dlssask::Answer as DlssAnswer;

    // 1. Refused nvidia_set reverts check mark, notifies, and still starts the game.
    let home = std::env::temp_dir().join(format!("vmm-sb-dlss-nfail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let backend = Arc::new(FakeBackend::new(
        home.clone(),
        Scenario::parse("fast,dlss,nvidia-fail"),
    ));
    let app = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/v"),
        '.',
        0,
    );
    let mut h = Headless::new(app, backend);
    h.send(Msg::Launched);
    let mut s = Script::parse(
        "wait:appsready;install:/d/game-setup.exe;wait:installed;closeinstall;\
         app:0:open;wait:dlssask;dlss:all;wait:running:0",
    )
    .unwrap();
    assert!(h.run(&mut s, Duration::from_secs(20), |a| {
        a.apps.len() == 1 && a.app_running(&a.apps[0]) && a.dlss_ask.is_none()
    }));
    assert_eq!(h.app.prefs.nvidia_ident, None, "reverted on refusal");
    assert!(
        h.outside.contains(&crate::drive::Outside::Notify(
            copy::DLSS_SAVE_FAILED_OPEN.into()
        )),
        "expected failure notice: {:?}",
        h.outside
    );
    let _ = std::fs::remove_dir_all(&home);

    // 2. Failed dlssask::set still starts the game and notifies.
    let g = rec("e1-0", "Game One");
    let mut a = ready();
    a.apps = vec![g.clone()];
    a.update(Msg::DlssNeeded {
        id: g.id.clone(),
        lacks: vec![],
        notes: vec![],
    });
    let fx = a.update(Msg::DlssRecorded {
        id: g.id.clone(),
        env: g.env.clone(),
        exe: g.exe.clone(),
        answer: DlssAnswer::On,
        result: Err("damaged".into()),
    });
    assert!(a.dlss_ask.is_none());
    assert!(fx.contains(&Effect::Notify(copy::DLSS_SAVE_FAILED_OPEN.into())));
    assert!(fx.contains(&Effect::LaunchApp(g)));
}

#[test]
fn dlss_ask_closing_window_starts_game_saves_nothing_and_asks_again() {
    let home = std::env::temp_dir().join(format!("vmm-sb-dlss-close-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let backend = Arc::new(FakeBackend::new(home.clone(), Scenario::parse("fast,dlss")));
    let app = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/v"),
        '.',
        0,
    );
    let mut h = Headless::new(app, backend);
    h.send(Msg::Launched);
    let mut s = Script::parse(
        "wait:appsready;install:/d/game-setup.exe;wait:installed;closeinstall;\
         app:0:open;wait:dlssask;dlss:close;wait:running:0",
    )
    .unwrap();
    assert!(h.run(&mut s, Duration::from_secs(20), |a| {
        a.apps.len() == 1 && a.app_running(&a.apps[0]) && a.dlss_ask.is_none()
    }));
    assert!(
        !home.join(vmmate_store::dlssask::FILE).exists(),
        "closing saves nothing"
    );

    // Stop and open again: asks again!
    let mut s2 = Script::parse("app:0:stop;wait:stopped:0;app:0:open;wait:dlssask").unwrap();
    assert!(h.run(&mut s2, Duration::from_secs(20), |a| a.dlss_ask.is_some()));
    assert_eq!(h.states.iter().filter(|(_, k)| k == "dlss-ask").count(), 2);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn dlss_app_without_offer_and_store_game_are_never_asked() {
    use std::collections::{BTreeMap, BTreeSet};

    // App without offer opens with no question.
    let home = std::env::temp_dir().join(format!("vmm-sb-dlss-none-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let backend = Arc::new(FakeBackend::new(home.clone(), Scenario::parse("fast")));
    let app = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/v"),
        '.',
        0,
    );
    let mut h = Headless::new(app, backend);
    h.send(Msg::Launched);
    let mut s = Script::parse(
        "wait:appsready;install:/d/app-setup.exe;wait:installed;closeinstall;\
         app:0:open;wait:running:0",
    )
    .unwrap();
    assert!(h.run(&mut s, Duration::from_secs(20), |a| {
        a.apps.len() == 1 && a.app_running(&a.apps[0])
    }));
    assert_eq!(h.states.iter().filter(|(_, k)| k == "dlss-ask").count(), 0);
    let _ = std::fs::remove_dir_all(&home);

    // Store game is never asked (both Open plan and launcher notification).
    let store_game = AppRecord {
        store: Some(StoreRef {
            client: "C:\\Program Files (x86)\\Steam\\steam.exe".into(),
            appid: 440,
        }),
        ..rec("esteam-440", "Team Fortress 2")
    };
    let decision = plan_open_with_dlss(
        OpenExplain {
            runtimes: vec![],
            dlss_offer: true,
        },
        &store_game,
        &BTreeMap::new(),
        &BTreeSet::new(),
        None,
        false,
    );
    assert_eq!(
        decision,
        OpenDecision::Proceed {
            lacks: vec![],
            notes: vec![],
        }
    );
    let mut a = ready();
    a.apps = vec![store_game.clone()];
    assert!(a.update(Msg::DlssOfferPosted(store_game.id)).is_empty());
    assert!(a.dlss_deferred.is_empty());
    assert!(a.dlss_ask.is_none());
}

#[test]
fn dlss_consent_comes_before_dlss_question() {
    use std::collections::{BTreeMap, BTreeSet};
    use vmmate_store::consent::{Answer, Component};

    let game = rec("e1-0", "Game");
    let explained = OpenExplain {
        runtimes: vec![vc_runtime()],
        dlss_offer: true,
    };
    let no_skip = BTreeSet::new();

    // Microsoft consent comes first.
    assert_eq!(
        plan_open_with_dlss(
            explained.clone(),
            &game,
            &BTreeMap::new(),
            &no_skip,
            None,
            false
        ),
        OpenDecision::NeedConsent(Component::VisualCpp)
    );

    // Once agreed, the DLSS question comes next (carrying the runtime note).
    let mut agreed = BTreeMap::new();
    agreed.insert(Component::VisualCpp, Answer::Agreed);
    assert_eq!(
        plan_open_with_dlss(explained, &game, &agreed, &no_skip, None, false),
        OpenDecision::NeedDlss {
            lacks: vec![],
            notes: vec![vc_runtime()],
        }
    );
}

#[test]
fn dlss_launcher_notification_waits_for_exit_and_never_starts_game() {
    use vmmate_store::dlssask::Answer as DlssAnswer;

    let game = rec("e1-0", "CyberGame");
    let mut a = ready();
    a.apps = vec![game.clone()];

    // Unknown app id is ignored.
    assert!(
        a.update(Msg::DlssOfferPosted("unknown-0".into()))
            .is_empty()
    );
    assert!(a.dlss_deferred.is_empty());

    // Notification for known unanswered game never takes focus; polls running state.
    let fx = a.update(Msg::DlssOfferPosted(game.id.clone()));
    assert!(!fx.contains(&Effect::OpenWindow));
    assert!(fx.contains(&Effect::PollRunning));
    assert!(a.dlss_ask.is_none());

    // While running, still waits and schedules another poll.
    let fx = a.update(Msg::Running(Some(vec![game.env.clone()])));
    assert!(!fx.contains(&Effect::OpenWindow));
    assert!(a.dlss_ask.is_none());
    assert!(a.poll_at_ms.is_some());

    // Once the game exits, the question opens with the "next time" line.
    let fx = a.update(Msg::Running(Some(vec![])));
    assert!(fx.contains(&Effect::OpenWindow));
    let ask = a.dlss_ask.as_ref().unwrap();
    assert_eq!(ask.id, game.id);
    assert!(!ask.launch_after);
    let t = texts(&a);
    assert!(t.contains(copy::DLSS_ASK_BODY), "{t}");
    assert!(t.contains(copy::DLSS_ASK_NEXT_TIME), "{t}");

    // Answering saves and NEVER starts the game.
    let fx = a.update(Msg::Act(Action::DlssThisGame));
    assert_eq!(
        fx,
        vec![Effect::RecordDlss {
            id: game.id.clone(),
            env: game.env.clone(),
            exe: game.exe.clone(),
            answer: DlssAnswer::On,
        }]
    );
    let fx = a.update(Msg::DlssRecorded {
        id: game.id.clone(),
        env: game.env.clone(),
        exe: game.exe.clone(),
        answer: DlssAnswer::On,
        result: Ok(()),
    });
    assert!(a.dlss_ask.is_none());
    assert!(
        !fx.iter()
            .any(|e| matches!(e, Effect::LaunchApp(_) | Effect::OpenApp(_))),
        "launcher question must never start the game: {fx:?}"
    );

    // Already answered: a second notification is ignored.
    assert!(a.update(Msg::DlssOfferPosted(game.id)).is_empty());
}

#[test]
fn dlss_per_game_menu_item_shows_only_with_saved_answer_and_flips() {
    use vmmate_store::dlssask::Answer as DlssAnswer;

    let game = rec("e1-0", "CyberGame");
    let mut a = ready();
    a.apps = vec![game.clone()];

    let find_item = |a: &App| -> Option<(String, bool)> {
        let m = view::menu(a);
        let app_menu = m.into_iter().find(|e| e.id == MenuId::App(0))?;
        app_menu
            .children
            .into_iter()
            .find(|c| c.id == MenuId::AppOp(0, AppOp::ToggleDlss))
            .map(|c| (c.title, c.checked))
    };

    // No saved answer: item hidden.
    assert_eq!(find_item(&a), None);

    // NotNow saved: item shown unchecked so it can be turned on.
    a.update(Msg::DlssRecorded {
        id: game.id.clone(),
        env: game.env.clone(),
        exe: game.exe.clone(),
        answer: DlssAnswer::NotNow,
        result: Ok(()),
    });
    assert_eq!(find_item(&a), Some((copy::APP_OFFER_DLSS.into(), false)));

    // Clicking flips NotNow -> On.
    let fx = a.update(Msg::Act(Action::App(0, AppOp::ToggleDlss)));
    assert_eq!(
        fx,
        vec![Effect::RecordDlss {
            id: game.id.clone(),
            env: game.env.clone(),
            exe: game.exe.clone(),
            answer: DlssAnswer::On,
        }]
    );
    a.update(Msg::DlssRecorded {
        id: game.id.clone(),
        env: game.env.clone(),
        exe: game.exe.clone(),
        answer: DlssAnswer::On,
        result: Ok(()),
    });
    assert_eq!(find_item(&a), Some((copy::APP_OFFER_DLSS.into(), true)));

    // Clicking flips On -> Off.
    let fx = a.update(Msg::Act(Action::App(0, AppOp::ToggleDlss)));
    assert_eq!(
        fx,
        vec![Effect::RecordDlss {
            id: game.id.clone(),
            env: game.env.clone(),
            exe: game.exe.clone(),
            answer: DlssAnswer::Off,
        }]
    );
    a.update(Msg::DlssRecorded {
        id: game.id.clone(),
        env: game.env.clone(),
        exe: game.exe.clone(),
        answer: DlssAnswer::Off,
        result: Ok(()),
    });
    assert_eq!(find_item(&a), Some((copy::APP_OFFER_DLSS.into(), false)));

    // Clicking flips Off -> On.
    let fx = a.update(Msg::Act(Action::App(0, AppOp::ToggleDlss)));
    assert_eq!(
        fx,
        vec![Effect::RecordDlss {
            id: game.id.clone(),
            env: game.env.clone(),
            exe: game.exe.clone(),
            answer: DlssAnswer::On,
        }]
    );

    // Damaged file (DlssRead { answers: None, .. }): reads as Off (never asks), menu item hidden.
    a.update(Msg::DlssRead {
        answers: None,
        seen: std::collections::BTreeSet::new(),
    });
    assert_eq!(a.dlss_answer(&game), Some(DlssAnswer::Off));
    assert_eq!(find_item(&a), None);
}

#[test]
fn scripted_run_refuses_answers_for_real_backend() {
    use crate::cli::{CliBackend, Config};
    use crate::drive::Outside;
    use crate::prefs::NvidiaIdent;
    use vmmate_store::consent::Component;

    let home = std::env::temp_dir().join(format!("vmm-sb-scripted-real-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();

    let fake = FakeBackend::new(home.clone(), Scenario::parse("fast"));
    assert!(fake.scripted_answers());

    let real = Arc::new(CliBackend::new(Config {
        bin: PathBuf::from("/nonexistent"),
        home: home.clone(),
        windows_base: "win64".into(),
    }));
    assert!(!real.scripted_answers());

    let g = rec("e1-0", "CyberGame");
    let mut app = ready();
    app.apps = vec![g.clone()];
    let mut h = Headless::new(app, real);

    // RecordDlss refused for real backend in Headless: no file written, notifies failure.
    h.app.dlss_ask = Some(DlssAsk {
        id: g.id.clone(),
        name: g.name.clone(),
        env: g.env.clone(),
        exe: g.exe.clone(),
        launch_after: false,
        lacks: vec![],
        notes: vec![],
    });
    h.send(Msg::Act(Action::DlssThisGame));
    assert!(h.app.dlss_ask.is_none());
    assert!(h.app.dlss_answer(&g).is_none());
    assert!(!home.join(vmmate_store::dlssask::FILE).exists());
    assert!(
        h.outside
            .contains(&Outside::Notify(copy::DLSS_SAVE_FAILED.into()))
    );

    // SetNvidiaIdent refused for real backend in Headless: reverts prefs via NvidiaFailed.
    h.send(Msg::Act(Action::SetNvidia(NvidiaIdent::Auto)));
    assert_eq!(h.app.prefs.nvidia_ident, None);
    assert_eq!(h.app.nvidia_sets, 0);

    // RecordConsent refuses BOTH NotNow and Agreed for real backend.
    for action in [Action::ConsentNotNow, Action::ConsentAgree] {
        h.app.consent = Some(Consent {
            component: Component::VisualCpp,
            waiting: vec![],
        });
        h.send(Msg::Act(action));
        assert!(h.app.consent.is_none());
        assert!(h.app.consent_answers.is_empty());
        assert!(!home.join(vmmate_store::consent::FILE).exists());
    }

    // RecordDirectXNotNow refused for real backend in Headless: no file written, alerts failure.
    h.outside.clear();
    h.app.consent = Some(Consent {
        component: Component::DirectX,
        waiting: vec![g.id.clone()],
    });
    h.send(Msg::Act(Action::ConsentNotNow));
    assert!(h.app.consent.is_none());
    assert!(h.app.directx_not_now.is_empty());
    assert!(!home.join(vmmate_store::dxgames::FILE).exists());
    assert!(
        h.outside.iter().any(|o| matches!(
            o,
            Outside::Other(s) if s.contains(copy::CONSENT_SAVE_FAILED)
        )),
        "expected save-failed alert: {:?}",
        h.outside
    );

    // RecordConsent(Agreed) stays refused in scripted runs with FakeBackend too.
    let mut app_fake = ready();
    app_fake.consent = Some(Consent {
        component: Component::VisualCpp,
        waiting: vec![],
    });
    let mut hf = Headless::new(app_fake, Arc::new(fake));
    hf.send(Msg::Act(Action::ConsentAgree));
    assert!(hf.app.consent.is_none());
    assert!(hf.app.consent_answers.is_empty());
    assert!(!home.join(vmmate_store::consent::FILE).exists());

    // AppKit drive mode carries the same guards on scripted_answers().
    let mod_src = include_str!("app/mod.rs");
    assert!(mod_src.contains("self.drive_mode() && !self.ivars().backend.scripted_answers()"));
    assert!(mod_src.contains("scripted runs cannot answer for the person"));
    assert!(mod_src.contains("scripted runs cannot agree to licence terms"));

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn window_closed_only_acts_on_visible_dlss_and_unmasks_questions() {
    use vmmate_store::consent::{Answer, Component};

    let g1 = rec("e1-0", "Game One");
    let g2 = rec("e2-0", "Game Two");
    let g3 = rec("e3-0", "Game Three");

    // 1. WindowClosed is ignored while consent is shown; ending consent unmasks dlss_ask once.
    let mut a = ready();
    a.apps = vec![g1.clone(), g2.clone()];
    a.update(Msg::DlssNeeded {
        id: g1.id.clone(),
        lacks: vec![],
        notes: vec![],
    });
    a.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: None,
    });
    let fx = a.update(Msg::WindowClosed);
    assert!(
        fx.is_empty(),
        "masked DLSS must ignore WindowClosed: {fx:?}"
    );
    assert_eq!(a.dlss_ask.as_ref().map(|d| d.id.as_str()), Some("e1-0"));

    let fx = a.update(Msg::ConsentRecorded {
        component: Component::VisualCpp,
        result: Ok(Answer::NotNow),
    });
    assert_eq!(
        fx.iter().filter(|e| **e == Effect::OpenWindow).count(),
        1,
        "unmasking dlss_ask emits OpenWindow once: {fx:?}"
    );

    // 2. Unmasking a launcher question (launch_after false) does not steal the window while a
    // deferred game is in self.running.
    let mut b = ready();
    b.apps = vec![g1.clone(), g2.clone()];
    b.dlss_ask = Some(DlssAsk {
        id: g1.id.clone(),
        name: g1.name.clone(),
        env: g1.env.clone(),
        exe: g1.exe.clone(),
        launch_after: false,
        lacks: vec![],
        notes: vec![],
    });
    b.dlss_deferred.insert(g2.id.clone(), true);
    b.running.insert(g2.env.clone());
    b.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: None,
    });
    let fx = b.update(Msg::ConsentSkipped(Component::VisualCpp));
    assert!(
        !fx.contains(&Effect::OpenWindow),
        "must not steal window while deferred game runs: {fx:?}"
    );

    // 3. WindowClosed with a queued launch_after=false question leaves it queued without
    // reopening; opening the window promotes it.
    let mut d = ready();
    d.apps = vec![g1.clone(), g2.clone(), g3.clone()];
    d.update(Msg::DlssNeeded {
        id: g1.id.clone(),
        lacks: vec![],
        notes: vec![],
    });
    d.dlss_queue.push_back(DlssAsk {
        id: g2.id.clone(),
        name: g2.name.clone(),
        env: g2.env.clone(),
        exe: g2.exe.clone(),
        launch_after: false,
        lacks: vec![],
        notes: vec![],
    });
    let fx = d.update(Msg::WindowClosed);
    assert!(fx.contains(&Effect::LaunchApp(g1.clone())));
    assert!(!fx.contains(&Effect::OpenWindow));
    assert!(d.dlss_ask.is_none());
    assert_eq!(d.dlss_queue.len(), 1);
    let fx = d.update(Msg::Act(Action::ShowApps));
    assert!(fx.contains(&Effect::OpenWindow));
    assert_eq!(d.dlss_ask.as_ref().map(|x| x.id.as_str()), Some("e2-0"));
    assert!(d.dlss_queue.is_empty());

    // 4. WindowClosed with a queued launch_after=true question opens it after the close.
    d.dlss_queue.push_back(DlssAsk {
        id: g3.id.clone(),
        name: g3.name.clone(),
        env: g3.env.clone(),
        exe: g3.exe.clone(),
        launch_after: true,
        lacks: vec![],
        notes: vec![],
    });
    let fx = d.update(Msg::WindowClosed);
    assert!(fx.contains(&Effect::OpenWindow));
    assert_eq!(d.dlss_ask.as_ref().map(|x| x.id.as_str()), Some("e3-0"));

    // 5. AppKit suppresses WindowClosed at quit, and defers it.
    let mod_src = include_str!("app/mod.rs");
    assert!(mod_src.contains("closing_window: Cell<bool>"));
    assert!(mod_src.contains("self.post().model(Msg::WindowClosed)"));
    assert!(!mod_src.contains("self.dispatch(Msg::WindowClosed)"));
}

#[test]
fn remove_app_confirmed_while_busy_keeps_dlss_wait_auto_and_skips_next_dlss() {
    let g1 = rec("e1-0", "Game One");
    let g2 = rec("e2-0", "Game Two");
    let mut a = ready();
    a.apps = vec![g1.clone(), g2.clone()];

    // Put g1 in dlss_wait_auto (busy Opening) while nvidia_set is in flight.
    a.update(Msg::DlssNeeded {
        id: g1.id.clone(),
        lacks: vec![],
        notes: vec![],
    });
    a.update(Msg::Act(Action::DlssAll));
    assert_eq!(a.busy.get(&g1.id), Some(&AppBusy::Opening));
    assert_eq!(a.dlss_wait_auto.len(), 1);

    // Park a queued question; RemoveAppConfirmed for busy g1 must not drop g1 or pop g2.
    a.dlss_queue.push_back(DlssAsk {
        id: g2.id.clone(),
        name: g2.name.clone(),
        env: g2.env.clone(),
        exe: g2.exe.clone(),
        launch_after: false,
        lacks: vec![],
        notes: vec![],
    });
    let fx = a.update(Msg::RemoveAppConfirmed(g1.id.clone()));
    assert!(fx.is_empty(), "busy app removal must not start: {fx:?}");
    assert_eq!(a.dlss_wait_auto.len(), 1);
    assert!(a.dlss_ask.is_none());
    assert_eq!(a.dlss_queue.len(), 1);

    // Once nvidia_set finishes, g1 launches instead of staying stuck busy.
    let fx = a.update(Msg::NvidiaDone);
    assert!(fx.contains(&Effect::LaunchApp(g1)), "{fx:?}");
    assert!(a.dlss_wait_auto.is_empty());

    // When removal really starts for the shown dlss_ask, next_dlss advances to the queued one.
    let mut b = ready();
    b.apps = vec![rec("e1-0", "Game One"), g2.clone()];
    b.update(Msg::DlssNeeded {
        id: "e1-0".into(),
        lacks: vec![],
        notes: vec![],
    });
    b.update(Msg::DlssNeeded {
        id: g2.id.clone(),
        lacks: vec![],
        notes: vec![],
    });
    let fx = b.update(Msg::RemoveAppConfirmed("e1-0".into()));
    assert!(fx.iter().any(|e| matches!(e, Effect::RemoveApp(_))));
    assert!(fx.contains(&Effect::OpenWindow));
    assert_eq!(b.dlss_ask.as_ref().map(|d| d.id.as_str()), Some("e2-0"));
}

#[test]
fn consent_needed_for_answered_or_skipped_component_proceeds_without_asking() {
    use vmmate_store::consent::{Answer, Component};

    let putty = rec("e1-0", "PuTTY");

    for setup_state in [0u8, 1, 2] {
        let mut a = ready();
        a.apps = vec![putty.clone()];
        match setup_state {
            0 => {
                a.consent_answers
                    .insert(Component::VisualCpp, Answer::NotNow);
            }
            1 => {
                a.consent_answers
                    .insert(Component::VisualCpp, Answer::Agreed);
            }
            _ => {
                a.consent_skipped.insert(Component::VisualCpp);
            }
        }
        a.busy.insert(putty.id.clone(), AppBusy::Opening);
        let fx = a.update(Msg::ConsentNeeded {
            component: Component::VisualCpp,
            app: Some(putty.id.clone()),
        });
        assert!(
            a.consent.is_none(),
            "must not ask again (case {setup_state})"
        );
        assert_eq!(a.busy.get(&putty.id), Some(&AppBusy::Opening));
        assert_eq!(
            fx,
            vec![Effect::ReadConsent, Effect::OpenApp(putty.clone())]
        );

        // With app: None, does nothing and does not ask.
        let fx = a.update(Msg::ConsentNeeded {
            component: Component::VisualCpp,
            app: None,
        });
        assert!(a.consent.is_none());
        assert!(fx.is_empty());
    }
}

#[test]
fn stopped_app_marks_polled_only_for_deferred_apps_in_that_env() {
    let other = rec("e1-0", "Notepad");
    let game = rec("e2-0", "CyberGame");
    let mut a = ready();
    a.apps = vec![other.clone(), game.clone()];
    a.running.insert(other.env.clone());
    a.polling = true;

    // Deferred offer arrives while a poll is already in flight: polled = false.
    a.update(Msg::DlssOfferPosted(game.id.clone()));
    assert_eq!(a.dlss_deferred.get(&game.id), Some(&false));

    // Stopping an app in a different env must not mark game as polled or open its question.
    let fx = a.update(Msg::AppDone {
        id: other.id,
        op: AppOp::Stop,
        result: Ok(AppOpDone::Stopped(Stopped::Stopped)),
    });
    assert_eq!(a.dlss_deferred.get(&game.id), Some(&false));
    assert!(a.dlss_ask.is_none());
    assert!(!fx.contains(&Effect::OpenWindow));

    // Stopping game's own env marks it polled and opens its DLSS question.
    let fx = a.update(Msg::AppDone {
        id: game.id.clone(),
        op: AppOp::Stop,
        result: Ok(AppOpDone::Stopped(Stopped::Stopped)),
    });
    assert!(a.dlss_deferred.is_empty());
    assert_eq!(a.dlss_ask.as_ref().map(|d| d.id.as_str()), Some("e2-0"));
    assert!(fx.contains(&Effect::OpenWindow));
}

#[test]
fn dlss_needed_while_nvidia_set_in_flight_waits_for_set_to_settle() {
    use crate::prefs::NvidiaIdent;

    let g = rec("e1-0", "CyberGame");
    let mut a = ready();
    a.apps = vec![g.clone()];
    a.busy.insert(g.id.clone(), AppBusy::Opening);

    a.update(Msg::Act(Action::SetNvidia(NvidiaIdent::Auto)));
    assert_eq!(a.nvidia_sets, 1);

    let fx = a.update(Msg::DlssNeeded {
        id: g.id.clone(),
        lacks: vec![],
        notes: vec![],
    });
    assert!(
        !fx.iter().any(|e| matches!(e, Effect::LaunchApp(_))),
        "must wait for SetNvidiaIdent to settle: {fx:?}"
    );
    assert!(a.dlss_ask.is_none());
    assert_eq!(a.busy.get(&g.id), Some(&AppBusy::Opening));
    assert_eq!(a.dlss_wait_auto.len(), 1);

    let fx = a.update(Msg::NvidiaDone);
    assert!(fx.contains(&Effect::LaunchApp(g)), "{fx:?}");
    assert!(a.dlss_wait_auto.is_empty());
}

#[test]
fn any_global_nvidia_choice_ends_dlss_questions_and_launches_after_settle() {
    use crate::prefs::NvidiaIdent;

    for mode in [NvidiaIdent::Off, NvidiaIdent::Auto, NvidiaIdent::On] {
        let g1 = rec("e1-0", "Game One");
        let g2 = rec("e2-0", "Game Two");
        let g3 = rec("e3-0", "Game Three");
        let g4 = rec("e4-0", "Game Four");

        // 1. From Action::SetNvidia(mode): clears shown, queued, deferred; launches launch_after
        // games only after NvidiaDone.
        let mut a = ready();
        a.apps = vec![g1.clone(), g2.clone(), g3.clone(), g4.clone()];
        a.update(Msg::DlssNeeded {
            id: g1.id.clone(),
            lacks: vec![],
            notes: vec![],
        });
        a.update(Msg::DlssNeeded {
            id: g2.id.clone(),
            lacks: vec![],
            notes: vec![],
        });
        a.dlss_queue.push_back(DlssAsk {
            id: g4.id.clone(),
            name: g4.name.clone(),
            env: g4.env.clone(),
            exe: g4.exe.clone(),
            launch_after: false,
            lacks: vec![],
            notes: vec![],
        });
        a.update(Msg::DlssOfferPosted(g3.id.clone()));

        let fx = a.update(Msg::Act(Action::SetNvidia(mode)));
        assert_eq!(a.prefs.nvidia_ident, Some(mode));
        assert!(a.dlss_ask.is_none());
        assert!(a.dlss_queue.is_empty());
        assert!(a.dlss_deferred.is_empty());
        assert!(!fx.iter().any(|e| matches!(e, Effect::LaunchApp(_))));

        let fx = a.update(Msg::NvidiaDone);
        assert!(
            fx.contains(&Effect::LaunchApp(g1.clone())),
            "{mode:?}: {fx:?}"
        );
        assert!(
            fx.contains(&Effect::LaunchApp(g2.clone())),
            "{mode:?}: {fx:?}"
        );
        assert!(!fx.contains(&Effect::LaunchApp(g3.clone())));
        assert!(!fx.contains(&Effect::LaunchApp(g4.clone())));

        // 2. From Msg::NvidiaRead(Some(mode)): clears all and launches launch_after immediately.
        let mut b = ready();
        b.apps = vec![g1.clone(), g2.clone(), g3.clone(), g4.clone()];
        b.update(Msg::DlssNeeded {
            id: g1.id.clone(),
            lacks: vec![],
            notes: vec![],
        });
        b.update(Msg::DlssNeeded {
            id: g2.id.clone(),
            lacks: vec![],
            notes: vec![],
        });
        b.dlss_queue.push_back(DlssAsk {
            id: g4.id.clone(),
            name: g4.name.clone(),
            env: g4.env.clone(),
            exe: g4.exe.clone(),
            launch_after: false,
            lacks: vec![],
            notes: vec![],
        });
        b.update(Msg::DlssOfferPosted(g3.id.clone()));

        let fx = b.update(Msg::NvidiaRead(Some(mode)));
        assert_eq!(b.prefs.nvidia_ident, Some(mode));
        assert!(b.dlss_ask.is_none());
        assert!(b.dlss_queue.is_empty());
        assert!(b.dlss_deferred.is_empty());
        assert!(fx.contains(&Effect::LaunchApp(g1)), "{mode:?}: {fx:?}");
        assert!(fx.contains(&Effect::LaunchApp(g2)), "{mode:?}: {fx:?}");
        assert!(!fx.contains(&Effect::LaunchApp(g3)));
        assert!(!fx.contains(&Effect::LaunchApp(g4)));
    }
}

#[test]
fn queued_consent_and_dlss_for_opening_app_still_open_window() {
    use vmmate_store::consent::Component;

    let a1 = rec("e1-0", "App One");
    let a2 = rec("e2-0", "App Two");
    let a3 = rec("e3-0", "App Three");

    // Consent: another opening app joining an active offered component still emits OpenWindow;
    // unoffered WebView2 is never queued or asked.
    let mut a = ready();
    a.apps = vec![a1.clone(), a2.clone(), a3.clone()];
    a.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: Some(a1.id.clone()),
    });
    let fx = a.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: Some(a2.id.clone()),
    });
    assert!(fx.contains(&Effect::OpenWindow), "{fx:?}");
    assert_eq!(
        a.consent.as_ref().unwrap().waiting,
        vec![a1.id.clone(), a2.id.clone()]
    );
    let fx = a.update(Msg::ConsentNeeded {
        component: Component::WebView2,
        app: Some(a3.id.clone()),
    });
    assert!(a.consent_queue.is_empty());
    assert!(!fx.contains(&Effect::OpenWindow), "{fx:?}");

    // Unoffered WebView2 with app: None is also ignored.
    let mut b = ready();
    b.update(Msg::ConsentNeeded {
        component: Component::VisualCpp,
        app: None,
    });
    let fx = b.update(Msg::ConsentNeeded {
        component: Component::WebView2,
        app: None,
    });
    assert!(b.consent_queue.is_empty());
    assert!(!fx.contains(&Effect::OpenWindow), "{fx:?}");

    // DLSS: queueing a second game with launch_after=true still emits OpenWindow.
    let mut c = ready();
    c.apps = vec![a1.clone(), a2.clone()];
    c.update(Msg::DlssNeeded {
        id: a1.id.clone(),
        lacks: vec![],
        notes: vec![],
    });
    let fx = c.update(Msg::DlssNeeded {
        id: a2.id.clone(),
        lacks: vec![],
        notes: vec![],
    });
    assert_eq!(c.dlss_queue.len(), 1);
    assert!(fx.contains(&Effect::OpenWindow), "{fx:?}");
    // Re-requesting the already-queued game with launch_after=true also emits OpenWindow.
    let fx = c.update(Msg::DlssNeeded {
        id: a2.id,
        lacks: vec![],
        notes: vec![],
    });
    assert!(fx.contains(&Effect::OpenWindow), "{fx:?}");
}

#[test]
fn components_menu_always_shows_for_unagreed_offered_and_rereads_on_open() {
    use vmmate_store::consent::{Answer, Component};

    let mut a = App::new(Prefs::default(), Path::new("/v"), '.', 0);
    let has = |a: &App| view::menu(a).iter().any(|e| e.id == MenuId::Components);
    // Hidden before engine_ready(), no startup prompt.
    assert!(!has(&a));
    assert!(a.consent.is_none());

    let fx = a.update(setup_passed());
    assert!(has(&a), "shown with no recorded answer");
    assert!(a.consent.is_none(), "no new question at startup");
    assert!(!fx.iter().any(|e| matches!(e, Effect::AskConsent(_))));

    // Choosing it asks unanswered offered components.
    let fx = a.update(Msg::Act(Action::Components));
    assert!(fx.contains(&Effect::AskConsent(Component::VisualCpp)));
    assert_eq!(a.consent.as_ref().unwrap().component, Component::VisualCpp);

    // NotNow keeps the menu item; Agreed for every offered component hides it.
    a.update(Msg::ConsentRecorded {
        component: Component::VisualCpp,
        result: Ok(Answer::NotNow),
    });
    assert_eq!(a.consent.as_ref().unwrap().component, Component::DirectX);
    a.update(Msg::Act(Action::ConsentNotNow));
    assert!(a.consent.is_none());
    assert!(has(&a));
    a.update(Msg::Act(Action::Components));
    a.update(Msg::ConsentRecorded {
        component: Component::VisualCpp,
        result: Ok(Answer::Agreed),
    });
    assert!(has(&a), "DirectX still unagreed");
    a.update(Msg::ConsentRecorded {
        component: Component::DirectX,
        result: Ok(Answer::Agreed),
    });
    assert!(!has(&a));

    // MenuOpened re-reads consent, nvidia and dlss answers.
    let fx = a.update(Msg::MenuOpened);
    assert!(fx.contains(&Effect::ReadConsent));
    assert!(fx.contains(&Effect::ReadNvidia));
    assert!(fx.contains(&Effect::ReadDlss));
}

#[test]
fn nvidia_off_rereads_dlss_and_fake_backend_clears_on_only() {
    use crate::prefs::NvidiaIdent;
    use vmmate_store::dlssask::{self, Answer as DlssAnswer};

    let home = std::env::temp_dir().join(format!("vmm-sb-nvoff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();

    dlssask::set(&home, "e1", "C:\\a.exe", DlssAnswer::On).unwrap();
    dlssask::set(&home, "e2", "C:\\b.exe", DlssAnswer::Off).unwrap();
    dlssask::set(&home, "e3", "C:\\c.exe", DlssAnswer::NotNow).unwrap();

    let fake = FakeBackend::new(home.clone(), Scenario::parse("fast"));
    fake.set_nvidia_ident(NvidiaIdent::Auto).unwrap();
    assert_eq!(
        dlssask::get(&home, "e1", "C:\\a.exe"),
        Some(DlssAnswer::On),
        "auto changes no answers"
    );
    fake.set_nvidia_ident(NvidiaIdent::Off).unwrap();
    assert_eq!(
        dlssask::get(&home, "e1", "C:\\a.exe"),
        Some(DlssAnswer::NotNow)
    );
    assert_eq!(
        dlssask::get(&home, "e2", "C:\\b.exe"),
        Some(DlssAnswer::Off)
    );
    assert_eq!(
        dlssask::get(&home, "e3", "C:\\c.exe"),
        Some(DlssAnswer::NotNow)
    );

    // Model re-reads DLSS after successful Off, not after Auto or failed Off.
    let mut a = ready();
    a.update(Msg::Act(Action::SetNvidia(NvidiaIdent::Auto)));
    assert!(!a.update(Msg::NvidiaDone).contains(&Effect::ReadDlss));

    a.update(Msg::Act(Action::SetNvidia(NvidiaIdent::Off)));
    assert!(a.update(Msg::NvidiaDone).contains(&Effect::ReadDlss));

    a.update(Msg::Act(Action::SetNvidia(NvidiaIdent::Off)));
    assert!(
        !a.update(Msg::NvidiaFailed {
            mode: NvidiaIdent::Off,
            previous: Some(NvidiaIdent::Off),
        })
        .contains(&Effect::ReadDlss)
    );

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn webview2_is_not_offered_and_treated_as_unavailable() {
    use std::collections::{BTreeMap, BTreeSet};
    use vmmate_store::consent::Component;

    assert!(!Component::WebView2.offered());
    let pending = vec![PendingRuntime {
        id: "webview2".into(),
        app: "Microsoft Edge WebView2 Runtime".into(),
        bytes: Some(214_000_000),
        unavailable: false,
        not_now: false,
    }];
    let empty = BTreeMap::new();
    let no_skip = BTreeSet::new();
    let plan = plan_open(pending, &empty, &no_skip);
    match plan {
        OpenPlan::Proceed { lacks, notes } => {
            assert!(lacks.is_empty());
            assert_eq!(notes.len(), 1);
            assert!(notes[0].unavailable);
        }
        OpenPlan::NeedConsent(c) => panic!("must not ask for unoffered {c:?}"),
    }

    // parse_runtimes_pending treats "consent": "not-offered" as unavailable too.
    let parsed = crate::cli::parse_runtimes_pending(&serde_json::json!({
        "runtimes_pending": [{
            "runtime": "webview2",
            "app": "Microsoft Edge WebView2 Runtime",
            "consent": "not-offered",
        }]
    }));
    assert_eq!(parsed.len(), 1);
    assert!(parsed[0].unavailable);

    // Setup, notification, menu and pending asks never ask for WebView2.
    let mut a = ready();
    a.update(Msg::Setup(SetupEvent::ConsentNeeded(Component::WebView2)));
    assert!(a.consent_owed.is_none());
    a.update(Msg::ConsentNeeded {
        component: Component::WebView2,
        app: None,
    });
    assert!(a.consent.is_none());
    a.update(Msg::PendingAsks(vmmate_store::asks::Pending {
        components: vec![Component::WebView2],
        dlss: vec![],
        directx: vec![],
    }));
    assert!(a.consent.is_none());
}

#[test]
fn pending_asks_taken_once_when_ready_and_skipped_for_scripted_real_backend() {
    use crate::cli::{CliBackend, Config};
    use crate::prefs::NvidiaIdent;
    use vmmate_store::asks;
    use vmmate_store::consent::{Answer, Component};
    use vmmate_store::dlssask::{self, Answer as DlssAnswer};

    let home = std::env::temp_dir().join(format!("vmm-sb-asks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();

    let g_ask = rec("e1-0", "CyberGame");
    let g_run = rec("e2-0", "RunningGame");
    let g_ans = rec("e3-0", "AnsweredGame");
    let mut g_store = rec("e4-0", "StoreGame");
    g_store.store = Some(StoreRef {
        client: "C:\\Steam\\steam.exe".into(),
        appid: 480,
    });

    // 1. Model does not take before engine_ready(), apps_loaded and running_known.
    let mut m = App::new(Prefs::default(), Path::new("/v"), '.', 0);
    assert!(
        !m.update(Msg::AppsLoaded(vec![g_ask.clone()]))
            .contains(&Effect::TakePendingAsks)
    );
    assert!(
        !m.update(Msg::Running(Some(vec![])))
            .contains(&Effect::TakePendingAsks)
    );
    let fx = m.update(setup_passed());
    assert!(fx.contains(&Effect::TakePendingAsks));
    // Taken at most once per start.
    assert!(
        !m.update(Msg::Running(Some(vec![])))
            .contains(&Effect::TakePendingAsks)
    );

    // 2. Empty file shows nothing at startup.
    let mut h_empty = Headless::new(
        App::new(Prefs::default(), Path::new("/v"), '.', 0),
        Arc::new(FakeBackend::new(home.clone(), Scenario::parse("fast"))),
    );
    h_empty.send(Msg::AppsLoaded(vec![]));
    h_empty.send(setup_passed());
    assert!(h_empty.app.consent.is_none());
    assert!(h_empty.app.dlss_ask.is_none());

    // 3. Headless with a real backend (CliBackend) does NOT take pending-asks.json.
    asks::add_component(&home, Component::VisualCpp).unwrap();
    asks::add_dlss(&home, &g_ask.id).unwrap();
    let real = Arc::new(CliBackend::new(Config {
        bin: PathBuf::from("/nonexistent"),
        home: home.clone(),
        windows_base: "win64".into(),
    }));
    let mut h_real = Headless::new(App::new(Prefs::default(), Path::new("/v"), '.', 0), real);
    h_real.send(Msg::AppsLoaded(vec![g_ask.clone()]));
    h_real.send(Msg::Running(Some(vec![])));
    h_real.send(setup_passed());
    assert!(home.join(asks::FILE).exists(), "real backend must not take");
    assert!(h_real.app.consent.is_none());
    assert!(h_real.app.dlss_ask.is_none());

    // 4. Filtering: asks offered unanswered component and eligible dlss (launch_after=false);
    // skips unoffered, answered, running, store, missing, and dlss under global choice.
    dlssask::set(&home, &g_ans.env, &g_ans.exe, DlssAnswer::NotNow).unwrap();
    let mut a = ready();
    a.apps = vec![g_ask.clone(), g_run.clone(), g_ans.clone(), g_store.clone()];
    a.running.insert(g_run.env.clone());
    a.dlss_answers = dlssask::answers(&home);
    let fx = a.update(Msg::PendingAsks(asks::Pending {
        components: vec![Component::WebView2, Component::VisualCpp],
        dlss: vec![
            "missing-0".into(),
            g_store.id.clone(),
            g_run.id.clone(),
            g_ans.id.clone(),
            g_ask.id.clone(),
        ],
        directx: vec![],
    }));
    assert!(fx.contains(&Effect::OpenWindow));
    assert_eq!(a.consent.as_ref().unwrap().component, Component::VisualCpp);
    let dlss = a.dlss_ask.as_ref().unwrap();
    assert_eq!(dlss.id, g_ask.id);
    assert!(!dlss.launch_after);
    assert!(a.dlss_queue.is_empty());

    // Under a global NVIDIA choice or already-answered consent, nothing is asked.
    let mut b = ready();
    b.apps = vec![g_ask.clone()];
    b.prefs.nvidia_ident = Some(NvidiaIdent::Auto);
    b.consent_answers
        .insert(Component::VisualCpp, Answer::NotNow);
    let fx = b.update(Msg::PendingAsks(asks::Pending {
        components: vec![Component::VisualCpp],
        dlss: vec![g_ask.id.clone()],
        directx: vec![],
    }));
    assert!(fx.is_empty());
    assert!(b.consent.is_none());
    assert!(b.dlss_ask.is_none());

    // AppKit takes the file on either notification and guards scripted real backend.
    let mod_src = include_str!("app/mod.rs");
    assert!(mod_src.contains("vmmate_store::asks::take"));

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn dlss_seen_shows_effective_toggle_under_auto_and_on() {
    use crate::prefs::NvidiaIdent;
    use std::collections::{BTreeMap, BTreeSet};
    use vmmate_store::dlssask::Answer as DlssAnswer;
    use vmmate_store::gamefile;

    let game = rec("e1-0", "CyberGame");
    let mut store_game = rec("e2-0", "StoreGame");
    store_game.store = Some(StoreRef {
        client: "C:\\Steam\\steam.exe".into(),
        appid: 480,
    });
    let key = gamefile::key(&game.env, &game.exe);
    let store_key = gamefile::key(&store_game.env, &store_game.exe);

    let mut a = ready();
    a.apps = vec![game.clone(), store_game.clone()];
    let find_item = |a: &App, idx: usize| -> Option<(String, bool)> {
        view::menu(a)
            .into_iter()
            .find(|e| e.id == MenuId::App(idx))
            .and_then(|e| {
                e.children
                    .into_iter()
                    .find(|c| c.id == MenuId::AppOp(idx, AppOp::ToggleDlss))
            })
            .map(|c| (c.title, c.checked))
    };

    // Seen key with no saved answer shows the item for non-store apps only.
    a.update(Msg::DlssRead {
        answers: Some(BTreeMap::new()),
        seen: BTreeSet::from([key.clone(), store_key]),
    });
    assert_eq!(find_item(&a, 1), None, "store game never shows item");

    // Default (no global choice) and global Off: unchecked; clicking saves On.
    assert_eq!(find_item(&a, 0), Some((copy::APP_OFFER_DLSS.into(), false)));
    let fx = a.update(Msg::Act(Action::App(0, AppOp::ToggleDlss)));
    assert_eq!(
        fx,
        vec![Effect::RecordDlss {
            id: game.id.clone(),
            env: game.env.clone(),
            exe: game.exe.clone(),
            answer: DlssAnswer::On,
        }]
    );

    // Global Auto or On with no answer (or NotNow): checked; clicking saves Off.
    for mode in [NvidiaIdent::Auto, NvidiaIdent::On] {
        a.prefs.nvidia_ident = Some(mode);
        a.dlss_answers = Some(BTreeMap::new());
        assert_eq!(find_item(&a, 0), Some((copy::APP_OFFER_DLSS.into(), true)));
        let fx = a.update(Msg::Act(Action::App(0, AppOp::ToggleDlss)));
        assert_eq!(
            fx,
            vec![Effect::RecordDlss {
                id: game.id.clone(),
                env: game.env.clone(),
                exe: game.exe.clone(),
                answer: DlssAnswer::Off,
            }]
        );

        // NotNow also follows chosen Auto / On.
        a.dlss_answers = Some(BTreeMap::from([(key.clone(), DlssAnswer::NotNow)]));
        assert_eq!(find_item(&a, 0), Some((copy::APP_OFFER_DLSS.into(), true)));
        let fx = a.update(Msg::Act(Action::App(0, AppOp::ToggleDlss)));
        assert_eq!(
            fx,
            vec![Effect::RecordDlss {
                id: game.id.clone(),
                env: game.env.clone(),
                exe: game.exe.clone(),
                answer: DlssAnswer::Off,
            }]
        );

        // Saved Off stays unchecked under Auto / On; clicking saves On.
        a.dlss_answers = Some(BTreeMap::from([(key.clone(), DlssAnswer::Off)]));
        assert_eq!(find_item(&a, 0), Some((copy::APP_OFFER_DLSS.into(), false)));
        let fx = a.update(Msg::Act(Action::App(0, AppOp::ToggleDlss)));
        assert_eq!(
            fx,
            vec![Effect::RecordDlss {
                id: game.id.clone(),
                env: game.env.clone(),
                exe: game.exe.clone(),
                answer: DlssAnswer::On,
            }]
        );
    }
}

#[test]
fn directx_consent_per_game_not_now_agree_menu_and_closed_app_ask() {
    use std::collections::{BTreeMap, BTreeSet};
    use vmmate_store::asks;
    use vmmate_store::consent::{Answer, Component};

    let dx_rt = |not_now| PendingRuntime {
        id: "directx-jun2010".into(),
        app: "Microsoft DirectX End-User Runtimes (June 2010)".into(),
        bytes: Some(100_275_120),
        unavailable: false,
        not_now,
    };

    // 1. parse_runtimes_pending carries "consent": "not-now" into not_now.
    let parsed = crate::cli::parse_runtimes_pending(&serde_json::json!({
        "runtimes_pending": [
            {"runtime": "directx-jun2010", "consent": "needed"},
            {"runtime": "directx-jun2010-x64", "consent": "not-now"},
        ]
    }));
    assert_eq!(parsed.len(), 2);
    assert!(!parsed[0].not_now && !parsed[0].unavailable);
    assert!(parsed[1].not_now && !parsed[1].unavailable);

    // 2. plan_open asks before first start, treats not_now as answered (lacks), and Agreed proceeds.
    let empty = BTreeMap::new();
    let no_skip = BTreeSet::new();
    assert_eq!(
        plan_open(vec![dx_rt(false)], &empty, &no_skip),
        OpenPlan::NeedConsent(Component::DirectX)
    );
    assert_eq!(
        plan_open(vec![dx_rt(true)], &empty, &no_skip),
        OpenPlan::Proceed {
            lacks: vec![Component::DirectX],
            notes: vec![],
        }
    );
    let mut agreed = BTreeMap::new();
    agreed.insert(Component::DirectX, Answer::Agreed);
    assert_eq!(
        plan_open(vec![dx_rt(true)], &agreed, &no_skip),
        OpenPlan::Proceed {
            lacks: vec![],
            notes: vec![dx_rt(true)],
        }
    );

    // 3. Startup / setup never asks for DirectX.
    let mut setup_app = ready();
    setup_app.update(Msg::Setup(SetupEvent::ConsentNeeded(Component::DirectX)));
    assert!(setup_app.consent_owed.is_none());

    // 4. Asked before first start; Not Now for game A records per game, starts A, and does NOT
    // affect game B.
    let game_a = rec("e1-0", "Orbiter");
    let game_b = rec("e2-0", "FlightSim");
    let game_c = rec("e3-0", "RaceSim");
    let mut a = ready();
    a.apps = vec![game_a.clone(), game_b.clone(), game_c.clone()];
    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    let fx = a.update(Msg::ConsentNeeded {
        component: Component::DirectX,
        app: Some(game_a.id.clone()),
    });
    assert!(fx.contains(&Effect::AskConsent(Component::DirectX)));
    let t = texts(&a);
    assert!(
        t.contains("Orbiter uses effects that need the Microsoft DirectX Runtime (June 2010)."),
        "{t}"
    );
    assert!(t.contains("install it for this game"), "{t}");
    assert!(t.contains(copy::CONSENT_DIRECTX_TERMS_NOTE), "{t}");

    let fx = a.update(Msg::Act(Action::ConsentNotNow));
    assert_eq!(
        fx,
        vec![Effect::RecordDirectXNotNow(vec![(
            game_a.env.clone(),
            game_a.exe.clone()
        )])]
    );
    let fx = a.update(Msg::ConsentRecorded {
        component: Component::DirectX,
        result: Ok(Answer::NotNow),
    });
    assert!(a.consent.is_none());
    assert!(!a.consent_answers.contains_key(&Component::DirectX));
    assert!(fx.contains(&Effect::OpenApp(game_a.clone())));
    assert!(!fx.contains(&Effect::BuildVcLayer));

    // A stale ConsentNeeded for game A after Not Now is treated as settled (opens, no re-prompt),
    // while the later menu route (Microsoft Components…) still asks for DirectX.
    let fx = a.update(Msg::ConsentNeeded {
        component: Component::DirectX,
        app: Some(game_a.id.clone()),
    });
    assert!(a.consent.is_none());
    assert!(!fx.contains(&Effect::AskConsent(Component::DirectX)));
    assert!(fx.contains(&Effect::ReadConsent));
    assert!(fx.contains(&Effect::OpenApp(game_a.clone())));
    a.busy.remove(&game_a.id);

    a.consent_answers
        .insert(Component::VisualCpp, Answer::Agreed);
    let fx = a.update(Msg::Act(Action::Components));
    assert!(fx.contains(&Effect::AskConsent(Component::DirectX)));
    assert_eq!(a.consent.as_ref().unwrap().component, Component::DirectX);
    let fx = a.update(Msg::Act(Action::ConsentNotNow));
    assert!(fx.is_empty());
    assert!(a.consent.is_none());

    // Game B is NOT affected by game A's Not Now.
    a.update(Msg::Act(Action::App(1, AppOp::Open)));
    let fx = a.update(Msg::ConsentNeeded {
        component: Component::DirectX,
        app: Some(game_b.id.clone()),
    });
    assert!(fx.contains(&Effect::AskConsent(Component::DirectX)));
    assert_eq!(a.consent.as_ref().unwrap().component, Component::DirectX);

    // ConsentSkipped for DirectX skips only the waiting game (B), never C or consent_skipped.
    let fx = a.update(Msg::ConsentSkipped(Component::DirectX));
    assert!(!a.consent_skipped.contains(&Component::DirectX));
    assert!(a.directx_skipped.contains(&game_b.id));
    assert!(fx.contains(&Effect::OpenApp(game_b.clone())));

    a.update(Msg::Act(Action::App(2, AppOp::Open)));
    let fx = a.update(Msg::ConsentNeeded {
        component: Component::DirectX,
        app: Some(game_c.id.clone()),
    });
    assert!(fx.contains(&Effect::AskConsent(Component::DirectX)));

    // 5. Agree starts the waiting game (and two waiting games share one answer).
    let mut two = ready();
    two.apps = vec![game_a.clone(), game_b.clone()];
    two.update(Msg::ConsentNeeded {
        component: Component::DirectX,
        app: Some(game_a.id.clone()),
    });
    two.update(Msg::ConsentNeeded {
        component: Component::DirectX,
        app: Some(game_b.id.clone()),
    });
    assert_eq!(
        two.consent.as_ref().unwrap().waiting,
        vec![game_a.id.clone(), game_b.id.clone()]
    );
    assert_eq!(
        two.update(Msg::Act(Action::ConsentAgree)),
        vec![Effect::RecordConsent {
            component: Component::DirectX,
            answer: Answer::Agreed,
        }]
    );
    let fx = two.update(Msg::ConsentRecorded {
        component: Component::DirectX,
        result: Ok(Answer::Agreed),
    });
    assert_eq!(
        two.consent_answers.get(&Component::DirectX),
        Some(&Answer::Agreed)
    );
    assert!(fx.contains(&Effect::OpenApp(game_a.clone())));
    assert!(fx.contains(&Effect::OpenApp(game_b.clone())));
    assert!(!fx.contains(&Effect::BuildVcLayer));

    // 6. Menu Not Now writes nothing, closes the screen, and keeps the menu item.
    let mut menu = ready();
    menu.consent_answers
        .insert(Component::VisualCpp, Answer::Agreed);
    menu.update(Msg::Act(Action::Components));
    assert_eq!(menu.consent.as_ref().unwrap().component, Component::DirectX);
    let mt = texts(&menu);
    assert!(mt.contains("install it for games that need it"), "{mt}");
    let fx = menu.update(Msg::Act(Action::ConsentNotNow));
    assert!(
        !fx.iter().any(|e| matches!(
            e,
            Effect::RecordConsent { .. } | Effect::RecordDirectXNotNow(_)
        )),
        "menu Not Now must write nothing: {fx:?}"
    );
    assert!(menu.consent.is_none());
    assert!(view::menu(&menu).iter().any(|e| e.id == MenuId::Components));

    // 7. Closed-app ask end to end: asks::add_directx + TakePendingAsks in Headless with the fake
    // backend consumes pending-asks.json, reaches the DirectX prompt without launching the app,
    // and Not Now records per game WITHOUT starting the app afterwards.
    let home = std::env::temp_dir().join(format!("vmm-sb-dx-asks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend::new(
        home.clone(),
        Scenario::parse("fast,directx"),
    ));
    asks::add_directx(&home, &game_a.id).unwrap();
    assert!(home.join(asks::FILE).exists());
    let mut h_take = Headless::new(
        App::new(Prefs::default(), Path::new("/v"), '.', 0),
        Arc::clone(&backend),
    );
    h_take.send(Msg::AppsLoaded(vec![game_a.clone()]));
    h_take.send(Msg::Running(Some(vec![])));
    h_take.send(setup_passed());
    assert!(
        !home.join(asks::FILE).exists(),
        "TakePendingAsks must consume file"
    );
    assert!(
        h_take.app.directx_skipped.contains(&game_a.id),
        "DirectX ask must reach AskConsent with game_a attached"
    );
    assert!(h_take.app.directx_notify_apps.is_empty());
    assert!(h_take.app.consent.is_none());
    assert!(
        !h_take.app.busy.contains_key(&game_a.id),
        "closed-app DirectX ask must not relaunch the app"
    );

    let mut closed = ready();
    closed.apps = vec![game_a.clone()];
    let mut h = Headless::new(closed, Arc::clone(&backend));
    h.app
        .consent_answers
        .insert(Component::VisualCpp, Answer::Agreed);
    h.app.directx_notify_apps.push(game_a.id.clone());
    h.app.consent = Some(Consent {
        component: Component::DirectX,
        waiting: vec![],
    });
    h.send(Msg::Act(Action::ConsentNotNow));
    assert!(h.app.consent.is_none());
    assert!(
        vmmate_store::dxgames::not_now(&home)
            .contains(&vmmate_store::gamefile::key(&game_a.env, &game_a.exe)),
        "closed-app DirectX Not Now must record the attached game"
    );
    assert!(
        !h.app.busy.contains_key(&game_a.id),
        "closed-app DirectX ask must not relaunch the app"
    );

    // Once recorded in component-games.json, another closed-app ask for game A is filtered out on
    // TakePendingAsks (DirectXGamesRead loads it before PendingAsks).
    asks::add_directx(&home, &game_a.id).unwrap();
    let mut h_after = Headless::new(App::new(Prefs::default(), Path::new("/v"), '.', 0), backend);
    h_after.send(Msg::AppsLoaded(vec![game_a.clone()]));
    h_after.send(Msg::Running(Some(vec![])));
    h_after.send(setup_passed());
    assert!(!home.join(asks::FILE).exists());
    assert!(
        h_after
            .app
            .directx_not_now
            .contains(&vmmate_store::gamefile::key(&game_a.env, &game_a.exe))
    );
    assert!(
        h_after.app.directx_skipped.is_empty(),
        "already-NotNow game must not be asked again"
    );

    // Pure PendingAsks flow attaches directx app id without putting it in waiting.
    let mut p_app = ready();
    p_app.apps = vec![game_a.clone()];
    let fx = p_app.update(Msg::PendingAsks(asks::Pending {
        components: vec![],
        dlss: vec![],
        directx: vec![game_a.id.clone()],
    }));
    assert!(fx.contains(&Effect::AskConsent(Component::DirectX)));
    assert_eq!(
        p_app.consent.as_ref().unwrap().component,
        Component::DirectX
    );
    assert!(p_app.consent.as_ref().unwrap().waiting.is_empty());
    assert_eq!(p_app.directx_notify_apps, vec![game_a.id.clone()]);
    let pt = texts(&p_app);
    assert!(pt.contains("Orbiter uses effects that need"), "{pt}");
    assert!(pt.contains("install it for games that need it"), "{pt}");
    let fx = p_app.update(Msg::Act(Action::ConsentNotNow));
    assert_eq!(
        fx,
        vec![Effect::RecordDirectXNotNow(vec![(
            game_a.env.clone(),
            game_a.exe.clone()
        )])]
    );
    let fx = p_app.update(Msg::ConsentRecorded {
        component: Component::DirectX,
        result: Ok(Answer::NotNow),
    });
    assert!(
        !fx.iter().any(|e| matches!(e, Effect::OpenApp(_))),
        "PendingAsks must not launch the app afterwards: {fx:?}"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// "Not Now" on the DirectX question is for the game it names; the next game is asked by name.
#[test]
fn directx_not_now_counts_only_for_the_named_game() {
    use vmmate_store::consent::{Answer, Component};
    let (g1, g2, g3) = (
        rec("e1-0", "Orbiter"),
        rec("e2-0", "FlightSim"),
        rec("e3-0", "RaceSim"),
    );
    let key = |a: &AppRecord| vmmate_store::gamefile::key(&a.env, &a.exe);
    let mut a = ready();
    a.apps = vec![g1.clone(), g2.clone(), g3.clone()];
    for g in [&g1, &g2] {
        a.update(Msg::ConsentNeeded {
            component: Component::DirectX,
            app: Some(g.id.clone()),
        });
    }
    // opened from Applications: it runs already and is only asked about
    a.update(Msg::DirectXConsentNotified(g3.id.clone()));

    for (g, next) in [(&g1, Some(&g2)), (&g2, Some(&g3)), (&g3, None)] {
        assert!(texts(&a).contains(&format!("{} uses effects", g.name)));
        assert_eq!(
            a.update(Msg::Act(Action::ConsentNotNow)),
            vec![Effect::RecordDirectXNotNow(vec![(
                g.env.clone(),
                g.exe.clone()
            )])]
        );
        let fx = a.update(Msg::ConsentRecorded {
            component: Component::DirectX,
            result: Ok(Answer::NotNow),
        });
        assert!(a.directx_not_now.contains(&key(g)));
        let opened: Vec<_> = fx
            .iter()
            .filter(|e| matches!(e, Effect::OpenApp(_)))
            .collect();
        if g.id == g3.id {
            assert!(opened.is_empty(), "{fx:?}");
        } else {
            assert_eq!(opened, [&Effect::OpenApp(g.clone())]);
        }
        match next {
            Some(n) => {
                assert!(!a.directx_not_now.contains(&key(n)));
                assert!(fx.contains(&Effect::AskConsent(Component::DirectX)));
                assert!(fx.contains(&Effect::OpenWindow));
            }
            None => assert!(a.consent.is_none()),
        }
    }
    assert!(!a.consent_answers.contains_key(&Component::DirectX));
}

/// A "Not Now" that can't be saved still starts the game, without the runtime; a damaged answers
/// file is replaced and never read as a yes.
#[test]
fn directx_not_now_starts_the_game_whatever_the_answers_file_is() {
    use std::os::unix::fs::PermissionsExt;
    use vmmate_store::consent::{Answer, Component};
    let home = std::env::temp_dir().join(format!("vmm-sb-dxbad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let file = home.join(vmmate_store::dxgames::FILE);
    std::fs::write(&file, b"not json").unwrap();
    let g = rec("e1-0", "Orbiter");

    let r = vmmate_store::dxgames::record_not_now(&home, &[(&g.env, &g.exe)]);
    assert!(matches!(
        directx_not_now_saved(r),
        Msg::ConsentRecorded {
            component: Component::DirectX,
            result: Ok(Answer::NotNow)
        }
    ));
    assert_eq!(vmmate_store::dxgames::not_now(&home).len(), 1);
    assert!(!vmmate_store::consent::agreed(&home, Component::DirectX));

    std::fs::write(&file, b"not json").unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o500)).unwrap();
    let r = vmmate_store::dxgames::record_not_now(&home, &[(&g.env, &g.exe)]);
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let unsaved = directx_not_now_saved(r);
    assert_eq!(unsaved, Msg::DirectXNotNowUnsaved);

    let mut a = ready();
    a.apps = vec![g.clone()];
    a.update(Msg::ConsentNeeded {
        component: Component::DirectX,
        app: Some(g.id.clone()),
    });
    let fx = a.update(unsaved);
    assert!(fx.contains(&Effect::OpenApp(g.clone())));
    assert!(a.consent.is_none());
    // that Open goes on without the runtime, and no yes was made up
    assert!(a.directx_skipped.contains(&g.id));
    assert!(!a.consent_answers.contains_key(&Component::DirectX));
    let _ = std::fs::remove_dir_all(&home);
}

/// The row's one visible button is the action that helps in the app's current state.
#[test]
fn row_button_follows_the_state_of_the_app() {
    let primary = |a: &App| {
        view::screen(a)
            .els
            .into_iter()
            .find_map(|e| match e {
                El::AppList(rows) => rows.into_iter().next(),
                _ => None,
            })
            .map(|r| (r.primary.action, r.primary.title, r.primary.enabled))
            .expect("an app row")
    };
    let mut a = opening_with_runtime();
    assert_eq!(
        primary(&a),
        (Action::App(0, AppOp::CancelSetup), "Cancel".into(), true)
    );
    a.update(Msg::Act(Action::App(0, AppOp::CancelSetup)));
    assert!(!primary(&a).2, "no second Cancel");

    let mut a = ready();
    a.apps = vec![rec("e1-0", "PuTTY")];
    assert_eq!(primary(&a).0, Action::App(0, AppOp::Open));
    a.asking.insert("e1-0".into());
    assert_eq!(
        primary(&a),
        (
            Action::App(0, AppOp::ForceStop),
            copy::ROW_FORCE_QUIT.into(),
            true
        )
    );
}

/// A command from an open menu reaches the app the menu showed, or nobody, after the list changed.
#[test]
fn a_menu_command_keeps_its_app_when_the_list_changes() {
    let mut a = ready();
    a.apps = vec![
        rec("e1-0", "PuTTY"),
        rec("e2-0", "Pidgin"),
        rec("e3-0", "GIMP"),
    ];
    let offered = |a: &App, app: usize, op: AppOp| {
        view::menu(a)
            .into_iter()
            .find(|m| m.id == view::MenuId::App(app))
            .and_then(|m| {
                m.children
                    .into_iter()
                    .find(|c| c.id == view::MenuId::AppOp(app, op))
            })
            .and_then(|c| c.app)
            .expect("the item knows its app")
    };
    let id = offered(&a, 1, AppOp::Open);
    let gone = offered(&a, 0, AppOp::Open);
    a.apps.remove(0);
    let row_ids: Vec<String> = view::screen(&a)
        .els
        .into_iter()
        .find_map(|e| match e {
            El::AppList(rows) => Some(rows.into_iter().map(|r| r.id).collect()),
            _ => None,
        })
        .expect("app list");
    assert_eq!(row_ids, ["e2-0", "e3-0"]);
    let fx = a.update(Msg::AppMenu {
        id: gone,
        op: AppOp::Open,
    });
    assert!(fx.is_empty() && a.busy.is_empty(), "a removed app: nothing");
    a.update(Msg::AppMenu {
        id,
        op: AppOp::Open,
    });
    assert!(a.busy.contains_key("e2-0") && a.busy.len() == 1);
}

/// An app's name comes from the installer: what is shown is one short line that reads as written.
#[test]
fn app_names_are_cleaned_where_they_come_in() {
    let name = |n: &str| {
        crate::cli::parse_install(
            &serde_json::json!({"result": {"env": "e1", "kind": "program",
            "apps": [{"name": n, "exe": "C:\\Apps\\putty.exe"}]}}),
        )
        .unwrap()
        .apps[0]
            .name
            .clone()
    };
    assert_eq!(name("PuTTY"), "PuTTY");
    assert_eq!(name("Büro 日本 \u{1f600}"), "Büro 日本 \u{1f600}");
    assert_eq!(name("Pu\nTTY\u{202e}exe\u{7}"), "Pu TTYexe");
    assert_eq!(name(&"x".repeat(500)).chars().count(), 64);
    assert_eq!(name("\u{200b}\n"), "putty.exe");
}

#[test]
fn background_app_opens_normally_offers_quit_and_force_quit_after_background_stop() {
    let mut a = ready();
    let app = rec("e1-0", "Pidgin");
    a.update(Msg::AppsLoaded(vec![app.clone()]));
    a.update(Msg::Running(Some(vec![])));
    a.update(Msg::Background(Some(vec!["e1".into(), "other".into()])));
    assert_eq!(a.background.len(), 1, "only our apps' environments");
    assert!(!a.app_running(&app), "background app is not running");
    assert_eq!(
        a.next_wake(),
        Some(POLL_MS),
        "keeps polling while background is non-empty"
    );

    // Menu offers Quit for a background app, and Open starts it rather than ShowApp.
    let ops = view::app_ops(&a, 0);
    assert!(
        ops.iter().any(|(op, _, on)| *op == AppOp::Stop && *on),
        "Quit enabled for background app: {ops:?}"
    );
    assert!(
        !ops.iter().any(|(op, ..)| *op == AppOp::ForceStop),
        "Force Quit not offered before a Quit attempt"
    );
    let fx_open = a.update(Msg::Act(Action::App(0, AppOp::Open)));
    assert_eq!(fx_open, vec![Effect::OpenApp(app.clone())]);
    // Finish the open (back to background after a Quit attempt below).
    a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Ok(AppOpDone::Opened(vec![])),
    });

    // Quit ends with Stopped::Background: no ShowApp, enters asking, announces and shows names.
    a.update(Msg::Act(Action::App(0, AppOp::Stop)));
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Stop,
        result: Ok(AppOpDone::Stopped(Stopped::Background(vec![
            "a.exe".into(),
            "b.exe".into(),
        ]))),
    });
    let expected =
        "Pidgin's windows are closed. Still running: a.exe, b.exe. Choose Force Quit to end it.";
    assert!(
        !fx.iter().any(|e| matches!(e, Effect::ShowApp(_))),
        "no ShowApp for background leftovers: {fx:?}"
    );
    assert_eq!(fx, vec![Effect::Announce(expected.into())]);
    assert!(a.asking.contains("e1-0"));
    assert!(texts(&a).contains(expected), "{}", texts(&a));
    assert!(
        view::app_ops(&a, 0)
            .iter()
            .any(|(op, _, on)| *op == AppOp::ForceStop && *on)
    );

    // Subsequent polls keep `asking` while the environment stays in `background`, and clear it
    // once `background` empties.
    a.update(Msg::Running(Some(vec![])));
    a.update(Msg::Background(Some(vec!["e1".into()])));
    assert!(a.asking.contains("e1-0"));
    assert_eq!(a.next_wake(), Some(POLL_MS));
    a.update(Msg::Running(Some(vec![])));
    a.update(Msg::Background(Some(vec![])));
    assert!(a.asking.is_empty());
    assert!(a.asking_bg.is_empty());
    assert_eq!(a.next_wake(), None);
}

#[test]
fn asking_survives_running_to_background_and_drops_bg_note_when_window_returns() {
    let mut a = ready();
    let app = rec("e1-0", "Pidgin");
    a.update(Msg::AppsLoaded(vec![app.clone()]));
    a.update(Msg::Running(Some(vec!["e1".into()])));
    a.update(Msg::Background(Some(vec![])));

    a.update(Msg::Act(Action::App(0, AppOp::Stop)));
    a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Stop,
        result: Ok(AppOpDone::Stopped(Stopped::Asking)),
    });
    assert!(a.asking.contains("e1-0"));

    // Leaving `running` keeps `asking` until `Msg::Background` arrives.
    a.update(Msg::Running(Some(vec![])));
    assert!(a.asking.contains("e1-0"));
    a.update(Msg::Background(Some(vec!["e1".into()])));
    assert!(a.asking.contains("e1-0"));
    assert!(a.app_background(&app));

    // When `Msg::Background(Some([]))` arrives without it, the app really quit.
    a.update(Msg::Running(Some(vec![])));
    a.update(Msg::Background(Some(vec![])));
    assert!(a.asking.is_empty());

    // A window returning drops the "windows are closed" note while keeping Force Quit.
    a.update(Msg::Act(Action::App(0, AppOp::Stop)));
    a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Stop,
        result: Ok(AppOpDone::Stopped(Stopped::Background(vec![
            "bg.exe".into(),
        ]))),
    });
    assert!(a.asking.contains("e1-0"));
    assert!(a.asking_bg.contains_key("e1-0"));

    a.update(Msg::Running(Some(vec!["e1".into()])));
    assert!(a.asking_bg.is_empty());
    assert!(a.asking.contains("e1-0"));
    assert!(a.app_running(&app));
    assert!(!a.app_background(&app));
    assert!(texts(&a).contains(copy::APP_ASKING), "{}", texts(&a));
    assert!(!texts(&a).contains("windows are closed"), "{}", texts(&a));
    assert!(
        view::app_ops(&a, 0)
            .iter()
            .any(|(op, _, on)| *op == AppOp::ForceStop && *on)
    );
    a.update(Msg::Background(Some(vec![])));
    assert!(a.asking.contains("e1-0"));
}

#[test]
fn failed_open_plans_a_poll_so_leftovers_enable_quit() {
    let mut a = ready();
    let app = rec("e1-0", "Pidgin");
    a.update(Msg::AppsLoaded(vec![app.clone()]));
    a.update(Msg::Running(Some(vec![])));
    a.update(Msg::Background(Some(vec![])));
    assert_eq!(a.next_wake(), None);
    assert!(
        !view::app_ops(&a, 0)
            .iter()
            .any(|(op, _, on)| *op == AppOp::Stop && *on)
    );

    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err("the starter ended with code 0, no window found".into()),
    });
    assert!(
        fx.iter().any(|e| matches!(e, Effect::AlertDetails { .. })),
        "{fx:?}"
    );
    assert_eq!(a.next_wake(), Some(POLL_MS));

    let now = a.now_ms + POLL_MS;
    assert_eq!(a.update(Msg::Tick(now)), vec![Effect::PollRunning]);
    a.update(Msg::Running(Some(vec![])));
    a.update(Msg::Background(Some(vec!["e1".into()])));
    assert!(a.app_background(&app));
    assert!(
        view::app_ops(&a, 0)
            .iter()
            .any(|(op, _, on)| *op == AppOp::Stop && *on)
    );
}

#[test]
fn a_waiting_dlss_question_keeps_the_poll_after_a_failed_status() {
    let game = rec("e1-0", "CyberGame");
    let mut a = ready();
    a.update(Msg::AppsLoaded(vec![game.clone()]));
    a.polling = true;
    a.update(Msg::DlssOfferPosted(game.id.clone()));
    a.update(Msg::Running(None));
    a.update(Msg::Background(None));
    assert!(a.dlss_deferred.contains_key(&game.id));
    assert!(a.poll_at_ms.is_some());
}

// ---- Files opened from the Finder ----

fn opened(p: &str) -> crate::apps::OpenedFile {
    crate::apps::OpenedFile {
        path: p.into(),
        dev: 1,
        ino: 2,
        size: 3,
        modified: 4,
        downloaded: false,
    }
}

fn open_files(a: &mut App, files: &[&str]) -> Vec<Effect> {
    a.update(Msg::FilesOpened {
        files: files.iter().map(|p| opened(p)).collect(),
        other: 0,
    })
}

fn asked(fx: &[Effect]) -> Vec<(String, usize)> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::AskOpened { file, more } => Some((file.path.display().to_string(), *more)),
            _ => None,
        })
        .collect()
}

fn alerts(fx: &[Effect]) -> Vec<&str> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::OpenedNotice(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

/// The notice on screen was read.
fn read(a: &mut App) -> Vec<Effect> {
    a.update(Msg::OpenedNoticed { shown: true })
}

/// Nothing is read or started for a file.
fn harmless(fx: &[Effect]) -> bool {
    !fx.iter().any(|e| {
        matches!(
            e,
            Effect::CheckWillRun { .. } | Effect::StartInstall(_) | Effect::OpenApp(_)
        )
    })
}

fn ready_with(apps: Vec<AppRecord>) -> App {
    let mut a = ready();
    a.update(Msg::AppsLoaded(apps));
    a
}

fn done(a: &mut App, app: &AppRecord, program: bool) -> Vec<Effect> {
    a.update(Msg::InstallDone(Ok(Installed {
        apps: vec![app.clone()],
        program,
        signed_in: false,
    })))
}

#[test]
fn a_file_opened_from_the_finder_is_only_installed_after_its_question() {
    let mut a = ready_with(vec![]);
    let fx = open_files(&mut a, &["/d/setup.exe"]);
    assert_eq!(asked(&fx), [("/d/setup.exe".to_string(), 0)]);
    assert!(harmless(&fx));
    assert!(a.install.is_none());
    // the same file opened again while its question is open: still one question
    assert_eq!(open_files(&mut a, &["/d/setup.exe"]), vec![]);
    let fx = a.update(Msg::OpenedAnswer(
        opened("/d/setup.exe"),
        OpenedAnswer::Cancel,
    ));
    assert_eq!(fx, vec![]);
    assert!(a.install.is_none() && a.opened.is_empty());

    // Open while VMMate's data is being removed or VMMate quits: nothing starts
    for quit in [false, true] {
        let mut b = ready_with(vec![]);
        open_files(&mut b, &["/d/setup.exe"]);
        b.removing_data = !quit;
        b.quit_pending = quit;
        let fx = b.update(Msg::OpenedAnswer(
            opened("/d/setup.exe"),
            OpenedAnswer::Open,
        ));
        assert!(harmless(&fx));
        assert!(b.install.is_none() && b.opened.is_empty());
    }

    open_files(&mut a, &["/d/setup.exe"]);
    let fx = a.update(Msg::OpenedAnswer(
        opened("/d/setup.exe"),
        OpenedAnswer::Open,
    ));
    // the way of "Install Windows App…": "Will it run?" first
    assert!(fx.contains(&Effect::CheckWillRun {
        pick: a.install_pick,
        path: "/d/setup.exe".into()
    }));
    assert!(!fx.iter().any(|e| matches!(e, Effect::StartInstall(_))));
    assert_eq!(a.opened_agreed, Some(opened("/d/setup.exe")));
    // and once more while it installs: nothing new
    assert_eq!(open_files(&mut a, &["/d/setup.exe"]), vec![]);
}

#[test]
fn a_file_that_starts_vmmate_waits_for_setup_and_the_question_in_the_window() {
    // first start: said once, asked when setup is done
    let mut a = App::new(Prefs::default(), Path::new("/a/vmmate"), '.', 1_000);
    a.update(Msg::Launched);
    a.update(Msg::AppsLoaded(vec![]));
    let fx = open_files(&mut a, &["/d/a.exe"]);
    assert_eq!(alerts(&fx), [copy::opened_waits_setup("a.exe")]);
    assert!(fx.contains(&Effect::OpenWindow));
    assert!(harmless(&fx) && asked(&fx).is_empty());
    assert_eq!(read(&mut a), vec![]);
    let fx = a.update(Msg::Preflight(Preflight::default()));
    assert!(alerts(&fx).is_empty() && asked(&fx).is_empty());
    a.consent = Some(Consent {
        component: vmmate_store::consent::Component::VisualCpp,
        waiting: vec![],
    });
    let fx = a.update(setup_passed());
    assert!(asked(&fx).is_empty(), "the window asks something first");
    a.consent = None;
    let fx = a.update(Msg::Tick(2_000));
    assert_eq!(asked(&fx), [("/d/a.exe".to_string(), 0)]);

    // an ordinary start: no message; a file from before the app list is read waits for it
    let prefs = Prefs {
        launched: true,
        setup_done: true,
        ..Prefs::default()
    };
    let mut a = App::new(prefs, Path::new("/a/vmmate"), '.', 1_000);
    a.update(Msg::Launched);
    assert_eq!(open_files(&mut a, &["/d/a.exe"]), vec![]);
    a.update(Msg::Preflight(Preflight::default()));
    assert!(asked(&a.update(setup_passed())).is_empty());
    let fx = a.update(Msg::AppsLoaded(vec![]));
    assert_eq!(asked(&fx), [("/d/a.exe".to_string(), 0)]);

    // setup that needs the person: said, and kept
    let mut a = ready_with(vec![]);
    a.setup = Setup::SelfTestFailed {
        diagnostics: String::new(),
    };
    let fx = open_files(&mut a, &["/d/a.exe"]);
    assert_eq!(alerts(&fx), [copy::opened_waits_setup("a.exe")]);
    assert_eq!(a.opened.len(), 1);
}

#[test]
fn several_files_are_asked_about_one_at_a_time() {
    let mut a = ready_with(vec![]);
    let names: Vec<String> = (0..OPENED_MAX + 3).map(|i| format!("/d/{i}.exe")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let fx = open_files(&mut a, &refs);
    assert_eq!(alerts(&fx), [copy::opened_too_many(OPENED_MAX)]);
    assert!(asked(&fx).is_empty(), "one alert at a time");
    assert_eq!(
        asked(&read(&mut a)),
        [("/d/0.exe".to_string(), OPENED_MAX - 1)]
    );
    let fx = a.update(Msg::OpenedAnswer(opened("/d/0.exe"), OpenedAnswer::Cancel));
    assert_eq!(asked(&fx), [("/d/1.exe".to_string(), OPENED_MAX - 2)]);
    // the next one waits until this one is installed
    let fx = a.update(Msg::OpenedAnswer(opened("/d/1.exe"), OpenedAnswer::Open));
    assert!(asked(&fx).is_empty());
    let fx = done(&mut a, &rec("e1-0", "One"), false);
    assert_eq!(asked(&fx), [("/d/2.exe".to_string(), OPENED_MAX - 3)]);
    let fx = a.update(Msg::OpenedAnswer(
        opened("/d/2.exe"),
        OpenedAnswer::CancelAll,
    ));
    assert!(asked(&fx).is_empty() && a.opened.is_empty());

    // other kinds of files: one message
    let fx = a.update(Msg::FilesOpened {
        files: vec![],
        other: 4,
    });
    assert_eq!(fx, vec![Effect::OpenedNotice(copy::OPENED_OTHER.into())]);
}

#[test]
fn a_file_waits_for_an_install_and_is_refused_during_an_update() {
    let mut a = ready_with(vec![]);
    pick_checked(&mut a, "/d/first.exe".into());
    let fx = open_files(&mut a, &["/d/second.msi"]);
    assert_eq!(alerts(&fx), [copy::opened_waits_install("second.msi")]);
    assert!(asked(&fx).is_empty() && harmless(&fx));
    assert_eq!(read(&mut a), vec![]);
    let fx = a.update(Msg::InstallDone(Err(InstallError::NothingInstalled)));
    assert_eq!(asked(&fx), [("/d/second.msi".to_string(), 0)]);
    // an install that began while the question was open goes first
    a.update(Msg::InstallFile("/d/third.exe".into()));
    let fx = a.update(Msg::OpenedAnswer(
        opened("/d/second.msi"),
        OpenedAnswer::Open,
    ));
    assert_eq!(fx, vec![]);
    assert_eq!(a.install.as_ref().unwrap().name, "third.exe");
    assert_eq!(a.opened.len(), 1);

    let mut a = ready_with(vec![]);
    a.updating = Some(UpdateStep::Verifying);
    let fx = open_files(&mut a, &["/d/a.exe"]);
    assert_eq!(fx, vec![Effect::OpenedNotice(copy::OPENED_UPDATING.into())]);
    assert!(a.opened.is_empty());
}

#[test]
fn a_file_question_never_covers_another_question() {
    let mut a = ready_with(vec![]);
    open_files(&mut a, &["/d/a.exe"]);
    let fx = a.update(Msg::OpenedAnswer(opened("/d/a.exe"), OpenedAnswer::Later));
    assert_eq!(fx, vec![]);
    assert!(a.next_wake().is_some_and(|w| w <= OPENED_RETRY_MS));
    let now = a.now_ms + OPENED_RETRY_MS;
    let fx = a.update(Msg::Tick(now));
    assert_eq!(asked(&fx), [("/d/a.exe".to_string(), 0)]);
}

#[test]
fn notices_about_opened_files_never_pile_up() {
    let wrong = || Msg::FilesOpened {
        files: vec![],
        other: 1,
    };
    // a hundred files of a wrong kind: one notice
    let mut a = ready_with(vec![]);
    let fx: Vec<Effect> = (0..100).flat_map(|_| a.update(wrong())).collect();
    assert_eq!(alerts(&fx), [copy::OPENED_OTHER]);
    assert_eq!(read(&mut a), vec![]);

    // while a file's question is open it waits, and then comes once
    open_files(&mut a, &["/d/a.exe"]);
    let fx: Vec<Effect> = (0..100).flat_map(|_| a.update(wrong())).collect();
    assert_eq!(fx, vec![]);
    let fx = a.update(Msg::OpenedAnswer(opened("/d/a.exe"), OpenedAnswer::Cancel));
    assert_eq!(alerts(&fx), [copy::OPENED_OTHER]);

    // another question of VMMate's is on screen: tried again later, still one
    let fx = a.update(Msg::OpenedNoticed { shown: false });
    assert_eq!(fx, vec![]);
    let fx: Vec<Effect> = (0..100).flat_map(|_| a.update(wrong())).collect();
    assert_eq!(fx, vec![]);
    let now = a.now_ms + OPENED_RETRY_MS;
    assert_eq!(alerts(&a.update(Msg::Tick(now))), [copy::OPENED_OTHER]);
}

#[test]
fn a_cancelled_check_forgets_what_was_agreed_to() {
    let mut a = ready_with(vec![]);
    open_files(&mut a, &["/d/a.exe"]);
    a.update(Msg::OpenedAnswer(opened("/d/a.exe"), OpenedAnswer::Open));
    assert!(a.opened_agreed.is_some());
    a.update(Msg::Act(Action::CancelInstall));
    assert!(a.install.is_none() && a.opened_agreed.is_none());
}

#[test]
fn only_the_file_the_person_agreed_to_is_staged() {
    use crate::apps::{NotStaged, opened_file, stage_agreed, unstage};
    let d = std::env::temp_dir().join(format!("vmm-sb-agreed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let home = d.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let left = || std::fs::read_dir(home.join("tmp")).map_or(0, Iterator::count);
    let f = d.join("a.exe");
    std::fs::write(&f, b"MZ one").unwrap();
    let agreed = opened_file(&f).unwrap();

    let (staged, from) = stage_agreed(&home, &agreed.path, Some(&agreed)).unwrap();
    assert_eq!(std::fs::read(&staged).unwrap(), b"MZ one");
    assert_eq!(from, Some(agreed.clone()));
    unstage(&staged);

    // another file under its name, of the same size: not installed, and what is there is told
    let g = d.join("b.exe");
    std::fs::write(&g, b"MZ two").unwrap();
    std::fs::rename(&g, &f).unwrap();
    assert_eq!(
        stage_agreed(&home, &agreed.path, Some(&agreed)),
        Err(NotStaged::Changed(opened_file(&f)))
    );
    assert_eq!(left(), 0, "nothing is kept");
    // picked in VMMate: as it is
    let (staged, _) = stage_agreed(&home, &f, None).unwrap();
    unstage(&staged);
    // gone
    std::fs::remove_file(&f).unwrap();
    assert!(matches!(
        stage_agreed(&home, &agreed.path, Some(&agreed)),
        Err(NotStaged::Failed(_))
    ));
    assert_eq!(left(), 0);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_program_file_opened_again_opens_the_app_it_was_added_as() {
    let game = rec("e1-0", "Game");
    let mut a = ready_with(vec![]);
    open_files(&mut a, &["/d/game.exe"]);
    a.update(Msg::OpenedAnswer(opened("/d/game.exe"), OpenedAnswer::Open));
    a.update(Msg::InstalledFrom(opened("/d/game.exe")));
    let fx = done(&mut a, &game, true);
    assert!(fx.contains(&Effect::SaveApps));
    let (apps, sources) = a.lists();
    assert_eq!(sources.len(), 1);
    a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Ok(AppOpDone::Opened(vec![])),
    });
    // it runs: to the front; no question
    let fx = open_files(&mut a, &["/d/game.exe"]);
    assert_eq!(fx, vec![Effect::ShowApp(game.clone())]);

    // after a restart too, also when the file is what starts VMMate
    let mut a = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            ..Prefs::default()
        },
        Path::new("/a/vmmate"),
        '.',
        1_000,
    );
    a.update(Msg::Launched);
    assert_eq!(open_files(&mut a, &["/d/game.exe"]), vec![]);
    a.update(Msg::SourcesLoaded(sources.clone()));
    a.update(Msg::AppsLoaded(apps));
    a.update(Msg::Preflight(Preflight::default()));
    let fx = a.update(setup_passed());
    assert!(fx.contains(&Effect::OpenApp(game.clone())));
    assert!(asked(&fx).is_empty());
    assert_eq!(a.apps.len(), 1);

    // a changed file, or an app that is gone: a new file
    let mut a = ready_with(vec![game.clone()]);
    a.update(Msg::SourcesLoaded(sources.clone()));
    let mut newer = opened("/d/game.exe");
    newer.modified += 1;
    let fx = a.update(Msg::FilesOpened {
        files: vec![newer],
        other: 0,
    });
    assert_eq!(asked(&fx).len(), 1);
    let mut a = ready_with(vec![]);
    a.update(Msg::SourcesLoaded(sources));
    assert_eq!(asked(&open_files(&mut a, &["/d/game.exe"])).len(), 1);
    assert!(a.lists().1.is_empty());
}

#[test]
fn an_installer_opened_again_is_asked_about_again() {
    let mut a = ready_with(vec![]);
    open_files(&mut a, &["/d/setup.exe"]);
    a.update(Msg::OpenedAnswer(
        opened("/d/setup.exe"),
        OpenedAnswer::Open,
    ));
    a.update(Msg::InstalledFrom(opened("/d/setup.exe")));
    done(&mut a, &rec("e1-0", "App"), false);
    assert!(a.sources.is_empty());
    assert_eq!(asked(&open_files(&mut a, &["/d/setup.exe"])).len(), 1);
}

#[test]
fn only_regular_windows_files_count_as_opened_and_their_sources_are_kept() {
    use std::os::unix::ffi::OsStrExt as _;
    let d = std::env::temp_dir().join(format!("vmm-sb-opened-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("folder.exe")).unwrap();
    let f = d.join("Grüße an alle ✓.EXE");
    std::fs::write(&f, b"MZ").unwrap();
    std::fs::write(d.join("a.txt"), b"x").unwrap();
    std::fs::write(d.join("a.dll"), b"MZ").unwrap();
    std::os::unix::fs::symlink(d.join("a.txt"), d.join("link.exe")).unwrap();
    std::os::unix::fs::symlink(&f, d.join("good.exe")).unwrap();
    for bad in ["folder.exe", "a.txt", "a.dll", "link.exe", "missing.exe"] {
        assert_eq!(crate::apps::opened_file(&d.join(bad)), None, "{bad}");
    }
    let o = crate::apps::opened_file(&f).unwrap();
    assert_eq!((o.size, o.downloaded), (2, false));
    assert_eq!(
        crate::apps::opened_file(&d.join("good.exe")),
        Some(o.clone())
    );
    let c = std::ffi::CString::new(f.as_os_str().as_bytes()).unwrap();
    // SAFETY: the strings are NUL-terminated and the value is 4 bytes long.
    let set = unsafe {
        libc::setxattr(
            c.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            b"0081".as_ptr().cast(),
            4,
            0,
            0,
        )
    };
    assert_eq!(set, 0);
    assert!(crate::apps::opened_file(&f).unwrap().downloaded);

    assert!(crate::apps::load_sources(&d).is_empty());
    let source = crate::apps::Source {
        app: "e1-0".into(),
        path: o.path.clone(),
        size: o.size,
        modified: o.modified,
    };
    let n = crate::apps::next_save();
    crate::apps::save_with_sources(&d, &[rec("e1-0", "G")], std::slice::from_ref(&source), n)
        .unwrap();
    assert_eq!(crate::apps::load_sources(&d), std::slice::from_ref(&source));
    assert!(source.is(&o));
    std::fs::write(&f, b"MZ2").unwrap();
    assert!(!source.is(&crate::apps::opened_file(&f).unwrap()));
    std::fs::write(d.join("apps/sources.json"), b"{broken").unwrap();
    assert!(crate::apps::load_sources(&d).is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_file_question_shows_the_name_as_it_is() {
    let p = Path::new("/Users/p/Downloads/gam\u{202E}gpj.\nexe");
    assert_eq!(shown_name(p), "gamgpj. exe");
    let long = format!("/d/{}.pdf.exe", "x".repeat(200));
    let shown = shown_name(Path::new(&long));
    assert_eq!(shown.chars().count(), 60);
    assert!(shown.ends_with(".pdf.exe"));
    let home = Some(Path::new("/Users/p"));
    assert_eq!(shown_folder(p, home), "~/Downloads");
    assert_eq!(shown_folder(Path::new("/Users/p/a.exe"), home), "~");
    assert_eq!(
        shown_folder(Path::new("/Volumes/USB/a.exe"), home),
        "/Volumes/USB"
    );
    let text = copy::opened_text("~/Downloads", true, 2);
    assert!(text.contains("downloaded") && text.contains("2 more files"));
    assert!(!copy::opened_text("~", false, 0).contains("downloaded"));
}

#[test]
fn folder_question_flow_for_each_answer_and_edge_cases() {
    use crate::apps::{Beside, FolderPick, OpenedFile};
    use vmmate_fscopy::folder::{Look, Refusal};

    let sample_pick = || FolderPick {
        dir: PathBuf::from("/Users/p/Games/MyApp"),
        name: "MyApp".into(),
        look: Look {
            files: 4,
            folders: 0,
            bytes: 12_000_000,
            skipped: vec![],
            skipped_n: 0,
            needs: true,
            own: true,
        },
    };
    let exe = PathBuf::from("/Users/p/Games/MyApp/game.exe");

    // 1. FolderAnswer::Folder -> sets install.folder and pushes StartInstall.
    let mut a = ready();
    a.folder_question = true;
    let fx = a.update(Msg::InstallFile(exe.clone()));
    assert!(fx.contains(&Effect::CheckWillRun {
        pick: 1,
        path: exe.clone(),
    }));
    let fx = a.update(Msg::InstallVerdict {
        pick: 1,
        path: exe.clone(),
        will_run: None,
    });
    assert_eq!(
        fx,
        vec![Effect::LookBeside {
            pick: 1,
            path: exe.clone(),
        }]
    );
    // A late duplicate verdict while still in Checking is dropped.
    assert!(
        a.update(Msg::InstallVerdict {
            pick: 1,
            path: exe.clone(),
            will_run: None,
        })
        .is_empty()
    );
    let fp = sample_pick();
    let fx = a.update(Msg::BesideLooked {
        pick: 1,
        path: exe.clone(),
        beside: Beside::Folder(fp.clone()),
    });
    assert_eq!(
        fx,
        vec![Effect::AskFolder {
            pick: 1,
            file: "game.exe".into(),
            beside: Beside::Folder(fp.clone()),
        }]
    );
    let fx = a.update(Msg::FolderAnswer {
        pick: 1,
        answer: FolderAnswer::Folder,
    });
    assert_eq!(fx, vec![Effect::StartInstall(exe.clone())]);
    assert_eq!(a.install.as_ref().unwrap().folder, Some(fp.clone()));
    assert_eq!(a.install.as_ref().unwrap().step, InstallStep::Preparing);

    // 2. FolderAnswer::File -> folder stays None, pushes StartInstall.
    let mut a = ready();
    a.folder_question = true;
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::InstallVerdict {
        pick: 1,
        path: exe.clone(),
        will_run: None,
    });
    a.update(Msg::BesideLooked {
        pick: 1,
        path: exe.clone(),
        beside: Beside::Folder(fp.clone()),
    });
    let fx = a.update(Msg::FolderAnswer {
        pick: 1,
        answer: FolderAnswer::File,
    });
    assert_eq!(fx, vec![Effect::StartInstall(exe.clone())]);
    assert_eq!(a.install.as_ref().unwrap().folder, None);
    assert_eq!(a.install.as_ref().unwrap().step, InstallStep::Preparing);

    // 3. FolderAnswer::Cancel -> drops install and opened_agreed.
    let mut a = ready();
    a.folder_question = true;
    a.opened_agreed = Some(OpenedFile {
        path: exe.clone(),
        dev: 1,
        ino: 2,
        size: 3,
        modified: 4,
        downloaded: false,
    });
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::InstallVerdict {
        pick: 1,
        path: exe.clone(),
        will_run: None,
    });
    a.update(Msg::BesideLooked {
        pick: 1,
        path: exe.clone(),
        beside: Beside::Folder(fp.clone()),
    });
    let fx = a.update(Msg::FolderAnswer {
        pick: 1,
        answer: FolderAnswer::Cancel,
    });
    assert!(fx.is_empty());
    assert!(a.install.is_none());
    assert!(a.opened_agreed.is_none());

    // 4. Beside::Alone -> goes straight to Preparing + StartInstall without AskFolder.
    let mut a = ready();
    a.folder_question = true;
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::InstallVerdict {
        pick: 1,
        path: exe.clone(),
        will_run: None,
    });
    let fx = a.update(Msg::BesideLooked {
        pick: 1,
        path: exe.clone(),
        beside: Beside::Alone,
    });
    assert_eq!(fx, vec![Effect::StartInstall(exe.clone())]);
    assert_eq!(a.install.as_ref().unwrap().step, InstallStep::Preparing);

    // 5. Beside::Refused -> asks, File proceeds, Cancel drops.
    let mut a = ready();
    a.folder_question = true;
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::InstallVerdict {
        pick: 1,
        path: exe.clone(),
        will_run: None,
    });
    let refused = Beside::Refused {
        name: "MyApp".into(),
        why: Refusal::TooLarge,
    };
    let fx = a.update(Msg::BesideLooked {
        pick: 1,
        path: exe.clone(),
        beside: refused.clone(),
    });
    assert_eq!(
        fx,
        vec![Effect::AskFolder {
            pick: 1,
            file: "game.exe".into(),
            beside: refused,
        }]
    );
    let fx = a.update(Msg::FolderAnswer {
        pick: 1,
        answer: FolderAnswer::File,
    });
    assert_eq!(fx, vec![Effect::StartInstall(exe.clone())]);

    // 6. Cancel during LookBeside stops the look and drops install; late BesideLooked is ignored.
    let mut a = ready();
    a.folder_question = true;
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::InstallVerdict {
        pick: 1,
        path: exe.clone(),
        will_run: None,
    });
    let fx = a.update(Msg::Act(Action::CancelInstall));
    assert_eq!(fx, vec![Effect::CancelWillRun]);
    assert!(a.install.is_none());
    assert!(
        a.update(Msg::BesideLooked {
            pick: 1,
            path: exe.clone(),
            beside: Beside::Folder(fp.clone()),
        })
        .is_empty()
    );

    // 7. Cancel during AskFolder and a late answer for an earlier pick.
    let mut a = ready();
    a.folder_question = true;
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::InstallVerdict {
        pick: 1,
        path: exe.clone(),
        will_run: None,
    });
    a.update(Msg::BesideLooked {
        pick: 1,
        path: exe.clone(),
        beside: Beside::Folder(fp.clone()),
    });
    let fx = a.update(Msg::Act(Action::CancelInstall));
    assert_eq!(fx, vec![Effect::CancelWillRun]);
    assert!(a.install.is_none());
    // Start pick 2, then deliver a stale FolderAnswer for pick 1 -> ignored.
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::InstallVerdict {
        pick: 2,
        path: exe.clone(),
        will_run: None,
    });
    a.update(Msg::BesideLooked {
        pick: 2,
        path: exe.clone(),
        beside: Beside::Folder(fp.clone()),
    });
    assert!(
        a.update(Msg::FolderAnswer {
            pick: 1,
            answer: FolderAnswer::Cancel,
        })
        .is_empty()
    );
    assert_eq!(a.install.as_ref().unwrap().pick, 2);

    // 8. FolderAnswer::Later retries AskFolder after OPENED_RETRY_MS while pick is still current.
    let t0 = a.now_ms;
    assert!(
        a.update(Msg::FolderAnswer {
            pick: 2,
            answer: FolderAnswer::Later,
        })
        .is_empty()
    );
    assert!(a.update(Msg::Tick(t0 + OPENED_RETRY_MS - 1)).is_empty());
    let fx = a.update(Msg::Tick(t0 + OPENED_RETRY_MS));
    assert_eq!(
        fx,
        vec![Effect::AskFolder {
            pick: 2,
            file: "game.exe".into(),
            beside: Beside::Folder(fp.clone()),
        }]
    );

    // 9. InstallAnyway from Paused goes through LookBeside when folder_question is on.
    let mut a = ready();
    a.folder_question = true;
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::InstallVerdict {
        pick: 1,
        path: exe.clone(),
        will_run: Some(WillRun {
            verdict: vmmate_compatdb::Verdict::DoesntWorkYet,
            label: "Known problem".into(),
            tested: true,
            listed: false,
            date: None,
            notes: vec!["fails".into()],
            setup: None,
        }),
    });
    assert_eq!(a.install.as_ref().unwrap().step, InstallStep::Paused);
    let fx = a.update(Msg::Act(Action::InstallAnyway));
    assert_eq!(
        fx,
        vec![Effect::LookBeside {
            pick: 1,
            path: exe.clone(),
        }]
    );
    assert_eq!(a.install.as_ref().unwrap().step, InstallStep::Checking);

    // 10. Feature off = no LookBeside; .msi = no LookBeside.
    let mut a = ready();
    assert!(!a.folder_question);
    a.update(Msg::InstallFile(exe.clone()));
    let fx = a.update(Msg::InstallVerdict {
        pick: 1,
        path: exe.clone(),
        will_run: None,
    });
    assert_eq!(fx, vec![Effect::StartInstall(exe.clone())]);

    let mut a = ready();
    a.folder_question = true;
    let msi = PathBuf::from("/Users/p/Games/MyApp/setup.msi");
    a.update(Msg::InstallFile(msi.clone()));
    let fx = a.update(Msg::InstallVerdict {
        pick: 1,
        path: msi.clone(),
        will_run: None,
    });
    assert_eq!(fx, vec![Effect::StartInstall(msi)]);

    // a look that comes late, while a newer install is being stopped for Quit, leaves that install
    let mut a = ready();
    a.folder_question = true;
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::Act(Action::CancelInstall));
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::InstallVerdict {
        pick: 2,
        path: exe.clone(),
        will_run: None,
    });
    a.update(Msg::BesideLooked {
        pick: 2,
        path: exe.clone(),
        beside: Beside::Alone,
    });
    a.quit_pending = true;
    a.update(Msg::BesideLooked {
        pick: 1,
        path: exe.clone(),
        beside: Beside::Alone,
    });
    assert_eq!(a.install.as_ref().unwrap().pick, 2);
    let fx = a.update(Msg::InstallDone(Err(InstallError::Cancelled)));
    assert!(fx.contains(&Effect::Terminate));

    // 11. quit_pending drops install instead of asking.
    let mut a = ready();
    a.folder_question = true;
    a.update(Msg::InstallFile(exe.clone()));
    a.update(Msg::InstallVerdict {
        pick: 1,
        path: exe.clone(),
        will_run: None,
    });
    a.quit_pending = true;
    let fx = a.update(Msg::BesideLooked {
        pick: 1,
        path: exe,
        beside: Beside::Folder(fp),
    });
    assert!(fx.is_empty());
    assert!(a.install.is_none());
}

#[test]
fn folder_question_copy_for_skipped_counts_sizes_and_errors() {
    use vmmate_fscopy::folder::{Look, Refusal};

    assert_eq!(copy::folder_size(850_000), "850 KB");
    assert_eq!(copy::folder_size(12_000_000), "12 MB");
    assert_eq!(copy::folder_size(1_200_000_000), "1.2 GB");
    assert_eq!(
        copy::folder_title("MyApp"),
        "Copy the whole folder “MyApp”?"
    );

    let make = |skipped: Vec<&str>, skipped_n: u64| Look {
        files: 4,
        folders: 0,
        bytes: 12_000_000,
        skipped: skipped.into_iter().map(String::from).collect(),
        skipped_n,
        needs: true,
        own: true,
    };

    // 0 skipped
    let t0 = copy::folder_text("game.exe", &make(vec![], 0));
    assert_eq!(
        t0,
        "“game.exe” has other files beside it. If the program needs them, copy the folder. The folder has 4 files (12 MB). VMMate copies it. The program can read everything in the copy. Your folder stays as it is."
    );

    let many = Look {
        files: 12_345,
        ..make(vec![], 0)
    };
    assert!(copy::folder_text("game.exe", &many).contains("has 12,345 files (12 MB)"));

    // 1 skipped
    let t1 = copy::folder_text("game.exe", &make(vec!["out.lnk"], 1));
    assert!(t1.ends_with("\n\n1 link isn’t copied: out.lnk"), "{t1}");

    // 3 skipped
    let t3 = copy::folder_text("game.exe", &make(vec!["a", "b", "c"], 3));
    assert!(
        t3.ends_with("\n\n3 links and special files aren’t copied: a, b, c"),
        "{t3}"
    );

    // 5 skipped
    let t5 = copy::folder_text("game.exe", &make(vec!["a", "b", "c", "d", "e"], 5));
    assert!(
        t5.ends_with("\n\n5 links and special files aren’t copied: a, b, c and 2 more"),
        "{t5}"
    );

    // Refused and copy-error wording
    assert_eq!(
        copy::folder_refused_title("MyApp"),
        "The folder “MyApp” can’t be copied"
    );
    assert_eq!(
        copy::folder_refused_text("game.exe", &Refusal::TooManyFiles),
        "It has more than 100,000 files. VMMate can take only “game.exe”. That’s enough if the program doesn’t need the other files."
    );
    assert_eq!(
        copy::folder_refusal_reason(&Refusal::TooLarge),
        "It’s larger than 16 GB."
    );
    assert_eq!(
        copy::folder_refusal_reason(&Refusal::TooDeep),
        "Its folders are nested too deeply."
    );
    assert_eq!(
        copy::folder_refusal_reason(&Refusal::NotDownloaded),
        "Some of its files are still in the cloud. Download the folder in the Finder, then try again."
    );
    assert_eq!(
        copy::folder_refusal_reason(&Refusal::BadName("CON.txt".into())),
        "Windows can’t use the name “CON.txt”."
    );
    assert_eq!(
        copy::folder_refusal_reason(&Refusal::SameName("readme.txt".into())),
        "It has two files whose names differ only in capital letters: “readme.txt”."
    );
    assert_eq!(
        copy::folder_refusal_reason(&Refusal::Unreadable("secret".into())),
        "VMMate isn’t allowed to read “secret”. You can allow it in System Settings > Privacy & Security > Files & Folders."
    );
    assert_eq!(
        copy::folder_refusal_reason(&Refusal::Failed("io".into())),
        "It couldn’t be read."
    );
    assert_eq!(
        copy::folder_copy_error(&Refusal::Changed),
        "The folder changed while it was being copied. Nothing was installed. Try again."
    );
    assert_eq!(
        copy::folder_copy_error(&Refusal::NoSpace(1_200_000_000)),
        "There isn’t enough free space to copy the folder (1.2 GB needed)."
    );
    assert!(
        copy::opened_text_folder("~/Downloads", false, 0)
            .contains("VMMate asks before it copies anything else from the folder.")
    );
}

/// An installer can leave its app open ("Launch now"): the list reads the running state at once.
#[test]
fn the_running_state_is_read_right_after_an_install() {
    let mut a = ready();
    pick_checked(&mut a, "/d/npp.Installer.x64.exe".into());
    let npp = rec("e2-0", "Notepad++");
    let fx = a.update(Msg::InstallDone(Ok(Installed {
        apps: vec![npp.clone()],
        program: false,
        signed_in: false,
    })));
    assert!(fx.contains(&Effect::PollRunning), "{fx:?}");
    assert!(a.next_wake().is_some());
    a.update(Msg::Running(Some(vec!["e2".into()])));
    assert_eq!(
        a.update(Msg::Act(Action::App(0, AppOp::Open))),
        vec![Effect::ShowApp(npp)]
    );
}

/// Open before the list knows that the app runs: its window comes forward, nothing failed.
#[test]
fn open_refused_because_the_app_runs_brings_it_forward() {
    let mut a = ready();
    // two programs of one environment: the state is the environment's, for both
    a.update(Msg::AppsLoaded(vec![
        rec("e1-0", "Editor"),
        rec("e1-1", "Viewer"),
    ]));
    a.update(Msg::Running(Some(vec![])));
    for (i, id, name) in [(0, "e1-0", "Editor"), (1, "e1-1", "Viewer")] {
        a.running.clear();
        assert_eq!(
            a.update(Msg::Act(Action::App(i, AppOp::Open))),
            vec![Effect::OpenApp(rec(id, name))]
        );
        let fx = a.update(Msg::AppDone {
            id: id.into(),
            op: AppOp::Open,
            result: Err(crate::backend::OPEN_ALREADY.into()),
        });
        assert!(fx.contains(&Effect::ShowApp(rec(id, name))), "{fx:?}");
        assert!(fx.contains(&Effect::PollRunning), "{fx:?}");
        assert!(
            !fx.iter()
                .any(|e| matches!(e, Effect::AlertDetails { .. } | Effect::Alert(_))),
            "{fx:?}"
        );
        assert!(!a.busy.contains_key(id));
        assert!(a.app_running(&rec(id, name)));
        a.update(Msg::Running(Some(vec!["e1".into()])));
        assert_eq!(
            a.update(Msg::Act(Action::App(i, AppOp::Open))),
            vec![Effect::ShowApp(rec(id, name))]
        );
    }
}

/// Finding 178, the list is some seconds old: Open right after the app was closed finds no
/// window, reads the state again and opens the app.
#[test]
fn open_right_after_closing_opens_the_app_again() {
    let mut a = ready();
    let app = rec("e1-0", "Editor");
    a.update(Msg::AppsLoaded(vec![app.clone()]));
    a.update(Msg::Running(Some(vec!["e1".into()])));
    let open = Msg::Act(Action::App(0, AppOp::Open));
    assert_eq!(a.update(open.clone()), vec![Effect::ShowApp(app.clone())]);
    let fx = a.update(Msg::AppShown("e1-0".into(), Shown::Nothing));
    assert!(fx.contains(&Effect::PollRunning), "{fx:?}");
    let fx = a.update(Msg::Running(Some(vec![])));
    assert!(fx.contains(&Effect::OpenApp(app.clone())), "{fx:?}");
    a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Ok(AppOpDone::Opened(vec![])),
    });
    assert_eq!(a.reopen, None);
}

/// Finding 178, the other way: the start is refused because the old run is still ending. The
/// app opens once it has ended, without an alert and without a second click.
#[test]
fn open_refused_by_an_ending_app_opens_it_afterwards() {
    let mut a = ready();
    let app = rec("e1-0", "Editor");
    a.update(Msg::AppsLoaded(vec![app.clone()]));
    a.update(Msg::Running(Some(vec![])));
    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    let refused = || Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err(crate::backend::OPEN_ALREADY.into()),
    };
    a.update(refused());
    a.update(Msg::AppShown("e1-0".into(), Shown::Nothing));
    // still ending: looked at again about a second later
    let fx = a.update(Msg::Running(Some(vec!["e1".into()])));
    let find = |forward| Effect::FindApp {
        app: app.clone(),
        forward,
    };
    assert!(fx.contains(&find(true)), "{fx:?}");
    assert!(a.next_wake().is_some_and(|w| w <= 1_100));
    let fx = a.update(Msg::Running(Some(vec![])));
    assert!(fx.contains(&Effect::OpenApp(app.clone())), "{fx:?}");
    // refused for ever, also by an answer that comes after the wait: it ends, silently as before
    let until = a.reopen.as_ref().unwrap().until_ms;
    a.update(Msg::Tick(until));
    a.update(Msg::Running(Some(vec![])));
    a.update(refused());
    a.update(Msg::AppShown("e1-0".into(), Shown::Nothing));
    a.update(Msg::Tick(until));
    let fx = a.update(Msg::Running(Some(vec![])));
    assert!(
        !fx.iter().any(|e| matches!(e, Effect::OpenApp(_))),
        "{fx:?}"
    );
    assert_eq!(a.reopen, None);
}

/// Finding 174: a minimized window was brought back at the first look; later looks don't take the
/// focus from what the person does meanwhile.
#[test]
fn a_minimized_app_comes_forward_once() {
    let mut a = ready();
    let app = rec("e1-0", "Editor");
    a.update(Msg::AppsLoaded(vec![app.clone()]));
    a.update(Msg::Running(Some(vec!["e1".into()])));
    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    a.update(Msg::AppShown("e1-0".into(), Shown::Hidden));
    let fx = a.update(Msg::Running(Some(vec!["e1".into()])));
    let look = Effect::FindApp {
        app,
        forward: false,
    };
    assert!(fx.contains(&look), "{fx:?}");
    a.update(Msg::AppShown("e1-0".into(), Shown::OnScreen));
    assert_eq!(a.reopen, None);
}

/// A starting app makes its window before it shows it: the look in between asks nothing, so the
/// window still comes forward once it is on screen.
#[test]
fn a_window_made_before_it_is_shown_still_comes_forward() {
    let mut a = ready();
    let app = rec("e1-0", "Editor");
    a.update(Msg::AppsLoaded(vec![app.clone()]));
    a.update(Msg::Running(Some(vec!["e1".into()])));
    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    a.update(Msg::AppShown(
        "e1-0".into(),
        Shown::seen(None, true, false).0,
    ));
    let look = Effect::FindApp { app, forward: true };
    for w in [None, Some((7, false)), Some((7, false))] {
        let fx = a.update(Msg::Running(Some(vec!["e1".into()])));
        assert!(fx.contains(&look), "{fx:?}");
        let (shown, front) = Shown::seen(w, false, true);
        assert_eq!(front, None);
        a.update(Msg::AppShown("e1-0".into(), shown));
    }
    let fx = a.update(Msg::Running(Some(vec!["e1".into()])));
    assert!(fx.contains(&look), "{fx:?}");
    assert_eq!(
        Shown::seen(Some((7, true)), false, true),
        (Shown::OnScreen, Some(7))
    );
    // brought forward already, or not asked to: the focus stays where it is
    assert_eq!(
        Shown::seen(Some((7, true)), false, false),
        (Shown::OnScreen, None)
    );
    assert_eq!(
        Shown::seen(Some((7, false)), true, false),
        (Shown::Hidden, Some(7))
    );
}

/// The start it was waiting for fails: one alert, no further start by itself.
#[test]
fn a_failed_open_is_not_tried_again() {
    let mut a = ready();
    a.update(Msg::AppsLoaded(vec![rec("e1-0", "Editor")]));
    a.update(Msg::Running(Some(vec!["e1".into()])));
    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    a.update(Msg::AppShown("e1-0".into(), Shown::Nothing));
    let fx = a.update(Msg::Running(Some(vec![])));
    assert!(fx.iter().any(|e| matches!(e, Effect::OpenApp(_))), "{fx:?}");
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err("io: broken".into()),
    });
    assert!(
        fx.iter().any(|e| matches!(e, Effect::AlertDetails { .. })),
        "{fx:?}"
    );
    a.update(Msg::AppShown("e1-0".into(), Shown::Nothing));
    let fx = a.update(Msg::Running(Some(vec![])));
    assert!(
        !fx.iter()
            .any(|e| matches!(e, Effect::OpenApp(_) | Effect::FindApp { .. })),
        "{fx:?}"
    );
}

/// Only an Open that waits starts an app: one whose window came forward, one the person quits,
/// and a Quit that brings a question forward start nothing when the app ends.
#[test]
fn an_app_that_ends_later_is_not_opened_again() {
    let app = rec("e1-0", "Editor");
    let open = || Msg::Act(Action::App(0, AppOp::Open));
    let quit = || Msg::Act(Action::App(0, AppOp::Stop));
    let asked = || Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Stop,
        result: Ok(AppOpDone::Stopped(Stopped::Asking)),
    };
    let shown = |w| {
        Msg::AppShown(
            "e1-0".into(),
            if w { Shown::OnScreen } else { Shown::Hidden },
        )
    };
    for steps in [
        vec![open(), shown(true)],
        vec![open(), shown(false), quit(), asked()],
        vec![
            open(),
            shown(false),
            Msg::ForceQuitConfirmed("e1-0".into()),
            Msg::AppDone {
                id: "e1-0".into(),
                op: AppOp::ForceStop,
                result: Ok(AppOpDone::Stopped(Stopped::Stopped)),
            },
        ],
        vec![quit(), asked(), shown(false)],
    ] {
        let mut a = ready();
        a.update(Msg::AppsLoaded(vec![app.clone()]));
        a.update(Msg::Running(Some(vec!["e1".into()])));
        for m in steps {
            a.update(m);
        }
        let fx = a.update(Msg::Running(Some(vec![])));
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::OpenApp(_))),
            "{fx:?}"
        );
    }
}

/// The Mac is too full for the controller to start anything: the alert says that, not advice about
/// the program.
#[test]
fn open_without_enough_space_says_so() {
    let mut a = ready();
    a.update(Msg::AppsLoaded(vec![rec("e1-0", "Editor")]));
    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err("disk quota: Not enough free space: VMMate needs 1.1 GB, and this Mac has 0.6 GB. Free some space and try again.".into()),
    });
    let want = "Free up space\nVMMate needs 1.1 GB, and this Mac has 0.6 GB. Free some space and try again.";
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::AlertDetails { text, .. } if text == want)),
        "{fx:?}"
    );
}

/// "Use VMMate" while macOS's first question is open answers the person.
#[test]
fn use_vmmate_while_macos_still_asks_says_so() {
    let mut a = ready();
    assert_eq!(
        a.update(Msg::OpenWithAsking),
        vec![Effect::Alert(copy::OPEN_WITH_ASKING.into())]
    );
}

fn asks_open_with(fx: &[Effect]) -> bool {
    fx.contains(&Effect::OpenWithVmmate { by_person: false })
}

/// An account without the mark is asked once, when VMMate is ready: also one set up earlier.
#[test]
fn opening_windows_files_is_asked_once_when_ready() {
    let start = |due: bool, passed: bool| {
        let mut a = App::new(
            Prefs {
                launched: true,
                setup_done: true,
                auto_update: false,
                ..Prefs::default()
            },
            Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
            '.',
            1_000,
        );
        a.open_with_due = due;
        let mut fx = a.update(Msg::Launched);
        fx.extend(a.update(Msg::Preflight(Preflight::default())));
        fx.extend(a.update(Msg::AppsLoaded(vec![rec("e1-0", "PuTTY")])));
        assert!(!asks_open_with(&fx), "not before VMMate is ready");
        let fx = a.update(Msg::SetupDone(Ok(SelfTest {
            passed,
            diagnostics: String::new(),
        })));
        (a, fx)
    };
    let (mut a, fx) = start(true, true);
    assert!(asks_open_with(&fx), "{fx:?}");
    assert!(!asks_open_with(&a.update(Msg::Running(Some(vec![])))));
    assert!(!asks_open_with(&start(false, true).1));
    let (mut a, fx) = start(true, false);
    assert!(!asks_open_with(&fx));
    assert!(!asks_open_with(&a.update(Msg::Running(Some(vec![])))));
}

#[test]
fn opening_windows_files_waits_for_an_install() {
    let mut a = ready();
    a.update(Msg::AppsLoaded(vec![]));
    pick_checked(&mut a, "/d/npp.Installer.x64.exe".into());
    a.open_with_due = true;
    assert!(!asks_open_with(
        &a.update(Msg::Install(InstallEvent::InstallerOpen))
    ));
    let fx = a.update(Msg::InstallDone(Ok(Installed {
        apps: vec![rec("e2-0", "Notepad++")],
        program: false,
        signed_in: false,
    })));
    assert!(asks_open_with(&fx), "{fx:?}");
}

#[test]
fn settings_offers_windows_files_only_in_the_installed_app() {
    let mut a = ready();
    let offered = |a: &App| {
        view::settings(a, false)
            .iter()
            .flat_map(|g| &g.rows)
            .any(|r| r.label == copy::SET_OPEN_WITH)
    };
    assert!(!offered(&a));
    a.open_with_offered = true;
    assert!(offered(&a));
    assert_eq!(
        a.update(Msg::Act(Action::OpenWithVmmate)),
        vec![Effect::OpenWithVmmate { by_person: true }]
    );
    assert_eq!(
        a.update(Msg::OpensWindowsFiles),
        vec![Effect::Alert(copy::OPEN_WITH_DONE.into())]
    );
}
