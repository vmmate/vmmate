//! Format 2: the scorecard on game entries (scripts/scorecard.py, docs/compat/README.md).

use super::*;

fn game(card: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"id": "g", "name": "Some Game 1.0", "kind": "game", "verdict": "works", "card": card})
}

fn parse(format: u32, entries: serde_json::Value) -> Result<Db, String> {
    Db::parse(
        serde_json::json!({"format": format, "entries": entries})
            .to_string()
            .as_bytes(),
    )
}

#[test]
fn bundled_db_is_format_2_with_cards_on_games_only() {
    let raw: serde_json::Value = serde_json::from_slice(Db::bundled_bytes()).unwrap();
    assert_eq!(raw["format"], FORMAT);
    let db = Db::bundled();
    assert!(!db.entries.is_empty());
    let cards: Vec<&Entry> = db.entries.iter().filter(|e| e.card.is_some()).collect();
    assert!(!cards.is_empty(), "the public games list has tested games");
    for e in &cards {
        assert!(
            e.kind == "game" || e.category.as_deref() == Some("game"),
            "{}",
            e.id
        );
        let c = e.card.as_ref().unwrap();
        assert!(!c.label.is_empty(), "{}", e.id);
        assert!(!c.label.to_lowercase().contains("low"), "{}", e.id);
    }
    let first = cards[0];
    assert_eq!(db.entry(&first.id).map(|e| &e.id), Some(&first.id));
    assert!(db.entry("no-such-entry").is_none());
}

#[test]
fn reads_format_1_and_2_and_refuses_others() {
    let plain = serde_json::json!([{"id": "a", "name": "A", "kind": "app", "verdict": "works"}]);
    assert!(parse(1, plain.clone()).is_ok());
    assert!(parse(2, plain.clone()).is_ok());
    for f in [0, 3, 99] {
        let e = parse(f, plain.clone()).unwrap_err();
        assert!(e.contains("format"), "{e}");
    }
}

#[test]
fn a_full_card_round_trips() {
    let c = serde_json::json!({
        "label": "Runs", "steam_failure": "Steam did not sign in", "game_failure": "the game crashed",
        "fps_median": 59.5, "fps_slowest_second": 41.2,
        "first_run": {"runs": 1, "first_frame_s": 9.0, "hitches_per_min": 4.0, "longest_hitch_ms": 80.0},
        "cached_run": {"runs": 2, "first_frame_s": 4.0},
        "settings": "1920x1080, High", "engine_build": "abc/def",
        "crossover": {"label": "Runs", "fps_median": 50.0, "fps_slowest_second": 30.0}
    });
    let db = parse(2, serde_json::json!([game(c)])).unwrap();
    let card = db.entries[0].card.as_ref().unwrap();
    assert_eq!(card.label, "Runs");
    assert_eq!(card.fps_slowest_second, Some(41.2));
    let first = card.first_run.as_ref().unwrap();
    assert_eq!((first.runs, first.longest_hitch_ms), (1, Some(80.0)));
    let cached = card.cached_run.as_ref().unwrap();
    assert_eq!((cached.runs, cached.hitches_per_min), (2, None));
    assert_eq!(card.crossover.as_ref().unwrap().fps_median, Some(50.0));
    let again = serde_json::to_value(&db.entries[0]).unwrap();
    let back: Entry = serde_json::from_value(again).unwrap();
    assert_eq!(&back, &db.entries[0]);
    let none = serde_json::to_value(Entry {
        card: None,
        ..db.entries[0].clone()
    })
    .unwrap();
    assert!(
        none.get("card").is_none(),
        "an entry without a card writes none"
    );
}

