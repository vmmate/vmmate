//! Tests for the licence window, thank-you state, Settings row and copy (VMMATE_LICENCE).

use std::path::{Path, PathBuf};

use vmmate_key::{Key, KeyError, Licence, SavedKey, State, Versions};
use vmmate_store::consent::Component;

use crate::apps::{OpenedFile, Source};
use crate::backend::{AppFiles, AppRecord, InstallError, OPEN_NEEDS_LICENCE, Preflight, SelfTest};
use crate::copy;
use crate::drive::state_key;
use crate::fixtures;
use crate::model::{
    Action, App, AppBusy, AppOp, Consent, Effect, Install, InstallStep, LicenceAsk, LicenceProblem,
    Msg, OpenedAnswer,
};
use crate::prefs::Prefs;
use crate::view::{self, El, Focus, SettingControl};

const DAY: u64 = 86_400;
const NOW_DAY: u16 = 20_900;
const NOW_S: u64 = NOW_DAY as u64 * DAY;
const ORDER: [u8; 10] = [0x39, 0x7d, 0x7b, 0x95, 0x94, 0xff, 0x50, 0x13, 0x5a, 0xea];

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
    a.wall_s = NOW_S;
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
        env: id.split('-').next().unwrap_or(id).into(),
        exe: format!("C:\\Program Files\\{name}\\{name}.exe"),
        icon: None,
        launcher: None,
        anticheat: None,
        supported: true,
        store: None,
    }
}

fn ended_licence() -> Licence {
    Licence {
        key: SavedKey::None,
        trial_started: Some(NOW_S - (vmmate_key::TRIAL_DAYS + 1) * DAY),
    }
}

fn trial_licence(days_left: u64) -> Licence {
    Licence {
        key: SavedKey::None,
        trial_started: Some(NOW_S - (vmmate_key::TRIAL_DAYS - days_left) * DAY),
    }
}

fn sample_key(versions: Versions) -> Key {
    Key {
        order: ORDER,
        bought: 20_891,
        versions,
    }
}

fn settings_licence_row(a: &App) -> Option<(String, String, Action)> {
    let g = view::settings(a, false)
        .into_iter()
        .find(|g| g.title == copy::SET_GROUP_LICENCE)?;
    let r = g.rows.into_iter().next()?;
    let SettingControl::Button { action, title, .. } = r.control else {
        return None;
    };
    Some((r.detail.unwrap_or_default(), title, action))
}

#[test]
fn off_has_no_group_no_gate_and_leaves_prefs_unchanged() {
    let mut a = ready();
    assert!(a.licence.is_none());
    assert!(a.licence_ask.is_none());
    assert!(!a.licence_ended());
    assert!(settings_licence_row(&a).is_none());
    assert_eq!(view::settings(&a, false).len(), 3);

    // LicenceWindow does nothing while the switch is off.
    assert!(a.update(Msg::Act(Action::LicenceWindow)).is_empty());
    assert!(a.licence_ask.is_none());

    // ReadLicence(None) produces no effects.
    assert!(a.update(Msg::LicenceRead(None)).is_empty());

    // Open and install work normally without gating.
    let putty = rec("e1-0", "PuTTY");
    a.apps = vec![putty.clone()];
    assert_eq!(
        a.update(Msg::Act(Action::App(0, AppOp::Open))),
        vec![Effect::OpenApp(putty)]
    );
    assert_eq!(
        a.update(Msg::Act(Action::InstallApp)),
        vec![Effect::PickInstaller]
    );

    // OpenSettings and MenuOpened push ReadLicence alongside their normal effects.
    let fx = a.update(Msg::Act(Action::OpenSettings));
    let rl = fx.iter().position(|e| *e == Effect::ReadLicence).unwrap();
    let os = fx.iter().position(|e| *e == Effect::OpenSettings).unwrap();
    assert!(rl < os, "ReadLicence must precede OpenSettings: {fx:?}");
}

