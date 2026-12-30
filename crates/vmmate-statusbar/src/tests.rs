//! State machine and view tests (T20-T26 verification without AppKit).

use std::path::{Path, PathBuf};

use crate::backend::*;
use crate::copy;
use crate::fixtures;
use crate::model::*;
use crate::prefs::{DEFAULT_NVIDIA, NvidiaIdent, Prefs};
use crate::view::{self, El, Icon, MenuId, Tone};

fn app() -> App {
    App::new(
        Prefs {
            launched: true,
            setup_done: true,
            // The daily update check's timer has its own tests (update_*).
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
        '.',
        1_000,
    )
}

fn pass_selftest() -> Msg {
    Msg::SetupDone(Ok(SelfTest {
        passed: true,
        diagnostics: String::new(),
    }))
}

fn ready_app() -> App {
    let mut a = app();
    a.update(Msg::Launched);
    a.update(Msg::Preflight(Preflight::default()));
    a.update(pass_selftest());
    assert_eq!(a.setup, Setup::Ready);
    a
}

fn start_install(a: &mut App, file: &str) {
    let path = PathBuf::from(file);
    a.update(Msg::InstallFile(path.clone()));
    a.update(Msg::InstallVerdict {
        pick: a.install_pick,
        path,
        will_run: None,
    });
}

fn texts(a: &App) -> String {
    view::screen(a).texts()
}

#[test]
fn first_launch_opens_window_once() {
    let mut a = app();
    a.prefs.launched = false;
    let fx = a.update(Msg::Launched);
    assert!(fx.contains(&Effect::OpenWindow));
    assert!(fx.contains(&Effect::Preflight));
    assert!(fx.contains(&Effect::SavePrefs));
    assert!(a.prefs.launched);
    let fx = a.update(Msg::Launched);
    assert!(!fx.contains(&Effect::OpenWindow));
}

#[test]
fn reopened_opens_window_without_changing_state() {
    let mut a = app();
    a.update(Msg::Launched);
    let before = a.clone();
    assert_eq!(a.update(Msg::Reopened), vec![Effect::OpenWindow]);
    assert_eq!(a.setup, Setup::Starting);
    assert_eq!(a.pane, Pane::Apps);
    assert_eq!(a, before);

    let mut b = ready_app();
    b.details_open = true;
    let before = b.clone();
    assert_eq!(b.update(Msg::Reopened), vec![Effect::OpenWindow]);
    assert_eq!(b.setup, Setup::Ready);
    assert!(b.details_open);
    assert_eq!(b, before);
}

#[test]
fn window_at_start_opens_only_for_a_persons_start() {
    for (case, open_event, login_mark, login_item, after_update, scripted, want) in [
        ("person's start", true, false, false, false, false, true),
        ("no open event", false, false, false, false, false, false),
        ("login mark", true, true, false, false, false, false),
        ("open at login on", true, false, true, false, false, false),
        ("after update", true, false, false, true, false, false),
        ("scripted or dev", true, false, false, false, true, false),
    ] {
        assert_eq!(
            window_at_start(open_event, login_mark, login_item, after_update, scripted),
            want,
            "{case}"
        );
    }
}

#[test]
fn first_launch_order_and_ready_notification() {
    let mut a = app();
    a.prefs.setup_done = false;
    a.update(Msg::Launched);
    assert_eq!(view::status_line(&a), copy::ST_SETTING_UP);
    assert_eq!(view::icon(&a), Icon::Progress(None));
    assert_eq!(
        a.update(Msg::Preflight(Preflight::default())),
        vec![Effect::Prepare]
    );
    a.update(Msg::Setup(SetupEvent::Downloading {
        done: 340_000_000,
        total: 798_000_000,
        eta_s: Some(110),
    }));
    assert_eq!(view::status_line(&a), "Setting up… 42%");
    assert!(texts(&a).contains("Downloading (340 of 798 MB, about 2 min)"));
    assert!(matches!(view::icon(&a), Icon::Progress(Some(p)) if (p - 0.426).abs() < 0.01));
    a.update(Msg::Setup(SetupEvent::Offline));
    assert!(texts(&a).contains(copy::STEP_WAITING_NETWORK));
    a.update(Msg::Setup(SetupEvent::Checking));
    assert_eq!(view::status_line(&a), copy::ST_SETTING_UP);
    a.update(Msg::Setup(SetupEvent::Preparing));
    assert!(texts(&a).contains(copy::STEP_PREPARING));
    a.update(Msg::Setup(SetupEvent::SelfTest));
    match &view::screen(&a).els[1] {
        El::Steps { current, .. } => assert_eq!(*current, 3),
        e => panic!("{e:?}"),
    }
    let fx = a.update(pass_selftest());
    assert!(fx.contains(&Effect::SavePrefs));
    assert!(fx.contains(&Effect::Notify(copy::READY_NOTIFICATION.into())));
    assert!(fx.contains(&Effect::Announce(copy::A_SETUP_DONE.into())));
    assert!(fx.contains(&Effect::PollBaseRefresh));
    assert_eq!(a.setup, Setup::Ready);
    assert!(a.prefs.setup_done);
    assert_eq!(view::status_line(&a), copy::ST_READY);
    assert_eq!(view::icon(&a), Icon::Idle);
    // Once only.
    a.setup = Setup::Starting;
    assert!(
        !a.update(pass_selftest())
            .iter()
            .any(|e| matches!(e, Effect::Notify(_)))
    );
}

#[test]
fn preflight_blocked_rechecks_by_itself() {
    let mut a = app();
    a.update(Msg::Launched);
    a.update(Msg::Preflight(Preflight {
        issues: vec![Issue::Disk {
            need: 2_100_000_000,
            have: 800_000_000,
        }],
        rosetta_missing: false,
    }));
    assert_eq!(view::status_line(&a), copy::ST_NEEDS_ATTENTION);
    assert_eq!(view::icon(&a), Icon::Attention);
    assert!(texts(&a).contains("Free up space: VMMate needs 2.1 GB, and 0.8 GB is available."));
    let s = view::screen(&a);
    assert!(matches!(
        &s.els[1],
        El::IssueRow {
            symbol: "exclamationmark.triangle.fill",
            tone: Tone::Warning,
            ..
        }
    ));
    assert_eq!(a.next_wake(), Some(RECHECK_MS));
    assert!(a.update(Msg::Tick(2_000)).is_empty());
    assert_eq!(a.update(Msg::Tick(6_000)), vec![Effect::Preflight]);
    assert_eq!(
        a.update(Msg::Act(Action::CheckAgain)),
        vec![Effect::Preflight]
    );
    a.update(Msg::Preflight(Preflight::default()));
    assert_eq!(a.next_wake(), None);
}

#[test]
fn rosetta_needs_the_users_agreement() {
    let mut a = app();
    a.update(Msg::Launched);
    a.update(Msg::Preflight(Preflight {
        issues: vec![],
        rosetta_missing: true,
    }));
    assert_eq!(view::status_line(&a), copy::ST_NEEDS_ROSETTA);
    assert_eq!(
        view::screen(&a).primary().unwrap().title,
        copy::W_INSTALL_ROSETTA
    );
    assert_eq!(
        a.update(Msg::Act(Action::InstallRosetta)),
        vec![Effect::ConfirmRosetta]
    );
    assert_eq!(a.update(Msg::RosettaAgreed), vec![Effect::InstallRosetta]);
    assert!(!view::screen(&a).primary().unwrap().enabled);
    // Declined in Apple's installer / failed: stays blocked with the same button.
    assert!(a.update(Msg::RosettaDone(Err("x".into()))).is_empty());
    assert_eq!(a.setup, Setup::NeedsRosetta { installing: false });
    assert!(view::screen(&a).primary().unwrap().enabled);
    a.update(Msg::RosettaAgreed);
    assert_eq!(a.update(Msg::RosettaDone(Ok(()))), vec![Effect::Preflight]);
}

#[test]
fn selftest_failure_disables_runs_and_offers_diagnostics() {
    let mut a = app();
    a.update(Msg::Launched);
    a.update(Msg::SetupDone(Ok(SelfTest {
        passed: false,
        diagnostics: "{\"passed\":false}".into(),
    })));
    assert_eq!(view::icon(&a), Icon::Error);
    assert_eq!(view::status_line(&a), copy::ST_CANT_RUN);
    assert!(texts(&a).contains(copy::SELFTEST_FAILED));
    assert_eq!(
        a.update(Msg::Act(Action::CopyDiagnostics)),
        vec![Effect::CopyDiagnostics(Diag::SelfTest(
            "{\"passed\":false}".into()
        ))]
    );
    // No app can be installed while self-test failed.
    assert!(!a.engine_ready());
    assert_eq!(
        a.update(Msg::Act(Action::InstallApp)),
        vec![Effect::Alert(copy::INSTALL_NOT_READY.into())]
    );
}

#[test]
fn stale_check_results_are_ignored() {
    let mut a = ready_app();
    a.update(Msg::InstallFile("/d/a.exe".into()));
    let pick_a = a.install_pick;
    a.update(Msg::Act(Action::CancelInstall));
    a.update(Msg::InstallFile("/d/b.exe".into()));
    let fx = a.update(Msg::InstallVerdict {
        pick: pick_a,
        path: "/d/a.exe".into(),
        will_run: None,
    });
    assert!(fx.is_empty());
    assert_eq!(a.install.as_ref().unwrap().step, InstallStep::Checking);
    assert_eq!(a.install.as_ref().unwrap().path, PathBuf::from("/d/b.exe"));
}

#[test]
fn every_failure_kind_follows_the_pattern() {
    for (kind, primary) in [
        (FailureKind::DownloadFailed, Action::TryAgain),
        (FailureKind::EngineBlocked, Action::TryAgain),
        (FailureKind::Sandbox, Action::CopyDiagnostics),
        (FailureKind::Unexpected, Action::TryAgain),
    ] {
        let mut a = app();
        a.setup = Setup::SetupFailed(Failure::new(kind, "error details"));
        let s = view::screen(&a);
        match &s.els[0] {
            El::Status { title, tone, .. } => {
                assert_eq!(title, copy::failure_headline(kind));
                assert_eq!(*tone, Tone::Failure);
            }
            e => panic!("{e:?}"),
        }
        assert_eq!(s.primary().unwrap().action, primary, "{kind:?}");
        assert_eq!(s.buttons().iter().filter(|b| b.primary).count(), 1);
        assert!(
            matches!(s.els.last(), Some(El::Details { open: false, title, .. }) if title == copy::TECH_DETAILS)
        );
        assert_eq!(s.focus, Some(view::Focus::Primary));
        assert_eq!(view::status_line(&a), copy::ST_NEEDS_ATTENTION);
        assert_eq!(view::icon(&a), Icon::Attention);
        if primary == Action::TryAgain {
            let fx = a.update(Msg::Act(Action::TryAgain));
            assert_eq!(fx, vec![Effect::Preflight]);
            assert_eq!(a.setup, Setup::Starting);
        }
    }
}

#[test]
fn quit_while_running_asks_then_cancels_then_quits() {
    let mut a = ready_app();
    assert_eq!(a.update(Msg::Act(Action::Quit)), vec![Effect::Terminate]);
    start_install(&mut a, "/d/setup.exe");
    assert_eq!(
        a.update(Msg::Act(Action::Quit)),
        vec![Effect::ConfirmQuitInstall]
    );
    assert_eq!(a.update(Msg::QuitConfirmed), vec![Effect::CancelInstall]);
    let fx = a.update(Msg::InstallDone(Err(InstallError::Cancelled)));
    assert_eq!(fx.last(), Some(&Effect::Terminate));
}

#[test]
fn remove_data_refuses_while_busy() {
    let mut a = ready_app();
    assert_eq!(
        a.update(Msg::Act(Action::RemoveData)),
        vec![Effect::ConfirmRemoveData]
    );
    start_install(&mut a, "/d/setup.exe");
    assert_eq!(
        a.update(Msg::Act(Action::RemoveData)),
        vec![Effect::Alert(copy::REMOVE_INSTALLING.into())]
    );
    assert_eq!(
        a.update(Msg::RemoveDataConfirmed),
        vec![Effect::Alert(copy::REMOVE_INSTALLING.into())]
    );
    a.update(Msg::InstallDone(Err(InstallError::Cancelled)));
    assert_eq!(a.update(Msg::RemoveDataConfirmed), vec![Effect::RemoveData]);
    let fx = a.update(Msg::DataRemoved(Ok(())));
    // vmmate quits after removing its data (no setup that would recreate it)
    assert_eq!(fx, vec![Effect::ClearPrefs, Effect::Terminate]);
    assert_eq!(a.setup, Setup::Starting);
    assert!(!a.prefs.setup_done);
    let mut b = app();
    b.setup = Setup::Downloading {
        done: 1,
        total: 2,
        eta_s: None,
        offline: false,
    };
    assert!(matches!(
        &b.update(Msg::Act(Action::RemoveData))[0],
        Effect::Alert(_)
    ));
}

#[test]
fn menu_is_task_first() {
    let mut a = app();
    a.update(pass_selftest());
    let m = view::menu(&a);
    let titles: Vec<String> = m.iter().map(|m| m.title.clone()).collect();
    assert_eq!(
        titles,
        vec![
            copy::ST_READY,
            "",
            copy::MENU_INSTALL_APP,
            "",
            copy::APPS_TITLE,
            copy::MENU_ALL_APPS,
            "",
            copy::MENU_CONNECT_AGENT,
            copy::MENU_COMPONENTS,
            "",
            copy::MENU_SETTINGS,
            copy::MENU_CHECK_UPDATES,
            copy::MENU_REPORT,
            "",
            copy::MENU_ABOUT,
            copy::MENU_QUIT,
        ]
    );
    assert!(
        !titles
            .windows(2)
            .any(|w| w[0].is_empty() && w[1].is_empty()),
        "no two separators in a row"
    );
    assert!(!m[0].enabled);
    assert!(m[2].enabled && !m[2].bold);
    assert_eq!(m[4].id, MenuId::AppsHeader);
    assert!(m[4].section_header && !m[4].enabled);
    assert_eq!(m[5].id, MenuId::AllApps);
    assert!(m[5].enabled);
    assert_eq!(m[7].id, MenuId::ConnectAgent);
    assert!(m[7].enabled && m[7].children.is_empty());
    assert_eq!(m[8].id, MenuId::Components);
    assert_eq!(m[10].id, MenuId::Settings);
    assert_eq!(m[10].key_equivalent, Some(","));
    assert_eq!(m[15].id, MenuId::Quit);
    assert_eq!(m[15].key_equivalent, Some("q"));
    assert_eq!(
        a.update(Msg::Act(Action::ConnectAgent)),
        vec![Effect::ConnectAgent(
            "claude mcp add --scope user vmmate -- /Applications/vmmate.app/Contents/MacOS/vmmate mcp"
                .into()
        )]
    );
    // No engine/sandbox jargon at the top level.
    for t in &titles {
        assert!(!t.to_lowercase().contains("engine") && !t.to_lowercase().contains("sandbox"));
    }
}

#[test]
fn mcp_command_quotes_odd_paths() {
    assert_eq!(
        mcp_command(Path::new("/Users/a b/vmmate.app/Contents/MacOS/vmmate")),
        "claude mcp add --scope user vmmate -- '/Users/a b/vmmate.app/Contents/MacOS/vmmate' mcp"
    );
}

#[test]
fn tags_round_trip() {
    for a in Action::ALL {
        assert_eq!(Action::from_tag(a.tag()), Some(a));
    }
    for id in [
        MenuId::Status,
        MenuId::Separator,
        MenuId::ConnectAgent,
        MenuId::AddToPath,
        MenuId::CopyDiagnostics,
        MenuId::About,
        MenuId::Quit,
        MenuId::InstallUpdate,
        MenuId::CheckUpdates,
        MenuId::InstallApp,
        MenuId::AllApps,
        MenuId::AppsInternet,
        MenuId::CollectDiagnostics,
        MenuId::ReportProblem,
        MenuId::AddSteam,
        MenuId::AddToMacSteam,
        MenuId::UndoMacSteam,
        MenuId::Nvidia,
        MenuId::NvidiaMode(NvidiaIdent::Off),
        MenuId::NvidiaMode(NvidiaIdent::Auto),
        MenuId::NvidiaMode(NvidiaIdent::On),
        MenuId::Settings,
        MenuId::AppsHeader,
    ] {
        assert_eq!(MenuId::from_tag(id.tag()), Some(id));
    }
    assert_eq!(
        MenuId::InstallUpdate.msg(),
        Some(Msg::Act(Action::InstallUpdate))
    );
    // Freed tag numbers stay unused.
    for freed in [3, 4, 5, 15, 17, 100, 101, 102, 103] {
        assert_eq!(MenuId::from_tag(freed), None, "tag {freed}");
    }
}

/// T22: every dev fixture state is reachable, shows its status line and icon, and
/// (for failures) its failure status and one primary action.
#[test]
fn every_dev_state_renders_per_the_table() {
    let states = fixtures::states();
    assert!(states.len() >= 28);
    for (name, a) in &states {
        let s = view::screen(a);
        assert!(!s.els.is_empty(), "{name}");
        assert!(
            s.buttons().iter().filter(|b| b.primary).count() <= 1,
            "{name}"
        );
        let line = view::status_line(a);
        let icon = view::icon(a);
        let (want_line, want_icon): (&str, Option<Icon>) = match *name {
            "Preflight blocked" => (copy::ST_NEEDS_ATTENTION, Some(Icon::Attention)),
            "Rosetta missing" => (copy::ST_NEEDS_ROSETTA, Some(Icon::Attention)),
            "Downloading engine" => ("Setting up… 42%", None),
            "Checking download" | "Preparing Windows support" | "Self-test" => {
                (copy::ST_SETTING_UP, Some(Icon::Progress(None)))
            }
            "Self-test failed" => (copy::ST_CANT_RUN, Some(Icon::Error)),
            "Apps: none yet" | "Apps: two, one running" => (copy::ST_READY, Some(Icon::Idle)),
            "Update available" => (copy::ST_UPDATE, Some(Icon::Update)),
            _ => ("", None),
        };
        if !want_line.is_empty() {
            assert_eq!(line, want_line, "{name}");
        }
        if let Some(i) = want_icon {
            assert_eq!(icon, i, "{name}");
        }
        if name.starts_with("Failure:") {
            assert!(
                matches!(
                    &s.els[0],
                    El::Status {
                        tone: Tone::Failure,
                        ..
                    }
                ),
                "{name}"
            );
            assert!(s.primary().is_some(), "{name}");
        }
    }
    let ready = &states.iter().find(|s| s.0 == "Apps: none yet").unwrap().1;
    let s = view::screen(ready);
    assert_eq!(s.primary().unwrap().title, copy::INSTALL_BUTTON);
    assert!(s.texts().contains(copy::APPS_EMPTY_TITLE));
    let update = &states.iter().find(|s| s.0 == "Update available").unwrap().1;
    assert!(matches!(view::screen(update).els[0], El::Banner { .. }));
}

#[test]
fn idle_needs_no_timers() {
    for (name, a) in fixtures::states() {
        let w = a.next_wake();
        if name != "Preflight blocked" {
            assert_eq!(w, None, "{name} must not wake the app");
        }
    }
}

/// The fake backend drives the model end to end the way the AppKit shell does.
#[test]
fn fake_backend_end_to_end() {
    use crate::fake::{FakeBackend, Scenario};
    let b = FakeBackend::new(
        std::env::temp_dir().join("vmm-sb-fake-e2e-unused"),
        Scenario::parse("fast,rosetta"),
    );
    let mut a = app();
    let mut queue: Vec<Effect> = a.update(Msg::Launched);
    let mut steps = 0;
    let mut install_started = false;
    while let Some(e) = (!queue.is_empty()).then(|| queue.remove(0)) {
        steps += 1;
        assert!(steps < 200, "loop");
        let msgs: Vec<Msg> = match e {
            Effect::Preflight => vec![Msg::Preflight(b.preflight())],
            Effect::ConfirmRosetta => vec![Msg::RosettaAgreed],
            Effect::InstallRosetta => vec![Msg::RosettaDone(b.install_rosetta())],
            Effect::Prepare => {
                let evs = std::cell::RefCell::new(vec![]);
                let r = b.prepare(&|e| evs.borrow_mut().push(Msg::Setup(e)));
                let mut v = evs.into_inner();
                v.push(Msg::SetupDone(r));
                v
            }
            Effect::CheckWillRun { pick, path } => vec![Msg::InstallVerdict {
                pick,
                path,
                will_run: None,
            }],
            Effect::StartInstall(p) => {
                let evs = std::cell::RefCell::new(vec![]);
                let r = b.install_app(
                    &p,
                    false,
                    &|e| evs.borrow_mut().push(Msg::Install(e)),
                    &Cancel::new(),
                );
                let mut v = evs.into_inner();
                v.push(Msg::InstallDone(r));
                v
            }
            _ => vec![],
        };
        for m in msgs {
            queue.extend(a.update(m));
        }
        if queue.is_empty() {
            match &a.setup {
                Setup::NeedsRosetta { installing: false } => {
                    queue.extend(a.update(Msg::Act(Action::InstallRosetta)))
                }
                Setup::Ready if !install_started => {
                    install_started = true;
                    queue.extend(a.update(Msg::InstallFile("/d/npp-setup.exe".into())));
                }
                _ => {}
            }
        }
    }
    assert_eq!(a.setup, Setup::Ready);
    assert_eq!(a.apps.len(), 1);
    assert_eq!(a.apps[0].name, "npp");
    assert!(texts(&a).contains("npp is installed"));
}

/// The app and the CLI name the same base (release v1: a CLI/MCP call after the app's setup
/// found no base when they differed).
#[test]
fn app_bases_are_the_cli_defaults() {
    use crate::cli::WINDOWS_BASE;
    let setup = include_str!("../../vmmate/src/setup.rs");
    assert!(setup.contains(&format!(
        "pub const DEFAULT_WINDOWS_BASE: &str = \"{WINDOWS_BASE}\";"
    )));
}

// ---------------------------------------------------------------- updates (docs/designs/updater.md)

const DAY_MS: u64 = UPDATE_EVERY_S * 1000;
const WALL: u64 = 1_792_000_000;

fn auto_app(last_check: u64) -> App {
    let mut a = app();
    a.prefs.auto_update = true;
    a.prefs.last_update_check = last_check;
    a.wall_s = WALL;
    a
}

#[test]
fn update_check_runs_daily_and_offers_install() {
    let mut a = auto_app(0);
    a.update(Msg::Launched);
    // a due check waits for the launch to settle, then runs once
    assert_eq!(a.update_check_at_ms, Some(1_000 + UPDATE_FIRST_MS));
    assert!(
        !a.update(Msg::Tick(2_000))
            .contains(&Effect::CheckUpdates { manual: false })
    );
    let fx = a.update(Msg::Tick(1_000 + UPDATE_FIRST_MS));
    assert!(fx.contains(&Effect::CheckUpdates { manual: false }));
    assert!(
        !a.update(Msg::Tick(2_000 + UPDATE_FIRST_MS))
            .contains(&Effect::CheckUpdates { manual: false }),
        "one check at a time"
    );
    // an automatic answer is not shown in an alert; the menu changes
    let fx = a.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::Available(fixtures::offer()),
    });
    assert_eq!(fx, vec![Effect::SavePrefs]);
    assert_eq!(a.prefs.last_update_check, WALL);
    assert_eq!(a.update_check_at_ms, Some(a.now_ms + DAY_MS));
    a.update(Msg::Preflight(Preflight::default()));
    a.update(pass_selftest());
    let m = view::menu(&a);
    assert_eq!(m[1].id, MenuId::InstallUpdate);
    assert_eq!(m[1].title, copy::MENU_INSTALL_UPDATE);
    assert!(m[1].enabled && m[1].bold);
    assert_eq!(view::status_line(&a), copy::ST_UPDATE);
    assert_eq!(view::icon(&a), Icon::Update);
    // the task window's banner installs too
    let banner = view::screen(&a)
        .els
        .iter()
        .find_map(|e| match e {
            El::Banner { button, .. } => button.clone(),
            _ => None,
        })
        .unwrap();
    assert_eq!(banner.action, Action::InstallUpdate);
    assert_eq!(banner.title, copy::UPDATE_INSTALL);
}

