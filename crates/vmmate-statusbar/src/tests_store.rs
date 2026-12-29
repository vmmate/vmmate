//! Store games' Mac launchers and "Add Games to Mac Steam" (block LS2, VMMATE_STORE_MACSTEAM=1):
//! the model's side. The scan, the launcher and the shortcuts file are the backend's and the
//! controller's (vmmate macsteam, crates/vmmate-macsteam).

use std::path::{Path, PathBuf};

use serde_json::json;
use vmmate_macsteam::store::Game;

use crate::backend::*;
use crate::copy;
use crate::model::*;
use crate::prefs::Prefs;
use crate::view::{self, MenuId};

fn ready(store_on: bool) -> App {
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
    a.store_on = store_on;
    a.update(Msg::Launched);
    a.update(Msg::Preflight(Preflight::default()));
    a.update(Msg::SetupDone(Ok(SelfTest {
        passed: true,
        diagnostics: String::new(),
    })));
    a
}

fn game(env: &str, appid: u64) -> Game {
    Game {
        env: env.into(),
        appid,
        name: format!("Game {appid}"),
        exe: Some(format!(
            "C:\\Program Files (x86)\\Steam\\steamapps\\common\\G{appid}\\g.exe"
        )),
        client: "C:\\Program Files (x86)\\Steam\\steam.exe".into(),
        icon: Some(PathBuf::from(format!(
            "/h/apps/icons/{env}-steam-{appid}.png"
        ))),
        portrait: None,
        header: None,
        hero: None,
        anticheat: None,
        root: None,
    }
}

fn scanned(games: Vec<Game>) -> Msg {
    Msg::StoreGames(Ok((vec!["s1".into()], games)))
}

#[test]
fn off_by_default_nothing_is_scanned_or_offered() {
    let mut a = ready(false);
    let fx = a.update(Msg::AppsLoaded(vec![]));
    assert!(!fx.contains(&Effect::ScanStoreGames));
    assert!(!fx.contains(&Effect::MacSteam(MacSteamOp::Status)));
    assert!(view::menu(&a).iter().all(|e| e.id != MenuId::AddToMacSteam));
    assert!(a.update(Msg::Act(Action::AddToMacSteam)).is_empty());
}

#[test]
fn installed_games_get_records_and_quiet_launchers_and_uninstalled_ones_go() {
    let mut a = ready(true);
    let fx = a.update(Msg::AppsLoaded(vec![]));
    assert!(fx.contains(&Effect::ScanStoreGames));
    assert!(fx.contains(&Effect::MacSteam(MacSteamOp::Status)));
    // a second scan does not start while one runs
    assert!(
        !a.update(Msg::Tick(1_000_000))
            .contains(&Effect::ScanStoreGames)
    );
    let fx = a.update(scanned(vec![game("s1", 480), game("s1", 70)]));
    assert_eq!(a.apps.len(), 2);
    let r = &a.apps[0];
    assert_eq!(r.id, "s1-steam-480");
    assert_eq!(
        r.store,
        Some(StoreRef {
            client: "C:\\Program Files (x86)\\Steam\\steam.exe".into(),
            appid: 480
        })
    );
    assert!(fx.contains(&Effect::SaveApps));
    assert!(fx.contains(&Effect::MakeStoreLaunchers(a.apps.clone())));
    // made: recorded, one notification, no Finder window or alert
    let fx = a.update(Msg::StoreLaunchers(vec![
        (
            "s1-steam-480".into(),
            Ok(PathBuf::from("/Users/p/Applications/vmmate/Game 480.app")),
        ),
        ("s1-steam-70".into(), Err("codesign".into())),
    ]));
    assert_eq!(
        a.apps[0].launcher,
        Some(PathBuf::from("/Users/p/Applications/vmmate/Game 480.app"))
    );
    assert!(fx.contains(&Effect::Notify(copy::store_launchers_made(&[
        "Game 480".into()
    ]))));
    assert!(
        !fx.iter()
            .any(|e| matches!(e, Effect::Alert(_) | Effect::ShowInFinder(_)))
    );
    // not added to Mac Steam yet: no sync
    assert!(!fx.contains(&Effect::MacSteam(MacSteamOp::Sync)));
    // the next scan is planned, and wakes the app
    assert!(a.next_wake().is_some_and(|w| w <= STORE_SCAN_MS));
    let t = a.now_ms + STORE_SCAN_MS;
    assert!(a.update(Msg::Tick(t)).contains(&Effect::ScanStoreGames));
    a.update(scanned(vec![game("s1", 480), game("s1", 70)]));
    // Game 480 uninstalled in the client: gone when two reads in a row miss it
    let gone = a.apps[0].clone();
    assert!(a.update(scanned(vec![game("s1", 70)])).is_empty());
    assert_eq!(a.apps.len(), 2);
    let fx = a.update(scanned(vec![game("s1", 70)]));
    assert_eq!(a.apps.len(), 1);
    assert!(fx.contains(&Effect::ForgetStoreApps(vec![gone])));
    // missed once, then back: kept
    a.update(scanned(vec![]));
    a.update(scanned(vec![game("s1", 70)]));
    assert_eq!(a.apps.len(), 1);
    // the same scan again changes nothing
    assert!(a.update(scanned(vec![game("s1", 70)])).is_empty());
    // a failed read removes nothing
    a.update(Msg::StoreGames(Err("controller".into())));
    assert_eq!(a.apps.len(), 1);
}