#[test]
fn ended_gates_every_start_while_running_quit_and_remove_work() {
    let mut a = ready();
    a.store_steam = true;
    let putty = rec("e1-0", "PuTTY");
    let running_app = rec("e2-0", "Inkscape");
    a.apps = vec![putty.clone(), running_app.clone()];
    a.running.insert(running_app.env.clone());
    a.update(Msg::LicenceRead(Some(ended_licence())));
    assert!(a.licence_ended());

    // Open on a stopped app opens Offer and starts nothing.
    let fx = a.update(Msg::Act(Action::App(0, AppOp::Open)));
    assert_eq!(fx, vec![Effect::OpenWindow]);
    assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));
    assert!(a.busy.is_empty());

    // InstallApp, drop (InstallFile), AddSteam and InstallAnyway all gate to Offer.
    a.licence_ask = None;
    assert_eq!(
        a.update(Msg::Act(Action::InstallApp)),
        vec![Effect::OpenWindow]
    );
    assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));

    a.licence_ask = None;
    let fx = a.update(Msg::InstallFile(PathBuf::from("/tmp/setup.exe")));
    assert_eq!(fx, vec![Effect::OpenWindow]);
    assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));
    assert!(a.install.is_none());

    a.licence_ask = None;
    let fx = a.update(Msg::Act(Action::AddSteam));
    assert_eq!(fx, vec![Effect::OpenWindow]);
    assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));
    assert!(a.install.is_none());

    a.licence_ask = None;
    a.install = Some(Install {
        name: "setup.exe".into(),
        path: PathBuf::from("/tmp/setup.exe"),
        pick: 1,
        step: InstallStep::Paused,
        cancelling: false,
        will_run: None,
        store: None,
        signed_in: false,
        folder: None,
    });
    let fx = a.update(Msg::Act(Action::InstallAnyway));
    assert_eq!(fx, vec![Effect::OpenWindow]);
    assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));
    assert_eq!(
        a.install.as_ref().map(|i| &i.step),
        Some(&InstallStep::Paused)
    );
    a.install = None;

    // A running app still comes forward; Quit and Remove still work.
    a.licence_ask = None;
    assert_eq!(
        a.update(Msg::Act(Action::App(1, AppOp::Open))),
        vec![Effect::ShowApp(running_app.clone())]
    );
    assert_eq!(
        a.update(Msg::Act(Action::App(1, AppOp::Stop))),
        vec![Effect::StopApp {
            app: running_app,
            force: false,
        }]
    );
    assert_eq!(
        a.update(Msg::Act(Action::App(0, AppOp::Remove))),
        vec![Effect::ConfirmRemoveApp {
            app: putty,
            also: vec![],
        }]
    );
    assert!(a.licence_ask.is_none());

    // Controller refusal (`OPEN_NEEDS_LICENCE`) opens Offer without an alert, plus ReadLicence.
    a.busy.insert("e1-0".into(), AppBusy::Opening);
    let fx = a.update(Msg::AppDone {
        id: "e1-0".into(),
        op: AppOp::Open,
        result: Err(OPEN_NEEDS_LICENCE.into()),
    });
    assert_eq!(fx, vec![Effect::OpenWindow, Effect::ReadLicence]);
    assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));
}

#[test]
fn an_install_refused_by_the_controller_leads_to_the_offer() {
    let mut a = ready();
    a.install = Some(Install {
        name: "setup.exe".into(),
        path: PathBuf::from("/tmp/setup.exe"),
        pick: 1,
        step: InstallStep::Preparing,
        cancelling: false,
        will_run: None,
        store: None,
        signed_in: false,
        folder: None,
    });
    let fx = a.update(Msg::InstallDone(Err(InstallError::NeedsLicence)));
    assert_eq!(fx, vec![Effect::OpenWindow, Effect::ReadLicence]);
    assert!(a.install.is_none());
    assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));
}