/// Additive under format 2: a card ignores fields it does not know (nothing of them is kept), a
/// card that does not parse is dropped with its entry kept, and entries still refuse unknown
/// fields.
#[test]
fn a_newer_card_never_costs_the_db() {
    for c in [
        serde_json::json!({"label": "Runs", "env": {"WINEDLLOVERRIDES": "x"}}),
        serde_json::json!({"label": "Runs", "first_run": {"runs": 1, "args": ["-dx11"]}}),
        serde_json::json!({"label": "Runs", "crossover": {"label": "Runs", "bottle": "x"}}),
    ] {
        let db = parse(2, serde_json::json!([game(c.clone())])).unwrap();
        let card = db.entries[0].card.as_ref().unwrap();
        assert_eq!(card.label, "Runs", "{c}");
        let out = serde_json::to_string(card).unwrap();
        assert!(
            !out.contains("WINEDLLOVERRIDES") && !out.contains("dx11") && !out.contains("bottle")
        );
    }
    for c in [
        serde_json::json!({"fps_median": 1.0}),
        serde_json::json!({"label": 7}),
        serde_json::json!({"label": "Runs", "first_run": {"runs": -1}}),
        serde_json::json!("Runs"),
    ] {
        let db = parse(2, serde_json::json!([game(c.clone())])).unwrap();
        assert_eq!(db.entries.len(), 1, "{c}");
        assert!(db.entries[0].card.is_none(), "{c}");
    }
    let mut e = game(serde_json::json!({"label": "Runs"}));
    e["env"] = serde_json::json!({"WINEDLLOVERRIDES": "x"});
    assert!(parse(2, serde_json::json!([e])).is_err());
}

#[test]
fn a_card_is_clipped() {
    let long = "x".repeat(5000);
    let c = serde_json::json!({
        "label": long, "game_failure": long, "settings": long, "engine_build": long,
        "fps_median": -1.0, "fps_slowest_second": 1e300,
        "first_run": {"runs": 4_000_000_000u32, "first_frame_s": 5.0, "hitches_per_min": -0.5, "longest_hitch_ms": 2e6},
        "crossover": {"label": long, "fps_median": 1e7, "fps_slowest_second": 12.0}
    });
    let db = parse(2, serde_json::json!([game(c)])).unwrap();
    let card = db.entries[0].card.as_ref().unwrap();
    assert_eq!(card.label.len(), 128);
    assert_eq!(card.game_failure.as_ref().unwrap().len(), 400);
    assert_eq!(card.settings.as_ref().unwrap().len(), 400);
    assert_eq!(card.engine_build.as_ref().unwrap().len(), 128);
    assert_eq!((card.fps_median, card.fps_slowest_second), (None, None));
    let r = card.first_run.as_ref().unwrap();
    assert_eq!(
        (r.first_frame_s, r.hitches_per_min, r.longest_hitch_ms),
        (Some(5.0), None, None)
    );
    let x = card.crossover.as_ref().unwrap();
    assert_eq!(
        (x.label.len(), x.fps_median, x.fps_slowest_second),
        (128, None, Some(12.0))
    );
    let multi = format!("{}é", "x".repeat(127));
    let db = parse(
        2,
        serde_json::json!([game(serde_json::json!({"label": multi}))]),
    )
    .unwrap();
    assert_eq!(db.entries[0].card.as_ref().unwrap().label.len(), 127);
}

/// A card shows on games of a format-2 file only (an app-suite game: kind app, category game).
#[test]
fn a_card_stays_on_format_2_game_entries() {
    let c = serde_json::json!({"label": "Runs", "fps_median": 60.0});
    let mut app = game(c.clone());
    app["kind"] = "app".into();
    let mut app_game = app.clone();
    app_game["category"] = "game".into();
    app["category"] = "utility".into();
    let db = parse(2, serde_json::json!([app, game(c.clone()), app_game])).unwrap();
    assert!(db.entries[0].card.is_none());
    assert!(db.entries[1].card.is_some());
    assert!(db.entries[2].card.is_some());
    let db = parse(1, serde_json::json!([game(c)])).unwrap();
    assert!(db.entries[0].card.is_none());
}