#[test]
fn with_the_switch_off_a_left_over_store_record_is_removed_alone() {
    let mut a = ready(true);
    a.update(Msg::AppsLoaded(vec![]));
    a.update(scanned(vec![game("s1", 480)]));
    let mut rec = a.apps[0].clone();
    rec.launcher = Some(PathBuf::from("/Users/p/Applications/vmmate/Game 480.app"));
    // the next launch has the switch off
    let mut a = ready(false);
    a.update(Msg::AppsLoaded(vec![rec.clone()]));
    let ops = view::app_ops(&a, 0);
    assert!(ops.iter().any(|(op, _, _)| *op == AppOp::Remove));
    let fx = a.update(Msg::Act(Action::App(0, AppOp::Remove)));
    assert!(a.apps.is_empty());
    assert!(fx.contains(&Effect::SaveApps));
    assert!(fx.contains(&Effect::ForgetStoreApps(vec![rec])));
    // never the environment
    assert!(
        !fx.iter()
            .any(|e| matches!(e, Effect::ConfirmRemoveApp { .. } | Effect::RemoveApp(_)))
    );
}

#[test]
fn a_store_game_opens_through_its_client_and_cannot_be_removed_here() {
    let mut a = ready(true);
    a.update(Msg::AppsLoaded(vec![]));
    a.update(scanned(vec![game("s1", 480)]));
    // Steam runs in the environment: the game is not "running", Open goes to the client
    a.update(Msg::Running(Some(vec!["s1".into()])));
    assert!(!a.app_running(&a.apps[0]));
    let ops = view::app_ops(&a, 0);
    assert!(ops.iter().all(|(op, _, _)| *op != AppOp::Remove));
    // nor through any other way in
    assert!(a.update(Msg::Act(Action::App(0, AppOp::Remove))).is_empty());
    let fx = a.update(Msg::Act(Action::App(0, AppOp::Open)));
    assert!(matches!(fx.as_slice(), [Effect::OpenApp(r)] if r.id == "s1-steam-480"));
    let args = crate::apps::launch_args(&a.apps[0]);
    assert_eq!(args["exe"], "C:\\Program Files (x86)\\Steam\\steam.exe");
    assert_eq!(args["args"], json!(["-silent", "-applaunch", "480"]));
    assert_eq!(args["env"], "s1");
}