#[test]
fn update_check_is_at_most_daily_across_launches() {
    // checked an hour ago: the next check is 23 h away, not at launch
    let mut a = auto_app(WALL - 3600);
    a.update(Msg::Launched);
    assert_eq!(a.update_check_at_ms, Some(1_000 + DAY_MS - 3_600_000));
    // a failed check retries sooner, a reached one waits a day
    let mut b = auto_app(0);
    b.update(Msg::Launched);
    b.update(Msg::Tick(1_000 + UPDATE_FIRST_MS));
    let fx = b.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::Failed("offline".into()),
    });
    assert!(fx.is_empty(), "no alert, no save for a silent failure");
    assert_eq!(b.update_check_at_ms, Some(b.now_ms + UPDATE_RETRY_S * 1000));
}

/// Review 2026-11-03: a last check recorded in the future (clock set ahead, then corrected)
/// delays the next automatic check by at most a day.
#[test]
fn update_check_after_a_clock_set_back_waits_at_most_a_day() {
    let mut a = auto_app(WALL + 30 * 24 * 3600);
    a.update(Msg::Launched);
    assert_eq!(a.update_check_at_ms, Some(1_000 + DAY_MS));
}

/// Lead 2026-11-03: an automatic check that cannot reach the host (updates.vmmate.com not live
/// yet) shows nothing and backs off (1 h, 2 h, 4 h, ... at most a day); a reached feed resets the
/// backoff; only a manual check says "Couldn't check for updates".
#[test]
fn unreachable_host_is_silent_and_backs_off() {
    assert_eq!(update_retry_s(1), UPDATE_RETRY_S);
    assert_eq!(update_retry_s(2), 2 * UPDATE_RETRY_S);
    assert_eq!(update_retry_s(3), 4 * UPDATE_RETRY_S);
    assert_eq!(update_retry_s(40), UPDATE_EVERY_S);
    let mut b = auto_app(0);
    b.update(Msg::Launched);
    let mut waits = vec![];
    for _ in 0..7 {
        let at = b.update_check_at_ms.unwrap();
        let fx = b.update(Msg::Tick(at));
        assert_eq!(fx, vec![Effect::CheckUpdates { manual: false }]);
        let fx = b.update(Msg::UpdateChecked {
            manual: false,
            result: UpdateCheck::Failed(
                "curl: (6) Could not resolve host: updates.vmmate.com".into(),
            ),
        });
        assert!(fx.is_empty(), "no alert, banner or save: {fx:?}");
        waits.push((b.update_check_at_ms.unwrap() - b.now_ms) / 1000);
    }
    let h = 3600;
    assert_eq!(waits, vec![h, 2 * h, 4 * h, 8 * h, 16 * h, 24 * h, 24 * h]);
    assert_eq!(b.update_failures, 7);
    // a manual check in between says it, and does not grow the backoff
    let fx = b.update(Msg::UpdateChecked {
        manual: true,
        result: UpdateCheck::Failed("offline".into()),
    });
    assert_eq!(
        fx,
        vec![Effect::Alert(copy::update_check_failed("offline"))]
    );
    assert_eq!(b.update_failures, 7);
    // reached: back to once a day, backoff reset
    b.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::UpToDate,
    });
    assert_eq!(b.update_failures, 0);
    assert_eq!(b.update_check_at_ms, Some(b.now_ms + UPDATE_EVERY_S * 1000));
}