#[test]
fn what_the_person_asks_for_replaces_the_licence_window() {
    let install = || Install {
        name: "setup.exe".into(),
        path: PathBuf::from("/tmp/setup.exe"),
        pick: 1,
        step: InstallStep::Preparing,
        cancelling: false,
        will_run: None,
        store: None,
        signed_in: false,
        folder: None,
    };
    let open = || {
        let mut a = ready();
        a.store_steam = true;
        a.licence = Some(trial_licence(5));
        a.licence_ask = Some(LicenceAsk::Offer);
        a
    };

    let mut a = open();
    a.update(Msg::Act(Action::Components));
    assert!(a.licence_ask.is_none());

    for action in [Action::InstallApp, Action::AddSteam] {
        let mut a = open();
        a.install = Some(install());
        a.update(Msg::Act(action));
        assert!(a.licence_ask.is_none(), "{action:?} while installing");
    }

    let mut a = open();
    a.update(Msg::Act(Action::AddSteam));
    assert!(a.licence_ask.is_none());

    let mut a = open();
    a.update(Msg::InstallFile(PathBuf::from("/tmp/setup.exe")));
    assert!(a.licence_ask.is_none());

    let mut a = open();
    a.apps = vec![rec("e1-0", "PuTTY")];
    a.consent = Some(Consent {
        component: Component::VisualCpp,
        waiting: vec!["e1-0".into()],
    });
    a.update(Msg::Act(Action::App(0, AppOp::Open)));
    assert!(a.licence_ask.is_none());
    assert!(a.consent.is_some());
}

#[test]
fn removing_the_data_names_the_key_only_when_one_is_saved() {
    let mut a = ready();
    let plain = copy::remove_confirm(1, "/Users/p/.vmmate");
    assert_eq!(a.remove_confirm(1, "/Users/p/.vmmate"), plain);
    assert!(plain.contains("command link, login item and settings. This"));
    a.licence = Some(ended_licence());
    assert_eq!(a.remove_confirm(1, "/Users/p/.vmmate"), plain);
    a.licence = Some(Licence {
        key: SavedKey::Good(sample_key(Versions::Lifetime)),
        trial_started: None,
    });
    assert!(
        a.remove_confirm(1, "/Users/p/.vmmate")
            .contains("your saved license key (you can enter it again from the email). This")
    );
}

#[test]
fn enter_key_again_keeps_what_was_typed() {
    let mut a = ready();
    a.licence = Some(ended_licence());
    a.update(Msg::Act(Action::LicenceEnter));
    a.update(Msg::ValueEdited("VMMATE-0415".into()));
    let before = a.licence_ask.clone();
    assert_eq!(
        a.update(Msg::Act(Action::LicenceWindow)),
        vec![Effect::OpenWindow]
    );
    assert_eq!(a.licence_ask, before);
}

#[test]
fn show_all_apps_leaves_the_licence_window() {
    let mut a = ready();
    a.licence_ask = Some(LicenceAsk::Offer);
    a.update(Msg::Act(Action::ShowApps));
    assert!(a.licence_ask.is_none());
}

fn opened(p: &str) -> OpenedFile {
    OpenedFile {
        path: p.into(),
        dev: 1,
        ino: 2,
        size: 3,
        modified: 4,
        downloaded: false,
    }
}

fn finder(a: &mut App, p: &str) -> Vec<Effect> {
    a.update(Msg::FilesOpened {
        files: vec![opened(p)],
        other: 0,
    })
}

fn asks(p: &str) -> Vec<Effect> {
    vec![Effect::AskOpened {
        file: opened(p),
        more: 0,
    }]
}

fn licensed() -> Licence {
    Licence {
        key: SavedKey::Good(sample_key(Versions::Lifetime)),
        trial_started: Some(NOW_S - (vmmate_key::TRIAL_DAYS + 1) * DAY),
    }
}

fn ready_with(apps: Vec<AppRecord>, licence: Option<Licence>) -> App {
    let mut a = ready();
    a.update(Msg::AppsLoaded(apps));
    a.licence = licence;
    a
}

#[test]
fn a_finder_file_is_asked_about_at_once_when_off_in_the_trial_and_with_a_key() {
    let not_started = Licence {
        key: SavedKey::None,
        trial_started: None,
    };
    for licence in [
        None,
        Some(not_started),
        Some(trial_licence(5)),
        Some(licensed()),
    ] {
        let mut a = ready_with(vec![], licence);
        assert_eq!(finder(&mut a, "/d/setup.exe"), asks("/d/setup.exe"));
        a.update(Msg::OpenedAnswer(
            opened("/d/setup.exe"),
            OpenedAnswer::Open,
        ));
        assert!(a.installing() && a.licence_ask.is_none());
    }
}