#[test]
fn add_to_mac_steam_then_remove() {
    let mut a = ready(true);
    a.update(Msg::AppsLoaded(vec![]));
    a.update(scanned(vec![game("s1", 480)]));
    // no launcher yet: not offered
    assert!(view::menu(&a).iter().all(|e| e.id != MenuId::AddToMacSteam));
    a.update(Msg::StoreLaunchers(vec![(
        "s1-steam-480".into(),
        Ok(PathBuf::from("/Users/p/Applications/vmmate/Game 480.app")),
    )]));
    let m = view::menu(&a);
    let add = m.iter().find(|e| e.id == MenuId::AddToMacSteam).unwrap();
    assert!(add.enabled);
    assert_eq!(add.title, copy::MENU_ADD_MAC_STEAM);
    assert!(m.iter().all(|e| e.id != MenuId::UndoMacSteam));
    assert_eq!(
        MenuId::from_tag(MenuId::AddToMacSteam.tag()),
        Some(MenuId::AddToMacSteam)
    );
    assert_eq!(
        MenuId::from_tag(MenuId::UndoMacSteam.tag()),
        Some(MenuId::UndoMacSteam)
    );
    let fx = a.update(MenuId::AddToMacSteam.msg().unwrap());
    assert_eq!(fx, vec![Effect::MacSteam(MacSteamOp::Add)]);
    // one at a time
    assert!(a.update(Msg::Act(Action::AddToMacSteam)).is_empty());
    // Steam was open: nothing changed, the person is told why
    let fx = a.update(Msg::MacSteamDone {
        op: MacSteamOp::Add,
        result: Err(("steam_running".into(), "Mac Steam is open".into())),
    });
    assert!(
        matches!(&fx[..], [Effect::AlertDetails { text, .. }] if *text == copy::mac_steam_failed("steam_running"))
    );
    assert!(!a.mac_steam_added);
    a.update(Msg::Act(Action::AddToMacSteam));
    let fx = a.update(Msg::MacSteamDone {
        op: MacSteamOp::Add,
        result: Ok(json!({"added": ["s1-steam-480"]})),
    });
    assert_eq!(fx, vec![Effect::Alert(copy::mac_steam_added(1))]);
    assert!(a.mac_steam_added);
    assert!(
        view::menu(&a)
            .iter()
            .any(|e| e.id == MenuId::UndoMacSteam && e.enabled)
    );
    // a later install or uninstall follows into Mac Steam
    a.update(scanned(vec![]));
    let fx = a.update(scanned(vec![]));
    assert!(fx.contains(&Effect::MacSteam(MacSteamOp::Sync)));
    // one change at a time: Undo waits for the sync, and the menu says so
    assert!(a.update(Msg::Act(Action::UndoMacSteam)).is_empty());
    assert!(
        view::menu(&a)
            .iter()
            .any(|e| e.id == MenuId::UndoMacSteam && !e.enabled)
    );
    // Steam was open for the sync: retried at the next read
    a.update(Msg::MacSteamDone {
        op: MacSteamOp::Sync,
        result: Err(("steam_running".into(), "open".into())),
    });
    assert!(a.mac_steam_sync_pending);
    let fx = a.update(scanned(vec![]));
    assert!(fx.contains(&Effect::MacSteam(MacSteamOp::Sync)));
    a.update(Msg::MacSteamDone {
        op: MacSteamOp::Sync,
        result: Ok(json!({})),
    });
    assert!(!a.mac_steam_sync_pending);
    let fx = a.update(Msg::Act(Action::UndoMacSteam));
    assert_eq!(fx, vec![Effect::MacSteam(MacSteamOp::Undo)]);
    let fx = a.update(Msg::MacSteamDone {
        op: MacSteamOp::Undo,
        result: Ok(json!({"restored": true})),
    });
    assert_eq!(fx, vec![Effect::Alert(copy::MAC_STEAM_REMOVED.into())]);
    assert!(!a.mac_steam_added);
}

#[test]
fn status_at_launch_says_whether_games_are_in_mac_steam() {
    let mut a = ready(true);
    a.update(Msg::AppsLoaded(vec![]));
    a.update(Msg::MacSteamDone {
        op: MacSteamOp::Status,
        result: Ok(json!({"can_undo": true, "added": []})),
    });
    assert!(a.mac_steam_added);
    assert!(view::menu(&a).iter().any(|e| e.id == MenuId::UndoMacSteam));
}

#[test]
fn macsteam_output_and_scan_parse() {
    assert_eq!(
        crate::cli::parse_macsteam_output(br#"{"ok":{"added":[]}}"#),
        Ok(json!({"added": []}))
    );
    assert_eq!(
        crate::cli::parse_macsteam_output(br#"{"error":{"kind":"steam_running","message":"m"}}"#),
        Err(("steam_running".into(), "m".into()))
    );
    assert!(crate::cli::parse_macsteam_output(b"").is_err());
    let g = game("s1", 480);
    let v = json!({"scanned": ["s1"], "games": [g.clone()]});
    assert_eq!(
        crate::cli::parse_store_games(&v),
        Ok((vec!["s1".to_string()], vec![g]))
    );
}

#[test]
fn the_switch_reaches_the_controller_and_launchers() {
    assert!(crate::apps::controller_var("VMMATE_STORE_MACSTEAM"));
}

#[test]
fn store_records_round_trip_through_the_app_list() {
    let r = crate::apps::store_record(&game("s1", 480));
    let back = crate::apps::parse_list(&crate::apps::list_text(std::slice::from_ref(&r)));
    assert_eq!(back, vec![r]);
    // a game that ships a kernel anti-cheat is labelled, as an install is
    let mut g = game("s1", 1);
    g.anticheat = Some("Easy Anti-Cheat".into());
    let r = crate::apps::store_record(&g);
    assert!(!r.supported);
    assert!(r.not_supported_label().is_some());
    // an older list (no "store") still reads
    let old = crate::apps::parse_list(
        r#"{"apps":[{"id":"e1-0","name":"A","env":"e1","exe":"C:\\a.exe"}]}"#,
    );
    assert_eq!(old[0].store, None);
}