#[test]
fn update_opt_out_stops_the_timer() {
    let mut a = auto_app(0);
    a.update(Msg::Launched);
    assert!(a.update_check_at_ms.is_some());
    assert_eq!(a.update(Msg::AutoUpdate(false)), vec![Effect::SavePrefs]);
    assert!(!a.prefs.auto_update);
    assert_eq!(a.update_check_at_ms, None);
    assert!(a.update(Msg::Tick(10 * DAY_MS)).is_empty());
    // a manual check still works
    assert_eq!(
        a.update(Msg::Act(Action::CheckUpdates)),
        vec![Effect::CheckUpdates { manual: true }]
    );
    let fx = a.update(Msg::UpdateChecked {
        manual: true,
        result: UpdateCheck::UpToDate,
    });
    assert!(fx.contains(&Effect::Alert(copy::UP_TO_DATE.into())));
    assert_eq!(a.update_check_at_ms, None, "still opted out");
    a.update(Msg::AutoUpdate(true));
    assert!(a.update_check_at_ms.is_some());
}

#[test]
fn manual_check_answers_in_words() {
    let mut a = ready_app();
    for (result, want) in [
        (
            UpdateCheck::NotConfigured("no key".into()),
            Effect::Alert(copy::updates_off("no key")),
        ),
        (
            UpdateCheck::Failed("curl exit 6".into()),
            Effect::Alert(copy::update_check_failed("curl exit 6")),
        ),
        (
            UpdateCheck::Available(fixtures::offer()),
            Effect::OfferUpdate(copy::update_available(&fixtures::offer())),
        ),
    ] {
        a.update(Msg::Act(Action::CheckUpdates));
        assert_eq!(
            a.update(Msg::Act(Action::CheckUpdates)),
            vec![],
            "one manual check at a time"
        );
        let fx = a.update(Msg::UpdateChecked {
            manual: true,
            result,
        });
        assert!(fx.contains(&want), "{fx:?}");
    }
    assert!(a.update.is_some());
}