#[test]
fn a_finder_file_waits_for_the_key_after_the_trial() {
    let mut a = ready_with(vec![], Some(ended_licence()));
    // the offer instead of a question that leads nowhere; again: it comes forward
    for _ in 0..2 {
        assert_eq!(finder(&mut a, "/d/setup.exe"), vec![Effect::OpenWindow]);
        assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));
        assert_eq!(a.opened.len(), 1);
    }

    // a key: the thank-you stays until it is closed, then the file's question comes
    for close in [Msg::Act(Action::LicenceDone), Msg::WindowClosed] {
        let mut b = a.clone();
        b.update(Msg::Act(Action::LicenceEnter));
        b.update(Msg::LicenceEntered(Ok(sample_key(Versions::Lifetime))));
        assert_eq!(b.update(Msg::LicenceRead(Some(licensed()))), vec![]);
        assert!(matches!(b.licence_ask, Some(LicenceAsk::Thanks(_))));
        assert_eq!(b.update(close), asks("/d/setup.exe"));
    }

    // without a key: leaving the window forgets the file, and the next one leads to it again
    for close in [
        Msg::Act(Action::LicenceNotNow),
        Msg::Act(Action::ShowApps),
        Msg::WindowClosed,
    ] {
        let mut b = a.clone();
        b.update(close);
        assert!(b.licence_ask.is_none() && b.opened.is_empty());
        assert_eq!(finder(&mut b, "/d/other.exe"), vec![Effect::OpenWindow]);
        assert_eq!(b.licence_ask, Some(LicenceAsk::Offer));
    }
}

#[test]
fn a_file_opened_after_the_licence_window_was_left_leads_to_it_again() {
    for close in [
        Msg::Act(Action::LicenceNotNow),
        Msg::Act(Action::ShowApps),
        Msg::Act(Action::Components),
        Msg::WindowClosed,
    ] {
        let mut a = ready_with(vec![], Some(ended_licence()));
        finder(&mut a, "/d/a.exe");
        // a question waits under the licence window
        a.consent = Some(Consent {
            component: Component::VisualCpp,
            waiting: vec![],
        });
        a.update(close.clone());
        assert!(a.licence_ask.is_none() && a.consent.is_some(), "{close:?}");
        assert!(a.opened.is_empty() && !a.opened_refused, "{close:?}");

        // the next file waits for that question, then the licence window comes for it
        finder(&mut a, "/d/b.exe");
        assert!(a.licence_ask.is_none(), "{close:?}");
        a.consent = None;
        a.update(Msg::Tick(2_000));
        assert_eq!(a.licence_ask, Some(LicenceAsk::Offer), "{close:?}");
        assert_eq!(a.opened, [opened("/d/b.exe")], "{close:?}");
    }
}

#[test]
fn a_trial_that_ends_during_the_files_question_leads_to_the_offer() {
    let mut a = ready_with(vec![], Some(trial_licence(1)));
    finder(&mut a, "/d/setup.exe");
    a.licence = Some(ended_licence());
    let fx = a.update(Msg::OpenedAnswer(
        opened("/d/setup.exe"),
        OpenedAnswer::Open,
    ));
    assert_eq!(fx, vec![Effect::OpenWindow]);
    assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));
    assert!(a.install.is_none() && a.opened_agreed.is_none());
    assert_eq!(a.opened.len(), 1);
}

#[test]
fn an_added_programs_file_opens_it_once_there_is_a_key() {
    let game = rec("e1-0", "Game");
    let mut a = ready_with(vec![game.clone()], Some(ended_licence()));
    a.update(Msg::SourcesLoaded(vec![Source {
        app: game.id.clone(),
        path: "/d/game.exe".into(),
        size: 3,
        modified: 4,
    }]));
    // it runs already: it comes forward
    a.running.insert(game.env.clone());
    assert_eq!(
        finder(&mut a, "/d/game.exe"),
        vec![Effect::ShowApp(game.clone())]
    );
    assert!(a.licence_ask.is_none());
    a.running.clear();

    assert_eq!(finder(&mut a, "/d/game.exe"), vec![Effect::OpenWindow]);
    assert!(a.busy.is_empty());
    assert_eq!(
        a.update(Msg::LicenceRead(Some(licensed()))),
        vec![Effect::OpenApp(game)]
    );
    assert!(a.opened.is_empty());
}

#[test]
fn a_finder_file_never_covers_the_licence_window() {
    let mut a = ready_with(vec![], Some(trial_licence(5)));
    a.update(Msg::Act(Action::LicenceWindow));
    assert_eq!(finder(&mut a, "/d/setup.exe"), vec![Effect::OpenWindow]);
    assert_eq!(
        a.update(Msg::Act(Action::LicenceNotNow)),
        asks("/d/setup.exe")
    );
}

#[test]
fn trial_allows_opening_and_reminds_in_the_last_three_days() {
    let mut a = ready();
    let putty = rec("e1-0", "PuTTY");
    a.apps = vec![putty.clone()];

    // 4 days left: no notice yet.
    assert!(
        a.update(Msg::LicenceRead(Some(trial_licence(4))))
            .is_empty()
    );
    assert_eq!(
        a.update(Msg::Act(Action::App(0, AppOp::Open))),
        vec![Effect::OpenApp(putty)]
    );

    // From 3 days on every read asks for the reminder: the file in the data folder, which the
    // launchers share, makes it one (`vmmate_key::claim_notice`).
    for days in [3, 2, 1] {
        let fx = a.update(Msg::LicenceRead(Some(trial_licence(days))));
        assert_eq!(fx, vec![Effect::RemindOfTrial(days)]);
    }
    for l in [ended_licence(), licensed()] {
        assert!(a.update(Msg::LicenceRead(Some(l))).is_empty());
    }
}

#[test]
fn buy_enter_wrong_key_and_right_key_flow() {
    let mut a = ready();
    a.update(Msg::LicenceRead(Some(ended_licence())));

    // Settings button opens Offer when trial ended.
    assert_eq!(
        a.update(Msg::Act(Action::LicenceWindow)),
        vec![Effect::OpenWindow]
    );
    assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));
    assert_eq!(state_key(&a), "licence-offer");

    // Buy opens browser and advances to Enter with from_offer = true.
    assert_eq!(
        a.update(Msg::Act(Action::LicenceBuy)),
        vec![Effect::OpenUrl(copy::LICENCE_BUY_URL)]
    );
    assert_eq!(
        a.licence_ask,
        Some(LicenceAsk::Enter {
            text: String::new(),
            problem: None,
            from_offer: true,
        })
    );
    assert_eq!(state_key(&a), "licence-key");

    // Blank text disables Use Key and ignores LicenceUseKey.
    let scr = view::screen(&a);
    assert_eq!(scr.focus, Some(Focus::Value));
    let use_btn = scr
        .buttons()
        .into_iter()
        .find(|b| b.action == Action::LicenceUseKey)
        .unwrap();
    assert!(!use_btn.enabled);
    assert!(a.update(Msg::Act(Action::LicenceUseKey)).is_empty());

    // Find My Key opens the lost-key URL.
    assert_eq!(
        a.update(Msg::Act(Action::LicenceFindKey)),
        vec![Effect::OpenUrl(copy::LICENCE_LOST_URL)]
    );

    // Entering text enables Use Key; wrong key shows problem; typing clears problem.
    a.update(Msg::ValueEdited("VMMATE-SHORT".into()));
    assert_eq!(
        a.update(Msg::Act(Action::LicenceUseKey)),
        vec![Effect::EnterLicence("VMMATE-SHORT".into())]
    );
    let fx = a.update(Msg::LicenceEntered(Err(KeyError::Incomplete.into())));
    assert_eq!(
        fx,
        vec![Effect::Announce(
            copy::licence_problem(&LicenceProblem::Incomplete).into()
        )]
    );
    assert!(
        view::screen(&a)
            .texts()
            .contains(copy::licence_problem(&LicenceProblem::Incomplete))
    );
    let kinds =
        |a: &App| -> Vec<&'static str> { view::screen(a).els.iter().map(El::kind).collect() };
    let with_problem = kinds(&a);
    a.update(Msg::ValueEdited("VMMATE-NEXT".into()));
    assert_eq!(
        kinds(&a),
        with_problem,
        "typing after a wrong key must not rebuild the window around the field"
    );
    assert!(matches!(
        a.licence_ask,
        Some(LicenceAsk::Enter { problem: None, .. })
    ));

    // Right key moves to Thanks, pushes ReadLicence and announces.
    let key = sample_key(Versions::Lifetime);
    let fx = a.update(Msg::LicenceEntered(Ok(key)));
    assert_eq!(
        fx,
        vec![
            Effect::ReadLicence,
            Effect::Announce(copy::LICENCE_THANKS_TITLE.into()),
        ]
    );
    assert_eq!(a.licence_ask, Some(LicenceAsk::Thanks(key)));
    assert_eq!(state_key(&a), "licence-thanks");

    // Settings reflects lifetime, dated, and past-dated states with order line.
    a.update(Msg::LicenceRead(Some(Licence {
        key: SavedKey::Good(key),
        trial_started: None,
    })));
    let (detail, btn, action) = settings_licence_row(&a).unwrap();
    assert_eq!(action, Action::LicenceWindow);
    assert_eq!(btn, copy::SET_LICENCE_KEY_BTN);
    assert!(detail.starts_with("Lifetime license, all new versions included\nOrder "));
    assert!(detail.contains(&key.order_text()));

    let dated = sample_key(Versions::Until(21_257));
    a.update(Msg::LicenceRead(Some(Licence {
        key: SavedKey::Good(dated),
        trial_started: None,
    })));
    let (detail, btn, _) = settings_licence_row(&a).unwrap();
    assert_eq!(btn, copy::SET_LICENCE_KEY_BTN);
    assert!(detail.starts_with(&format!(
        "Licensed, new versions until {}\nOrder {}",
        vmmate_key::date_text(21_257),
        dated.order_text()
    )));

    let past = sample_key(Versions::Until(NOW_DAY - 1));
    a.update(Msg::LicenceRead(Some(Licence {
        key: SavedKey::Good(past),
        trial_started: None,
    })));
    let (detail, _, _) = settings_licence_row(&a).unwrap();
    assert_eq!(
        detail,
        format!(
            "Licensed. New versions were included until {}, and VMMate keeps working.\nOrder {}",
            vmmate_key::date_text(NOW_DAY - 1),
            past.order_text()
        )
    );
}