#[test]
fn install_and_relaunch_flow() {
    let mut a = ready_app();
    a.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::Available(fixtures::offer()),
    });
    // not while an app install runs
    start_install(&mut a, "/d/setup.exe");
    assert!(a.installing());
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::Alert(copy::UPDATE_INSTALLING.into())]
    );
    // a paused install waits for the person, so it refuses with the same words
    a.install.as_mut().unwrap().step = InstallStep::Paused;
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::Alert(copy::UPDATE_INSTALLING.into())]
    );
    a.update(Msg::InstallDone(Err(InstallError::Cancelled)));
    // install; open apps need a yes first
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::InstallUpdate { force_stop: false }]
    );
    assert_eq!(a.updating, Some(UpdateStep::Starting));
    assert!(a.update(Msg::Act(Action::InstallUpdate)).is_empty(), "once");
    a.update(Msg::UpdateProgress(UpdateStep::Downloading {
        done: 50,
        total: 100,
    }));
    assert_eq!(view::status_line(&a), "Downloading the update… 50%");
    let m = view::menu(&a);
    assert_eq!(m[1].id, MenuId::InstallUpdate);
    assert!(!m[1].enabled, "progress, not a button");
    assert!(
        !m.iter()
            .find(|e| e.id == MenuId::CheckUpdates)
            .unwrap()
            .enabled,
        "no check while installing"
    );
    assert!(a.remove_refusal().is_some());
    assert_eq!(
        a.update(Msg::UpdateDone(Err(UpdateError::AppsOpen))),
        vec![Effect::ConfirmStopForUpdate]
    );
    assert_eq!(a.updating, None);
    assert_eq!(
        a.update(Msg::UpdateStopConfirmed),
        vec![Effect::InstallUpdate { force_stop: true }]
    );
    // an app install cannot start while the app is being replaced
    assert!(
        !a.update(Msg::Act(Action::InstallApp))
            .iter()
            .any(|e| matches!(e, Effect::PickInstaller))
    );
    assert!(
        !a.update(Msg::InstallFile("/d/setup.exe".into()))
            .iter()
            .any(|e| matches!(e, Effect::CheckWillRun { .. } | Effect::StartInstall(_)))
    );
    assert_eq!(a.update(Msg::UpdateDone(Ok(()))), vec![Effect::Relaunch]);
    // the finisher could not start: unblock the app and say how to finish
    assert_eq!(
        a.update(Msg::RelaunchFailed),
        vec![Effect::Alert(copy::RELAUNCH_BY_HAND.into())]
    );
    assert_eq!((a.updating, a.update.clone()), (None, None));
    assert!(a.remove_refusal().is_none());
}

#[test]
fn a_failed_install_keeps_the_offer() {
    let mut a = ready_app();
    a.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::Available(fixtures::offer()),
    });
    a.update(Msg::Act(Action::InstallUpdate));
    let fx = a.update(Msg::UpdateDone(Err(UpdateError::Failed(
        "the download's sha256 does not match the signed feed".into(),
    ))));
    assert_eq!(
        fx,
        vec![Effect::Alert(copy::update_failed(
            "the download's sha256 does not match the signed feed"
        ))]
    );
    assert_eq!(a.updating, None);
    assert!(a.update.is_some());
    assert_eq!(view::menu(&a)[1].title, copy::MENU_INSTALL_UPDATE);
}

#[test]
fn startup_reports_an_update_or_a_rollback() {
    let mut a = app();
    let fx = a.update(Msg::Launched);
    assert_eq!(fx[0], Effect::LoadApps);
    assert_eq!(fx[1], Effect::UpdateStartup);
    assert_eq!(
        a.update(Msg::UpdateStartup(UpdateStartup::Updated {
            from: "0.1.0".into(),
            to: "0.2.0".into()
        })),
        vec![Effect::Announce(copy::updated_to("0.2.0"))]
    );
    assert_eq!(
        a.update(Msg::UpdateStartup(UpdateStartup::RolledBack {
            version: "0.1.0".into(),
            reason: "the new version did not start".into()
        })),
        vec![Effect::Alert(copy::update_rolled_back(
            "0.1.0",
            "the new version did not start"
        ))]
    );
    assert!(
        a.update(Msg::UpdateStartup(UpdateStartup::Nothing))
            .is_empty()
    );
    assert!(
        a.update(Msg::UpdateStartup(UpdateStartup::Superseded))
            .is_empty()
    );
    assert!(!a.update_recover_owed);
    assert!(a.update_pending.is_none());
    assert_eq!(
        a.update(Msg::UpdateStartup(UpdateStartup::Recover)),
        vec![Effect::UpdateRecover]
    );
}

#[test]
fn pending_update_commits_once_on_ready() {
    let commits = |fx: &[Effect]| fx.iter().filter(|e| **e == Effect::UpdateCommit).count();

    // (a) Pending then Ready dispatches UpdateCommit once; announces and clears pending only on
    // UpdateCommitted(true).
    let mut a = app();
    a.update(Msg::Launched);
    let fx = a.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    assert_eq!(commits(&fx), 0);
    let fx = a.update(pass_selftest());
    assert_eq!(commits(&fx), 1);
    assert!(!fx.contains(&Effect::Announce(copy::updated_to("0.2.0"))));
    assert!(a.update_pending.is_some());
    assert!(a.update_committing);
    assert!(a.update_beat_at_ms.is_none());
    let fx2 = a.update(pass_selftest());
    assert_eq!(commits(&fx2), 0);
    assert!(!fx2.contains(&Effect::Announce(copy::updated_to("0.2.0"))));
    let fx3 = a.update(Msg::UpdateCommitted(true));
    assert_eq!(fx3, vec![Effect::Announce(copy::updated_to("0.2.0"))]);
    assert!(a.update_pending.is_none());
    assert!(!a.update_committing);
    assert!(a.update_beat_at_ms.is_none());
    let fx4 = a.update(pass_selftest());
    assert_eq!(commits(&fx4), 0);
    assert!(!fx4.contains(&Effect::Announce(copy::updated_to("0.2.0"))));

    // (b) Ready arrives before Pending: dispatches UpdateCommit immediately on Pending, then
    // announces only on UpdateCommitted(true).
    let mut b = ready_app();
    let fx = b.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    assert_eq!(commits(&fx), 1);
    assert!(!fx.contains(&Effect::Announce(copy::updated_to("0.2.0"))));
    assert!(b.update_pending.is_some());
    assert!(b.update_committing);
    assert!(b.update_beat_at_ms.is_none());
    let fx2 = b.update(Msg::UpdateCommitted(true));
    assert_eq!(fx2, vec![Effect::Announce(copy::updated_to("0.2.0"))]);
    assert!(b.update_pending.is_none());
    assert!(!b.update_committing);

    // (c) Ready commits on first launch too (when setup_done is false and SetupDone emits extra fx).
    let mut c = app();
    c.prefs.setup_done = false;
    c.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    let fx = c.update(pass_selftest());
    assert_eq!(commits(&fx), 1);
    assert!(fx.contains(&Effect::Notify(copy::READY_NOTIFICATION.into())));
    assert!(!fx.contains(&Effect::Announce(copy::updated_to("0.2.0"))));
    assert!(c.update_pending.is_some());
    let fx2 = c.update(Msg::UpdateCommitted(true));
    assert_eq!(fx2, vec![Effect::Announce(copy::updated_to("0.2.0"))]);
    assert!(c.update_pending.is_none());
}

#[test]
fn failed_model_commit_never_announces_or_clears_pending() {
    let commits = |fx: &[Effect]| fx.iter().filter(|e| **e == Effect::UpdateCommit).count();
    let beats = |fx: &[Effect]| fx.iter().filter(|e| **e == Effect::UpdateBeat).count();

    let mut a = app();
    a.update(Msg::Launched);
    a.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    let fx = a.update(pass_selftest());
    assert_eq!(commits(&fx), 1);
    assert!(!fx.contains(&Effect::Announce(copy::updated_to("0.2.0"))));

    // Async commit rejected (rollback already decided): no Announce, pending stays set, latch stays
    // engaged so commit is never re-dispatched and overlapping installs remain refused.
    let fx = a.update(Msg::UpdateCommitted(false));
    assert!(fx.is_empty());
    assert!(a.update_pending.is_some());
    assert!(a.update_committing);
    assert_eq!(a.update_beat_at_ms, None);
    assert_eq!(a.update_refusal(), Some(copy::UPDATE_BUSY.to_string()));

    let fx2 = a.update(pass_selftest());
    assert_eq!(commits(&fx2), 0);
    assert!(!fx2.contains(&Effect::Announce(copy::updated_to("0.2.0"))));
    assert_eq!(beats(&a.update(Msg::Tick(20_000))), 0);
}

#[test]
fn pending_update_reports_only_rollback_worthy_failures() {
    let pending = || UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    };
    let commits = |fx: &[Effect]| fx.iter().filter(|e| **e == Effect::UpdateCommit).count();
    let failures = |fx: &[Effect]| {
        fx.iter()
            .filter(|e| matches!(e, Effect::UpdateFailed(_)))
            .count()
    };

    // (d) SelfTestFailed
    let mut a = app();
    a.update(Msg::UpdateStartup(pending()));
    let fx = a.update(Msg::SetupDone(Ok(SelfTest {
        passed: false,
        diagnostics: "probe failed".into(),
    })));
    assert_eq!(failures(&fx), 1);
    assert_eq!(commits(&fx), 0);
    assert!(fx.contains(&Effect::UpdateFailed("its self-test failed".into())));
    assert!(a.update_pending.is_none());
    assert!(a.update_beat_at_ms.is_none());

    // SetupFailed(DownloadFailed)
    let mut a = app();
    a.update(Msg::UpdateStartup(pending()));
    let fx = a.update(Msg::SetupDone(Err(Failure::new(
        FailureKind::DownloadFailed,
        "engine missing",
    ))));
    assert_eq!(failures(&fx), 1);
    assert_eq!(commits(&fx), 0);
    assert!(fx.contains(&Effect::UpdateFailed("its engine check failed".into())));
    assert!(a.update_pending.is_none());
    assert!(a.update_beat_at_ms.is_none());

    // SetupFailed(Sandbox)
    let mut a = app();
    a.setup = Setup::SetupFailed(Failure::new(FailureKind::Sandbox, "seatbelt"));
    let fx = a.update(Msg::UpdateStartup(pending()));
    assert_eq!(failures(&fx), 1);
    assert_eq!(commits(&fx), 0);
    assert!(fx.contains(&Effect::UpdateFailed("its sandbox check failed".into())));
    assert!(a.update_pending.is_none());

    // Blocked([MacosTooOld])
    let mut a = app();
    a.update(Msg::UpdateStartup(pending()));
    let fx = a.update(Msg::Preflight(Preflight {
        issues: vec![Issue::MacosTooOld {
            have: "15.0".into(),
            need: "27.0".into(),
        }],
        rosetta_missing: false,
    }));
    assert_eq!(failures(&fx), 1);
    assert_eq!(commits(&fx), 0);
    assert!(fx.contains(&Effect::UpdateFailed("it needs a newer macOS".into())));
    assert!(a.update_pending.is_none());

    // Blocked([Disk, MacosTooOld])
    let mut a = app();
    a.update(Msg::UpdateStartup(pending()));
    let fx = a.update(Msg::Preflight(Preflight {
        issues: vec![
            Issue::Disk {
                need: 2_000_000_000,
                have: 100_000,
            },
            Issue::MacosTooOld {
                have: "15.0".into(),
                need: "27.0".into(),
            },
        ],
        rosetta_missing: false,
    }));
    assert_eq!(failures(&fx), 1);
    assert_eq!(commits(&fx), 0);
    assert!(fx.contains(&Effect::UpdateFailed("it needs a newer macOS".into())));
    assert!(a.update_pending.is_none());

    // Blocked([NotAppleSilicon])
    let mut a = app();
    a.update(Msg::UpdateStartup(pending()));
    let fx = a.update(Msg::Preflight(Preflight {
        issues: vec![Issue::NotAppleSilicon],
        rosetta_missing: false,
    }));
    assert_eq!(failures(&fx), 1);
    assert_eq!(commits(&fx), 0);
    assert!(fx.contains(&Effect::UpdateFailed("it does not run on this Mac".into())));
    assert!(a.update_pending.is_none());

    // (e) Blocked([Disk]) only, NeedsRosetta, SetupFailed(Unexpected) keep pending.
    let mut a = app();
    a.update(Msg::UpdateStartup(pending()));
    let fx = a.update(Msg::Preflight(Preflight {
        issues: vec![Issue::Disk {
            need: 2_000_000_000,
            have: 100_000,
        }],
        rosetta_missing: false,
    }));
    assert_eq!(failures(&fx), 0);
    assert_eq!(commits(&fx), 0);
    assert!(a.update_pending.is_some());

    let mut a = app();
    a.update(Msg::UpdateStartup(pending()));
    let fx = a.update(Msg::Preflight(Preflight {
        issues: vec![],
        rosetta_missing: true,
    }));
    assert_eq!(failures(&fx), 0);
    assert_eq!(commits(&fx), 0);
    assert!(a.update_pending.is_some());

    let mut a = app();
    a.update(Msg::UpdateStartup(pending()));
    let fx = a.update(Msg::SetupDone(Err(Failure::new(
        FailureKind::Unexpected,
        "transient",
    ))));
    assert_eq!(failures(&fx), 0);
    assert_eq!(commits(&fx), 0);
    assert!(a.update_pending.is_some());
}

#[test]
fn pending_update_beats_and_refuses_overlapping_install() {
    let beats = |fx: &[Effect]| fx.iter().filter(|e| **e == Effect::UpdateBeat).count();

    let mut a = app();
    a.setup = Setup::NeedsRosetta { installing: false };
    assert_eq!(a.update_refusal(), None);

    a.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    // (g) update_refusal while pending (and Action::InstallUpdate refuses with UPDATE_BUSY)
    assert_eq!(a.update_refusal(), Some(copy::UPDATE_BUSY.to_string()));
    a.update = Some(fixtures::offer());
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::Alert(copy::UPDATE_BUSY.into())]
    );

    // (f) Tick emits UpdateBeat every 5 s while pending
    assert_eq!(a.update_beat_at_ms, Some(1_000 + UPDATE_BEAT_MS));
    assert_eq!(a.next_wake(), Some(UPDATE_BEAT_MS));
    assert_eq!(beats(&a.update(Msg::Tick(5_999))), 0);
    assert_eq!(beats(&a.update(Msg::Tick(6_000))), 1);
    assert_eq!(a.update_beat_at_ms, Some(11_000));
    assert_eq!(beats(&a.update(Msg::Tick(11_000))), 1);

    // Still refused while async commit is in flight; cleared only on UpdateCommitted(true).
    a.update(pass_selftest());
    assert_eq!(a.update_beat_at_ms, None);
    assert_eq!(beats(&a.update(Msg::Tick(20_000))), 0);
    assert_eq!(a.update_refusal(), Some(copy::UPDATE_BUSY.to_string()));
    a.update(Msg::UpdateCommitted(true));
    assert_eq!(a.update_refusal(), None);

    // None after failure
    let mut b = app();
    b.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    b.update(Msg::SetupDone(Err(Failure::new(
        FailureKind::DownloadFailed,
        "broken",
    ))));
    assert_eq!(b.update_beat_at_ms, None);
    assert_eq!(beats(&b.update(Msg::Tick(20_000))), 0);

    // Postponed recovery also refuses new installs while owed.
    let mut c = ready_app();
    assert_eq!(c.update_refusal(), None);
    c.update(Msg::UpdateStartup(UpdateStartup::Recover));
    assert_eq!(c.update_refusal(), Some(copy::UPDATE_BUSY.to_string()));
}

#[test]
fn remove_data_refused_while_update_unresolved() {
    let want_alert = Effect::Alert(
        "VMMate is installing an update. Remove its data when it has finished.".into(),
    );
    let check_refused = |a: &mut App, label: &str| {
        assert!(a.remove_refusal().is_some(), "{label}");
        assert_eq!(
            a.update(Msg::Act(Action::RemoveData)),
            vec![want_alert.clone()],
            "{label}: Action::RemoveData"
        );
        assert_eq!(
            a.update(Msg::RemoveDataConfirmed),
            vec![want_alert.clone()],
            "{label}: Msg::RemoveDataConfirmed"
        );
    };

    // 1. Pending startup confirmation
    let mut a = app();
    a.setup = Setup::NeedsRosetta { installing: false };
    a.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    check_refused(&mut a, "pending");

    // 2. Async committing in flight
    a.update(pass_selftest());
    assert!(a.update_committing);
    check_refused(&mut a, "committing");

    // 3. Rejected commit (rollback decided concurrently)
    a.update(Msg::UpdateCommitted(false));
    check_refused(&mut a, "rejected commit");

    // 4. Resolved commit unlocks both remove-data actions
    let mut ok = ready_app();
    ok.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    ok.update(Msg::UpdateCommitted(true));
    assert_eq!(ok.remove_refusal(), None);
    assert_eq!(
        ok.update(Msg::Act(Action::RemoveData)),
        vec![Effect::ConfirmRemoveData]
    );
    assert_eq!(
        ok.update(Msg::RemoveDataConfirmed),
        vec![Effect::RemoveData]
    );

    // 5. Recover / postponed rollback
    let mut r = ready_app();
    r.update(Msg::UpdateStartup(UpdateStartup::Recover));
    check_refused(&mut r, "recover");

    // 6. Failed build (rollback-worthy startup failure)
    let mut f = app();
    f.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    f.update(Msg::SetupDone(Ok(SelfTest {
        passed: false,
        diagnostics: "failed".into(),
    })));
    check_refused(&mut f, "failed build");
}

#[test]
fn update_heartbeat_active_tracks_pending_lifecycle() {
    let mut a = app();
    a.setup = Setup::NeedsRosetta { installing: false };
    assert!(!a.update_heartbeat_active());

    a.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    assert!(a.update_heartbeat_active());

    // Transient block keeps heartbeat active.
    a.update(Msg::Preflight(Preflight {
        issues: vec![Issue::Disk {
            need: 2_000_000_000,
            have: 100_000,
        }],
        rosetta_missing: false,
    }));
    assert!(a.update_heartbeat_active());

    // Entering commit immediately deactivates modal/tracking heartbeat.
    a.update(pass_selftest());
    assert!(!a.update_heartbeat_active());
    a.update(Msg::UpdateCommitted(true));
    assert!(!a.update_heartbeat_active());

    // Rollback-worthy failure immediately deactivates modal/tracking heartbeat.
    let mut f = app();
    f.update(Msg::UpdateStartup(UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    }));
    assert!(f.update_heartbeat_active());
    f.update(Msg::SetupDone(Err(Failure::new(
        FailureKind::DownloadFailed,
        "broken",
    ))));
    assert!(!f.update_heartbeat_active());

    // Recover never activates modal/tracking heartbeat.
    let mut r = ready_app();
    r.update(Msg::UpdateStartup(UpdateStartup::Recover));
    assert!(!r.update_heartbeat_active());
}

#[test]
fn the_fake_backend_scripts_updates() {
    use crate::fake::{FakeBackend, Scenario};
    let b = FakeBackend::new(
        std::env::temp_dir().join("vmmate-statusbar-fake-unused"),
        Scenario::parse("fast,update-apps"),
    );
    assert!(matches!(b.update_check(), UpdateCheck::Available(_)));
    assert_eq!(b.update_install(false, &|_| {}), Err(UpdateError::AppsOpen));
    let steps = std::sync::Mutex::new(Vec::new());
    assert_eq!(
        b.update_install(true, &|s| steps.lock().unwrap().push(s)),
        Ok(())
    );
    assert_eq!(steps.lock().unwrap().last(), Some(&UpdateStep::Installing));
    let f = FakeBackend::new(
        std::env::temp_dir().join("vmmate-statusbar-fake-unused"),
        Scenario::parse("fast,update-fail"),
    );
    assert!(matches!(
        f.update_install(false, &|_| {}),
        Err(UpdateError::Failed(_))
    ));
}

/// The internet switch (docs/designs/network.md): on by default, moved to Settings while
/// keeping `MenuId::AppsInternet` and `Action::ToggleInternet`.
#[test]
fn apps_internet_switch() {
    let mut a = app();
    assert!(a.prefs.apps_internet);
    assert!(
        view::menu(&a).iter().all(|m| m.id != MenuId::AppsInternet),
        "moved from menu to Settings"
    );
    let setting_on = |a: &App| {
        view::settings(a, false)
            .into_iter()
            .flat_map(|g| g.rows)
            .find_map(|r| match r.control {
                view::SettingControl::Switch {
                    id: view::SettingId::AppsInternet,
                    on,
                } => Some(on),
                _ => None,
            })
            .unwrap()
    };
    assert!(setting_on(&a));
    let fx = a.update(Msg::Act(Action::ToggleInternet));
    assert!(!a.prefs.apps_internet);
    assert!(!setting_on(&a));
    assert!(fx.contains(&Effect::SavePrefs));
    assert!(fx.contains(&Effect::SetNetworkDefault(false)));
    a.update(Msg::NetworkDone);
    let fx = a.update(Msg::Act(Action::ToggleInternet));
    assert!(fx.contains(&Effect::SetNetworkDefault(true)));
    assert!(setting_on(&a));
    assert_eq!(
        MenuId::AppsInternet.msg(),
        Some(Msg::Act(Action::ToggleInternet))
    );
}