#[test]
fn cancel_and_window_close_preserve_underlying_consent() {
    let mut a = ready();
    a.update(Msg::LicenceRead(Some(ended_licence())));
    a.consent = Some(Consent {
        component: Component::VisualCpp,
        waiting: vec![],
    });

    // Offer -> Enter -> Cancel returns to Offer.
    a.update(Msg::Act(Action::LicenceWindow));
    a.update(Msg::Act(Action::LicenceEnter));
    a.update(Msg::Act(Action::LicenceCancel));
    assert_eq!(a.licence_ask, Some(LicenceAsk::Offer));

    // Not Now closes licence_ask and keeps consent intact.
    a.update(Msg::Act(Action::LicenceNotNow));
    assert!(a.licence_ask.is_none());
    assert!(a.consent.is_some());

    // Direct Enter (when licensed or unreadable): Cancel closes completely.
    a.update(Msg::LicenceRead(Some(Licence {
        key: SavedKey::Unreadable,
        trial_started: None,
    })));
    a.update(Msg::Act(Action::LicenceWindow));
    assert!(matches!(
        a.licence_ask,
        Some(LicenceAsk::Enter {
            from_offer: false,
            ..
        })
    ));
    a.update(Msg::Act(Action::LicenceCancel));
    assert!(a.licence_ask.is_none());

    // WindowClosed closes licence_ask first and leaves consent untouched.
    a.update(Msg::Act(Action::LicenceWindow));
    assert!(a.licence_ask.is_some());
    assert_eq!(a.update(Msg::WindowClosed), vec![Effect::OpenWindow]);
    assert!(a.licence_ask.is_none());
    assert!(a.consent.is_some());

    // Late LicenceEntered when Enter is gone: Ok still triggers ReadLicence, Err is dropped.
    let key = sample_key(Versions::Lifetime);
    assert_eq!(
        a.update(Msg::LicenceEntered(Ok(key))),
        vec![Effect::ReadLicence]
    );
    assert!(a.licence_ask.is_none());
    assert!(
        a.update(Msg::LicenceEntered(Err(LicenceProblem::NotGenuine)))
            .is_empty()
    );
    assert!(a.licence_ask.is_none());
}

#[test]
fn licence_copy_rules_buttons_and_action_tags() {
    let lifetime = sample_key(Versions::Lifetime);
    let dated = sample_key(Versions::Until(21_257));
    let past = sample_key(Versions::Until(NOW_DAY - 1));

    let mut all_texts = vec![
        copy::LICENCE_ENDED_TITLE.to_string(),
        copy::LICENCE_ENDED_BODY.to_string(),
        copy::licence_trial_title(1),
        copy::licence_trial_title(12),
        copy::LICENCE_TRIAL_BODY.to_string(),
        copy::licence_not_started_title(),
        copy::LICENCE_NOT_STARTED_BODY.to_string(),
        copy::LICENCE_BUY_NOTE.to_string(),
        copy::LICENCE_BUY.to_string(),
        copy::LICENCE_ENTER.to_string(),
        copy::LICENCE_NOT_NOW.to_string(),
        copy::LICENCE_KEY_TITLE.to_string(),
        copy::LICENCE_KEY_BODY.to_string(),
        copy::LICENCE_KEY_PLACEHOLDER.to_string(),
        copy::LICENCE_KEY_A11Y.to_string(),
        copy::LICENCE_KEY_PRIVATE.to_string(),
        copy::LICENCE_KEY_USE.to_string(),
        copy::LICENCE_KEY_FIND.to_string(),
        copy::LICENCE_KEY_CANCEL.to_string(),
        copy::licence_problem(&LicenceProblem::Incomplete).to_string(),
        copy::licence_problem(&LicenceProblem::NotGenuine).to_string(),
        copy::licence_problem(&LicenceProblem::NewerVersion).to_string(),
        copy::licence_problem(&LicenceProblem::NotSaved).to_string(),
        copy::LICENCE_THANKS_TITLE.to_string(),
        copy::licence_thanks(&lifetime),
        copy::licence_thanks(&dated),
        copy::licence_notice(1),
        copy::licence_notice(3),
        copy::SET_GROUP_LICENCE.to_string(),
        copy::SET_LICENCE.to_string(),
        copy::SET_LICENCE_TRIAL_BTN.to_string(),
        copy::SET_LICENCE_KEY_BTN.to_string(),
        copy::licence_status(&State::NotStarted, NOW_DAY),
        copy::licence_status(&State::Trial { days_left: 1 }, NOW_DAY),
        copy::licence_status(&State::Trial { days_left: 12 }, NOW_DAY),
        copy::licence_status(&State::Ended, NOW_DAY),
        copy::licence_status(&State::Licensed(lifetime), NOW_DAY),
        copy::licence_status(&State::Licensed(dated), NOW_DAY),
        copy::licence_status(&State::Licensed(past), NOW_DAY),
        copy::licence_status(&State::KeyUnreadable, NOW_DAY),
    ];
    for (name, a) in fixtures::app_states() {
        if name.starts_with("Licence:") {
            all_texts.push(view::screen(&a).texts());
        }
    }

    for t in &all_texts {
        let lower = t.to_lowercase();
        for forbidden in [
            "wine",
            "environment",
            "sandbox",
            "prefix",
            "$",
            "€",
            "licence",
            "buy",
        ] {
            assert!(
                !lower.contains(forbidden),
                "forbidden {forbidden:?} in {t:?}"
            );
        }
    }

    // Lifetime texts contain neither "until" nor "renew".
    for t in [
        copy::licence_thanks(&lifetime),
        copy::licence_status(&State::Licensed(lifetime), NOW_DAY),
    ] {
        let lower = t.to_lowercase();
        assert!(!lower.contains("until"), "unexpected 'until' in {t:?}");
        assert!(!lower.contains("renew"), "unexpected 'renew' in {t:?}");
    }

    // Button titles on each screen.
    let mut a = ready();
    a.update(Msg::LicenceRead(Some(ended_licence())));
    a.licence_ask = Some(LicenceAsk::Offer);
    let offer_scr = view::screen(&a);
    let offer_btns: Vec<&str> = offer_scr
        .buttons()
        .into_iter()
        .map(|b| b.title.as_str())
        .collect();
    assert_eq!(
        offer_btns,
        vec![
            copy::LICENCE_NOT_NOW,
            copy::LICENCE_ENTER,
            copy::LICENCE_BUY
        ]
    );

    a.licence_ask = Some(LicenceAsk::Enter {
        text: "VMMATE-X".into(),
        problem: None,
        from_offer: true,
    });
    let enter_scr = view::screen(&a);
    assert!(
        enter_scr
            .els
            .iter()
            .any(|e| matches!(e, El::KeyField { .. }))
    );
    let enter_btns: Vec<&str> = enter_scr
        .buttons()
        .into_iter()
        .map(|b| b.title.as_str())
        .collect();
    assert_eq!(
        enter_btns,
        vec![
            copy::LICENCE_KEY_FIND,
            copy::LICENCE_KEY_CANCEL,
            copy::LICENCE_KEY_USE,
        ]
    );

    a.licence_ask = Some(LicenceAsk::Thanks(lifetime));
    let thanks_scr = view::screen(&a);
    let thanks_btns: Vec<&str> = thanks_scr
        .buttons()
        .into_iter()
        .map(|b| b.title.as_str())
        .collect();
    assert_eq!(thanks_btns, vec![copy::DONE]);

    // Every Action::ALL tag round-trips uniquely.
    for action in Action::ALL {
        assert_eq!(Action::from_tag(action.tag()), Some(action));
    }
}