/// PM4: "Offer DLSS in games" (Off / Automatic / On) lives in Settings while keeping its
/// `MenuId`s and messages, off at first; a choice saves the preference and tells the controller,
/// and a refusal puts the previous choice back.
#[test]
fn nvidia_submenu() {
    let mut a = app();
    assert!(
        view::menu(&a).iter().all(|e| e.id != MenuId::Nvidia),
        "moved from menu to Settings"
    );
    let selected = |a: &App| -> NvidiaIdent {
        view::settings(a, false)
            .into_iter()
            .flat_map(|g| g.rows)
            .find_map(|r| match r.control {
                view::SettingControl::PopUp {
                    id: view::SettingId::NvidiaIdent,
                    options,
                    selected,
                } => {
                    assert_eq!(options, vec!["Off", "Automatic", "On"]);
                    Some(NvidiaIdent::ALL[selected])
                }
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(selected(&a), DEFAULT_NVIDIA);
    assert_eq!(DEFAULT_NVIDIA, NvidiaIdent::Off);
    assert_eq!(
        MenuId::NvidiaMode(NvidiaIdent::Auto).msg(),
        Some(Msg::Act(Action::SetNvidia(NvidiaIdent::Auto)))
    );
    assert_eq!(MenuId::Nvidia.msg(), None);
    let fx = a.update(Msg::Act(Action::SetNvidia(NvidiaIdent::Auto)));
    assert_eq!(
        fx,
        vec![
            Effect::SavePrefs,
            Effect::SetNvidiaIdent {
                mode: NvidiaIdent::Auto,
                previous: None
            }
        ]
    );
    assert_eq!(selected(&a), NvidiaIdent::Auto);
    assert_eq!(a.prefs.nvidia_ident, Some(NvidiaIdent::Auto));
    // the controller refused: the selection goes back, to no choice
    let fx = a.update(Msg::NvidiaFailed {
        mode: NvidiaIdent::Auto,
        previous: None,
    });
    assert_eq!(fx, vec![Effect::SavePrefs]);
    assert_eq!(a.prefs.nvidia_ident, None);
    assert_eq!(selected(&a), DEFAULT_NVIDIA);
    // a refusal of an older choice leaves a newer one
    a.update(Msg::Act(Action::SetNvidia(NvidiaIdent::On)));
    let fx = a.update(Msg::NvidiaFailed {
        mode: NvidiaIdent::Auto,
        previous: None,
    });
    assert!(fx.is_empty());
    assert_eq!(selected(&a), NvidiaIdent::On);
    // a saved choice of Auto stays Auto even though the default is Off
    let mut saved = app();
    saved.prefs.nvidia_ident = Some(NvidiaIdent::Auto);
    assert_eq!(selected(&saved), NvidiaIdent::Auto);
}

#[test]
fn settings_window_view_data_and_open_effect() {
    let mut a = ready_app();
    let fx = a.update(MenuId::Settings.msg().unwrap());
    assert_eq!(
        fx,
        vec![
            Effect::ReadNvidia,
            Effect::ReadNetworkDefault,
            Effect::ReadLicence,
            Effect::OpenSettings
        ]
    );

    let groups = view::settings(&a, true);
    let titles: Vec<&str> = groups.iter().map(|g| g.title.as_str()).collect();
    assert_eq!(
        titles,
        vec![
            copy::SET_GROUP_GENERAL,
            copy::SET_GROUP_APPS,
            copy::SET_GROUP_ADVANCED
        ]
    );
    let labels: Vec<&str> = groups
        .iter()
        .flat_map(|g| g.rows.iter().map(|r| r.label.as_str()))
        .collect();
    assert_eq!(
        labels,
        vec![
            copy::OPEN_AT_LOGIN,
            copy::AUTO_UPDATE,
            copy::SET_INTERNET,
            crate::agentask::SET_AGENT_INTERNET,
            copy::SET_NVIDIA,
            copy::SET_TERMINAL,
            copy::SET_DIAG,
            copy::SET_DATA,
        ]
    );
    // Open at login reflects the passed bool; Remove… is marked destructive.
    assert!(matches!(
        groups[0].rows[0].control,
        view::SettingControl::Switch {
            id: view::SettingId::OpenAtLogin,
            on: true
        }
    ));
    assert!(matches!(
        groups[2].rows[2].control,
        view::SettingControl::Button {
            action: Action::RemoveData,
            destructive: true,
            enabled: true,
            ..
        }
    ));
    for id in [
        view::SettingId::OpenAtLogin,
        view::SettingId::AutoUpdate,
        view::SettingId::AppsInternet,
        view::SettingId::NvidiaIdent,
        view::SettingId::AgentInternet,
    ] {
        assert_eq!(view::SettingId::from_tag(id.tag()), Some(id));
    }
}

#[test]
fn first_run_and_selftest_failed_use_new_elements() {
    let mut a = app();
    a.setup = Setup::Downloading {
        done: 340_000_000,
        total: 798_000_000,
        eta_s: Some(110),
        offline: false,
    };
    let s = view::screen(&a);
    assert!(matches!(
        &s.els[0],
        El::SetupHeader { title, subtitle }
            if title == copy::W_SETUP_TITLE && subtitle == copy::W_SETUP_SUBTITLE
    ));
    match &s.els[1] {
        El::Steps { items, current } => {
            assert_eq!(*current, 0);
            assert_eq!(items[0].label, copy::STEP_DOWNLOADING);
            assert_eq!(
                items[0].detail.as_deref(),
                Some("340 of 798 MB, about 2 min")
            );
        }
        e => panic!("{e:?}"),
    }

    a.setup = Setup::SelfTestFailed {
        diagnostics: "{}".into(),
    };
    let s = view::screen(&a);
    assert!(matches!(
        &s.els[0],
        El::Status {
            symbol: "xmark.circle.fill",
            tone: Tone::Failure,
            ..
        }
    ));
}

/// PM4: the check mark follows the controller's setting, read at each menu open, so a
/// `vmmate call nvidia_set` from the command line shows; a choice still on its way to the
/// controller wins over the file until the controller answers.
#[test]
fn nvidia_mark_follows_the_controller() {
    let mut a = app();
    let reads = |a: &mut App| a.update(Msg::MenuOpened).contains(&Effect::ReadNvidia);
    assert!(reads(&mut a));
    let fx = a.update(Msg::NvidiaRead(Some(NvidiaIdent::On)));
    assert_eq!(fx, vec![Effect::SavePrefs]);
    assert_eq!(a.prefs.nvidia(), NvidiaIdent::On);
    assert!(
        a.update(Msg::NvidiaRead(Some(NvidiaIdent::On))).is_empty(),
        "unchanged: nothing saved"
    );
    // the file went away: no choice, the default
    assert_eq!(a.update(Msg::NvidiaRead(None)), vec![Effect::SavePrefs]);
    assert_eq!(a.prefs.nvidia_ident, None);
    // a choice on its way: no read, and a late one changes nothing
    a.update(Msg::Act(Action::SetNvidia(NvidiaIdent::Auto)));
    assert!(!reads(&mut a), "no read while the choice is on its way");
    assert!(a.update(Msg::NvidiaRead(Some(NvidiaIdent::Off))).is_empty());
    assert_eq!(a.prefs.nvidia(), NvidiaIdent::Auto);
    a.update(Msg::NvidiaDone);
    assert!(reads(&mut a));
    a.update(Msg::NvidiaRead(Some(NvidiaIdent::Off)));
    assert_eq!(a.prefs.nvidia(), NvidiaIdent::Off);
    // a refused choice ends the wait too
    a.update(Msg::Act(Action::SetNvidia(NvidiaIdent::On)));
    a.update(Msg::NvidiaFailed {
        mode: NvidiaIdent::On,
        previous: Some(NvidiaIdent::Off),
    });
    assert!(reads(&mut a));
}

fn diag_preview() -> DiagPreview {
    DiagPreview {
        listing: "2 items".into(),
        text: "===== versions.txt =====\nVMMate controller: 1\n".into(),
        items: 2,
        total: 42,
    }
}

#[test]
fn collect_diagnostics_previews_then_saves_once() {
    let mut a = ready_app();
    let diag_btn = |a: &App| {
        view::settings(a, false)
            .into_iter()
            .flat_map(|g| g.rows)
            .find_map(|r| match r.control {
                view::SettingControl::Button {
                    action: Action::CollectDiagnostics,
                    title,
                    enabled,
                    ..
                } => Some((title, enabled)),
                _ => None,
            })
            .unwrap()
    };
    assert!(
        view::menu(&a)
            .iter()
            .all(|e| e.id != MenuId::CollectDiagnostics),
        "moved from menu to Settings"
    );
    let (title, enabled) = diag_btn(&a);
    assert_eq!(title, copy::SET_DIAG_BTN);
    assert!(enabled);
    assert_eq!(
        MenuId::from_tag(MenuId::CollectDiagnostics.tag()),
        Some(MenuId::CollectDiagnostics)
    );
    assert_eq!(
        Action::from_tag(Action::CollectDiagnostics.tag()),
        Some(Action::CollectDiagnostics)
    );
    assert_eq!(
        a.update(MenuId::CollectDiagnostics.msg().unwrap()),
        vec![Effect::DiagPreview]
    );
    assert!(!diag_btn(&a).1);
    // a second click while collecting does nothing
    assert!(a.update(Msg::Act(Action::CollectDiagnostics)).is_empty());
    // the preview is shown with Save / Cancel
    assert_eq!(
        a.update(Msg::DiagPreviewed(Ok(diag_preview()))),
        vec![Effect::ConfirmDiagSave(diag_preview())]
    );
    // Save runs the save once, even if confirmed twice
    assert_eq!(a.update(Msg::DiagSaveConfirmed), vec![Effect::DiagSave]);
    assert!(a.update(Msg::DiagSaveConfirmed).is_empty());
    let zip = PathBuf::from("/h/.vmmate/diagnostics/vmmate-diagnostics-1.zip");
    let fx = a.update(Msg::DiagSaved(Ok(zip.clone())));
    assert_eq!(
        fx,
        vec![
            Effect::ShowInFinder(zip.clone()),
            Effect::Alert(copy::diag_saved(&zip.to_string_lossy())),
        ]
    );
    assert_eq!(a.last_diag_zip, Some(zip));
    assert_eq!(a.diag_collect, None);
    assert!(diag_btn(&a).1);
    // a late answer changes nothing
    assert!(a.update(Msg::DiagSaved(Err("late".into()))).is_empty());
}

#[test]
fn collect_diagnostics_cancel_does_nothing() {
    let mut a = ready_app();
    a.update(Msg::Act(Action::CollectDiagnostics));
    a.update(Msg::DiagPreviewed(Ok(diag_preview())));
    assert!(a.update(Msg::DiagCancelled).is_empty());
    assert_eq!(a.diag_collect, None);
    assert_eq!(a.last_diag_zip, None);
    // a stray Save after Cancel saves nothing
    assert!(a.update(Msg::DiagSaveConfirmed).is_empty());
}

#[test]
fn collect_diagnostics_errors_are_shown() {
    let mut a = ready_app();
    a.update(Msg::Act(Action::CollectDiagnostics));
    assert_eq!(
        a.update(Msg::DiagPreviewed(Err("no data".into()))),
        vec![Effect::AlertDetails {
            text: copy::DIAG_FAILED.into(),
            details: "no data".into(),
            report: None,
        }]
    );
    assert_eq!(a.diag_collect, None);
    a.update(Msg::Act(Action::CollectDiagnostics));
    a.update(Msg::DiagPreviewed(Ok(diag_preview())));
    a.update(Msg::DiagSaveConfirmed);
    assert_eq!(
        a.update(Msg::DiagSaved(Err("disk full".into()))),
        vec![Effect::AlertDetails {
            text: copy::DIAG_SAVE_FAILED.into(),
            details: "disk full".into(),
            report: None,
        }]
    );
    assert_eq!(a.diag_collect, None);
    assert_eq!(a.last_diag_zip, None);
}

#[test]
fn base_refresh_shows_in_the_status_line_while_it_runs() {
    let mut a = ready_app();
    a.pane = Pane::Apps;
    assert_eq!(view::status_line(&a), copy::ST_READY);
    let fx = a.update(Msg::BaseRefresh(Some(BaseRefresh {
        base: "win64-ref1-full".into(),
        done: 0,
        total: 2,
    })));
    assert!(fx.is_empty());
    assert_eq!(view::status_line(&a), "Updating Windows (1 of 2)…");
    assert_eq!(view::icon(&a), Icon::Progress(None));
    // read again while it runs
    let at = a.base_refresh_at_ms.expect("polled again");
    assert!(a.next_wake().is_some_and(|w| w <= BASE_REFRESH_POLL_MS));
    assert!(a.update(Msg::Tick(at)).contains(&Effect::PollBaseRefresh));
    a.update(Msg::BaseRefresh(Some(BaseRefresh {
        base: "win64-ref1".into(),
        done: 1,
        total: 2,
    })));
    assert_eq!(view::status_line(&a), "Updating Windows (2 of 2)…");
    // done: back to Ready, no more reads
    a.update(Msg::BaseRefresh(None));
    assert_eq!(view::status_line(&a), copy::ST_READY);
    assert_eq!(a.base_refresh_at_ms, None);
    assert_eq!(copy::st_base_refresh(0, 1), "Updating Windows…");
}

#[test]
fn base_refresh_record_counts_only_while_its_process_lives() {
    let running = br#"{"state":"running","pid":4242,"base":"win64-ref1-full","done":0,"total":1}"#;
    assert_eq!(
        crate::cli::parse_base_refresh(running, |p| p == 4242),
        Some(BaseRefresh {
            base: "win64-ref1-full".into(),
            done: 0,
            total: 1
        })
    );
    // a refresh that died left "running" behind
    assert_eq!(crate::cli::parse_base_refresh(running, |_| false), None);
    assert_eq!(
        crate::cli::parse_base_refresh(br#"{"state":"done","total":1}"#, |_| true),
        None
    );
    assert_eq!(crate::cli::parse_base_refresh(b"not json", |_| true), None);
}

#[test]
fn remove_data_latches_and_blocks_duplicate_remove_and_normal_or_forced_install() {
    let mut a = ready_app();
    a.update = Some(fixtures::offer());
    assert!(!a.removing_data);

    // Non-latched DataRemoved is ignored (no reentrancy / spurious terminate).
    assert!(a.update(Msg::DataRemoved(Ok(()))).is_empty());
    assert!(
        a.update(Msg::DataRemoved(Err("spurious".into())))
            .is_empty()
    );
    assert_eq!(a.setup, Setup::Ready);
    assert!(a.data_removed.is_none());

    // RemoveDataConfirmed latches removing_data before Effect::RemoveData.
    assert_eq!(a.update(Msg::RemoveDataConfirmed), vec![Effect::RemoveData]);
    assert!(a.removing_data);

    // Duplicate remove (confirm & confirmed) is refused while latched.
    assert!(matches!(
        &a.update(Msg::Act(Action::RemoveData))[..],
        [Effect::Alert(_)]
    ));
    assert!(matches!(
        &a.update(Msg::RemoveDataConfirmed)[..],
        [Effect::Alert(_)]
    ));

    // Normal install and forced install (UpdateStopConfirmed) are both blocked while latched.
    assert_eq!(a.update_refusal(), Some(copy::UPDATE_BUSY.to_string()));
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::Alert(copy::UPDATE_BUSY.into())]
    );
    assert!(a.updating.is_none());
    assert!(a.update(Msg::UpdateStopConfirmed).is_empty());
    assert!(a.updating.is_none());

    // Failure clears the latch and reports AlertDetails, allowing retry or update again.
    let fx = a.update(Msg::DataRemoved(Err("locked".into())));
    assert!(!a.removing_data);
    assert!(matches!(
        &fx[..],
        [Effect::AlertDetails { details, .. }] if details == "locked"
    ));
    assert_eq!(a.remove_refusal(), None);
    assert_eq!(a.update_refusal(), None);

    // Success keeps the latch active through termination so nothing can start in the exit window.
    assert_eq!(a.update(Msg::RemoveDataConfirmed), vec![Effect::RemoveData]);
    assert!(a.removing_data);
    assert_eq!(
        a.update(Msg::DataRemoved(Ok(()))),
        vec![Effect::ClearPrefs, Effect::Terminate]
    );
    assert!(a.removing_data);
    assert!(matches!(
        &a.update(Msg::RemoveDataConfirmed)[..],
        [Effect::Alert(_)]
    ));
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::Alert(copy::UPDATE_BUSY.into())]
    );
    assert!(a.update(Msg::UpdateStopConfirmed).is_empty());
}