#[test]
fn an_apps_files_show_after_the_trial_and_while_it_is_busy() {
    let putty = rec("e1-0", "PuTTY");
    let mut a = ready_with(vec![putty.clone()], Some(ended_licence()));
    let show = Msg::Act(Action::App(0, AppOp::ShowFiles));
    assert_eq!(
        a.update(show.clone()),
        vec![Effect::ShowAppFiles(putty.clone())]
    );
    a.busy.insert(putty.id.clone(), AppBusy::Opening);
    assert!(
        view::app_ops(&a, 0)
            .iter()
            .any(|(op, _, on)| *op == AppOp::ShowFiles && *on)
    );
    assert_eq!(a.update(show), vec![Effect::ShowAppFiles(putty)]);
    assert!(a.licence_ask.is_none());
}

#[test]
fn an_apps_files_open_in_the_finder_or_say_why_not() {
    let mut a = ready_with(vec![], Some(trial_licence(9)));
    let done = |result| Msg::AppFiles {
        name: "PuTTY".into(),
        result,
    };
    let files = |checked| AppFiles {
        folder: "/d/Documents".into(),
        checked,
    };
    let show = Effect::ShowInFinder("/d/Documents".into());
    assert_eq!(a.update(done(Ok(files(true)))), vec![show.clone()]);
    assert_eq!(
        a.update(done(Ok(files(false)))),
        vec![Effect::Alert(copy::app_files_unchecked("PuTTY")), show]
    );
    let missing = |can_open| vec![Effect::Alert(copy::no_app_files("PuTTY", can_open))];
    assert_eq!(a.update(done(Err("gone".into()))), missing(true));
    // after the trial nobody can "open it once"
    a.update(Msg::LicenceRead(Some(ended_licence())));
    assert_eq!(a.update(done(Err("gone".into()))), missing(false));
    assert!(!copy::no_app_files("PuTTY", false).contains("open it"));
}

#[test]
fn the_trial_is_read_daily_without_automatic_updates() {
    let mut a = ready();
    a.prefs.auto_update = false;
    a.update_check_at_ms = None;
    assert!(a.licence_read_at_ms.is_none(), "licensing is off");
    a.update(Msg::LicenceRead(Some(trial_licence(9))));
    let at = a.licence_read_at_ms.unwrap();
    assert!(a.next_wake().is_some());
    assert!(!a.update(Msg::Tick(at - 1)).contains(&Effect::ReadLicence));
    assert!(a.update(Msg::Tick(at)).contains(&Effect::ReadLicence));
}

/// People read American English everywhere in the app, not only in the licence window.
#[test]
fn no_text_a_person_reads_says_licence() {
    let source = include_str!("copy.rs");
    for (i, l) in source.lines().enumerate() {
        let quoted: String = l.split('"').skip(1).step_by(2).collect();
        assert!(
            l.trim_start().starts_with("//") || !quoted.to_lowercase().contains("licence"),
            "copy.rs:{}: {l}",
            i + 1
        );
    }
}