#[test]
fn remove_data_latch_suppresses_manual_and_auto_update_checks_without_busy_tick_loop() {
    let mut a = ready_app();
    a.prefs.auto_update = true;
    a.update_check_at_ms = Some(a.now_ms + 1_000);
    assert!(a.next_wake().is_some());

    // Latching removing_data clears any pending auto-check deadline so next_wake stays idle.
    assert_eq!(a.update(Msg::RemoveDataConfirmed), vec![Effect::RemoveData]);
    assert!(a.removing_data);
    assert_eq!(a.update_check_at_ms, None);
    assert_eq!(a.next_wake(), None);

    // Manual CheckUpdates is suppressed while latched.
    assert!(a.update(Msg::Act(Action::CheckUpdates)).is_empty());
    assert_eq!(a.update_checking, None);

    // AutoUpdate(true) and a late UpdateChecked while latched do not reschedule checks.
    assert!(a.update(Msg::AutoUpdate(true)).is_empty());
    assert_eq!(a.update_check_at_ms, None);
    let _ = a.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::UpToDate,
    });
    assert_eq!(a.update_check_at_ms, None);
    assert_eq!(a.next_wake(), None);

    // Even if a due deadline is present while latched, Tick clears it without starting a check
    // or leaving a 1 ms busy tick loop.
    a.update_check_at_ms = Some(a.now_ms);
    assert_eq!(a.next_wake(), None);
    let fx = a.update(Msg::Tick(a.now_ms + 10));
    assert!(!fx.iter().any(|e| matches!(e, Effect::CheckUpdates { .. })));
    assert_eq!(a.update_check_at_ms, None);
    assert_eq!(a.update_checking, None);
    assert_eq!(a.next_wake(), None);

    // Failure unlatches removing_data and restores automatic and manual checks.
    let _ = a.update(Msg::DataRemoved(Err("locked".into())));
    assert!(!a.removing_data);
    assert!(a.update_check_at_ms.is_some());
    assert_eq!(
        a.update(Msg::Act(Action::CheckUpdates)),
        vec![Effect::CheckUpdates { manual: true }]
    );
    a.update_checking = None;

    // Success keeps the latch active and checks suppressed through termination.
    assert_eq!(a.update(Msg::RemoveDataConfirmed), vec![Effect::RemoveData]);
    assert_eq!(
        a.update(Msg::DataRemoved(Ok(()))),
        vec![Effect::ClearPrefs, Effect::Terminate]
    );
    assert!(a.removing_data);
    assert_eq!(a.update_check_at_ms, None);
    assert_eq!(a.next_wake(), None);
    assert!(a.update(Msg::Act(Action::CheckUpdates)).is_empty());
}

#[test]
fn engine_blocked_setup_windows_json_triggers_terminal_update_failure() {
    let pending = || UpdateStartup::Pending {
        from: "0.1.0".into(),
        to: "0.2.0".into(),
    };
    let commits = |fx: &[Effect]| fx.iter().filter(|e| **e == Effect::UpdateCommit).count();
    let beats = |fx: &[Effect]| fx.iter().filter(|e| **e == Effect::UpdateBeat).count();
    fn failures(fx: &[Effect]) -> Vec<&str> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::UpdateFailed(r) => Some(r.as_str()),
                _ => None,
            })
            .collect()
    }

    for payload in [
        serde_json::json!({
            "error": {
                "kind": "engine_blocked",
                "message": "engine blocked: macOS stopped the Windows engine as it started (its loader /Applications/vmmate.app/Contents/Resources/wine/bin/wine was killed at launch: its code signature or entitlements are not accepted on this Mac), so no Windows app can run. Install VMMate again from its download."
            }
        }),
        serde_json::json!({
            "error": {
                "kind": "engine_blocked",
                "message": "engine blocked: engine warmup failed: Notepad did not open a window"
            }
        }),
    ] {
        let failure = crate::cli::parse_setup_windows(&payload).unwrap_err();
        assert_eq!(failure.kind, FailureKind::EngineBlocked);
        assert_eq!(
            view::failure_actions(failure.kind),
            vec![(Action::TryAgain, copy::TRY_AGAIN)]
        );

        let mut a = app();
        a.update(Msg::UpdateStartup(pending()));
        assert!(a.update_heartbeat_active());

        let fx = a.update(Msg::SetupDone(Err(failure.clone())));
        assert_eq!(failures(&fx), vec!["its engine check failed"]);
        assert_eq!(commits(&fx), 0);
        assert_eq!(beats(&fx), 0);
        assert!(a.update_pending.is_none());
        assert!(a.update_beat_at_ms.is_none());
        assert!(!a.update_heartbeat_active());
        assert!(a.update_recover_owed);
        assert!(a.update_refusal().is_some());
        assert!(a.remove_refusal().is_some());

        let screen = view::screen(&a);
        assert!(
            screen
                .texts()
                .contains(copy::failure_headline(FailureKind::EngineBlocked))
        );
        assert!(
            !screen
                .texts()
                .contains(copy::failure_headline(FailureKind::DownloadFailed))
        );

        let fx_repeat = a.update(Msg::SetupDone(Err(failure)));
        assert!(failures(&fx_repeat).is_empty());
        assert_eq!(commits(&fx_repeat), 0);
        assert_eq!(beats(&fx_repeat), 0);

        let fx_tick = a.update(Msg::Tick(a.now_ms + 30_000));
        assert!(failures(&fx_tick).is_empty());
        assert_eq!(commits(&fx_tick), 0);
        assert_eq!(beats(&fx_tick), 0);

        let fx_ready = a.update(pass_selftest());
        assert!(failures(&fx_ready).is_empty());
        assert_eq!(commits(&fx_ready), 0);
    }

    let unexpected = crate::cli::parse_setup_windows(&serde_json::json!({
        "error": {"kind": "io", "message": "transient read failed"}
    }))
    .unwrap_err();
    assert_eq!(unexpected.kind, FailureKind::Unexpected);

    let mut u = app();
    u.update(Msg::UpdateStartup(pending()));
    let fx_u = u.update(Msg::SetupDone(Err(unexpected)));
    assert!(failures(&fx_u).is_empty());
    assert_eq!(commits(&fx_u), 0);
    assert!(u.update_pending.is_some());
    assert!(u.update_heartbeat_active());
    assert!(!u.update_recover_owed);
    assert_eq!(beats(&u.update(Msg::Tick(u.now_ms + UPDATE_BEAT_MS))), 1);
}

/// The internet switch follows the controller: read when Settings opens, put back with an alert
/// when a change is refused, and never overwritten while a change is on its way.
#[test]
fn apps_internet_follows_the_controller() {
    let mut a = app();
    let reads = |a: &mut App| {
        a.update(Msg::Act(Action::OpenSettings))
            .contains(&Effect::ReadNetworkDefault)
    };
    assert!(reads(&mut a));
    assert_eq!(a.update(Msg::NetworkRead(false)), vec![Effect::SavePrefs]);
    assert!(!a.prefs.apps_internet);
    a.update(Msg::Act(Action::ToggleInternet));
    assert!(!reads(&mut a), "no read while the change is on its way");
    assert!(a.update(Msg::NetworkRead(false)).is_empty());
    assert!(a.prefs.apps_internet);
    let fx = a.update(Msg::NetworkFailed {
        on: true,
        error: "disk full".into(),
    });
    assert!(!a.prefs.apps_internet, "put back");
    assert!(fx.contains(&Effect::SavePrefs) && fx.contains(&Effect::ReadNetworkDefault));
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::Alert(t) if t.contains("Internet access")))
    );
    a.update(Msg::Act(Action::ToggleInternet));
    a.update(Msg::NetworkDone);
    assert!(a.prefs.apps_internet);
    assert!(reads(&mut a));
}

/// Two quick changes of the internet switch go to the controller one after the other.
#[test]
fn quick_internet_changes_end_on_the_last_choice() {
    let mut a = app();
    let sent = |fx: &[Effect]| {
        fx.iter().find_map(|e| match e {
            Effect::SetNetworkDefault(on) => Some(*on),
            _ => None,
        })
    };
    let fx = a.update(Msg::Act(Action::ToggleInternet));
    assert_eq!(sent(&fx), Some(false));
    let fx = a.update(Msg::Act(Action::ToggleInternet));
    assert_eq!(sent(&fx), None, "waits for the first");
    let fx = a.update(Msg::NetworkDone);
    assert_eq!(sent(&fx), Some(true));
    let fx = a.update(Msg::NetworkDone);
    assert_eq!(fx, vec![Effect::ReadNetworkDefault]);
    assert!(a.prefs.apps_internet);

    // switched off and back on, and the first change is refused: on stays
    a.update(Msg::Act(Action::ToggleInternet));
    a.update(Msg::Act(Action::ToggleInternet));
    let fx = a.update(Msg::NetworkFailed {
        on: false,
        error: "disk full".into(),
    });
    assert!(a.prefs.apps_internet && sent(&fx).is_none());
}

/// The consent and DLSS questions use the shared look: a symbol with the question, and one row of
/// buttons.
#[test]
fn question_windows_have_one_button_row() {
    let states = fixtures::app_states();
    let mut seen = 0;
    for (name, a) in &states {
        if !name.starts_with("Consent:") && !name.starts_with("DLSS:") {
            continue;
        }
        seen += 1;
        let s = view::screen(a);
        assert!(matches!(s.els[0], El::Status { .. }), "{name}");
        if name.ends_with("for an app") {
            let id = &a.consent.as_ref().unwrap().waiting[0];
            let app = a.apps.iter().find(|x| &x.id == id).expect("a sample app");
            assert!(s.texts().contains(&app.name), "{name} names the app");
        }
        let rows = s.els.iter().filter(|e| matches!(e, El::Buttons(_))).count();
        assert_eq!(rows, 1, "{name}");
        assert_eq!(s.buttons().len(), 3, "{name}");
    }
    assert_eq!(seen, 6);
}

#[test]
fn report_a_problem_is_offered_where_something_failed() {
    use crate::backend::InstallError;
    use crate::model::{Install, InstallStep};
    let mut a = ready_app();
    // the menu: always there, about no program
    a.diag_collect = Some(crate::model::DiagStage::Saving);
    let m = view::menu(&a);
    let e = m.iter().find(|e| e.id == MenuId::ReportProblem).unwrap();
    assert!(e.enabled && e.title == "Report a Problem…");
    a.diag_collect = None;
    assert_eq!(
        a.update(MenuId::ReportProblem.msg().unwrap()),
        vec![Effect::ReportProblem(None)]
    );
    // no install failed: its button does nothing
    assert!(a.update(Msg::Act(Action::ReportInstall)).is_empty());

    // a failed install: the program's name, without its folder or extension
    let mut i = Install {
        name: "npp.8.7.Installer.x64.exe".into(),
        path: PathBuf::from("/private/folder/npp.8.7.Installer.x64.exe"),
        pick: 1,
        step: InstallStep::Failed(InstallError::InstallerFailed("secret log line".into())),
        cancelling: false,
        will_run: None,
        store: None,
        signed_in: false,
        folder: None,
    };
    a.install = Some(i.clone());
    let s = view::screen(&a);
    let b: Vec<Action> = s.buttons().iter().map(|b| b.action).collect();
    assert!(b.contains(&Action::ReportInstall), "{b:?}");
    assert!(
        s.buttons()
            .iter()
            .all(|b| !(b.primary && b.action == Action::ReportInstall))
    );
    assert_eq!(
        a.update(Msg::Act(Action::ReportInstall)),
        vec![Effect::ReportProblem(Some("npp.8.7.Installer.x64".into()))]
    );
    // a running install offers none
    i.step = InstallStep::InstallerOpen;
    a.install = Some(i);
    assert!(
        view::screen(&a)
            .buttons()
            .iter()
            .all(|b| b.action != Action::ReportInstall)
    );

    // the alert's button, about the app that didn't open
    assert_eq!(
        a.update(Msg::ReportApp("Pidgin".into())),
        vec![Effect::ReportProblem(Some("Pidgin".into()))]
    );
    // the question says what is filled in, and that reports are public
    for app in [None, Some("Pidgin")] {
        let t = copy::report_body(app);
        for w in [
            "macOS version",
            "Mac model",
            "chip",
            "memory",
            "when the page opens, even if you don’t submit",
            "public",
            "free GitHub account",
            "next to Diagnostics",
        ] {
            assert!(t.contains(w), "{t}");
        }
        assert_eq!(t.contains("this name"), app.is_some());
    }
    assert!(copy::report_title(Some("Pidgin")).contains("Pidgin"));
}

/// The app's own texts don't talk its programs down; test results stay.
#[test]
fn texts_have_no_general_doubts() {
    let copy = include_str!("copy.rs").to_lowercase().replace('’', "'");
    for w in [
        "work yet",
        "not every",
        "may not work in",
        "doesn't work",
        "don't work",
        "may not",
        "might",
        "not tested",
        "will it run",
        "can't promise",
    ] {
        assert!(!copy.contains(w), "{w:?}");
    }
    assert_eq!(
        vmmate_compatdb::Verdict::DoesntWorkYet.label(),
        "Problem found"
    );
}

#[test]
fn the_menu_has_no_technical_words() {
    fn check(name: &str, entries: &[view::MenuEntry]) {
        for e in entries {
            let lower = e.title.to_lowercase();
            for w in ["mcp", "path", "diagnostics", "will it run"] {
                assert!(!lower.contains(w), "{name}: {w:?} in {:?}", e.title);
            }
            check(name, &e.children);
        }
    }
    for (name, a) in fixtures::app_states() {
        check(name, &view::menu(&a));
    }
    let actions: Vec<Action> = view::settings(&ready_app(), false)
        .into_iter()
        .flat_map(|g| g.rows)
        .filter_map(|r| match r.control {
            view::SettingControl::Button { action, .. } => Some(action),
            _ => None,
        })
        .collect();
    assert!(actions.contains(&Action::AddToPath));
    assert!(actions.contains(&Action::CollectDiagnostics));
}
