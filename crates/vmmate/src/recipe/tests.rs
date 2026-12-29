//! Recipe format, runner, record and session tests. The runner is driven against `Fake`, a
//! tool-level simulation of Sample Settings' flow (Welcome, File > Open, Notice, settings
//! page, Confirm on an edited close, close-write) on sample `.vmset` files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::runner::{self, Host, Request, Setting, gui_check};
use super::*;
use crate::util::sha256_hex;
use crate::verify::sample;

fn text() -> String {
    std::fs::read_to_string(sample::RECIPE).unwrap()
}

// ---- format ----

#[test]
fn the_sample_recipe_parses_and_validates() {
    let r = Recipe::parse(&text()).unwrap();
    assert_eq!((r.schema, r.name.as_str()), (SCHEMA, "sample-set"));
    assert!(r.version >= 1);
    assert_eq!(r.file.kind, FileKind::Sections);
    assert_eq!(r.file.save, SaveMode::CloseWrite);
    assert_eq!(r.app.installer.as_deref(), Some("sample-settings"));
    assert_eq!(r.file.volatile.len(), 1);
    assert_eq!(r.file.volatile[0].name, "save time");
    assert_eq!(r.file.volatile[0].section, "VALUES");
    assert_eq!(
        (r.file.volatile[0].offset, r.file.volatile[0].width),
        (12, 8)
    );
    assert_eq!(r.sha256, sha256_hex(text().as_bytes()));
    assert!(matches!(r.steps.start[0], Step::Launch { .. }));
    // The sessions: control reads and closes, edited edits and confirms, reopen reads.
    let tools = |p| r.sequence(p).iter().map(|s| s.tool()).collect::<Vec<_>>();
    assert!(tools(Phase::Control).contains(&"read_settings"));
    assert!(!tools(Phase::Edited).contains(&"read_settings"));
    assert!(tools(Phase::Edited).contains(&"set_text"));
    assert_eq!(tools(Phase::Reopen).last(), Some(&"read_settings"));
    assert!(r.windows["error"].fail);
    assert_eq!(r.fields["brightness"].label, "Brightness");
}

fn with(edit: impl Fn(&str) -> String) -> Result<Recipe> {
    Recipe::parse(&edit(&text()))
}

fn err(edit: impl Fn(&str) -> String) -> String {
    with(edit).unwrap_err().to_string()
}

#[test]
fn unknown_keys_are_refused_everywhere() {
    assert!(err(|t| t.replace("title = \"Change", "titel = \"Change")).contains("titel"));
    assert!(err(|t| t.replace("[app]\n", "[app]\ncolour = 1\n")).contains("colour"));
    assert!(
        err(|t| t.replace("ready_ms = 15000", "ready_ms = 15000\nreadyms = 1")).contains("readyms")
    );
    assert!(err(|t| t.replace("tool = \"launch\"", "tool = \"lunch\"")).contains("lunch"));
    assert!(err(|t| t.replace("mask = 0xffff\n", "mask = 0xffff\nbits = 3\n")).contains("bits"));
    assert!(err(|t| t.replace("width = 8\n", "width = 8\nextra = 1\n")).contains("extra"));
}

#[test]
fn schema_is_checked_first() {
    let e = err(|t| t.replace("schema = 1", "schema = 2\nnew_thing = true"));
    assert!(e.contains("schema 2") && e.contains("update VMMate"), "{e}");
    assert!(err(|t| t.replace("schema = 1\n", "")).contains("schema"));
}

#[test]
fn bindings_windows_keys_and_templates_are_validated() {
    // A control used before it is bound.
    let e = err(|t| t.replacen("control = \"ok\"", "control = \"nope\"", 1));
    assert!(e.contains("`nope` is not bound"), "{e}");
    // A window that is not declared.
    let e = err(|t| {
        t.replacen(
            "window = \"file_dialog\"\n",
            "window = \"save_dialog\"\n",
            1,
        )
    });
    assert!(e.contains("[windows.save_dialog]"), "{e}");
    // A failure window cannot be waited for.
    let e = err(|t| t.replacen("window = \"confirm\"\n", "window = \"error\"\n", 1));
    assert!(e.contains("failure window"), "{e}");
    // A key the helper would refuse.
    assert!(
        err(|t| t.replace("key = \"tab\"", "key = \"hyper+tab\"")).contains("is not a modifier")
    );
    // An unknown placeholder.
    let e = err(|t| t.replace("text = \"{value}\"", "text = \"{valu}\""));
    assert!(e.contains("{valu}"), "{e}");
    // The app is launched first.
    let e = err(|t| {
        t.replacen(
            "tool = \"launch\"\nready_ms = 15000",
            "tool = \"wait_window\"\nwindow = \"main\"",
            1,
        )
    });
    assert!(e.contains("launch"), "{e}");
    // Ranges must fit the type.
    assert!(err(|t| t.replace("max = 65535", "max = 70000")).contains("does not fit"));
    // Pins must exist.
    assert!(
        err(|t| t.replace("installer = \"sample-settings\"", "installer = \"nope\""))
            .contains("nope")
    );
    assert!(
        err(|t| t.replace("exe_sha256 = \"0000", "exe_sha256 = \"X000")).contains("exe_sha256")
    );
    // Volatile entries require a non-empty name and width 1..=8.
    assert!(err(|t| t.replace("name = \"save time\"", "name = \"\"")).contains("no name"));
    assert!(err(|t| t.replace("width = 8", "width = 0")).contains("1..=8"));
    assert!(err(|t| t.replace("width = 8", "width = 9")).contains("1..=8"));
}

#[test]
fn templates_expand_known_placeholders_only() {
    let vars: HashMap<&str, String> =
        [("value", "214".to_string()), ("file", "C:\\x".into())].into();
    assert_eq!(
        expand("v={value} f={file}", &vars).unwrap(),
        "v=214 f=C:\\x"
    );
    assert_eq!(expand("plain", &vars).unwrap(), "plain");
    assert!(expand("{nope}", &vars).is_err());
    assert!(expand("{value", &vars).is_err());
}

#[test]
fn recipes_are_found_by_name_or_path() {
    let home = Tmp::new("find");
    let dir = home.0.join("recipes");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mine.toml"), text()).unwrap();
    assert_eq!(find(&home.0, "mine").unwrap(), dir.join("mine.toml"));
    assert!(find(&home.0, "../etc").is_err());
    assert!(matches!(
        find(&home.0, "missing-recipe"),
        Err(Error::NotFound(_))
    ));
    assert_eq!(
        find(&home.0, "/x/y.toml").unwrap(),
        PathBuf::from("/x/y.toml")
    );
}

#[test]
fn the_mcp_tool_schema_matches_the_run_arguments() {
    let s = tool_schema();
    assert_eq!(s["name"], "recipe_run");
    let props = s["inputSchema"]["properties"].as_object().unwrap();
    let args: RunArgs = serde_json::from_value(json!({
        "recipe": "my-recipe",
        "file": "/a.vmset",
        "field": "brightness",
        "value": 214,
        "session": "ab"
    }))
    .unwrap();
    assert_eq!((args.value, args.session.as_deref()), (214, Some("ab")));
    for k in ["recipe", "file", "field", "value", "base", "session"] {
        assert!(props.contains_key(k), "{k}");
    }
    assert!(
        serde_json::from_value::<RunArgs>(
            json!({"recipe": "r", "file": "/a", "field": "f", "value": 1, "extra": 1})
        )
        .is_err()
    );
}

#[test]
fn mcp_cancel_reaches_the_run_serving_that_request() {
    let c = Cancel::new();
    mcp_runs()
        .lock()
        .unwrap()
        .insert(json!(42).to_string(), c.clone());
    assert!(!cancel_request(&json!(41)));
    assert!(cancel_request(&json!(42)));
    assert!(c.is_cancelled());
    mcp_runs().lock().unwrap().remove(&json!(42).to_string());
}

// ---- GUI read set ----

fn ctl(hwnd: i64, class: &str, title: &str, r: [i64; 4]) -> Value {
    json!({"hwnd": hwnd, "class": class, "title": title, "rect": r, "visible": true})
}

/// Sample Settings' page as `controls` shows it: STATIC labels to the left of EDITs, check
/// boxes, radio button, an unlabelled Edit, a hidden Edit and a Refresh push button.
fn settings_page(schedule_on: bool) -> Vec<Value> {
    vec![
        ctl(60, "Edit", "", [140, 20, 200, 42]),
        ctl(58, "Static", "Contrast", [20, 23, 120, 40]),
        ctl(56, "Static", "%", [206, 53, 224, 70]),
        ctl(20, "Edit", "", [140, 50, 200, 72]),
        ctl(52, "Static", "Brightness", [20, 53, 120, 70]),
        json!({"hwnd": 21, "class": "Button", "title": "Use schedule", "rect": [20, 84, 180, 102], "visible": true, "checked": schedule_on}),
        json!({"hwnd": 22, "class": "Button", "title": "Locked", "rect": [20, 112, 140, 130], "visible": true, "checked": false}),
        json!({"hwnd": 23, "class": "Button", "title": "Locked", "rect": [20, 140, 140, 158], "visible": true, "checked": true}),
        json!({"hwnd": 24, "class": "Button", "title": "&Large text", "rect": [20, 168, 160, 186], "visible": true, "checked": true}),
        ctl(25, "Edit", "", [140, 200, 200, 222]),
        json!({"hwnd": 26, "class": "Edit", "title": "", "rect": [0, 0, 1, 1], "visible": false}),
        ctl(27, "Button", "Refresh", [20, 240, 100, 264]),
    ]
}

#[test]
fn settings_are_keyed_by_their_labels() {
    let l = runner::settings_layout(&settings_page(true));
    let keys: Vec<(&str, i64)> = l
        .iter()
        .map(|(k, _, c)| (k.as_str(), c["hwnd"].as_i64().unwrap()))
        .collect();
    assert_eq!(
        keys,
        vec![
            ("Contrast", 60),
            ("Brightness", 20),
            ("Use schedule", 21),
            ("Locked", 22),
            ("Locked #2", 23),
            ("Large text", 24),
            ("Edit 1", 25),
        ]
    );
    assert_eq!(l[1].1, runner::SettingKind::Text);
    assert_eq!(l[2].1, runner::SettingKind::Check);
}

/// Delphi and other toolkits name their controls differently from plain Win32.
#[test]
fn settings_of_other_toolkits_are_recognised_by_class() {
    let page = vec![
        ctl(1, "TEdit", "", [140, 20, 200, 42]),
        ctl(2, "TLabel", "Level", [20, 23, 120, 40]),
        json!({"hwnd": 3, "class": "TCheckBox", "title": "Enable", "rect": [20, 60, 180, 78], "visible": true, "checked": true}),
        json!({"hwnd": 4, "class": "TDBCheckBox", "title": "Remote", "rect": [20, 90, 180, 108], "visible": true, "checked": false}),
        json!({"hwnd": 5, "class": "TGroupButton", "title": "&50Hz", "rect": [20, 120, 180, 138], "visible": true, "checked": true}),
        json!({"hwnd": 6, "class": "TRadioButton", "title": "Fast", "rect": [20, 150, 180, 168], "visible": true, "checked": true}),
        ctl(7, "TLabel", "Mode", [20, 183, 120, 200]),
        ctl(8, "TComboBox", "", [140, 180, 200, 202]),
        ctl(9, "TButton", "Release", [20, 240, 100, 264]),
    ];
    let l = runner::settings_layout(&page);
    let got: Vec<_> = l.iter().map(|(k, kind, _)| (k.as_str(), *kind)).collect();
    use runner::SettingKind::{Check, Text};
    assert_eq!(
        got,
        vec![
            ("Level", Text),
            ("Enable", Check),
            ("Remote", Check),
            ("50Hz", Check),
            ("Fast", Check),
            ("Mode", Text),
        ]
    );
}

fn read(vals: &[(&str, &str)]) -> Vec<Setting> {
    vals.iter()
        .map(|(k, v)| Setting {
            key: k.to_string(),
            value: v.to_string(),
        })
        .collect()
}

#[test]
fn gui_rule_accepts_the_target_and_expected_dependents_only() {
    let r = Recipe::parse(&text()).unwrap();
    let before = read(&[
        ("Brightness", "213"),
        ("Use schedule", "on"),
        ("Contrast", "50"),
    ]);
    let ok = gui_check(
        &r,
        "brightness",
        213,
        214,
        &before,
        &read(&[
            ("Brightness", "214"),
            ("Use schedule", "on"),
            ("Contrast", "50"),
        ]),
    )
    .unwrap();
    assert_eq!(
        (ok.checked, ok.target.new.as_str(), ok.dependents.len()),
        (3, "214", 0)
    );
    // 0 % unticks Use schedule: a labelled, expected dependent.
    let zero = gui_check(
        &r,
        "brightness",
        213,
        0,
        &before,
        &read(&[
            ("Brightness", "0"),
            ("Use schedule", "off"),
            ("Contrast", "50"),
        ]),
    )
    .unwrap();
    assert_eq!(zero.dependents[0].label, "Use schedule");
    assert_eq!(
        (
            zero.dependents[0].old.as_str(),
            zero.dependents[0].new.as_str()
        ),
        ("on", "off")
    );
    // The same dependent changing for a non-zero value is not allowed.
    let e = gui_check(
        &r,
        "brightness",
        213,
        214,
        &before,
        &read(&[
            ("Brightness", "214"),
            ("Use schedule", "off"),
            ("Contrast", "50"),
        ]),
    )
    .unwrap_err();
    assert_eq!(e.kind, "gui_check_failed");
    // Anything undeclared fails.
    let e = gui_check(
        &r,
        "brightness",
        213,
        214,
        &before,
        &read(&[
            ("Brightness", "214"),
            ("Use schedule", "on"),
            ("Contrast", "40"),
        ]),
    )
    .unwrap_err();
    assert!(e.message.contains("Contrast"), "{}", e.message);
    assert!(e.message.contains("Sample Settings"), "{}", e.message);
    // The target must show the requested value, and the old one before (map ↔ GUI).
    assert!(
        gui_check(
            &r,
            "brightness",
            213,
            214,
            &before,
            &read(&[
                ("Brightness", "215"),
                ("Use schedule", "on"),
                ("Contrast", "50")
            ])
        )
        .is_err()
    );
    let e = gui_check(&r, "brightness", 200, 214, &before, &before).unwrap_err();
    assert!(e.message.contains("byte map disagrees"), "{}", e.message);
    // A page that changed shape fails.
    assert!(
        gui_check(
            &r,
            "brightness",
            213,
            214,
            &before,
            &read(&[("Brightness", "214")])
        )
        .is_err()
    );
}

// ---- record ----

#[test]
fn redaction_removes_private_values_and_title_owners() {
    let secrets = vec![sample::OWNER.to_string()];
    let after = vec!["Owner:".to_string()];
    assert_eq!(
        record::redact_str(
            "Sample Settings ( Model 7 Owner: HQ1234ABCDE )",
            &secrets,
            &after
        ),
        "Sample Settings ( Model 7 Owner: <redacted> )"
    );
    assert_eq!(
        record::redact_str("Owner:HQ1 and Owner: HQ2)", &secrets, &after),
        "Owner:<redacted> and Owner: <redacted>)"
    );
    assert_eq!(
        record::redact_str("file has XX0000TEST0 inside", &secrets, &after),
        "file has <redacted> inside"
    );
    let mut v = json!({"a": ["Owner: X1", {"b": "XX0000TEST0"}], "n": 3});
    record::redact(&mut v, &secrets, &after);
    assert_eq!(
        v,
        json!({"a": ["Owner: <redacted>", {"b": "<redacted>"}], "n": 3})
    );
}

#[test]
fn a_control_close_differing_only_in_the_save_time_is_named() {
    let r = Recipe::parse(&text()).unwrap();
    let orig = sample::original();
    let mut c = orig.clone();
    c[sample::VALUES_START + sample::SAVE_TIME_OFFSET + 1] ^= 0x10;
    sample::reseal(&mut c);
    assert_eq!(
        record::name_rule1_difference(&r, &orig, &c).as_deref(),
        Some("only the file's save time (VALUES+0xc) and its checksum differ")
    );
    // A non-volatile byte difference is not named as volatile.
    let mut other = orig.clone();
    other[sample::VALUES_START + sample::BRIGHTNESS_OFFSET] ^= 1;
    sample::reseal(&mut other);
    assert_eq!(record::name_rule1_difference(&r, &orig, &other), None);
    // A checksum-only difference with no volatile byte changed is not named.
    let mut ck_only = orig.clone();
    ck_only[sample::VALUES_START + sample::VALUES_CHECKSUM_OFFSET] ^= 1;
    assert_eq!(record::name_rule1_difference(&r, &orig, &ck_only), None);
}

#[test]
fn stamps_and_failure_copy() {
    let s = record::local_stamp(1_791_978_442_077);
    assert_eq!(s.len(), 15);
    assert_eq!(&s[8..9], "-");
    assert!(s.bytes().filter(|b| *b != b'-').all(|b| b.is_ascii_digit()));
    let app = "Sample Settings";
    assert_eq!(
        record::failure_copy("parse_error", app).0,
        "This isn't a valid settings file"
    );
    assert_eq!(
        record::failure_copy("unknown_device", app).1,
        "Check for updates"
    );
    assert_eq!(
        record::failure_copy("stale_original", app).0,
        "Your file changed while VMMate was working"
    );
    assert_eq!(
        record::failure_copy("rule2_failed", app).0,
        "Sample Settings changed more than expected"
    );
    assert_eq!(
        record::failure_copy("step_failed", app).0,
        "Sample Settings didn't respond as expected"
    );
    assert_eq!(
        record::failure_copy("hash_mismatch", app).0,
        "The publisher released a new installer"
    );
    assert_eq!(
        record::failure_copy("needs_person", app),
        (
            "Sample Settings isn't set up yet".to_string(),
            "Set up Sample Settings".to_string()
        )
    );
    assert!(!record::macos_version().is_empty());
}

#[test]
fn old_recipe_runs_are_pruned_keeping_the_newest_ten() {
    let t = Tmp::new("prune");
    let runs = t.0.join("runs");
    for i in 0..13 {
        std::fs::create_dir_all(runs.join(format!("recipe-{i:02}"))).unwrap();
    }
    std::fs::create_dir_all(runs.join("1791830295866-869137d0989808ad")).unwrap();
    let now = crate::run::now_ms();
    // Nothing is old yet.
    assert_eq!(record::prune(&runs, now), 0);
    // 31 days later: all but the newest ten recipe runs go; app run records stay.
    assert_eq!(record::prune(&runs, now + 31 * 24 * 3600 * 1000), 3);
    let left: Vec<_> = std::fs::read_dir(&runs).unwrap().flatten().collect();
    assert_eq!(left.len(), 11);
    assert!(runs.join("1791830295866-869137d0989808ad").exists());
}

/// The copy of the person's file a crashed run left is removed once its owner is gone; a
/// run still going keeps it.
#[test]
fn input_copies_of_dead_runs_are_pruned() {
    let t = Tmp::new("inputs");
    let runs = t.0.join("runs");
    let now = crate::run::now_ms();
    let mk = |name: &str| {
        let d = runs.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(record::INPUT_FILE), b"settings data").unwrap();
        d
    };
    // this process's own run: still going
    let live = mk("recipe-live");
    record::write_owner(&live).unwrap();
    // a run whose controller died (a pid no process has)
    let dead = mk("recipe-dead");
    std::fs::write(
        dead.join(record::OWNER_FILE),
        json!({"pid": i32::MAX - 7, "start": [1, 2]}).to_string(),
    )
    .unwrap();
    // this pid, but another start time: the pid was reused
    let reused = mk("recipe-reused");
    std::fs::write(
        reused.join(record::OWNER_FILE),
        json!({"pid": std::process::id(), "start": [1, 2]}).to_string(),
    )
    .unwrap();
    // an old run without an owner record: kept for a day, then removed
    let legacy = mk("recipe-legacy");
    assert_eq!(record::prune_inputs(&runs, now), 2);
    assert!(live.join(record::INPUT_FILE).exists());
    assert!(!dead.join(record::INPUT_FILE).exists() && !reused.join(record::INPUT_FILE).exists());
    assert!(legacy.join(record::INPUT_FILE).exists());
    assert_eq!(record::prune_inputs(&runs, now + 25 * 3600 * 1000), 1);
    assert!(!legacy.join(record::INPUT_FILE).exists());
    // prune (each run's start) does it too
    let dead2 = mk("recipe-dead2");
    std::fs::write(
        dead2.join(record::OWNER_FILE),
        json!({"pid": i32::MAX - 7, "start": [1, 2]}).to_string(),
    )
    .unwrap();
    record::prune(&runs, now);
    assert!(!dead2.join(record::INPUT_FILE).exists());
}

/// Runs left by earlier versions may have an `input.*` copy with another extension; only
/// regular files directly inside a dead run's folder are removed.
#[test]
fn input_copies_with_other_extensions_are_pruned() {
    let t = Tmp::new("inputs-ext");
    let runs = t.0.join("runs");
    let now = crate::run::now_ms();
    let target = t.0.join("keep.txt");
    std::fs::write(&target, b"keep").unwrap();

    let dead = runs.join("recipe-dead-ext");
    std::fs::create_dir_all(dead.join("sub")).unwrap();
    std::fs::write(
        dead.join(record::OWNER_FILE),
        json!({"pid": i32::MAX - 7, "start": [1, 2]}).to_string(),
    )
    .unwrap();
    std::fs::write(dead.join("input.old"), b"old copy").unwrap();
    std::fs::write(dead.join("input.bin"), b"bin copy").unwrap();
    std::fs::write(dead.join("keep.dat"), b"unrelated").unwrap();
    std::fs::write(dead.join("sub/input.old"), b"nested").unwrap();
    std::os::unix::fs::symlink(&target, dead.join("input.link")).unwrap();

    let live = runs.join("recipe-live-ext");
    std::fs::create_dir_all(&live).unwrap();
    record::write_owner(&live).unwrap();
    std::fs::write(live.join("input.old"), b"still running").unwrap();

    let legacy = runs.join("recipe-legacy-ext");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("input.old"), b"old without owner").unwrap();

    assert_eq!(record::prune_inputs(&runs, now), 2);
    assert!(!dead.join("input.old").exists());
    assert!(!dead.join("input.bin").exists());
    assert!(dead.join("keep.dat").exists());
    assert!(dead.join("sub/input.old").exists());
    assert!(std::fs::symlink_metadata(dead.join("input.link")).is_ok());
    assert!(target.exists());
    assert!(live.join("input.old").exists());
    assert!(legacy.join("input.old").exists());

    assert_eq!(record::prune_inputs(&runs, now + 25 * 3600 * 1000), 1);
    assert!(!legacy.join("input.old").exists());
}

// ---- the runner against a simulated Sample Settings ----

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "vmmate-recipe-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Starting,
    Ready,
    Dialog,
    Notice,
    Loaded,
    Confirm,
    Closed,
}

struct EnvState {
    stage: Stage,
    file: Vec<u8>,
    dialog_path: String,
    field: String,
    loaded: String,
}

#[derive(Default)]
struct Faults {
    /// The control close also rewrites a byte (Rule 1).
    control_rewrites: bool,
    /// The edited close also changes an undeclared byte (Rule 2).
    stray_byte: bool,
    /// No Edit 1152 in the file dialog (UI drift).
    no_file_name_edit: bool,
    /// The edited close shows "Error" instead of writing.
    error_on_save: bool,
    /// Launch takes this long (cancel test).
    slow_launch_ms: u64,
    /// The reopen shows another value in an undeclared setting (GUI check).
    gui_drift: bool,
    /// Write this to the user's original right after the edited close.
    touch_original: Option<PathBuf>,
    /// The recipe's base does not exist until set_up_base builds it.
    no_base: bool,
    /// A session thread panics at its close-write (before the fake takes any lock).
    panic_at_close_write: bool,
}

struct Fake {
    dir: PathBuf,
    exe: PathBuf,
    envs: Mutex<HashMap<String, EnvState>>,
    created: AtomicUsize,
    destroyed: AtomicUsize,
    faults: Faults,
    /// Launch times per env, to see that sessions overlap.
    launches: Mutex<Vec<(String, Instant)>>,
    /// `close` calls (env, when): the sessions' close steps begin.
    closes: Mutex<Vec<(String, Instant)>>,
    /// Calls in flight per env, and destroys that happened under one.
    in_flight: Mutex<HashMap<String, usize>>,
    destroyed_under_call: AtomicUsize,
    /// When each `env_destroy` arrived, and when the last other call returned.
    destroys: Mutex<Vec<(String, Instant)>>,
    last_call: Mutex<Option<Instant>>,
    /// When the last call on each env (other than its destroy) returned.
    last_call_by_env: Mutex<HashMap<String, Instant>>,
    /// set_up_base calls (installer, base).
    setups: Mutex<Vec<(String, String)>>,
}

const MSG: i64 = 100;
const MAIN: i64 = 200;
const DLG: i64 = 300;
const CONFIRM: i64 = 400;
const ERR: i64 = 500;

impl Fake {
    fn new(t: &Tmp, faults: Faults) -> Fake {
        let exe = t.0.join("sample-settings.exe");
        std::fs::write(&exe, b"fake Sample Settings").unwrap();
        Fake {
            dir: t.0.join("host"),
            exe,
            envs: Mutex::default(),
            created: AtomicUsize::new(0),
            destroyed: AtomicUsize::new(0),
            faults,
            launches: Mutex::default(),
            closes: Mutex::default(),
            in_flight: Mutex::default(),
            destroyed_under_call: AtomicUsize::new(0),
            destroys: Mutex::default(),
            last_call: Mutex::default(),
            last_call_by_env: Mutex::default(),
            setups: Mutex::default(),
        }
    }

    fn live(&self) -> usize {
        self.envs.lock().unwrap().len()
    }

    /// What Sample Settings writes on a confirmed close: brightness, schedule zeroed for 0,
    /// and the VALUES section checksum.
    fn write_settings(&self, file: &mut [u8], value: u16, stray: bool) {
        let secs = crate::verify::sections(file).unwrap();
        let d = secs.iter().find(|s| s.name == "VALUES").unwrap().clone();
        file[d.start + sample::BRIGHTNESS_OFFSET..d.start + sample::BRIGHTNESS_OFFSET + 2]
            .copy_from_slice(&value.to_le_bytes());
        if value == 0 {
            file[d.start + sample::SCHEDULE_START_OFFSET
                ..d.start + sample::SCHEDULE_END_OFFSET + 2]
                .copy_from_slice(&[0; 4]);
        }
        if stray {
            file[d.start + sample::RESERVED_OFFSET + 4] ^= 0x01;
        }
        let ck = crate::verify::section_checksum(file, &d).to_le_bytes();
        file[d.end - 4..d.end].copy_from_slice(&ck);
    }

    fn windows(&self, st: &EnvState) -> Vec<Value> {
        let w =
            |h: i64, title: &str, class: &str| json!({"hwnd": h, "title": title, "class": class});
        let main_title = if matches!(st.stage, Stage::Starting | Stage::Ready) {
            "Sample Settings".to_string()
        } else {
            format!(
                "Sample Settings ( Model {} Owner: {} )",
                sample::MODEL,
                sample::OWNER
            )
        };
        let main = w(MAIN, &main_title, "VMMateSampleSettings");
        match st.stage {
            Stage::Starting => vec![w(MSG, "Welcome", "VMMateSampleMessage")],
            Stage::Ready | Stage::Loaded => vec![main],
            Stage::Dialog => vec![main, w(DLG, "Open", "#32770")],
            Stage::Notice => vec![main, w(MSG, "Notice", "VMMateSampleMessage")],
            Stage::Confirm if self.faults.error_on_save => {
                vec![main, w(ERR, "Error", "VMMateSampleMessage")]
            }
            Stage::Confirm => vec![main, w(CONFIRM, "Confirm", "VMMateSampleMessage")],
            Stage::Closed => vec![],
        }
    }

    fn page(&self, st: &EnvState, _env: &str) -> Vec<Value> {
        let secs = crate::verify::sections(&st.file).unwrap();
        let d = secs.iter().find(|s| s.name == "VALUES").unwrap().clone();
        let sched = u16::from_le_bytes([
            st.file[d.start + sample::SCHEDULE_START_OFFSET],
            st.file[d.start + sample::SCHEDULE_START_OFFSET + 1],
        ]) != 0;
        let mut p = settings_page(sched);
        let brightness = u16::from_le_bytes([
            st.file[d.start + sample::BRIGHTNESS_OFFSET],
            st.file[d.start + sample::BRIGHTNESS_OFFSET + 1],
        ]);
        if self.faults.gui_drift && brightness == 214 {
            p[6]["checked"] = json!(true);
        }
        p
    }
}

impl Host for Fake {
    fn call(&self, tool: &str, a: Value) -> Result<Value> {
        if self.faults.panic_at_close_write && tool == "collect_artifacts" {
            panic!("injected panic at close-write");
        }
        let env = a["env"].as_str().unwrap_or("").to_string();
        // recipes drive dialogs with posted input, never by taking the foreground
        if matches!(tool, "click" | "key" | "type") {
            assert_eq!(a["focus"], json!(false), "{tool} without focus false: {a}");
        }
        if tool == "env_destroy" {
            if self
                .in_flight
                .lock()
                .unwrap()
                .get(&env)
                .copied()
                .unwrap_or(0)
                > 0
            {
                self.destroyed_under_call.fetch_add(1, Ordering::SeqCst);
            }
            self.destroys
                .lock()
                .unwrap()
                .push((env.clone(), Instant::now()));
            return self.tool(tool, a);
        }
        if tool == "close" {
            self.closes
                .lock()
                .unwrap()
                .push((env.clone(), Instant::now()));
        }
        *self
            .in_flight
            .lock()
            .unwrap()
            .entry(env.clone())
            .or_insert(0) += 1;
        let r = self.tool(tool, a);
        *self.in_flight.lock().unwrap().get_mut(&env).unwrap() -= 1;
        *self.last_call.lock().unwrap() = Some(Instant::now());
        self.last_call_by_env
            .lock()
            .unwrap()
            .insert(env.clone(), Instant::now());
        r
    }

    fn base_file(&self, base: &str, _dos: &str) -> Result<PathBuf> {
        if self.faults.no_base && self.setups.lock().unwrap().is_empty() {
            return Err(crate::error::Error::NotFound(format!("base {base:?}")));
        }
        Ok(self.exe.clone())
    }

    fn set_up_base(
        &self,
        installer: &str,
        base: &str,
        _cancel: &Cancel,
        _progress: &(dyn Fn(Value) + Sync),
    ) -> std::result::Result<Value, runner::Failure> {
        self.setups
            .lock()
            .unwrap()
            .push((installer.to_string(), base.to_string()));
        Ok(json!({"base": base}))
    }

    fn engine(&self) -> Value {
        json!({"name": "fake", "dir": "fake-engine", "identity": "00"})
    }
}

impl Fake {
    fn tool(&self, tool: &str, a: Value) -> Result<Value> {
        let env = a["env"].as_str().unwrap_or("").to_string();
        if tool == "env_create" {
            assert_eq!(
                a["ephemeral"],
                json!(true),
                "a recipe fork that is not ephemeral"
            );
            let n = self.created.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("env{n}");
            self.envs.lock().unwrap().insert(
                id.clone(),
                EnvState {
                    stage: Stage::Closed,
                    file: vec![],
                    dialog_path: String::new(),
                    field: String::new(),
                    loaded: String::new(),
                },
            );
            return Ok(json!({"env": id}));
        }
        if tool == "env_destroy" {
            if self.envs.lock().unwrap().remove(&env).is_some() {
                self.destroyed.fetch_add(1, Ordering::SeqCst);
            }
            return Ok(json!({}));
        }
        if tool == "launch" {
            self.launches
                .lock()
                .unwrap()
                .push((env.clone(), Instant::now()));
            let until = Instant::now() + Duration::from_millis(self.faults.slow_launch_ms.max(30));
            while Instant::now() < until {
                if !self.envs.lock().unwrap().contains_key(&env) {
                    return Err(crate::error::Error::Destroyed(env));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let mut envs = self.envs.lock().unwrap();
        let st = envs
            .get_mut(&env)
            .ok_or_else(|| Error::NotFound(format!("environment {env}")))?;
        let hwnd = a["hwnd"].as_i64().unwrap_or(0);
        Ok(match tool {
            "install" => {
                st.file = std::fs::read(a["path"].as_str().unwrap()).unwrap();
                json!({})
            }
            "launch" => {
                st.stage = Stage::Starting;
                json!({})
            }
            "windows" => json!({"windows": self.windows(st)}),
            "find" => {
                let label = a["label"].as_str().unwrap();
                let hit = match (hwnd, label) {
                    (MSG, "OK") if matches!(st.stage, Stage::Starting | Stage::Notice) => Some(11),
                    (MAIN, "Brightness") if st.stage == Stage::Loaded => Some(20),
                    (CONFIRM, "&Yes") if st.stage == Stage::Confirm => Some(31),
                    _ => None,
                };
                match hit {
                    Some(h) => json!({"matches": [{"field": {"hwnd": h}}]}),
                    None => json!({"matches": []}),
                }
            }
            "controls" => match hwnd {
                DLG => {
                    let mut c = vec![
                        json!({"hwnd": 42, "class": "Button", "ctrl_id": 1, "title": "&Open"}),
                    ];
                    if !self.faults.no_file_name_edit {
                        c.push(json!({"hwnd": 41, "class": "Edit", "ctrl_id": 1152, "title": ""}));
                    }
                    json!({"controls": c})
                }
                MAIN => json!({"controls": self.page(st, &env)}),
                _ => json!({"controls": []}),
            },
            "menu" => {
                assert_eq!(a["path"], "File > Open");
                st.stage = Stage::Dialog;
                json!({})
            }
            "set_text" => {
                let t = a["text"].as_str().unwrap().to_string();
                match hwnd {
                    41 => st.dialog_path = t,
                    20 => st.field = t,
                    _ => {}
                }
                json!({})
            }
            "key" => json!({}),
            "click" => {
                match (hwnd, st.stage) {
                    (11, Stage::Starting) => st.stage = Stage::Ready,
                    (11, Stage::Notice) => st.stage = Stage::Loaded,
                    (42, Stage::Dialog) => {
                        assert_eq!(st.dialog_path, "C:\\vmmate\\work\\sample.vmset");
                        let map = Recipe::parse(&text()).unwrap().map();
                        let mut m = map.clone();
                        m.fingerprints = vec![crate::verify::fingerprint(&st.file).unwrap()];
                        st.field = crate::verify::read_field(&m, "brightness", &st.file)
                            .unwrap()
                            .to_string();
                        st.loaded = st.field.clone();
                        st.stage = Stage::Notice;
                    }
                    (31, Stage::Confirm) => {
                        let v: u16 = st.field.parse().unwrap();
                        let mut f = st.file.clone();
                        self.write_settings(&mut f, v, self.faults.stray_byte);
                        st.file = f;
                        st.stage = Stage::Closed;
                        if let Some(p) = &self.faults.touch_original {
                            std::fs::write(p, sample::edited_65535()).unwrap();
                        }
                    }
                    _ => {}
                }
                json!({})
            }
            "get_text" => {
                json!({"text": if hwnd == 20 { st.field.clone() } else { "50".into() }})
            }
            "close" => {
                if st.field != st.loaded {
                    st.stage = Stage::Confirm;
                } else {
                    if self.faults.control_rewrites {
                        let n = st.file.len();
                        st.file[n - 1] ^= 0xff;
                    }
                    st.stage = Stage::Closed;
                }
                json!({})
            }
            "collect_artifacts" => {
                std::fs::create_dir_all(&self.dir).unwrap();
                let saved = self
                    .dir
                    .join(format!("{env}-{}.vmset", crate::env::new_id()));
                std::fs::write(&saved, &st.file).unwrap();
                json!({"artifacts": [{"saved": saved, "sha256": sha256_hex(&st.file), "modified_ms": 1}]})
            }
            other => panic!("unexpected tool {other}"),
        })
    }
}

/// The sample recipe wired to the fake exe's sha256.
fn test_recipe(fake: &Fake) -> Recipe {
    let mut r = Recipe::parse(&text()).unwrap();
    r.app.exe_sha256 = crate::util::sha256_file(&fake.exe).unwrap();
    r
}

struct Run {
    t: Tmp,
    home: PathBuf,
    original: PathBuf,
}

fn setup(tag: &str, bytes: &[u8]) -> Run {
    let t = Tmp::new(tag);
    let home = t.0.join("home");
    let user = t.0.join("user");
    std::fs::create_dir_all(&user).unwrap();
    let original = user.join("sample.vmset");
    std::fs::write(&original, bytes).unwrap();
    Run { t, home, original }
}

fn go(
    r: &Run,
    fake: &Fake,
    recipe: &Recipe,
    value: i64,
    session: Option<String>,
) -> runner::Outcome {
    let req = Request {
        recipe,
        file: r.original.clone(),
        field: "brightness".into(),
        value,
        base: None,
        session,
        pinned: None,
        progress: None,
    };
    runner::run(fake, &r.home, &req, &Cancel::new())
}

/// Files next to the user's original, other than the original.
fn next_to_original(r: &Run) -> Vec<String> {
    std::fs::read_dir(r.original.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "sample.vmset")
        .collect()
}

fn run_json(o: &runner::Outcome) -> Value {
    serde_json::from_slice(&std::fs::read(o.run_dir.join("run.json")).unwrap()).unwrap()
}

#[test]
fn a_missing_base_is_set_up_from_the_installer_first() {
    let r = setup("nobase", &sample::original());
    let fake = Fake::new(
        &r.t,
        Faults {
            no_base: true,
            ..Faults::default()
        },
    );
    let recipe = test_recipe(&fake);
    let steps = Mutex::new(Vec::new());
    let progress = |s: &str, _: Option<usize>| steps.lock().unwrap().push(s.to_string());
    let req = Request {
        recipe: &recipe,
        file: r.original.clone(),
        field: "brightness".into(),
        value: 214,
        base: None,
        session: None,
        pinned: None,
        progress: Some(&progress),
    };
    let o = runner::run(&fake, &r.home, &req, &Cancel::new());
    assert!(o.verified, "{:#}", o.result);
    assert_eq!(
        *fake.setups.lock().unwrap(),
        vec![("sample-settings".to_string(), recipe.app.base.clone())]
    );
    assert_eq!(steps.lock().unwrap()[0], "setting_up");
    assert!(o.result["timings_ms"]["setup"].is_number());
}

#[test]
fn a_verified_run_writes_exactly_the_checked_bytes_next_to_the_original() {
    let r = setup("ok", &sample::original());
    let fake = Fake::new(&r.t, Faults::default());
    let recipe = test_recipe(&fake);
    let o = go(&r, &fake, &recipe, 214, None);
    assert!(o.verified, "{:#}", o.result);
    let names = next_to_original(&r);
    assert_eq!(names.len(), 1);
    assert!(
        names[0].starts_with("sample.vmmate-") && names[0].ends_with(".vmset"),
        "{names:?}"
    );
    let out = std::fs::read(r.original.parent().unwrap().join(&names[0])).unwrap();
    assert_eq!(out, sample::edited_214());
    assert_eq!(std::fs::read(&r.original).unwrap(), sample::original());
    // The ordered display result.
    let d: Vec<(String, String)> = o.result["display"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["role"].as_str().unwrap().into(),
                l["text"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(d[0], ("headline".into(), "Brightness: 213 → 214 %".into()));
    assert_eq!(d[1].1, "Verified copy saved");
    assert_eq!(d[2].1, "Only this setting changed");
    assert!(
        d[3].1
            .starts_with("Nothing else changed: 7 settings checked"),
        "{d:?}"
    );
    assert_eq!(d[5], ("file".into(), names[0].clone()));
    assert_eq!(
        d[6].1,
        "Your original is unchanged. VMMate uploads nothing."
    );
    // Verdicts and the labelled file-level dependent (the checksum).
    let checks = &o.result["checks"];
    for c in ["fingerprint", "rule1", "rule2", "gui", "original_recheck"] {
        assert_eq!(checks[c], "pass", "{c}");
    }
    let deps = o.result["dependents"].as_array().unwrap();
    assert_eq!(
        deps[0]["label"],
        "also changed by Sample Settings: VALUES checksum"
    );
    // Three forks, all destroyed.
    assert_eq!(fake.created.load(Ordering::SeqCst), 3);
    assert_eq!(fake.live(), 0);
    // run.json: versions, timings and hashes.
    let j = run_json(&o);
    assert_eq!(j["verdict"], "verified");
    assert_eq!(j["recipe"]["name"], "sample-set");
    assert_eq!(j["recipe"]["sha256"], recipe.sha256);
    assert_eq!(j["installer"]["id"], "sample-settings");
    assert_eq!(j["engine"]["dir"], "fake-engine");
    assert_eq!(j["output"]["sha256"], sha256_hex(&sample::edited_214()));
    assert_eq!(j["input"]["sha256"], sha256_hex(&sample::original()));
    for k in [
        "precheck",
        "control_session",
        "edited_session",
        "reopen_session",
        "verify_file",
        "egress",
        "total",
    ] {
        assert!(j["timings_ms"][k].is_number(), "{k}: {}", j["timings_ms"]);
    }
    assert!(j["steps"].as_array().unwrap().len() > 40);
    // The run directory keeps the verified copy; the input copy is gone.
    assert!(o.run_dir.join("verified.vmset").exists());
    assert!(!o.run_dir.join(record::INPUT_FILE).exists());
}

/// run.json (and the result) never hold the file's bytes or private values.
#[test]
fn run_json_never_contains_file_bytes_or_private_values() {
    for faults in [
        Faults::default(),
        Faults {
            stray_byte: true,
            ..Faults::default()
        },
        Faults {
            no_file_name_edit: true,
            ..Faults::default()
        },
    ] {
        let r = setup("c4", &sample::original());
        let fake = Fake::new(&r.t, faults);
        let mut recipe = test_recipe(&fake);
        if let Step::Controls { timeout_ms, .. } = &mut recipe.steps.open[2] {
            *timeout_ms = Some(200);
        }
        let o = go(&r, &fake, &recipe, 214, None);
        let text = std::fs::read_to_string(o.run_dir.join("run.json")).unwrap();
        let result = o.result.to_string();
        let file = sample::original();
        for s in [&text, &result] {
            assert!(!s.contains(sample::OWNER), "owner leaked: {s}");
            assert!(!s.contains("Owner: XX"), "title owner leaked");
            // No 12-byte window of the file, as hex or base64.
            for w in file.windows(12).step_by(17) {
                let hex: String = w.iter().map(|b| format!("{b:02x}")).collect();
                assert!(!s.contains(&hex), "file bytes (hex) leaked");
                let b64 = crate::util::base64(w);
                assert!(!s.contains(&b64[..12]), "file bytes (base64) leaked");
            }
        }
        assert!(text.len() < 64 * 1024);
    }
}

#[test]
fn rule1_failure_writes_nothing_next_to_the_original() {
    let r = setup("rule1", &sample::original());
    let fake = Fake::new(
        &r.t,
        Faults {
            control_rewrites: true,
            ..Faults::default()
        },
    );
    let o = go(&r, &fake, &test_recipe(&fake), 214, None);
    assert!(!o.verified);
    assert_eq!(o.result["kind"], "rule1_failed");
    assert_eq!(o.result["checks"]["rule1"], "fail");
    assert!(next_to_original(&r).is_empty());
    assert!(o.run_dir.join("FAILED-do-not-use.vmset").exists());
    assert_eq!(
        o.result["display"][0]["text"],
        "Sample Settings changed more than expected"
    );
    assert_eq!(
        o.result["display"][1]["text"],
        "Your original file was not changed. No new file was written."
    );
    assert_eq!(fake.live(), 0);
    assert_eq!(run_json(&o)["verdict"], "failed");
}

#[test]
fn rule2_stray_change_fails() {
    let r = setup("rule2", &sample::original());
    let fake = Fake::new(
        &r.t,
        Faults {
            stray_byte: true,
            ..Faults::default()
        },
    );
    let o = go(&r, &fake, &test_recipe(&fake), 214, None);
    assert_eq!(o.result["kind"], "rule2_failed");
    assert_eq!(o.result["checks"]["rule1"], "pass");
    assert!(next_to_original(&r).is_empty());
    assert!(o.run_dir.join("FAILED-do-not-use.vmset").exists());
    assert_eq!(fake.live(), 0);
}

#[test]
fn zero_brightness_labels_the_schedule_in_both_checks() {
    let r = setup("zero", &sample::original());
    let fake = Fake::new(&r.t, Faults::default());
    let o = go(&r, &fake, &test_recipe(&fake), 0, None);
    assert!(o.verified, "{:#}", o.result);
    let lines: Vec<&str> = o.result["display"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["text"].as_str().unwrap())
        .collect();
    assert!(
        lines.contains(&"Also changed by Sample Settings: Use schedule on → off (expected)"),
        "{lines:?}"
    );
    assert!(
        lines
            .contains(&"Only this setting changed (plus 1 expected adjustment by Sample Settings)"),
        "{lines:?}"
    );
    let deps = o.result["dependents"].as_array().unwrap();
    assert!(
        deps.iter()
            .any(|d| d["source"] == "file" && d["name"] == "Schedule start")
    );
    let out = std::fs::read(r.original.parent().unwrap().join(&next_to_original(&r)[0])).unwrap();
    assert_eq!(out, sample::edited_0());
}

#[test]
fn gui_drift_in_the_reopen_fails_the_run() {
    let r = setup("gui", &sample::original());
    let fake = Fake::new(
        &r.t,
        Faults {
            gui_drift: true,
            ..Faults::default()
        },
    );
    let o = go(&r, &fake, &test_recipe(&fake), 214, None);
    assert_eq!(o.result["kind"], "gui_check_failed", "{:#}", o.result);
    assert_eq!(o.result["checks"]["gui"], "fail");
    assert!(next_to_original(&r).is_empty());
    assert!(o.run_dir.join("FAILED-do-not-use.vmset").exists());
}

#[test]
fn step_drift_stops_with_a_gap_report_and_never_guesses() {
    let r = setup("drift", &sample::original());
    let fake = Fake::new(
        &r.t,
        Faults {
            no_file_name_edit: true,
            ..Faults::default()
        },
    );
    let mut recipe = test_recipe(&fake);
    if let Step::Controls { timeout_ms, .. } = &mut recipe.steps.open[2] {
        *timeout_ms = Some(200);
    }
    let t = Instant::now();
    let o = go(&r, &fake, &recipe, 214, None);
    assert!(t.elapsed() < Duration::from_secs(5));
    assert_eq!(o.result["kind"], "step_failed");
    let gap = &o.result["gap"];
    assert_eq!(gap["kind"], "timeout");
    assert_eq!(gap["tool"], "controls");
    assert_eq!(gap["step"], recipe.steps.start.len() + 3);
    assert!(gap["action"].as_str().unwrap().contains("id 1152"));
    // What the app showed instead, with the owner redacted.
    let wins = gap["windows"].as_array().unwrap();
    assert!(
        wins.iter()
            .any(|w| w.as_str().unwrap().contains("Open (#32770)")),
        "{wins:?}"
    );
    assert!(
        wins.iter()
            .any(|w| w.as_str().unwrap().contains("Owner: <redacted>")),
        "{wins:?}"
    );
    assert_eq!(
        o.result["display"][0]["text"],
        "Sample Settings didn't respond as expected"
    );
    assert!(next_to_original(&r).is_empty());
    assert_eq!(fake.live(), 0);
    assert_eq!(run_json(&o)["gap"]["tool"], "controls");
}

#[test]
fn an_error_dialog_stops_the_run_at_once() {
    let r = setup("errdlg", &sample::original());
    let fake = Fake::new(
        &r.t,
        Faults {
            error_on_save: true,
            ..Faults::default()
        },
    );
    let t = Instant::now();
    let o = go(&r, &fake, &test_recipe(&fake), 214, None);
    assert!(t.elapsed() < Duration::from_secs(5));
    assert_eq!(o.result["gap"]["kind"], "error_dialog", "{:#}", o.result);
    assert_eq!(o.result["gap"]["phase"], "edited");
    assert!(next_to_original(&r).is_empty());
    assert_eq!(fake.live(), 0);
}

#[test]
fn cancel_kills_every_fork_at_once_and_writes_nothing() {
    let r = setup("cancel", &sample::original());
    let fake = Fake::new(
        &r.t,
        Faults {
            slow_launch_ms: 5_000,
            ..Faults::default()
        },
    );
    let recipe = test_recipe(&fake);
    let cancel = Cancel::new();
    let req = Request {
        recipe: &recipe,
        file: r.original.clone(),
        field: "brightness".into(),
        value: 214,
        base: None,
        session: None,
        pinned: None,
        progress: None,
    };
    let o = std::thread::scope(|sc| {
        let h = sc.spawn(|| runner::run(&fake, &r.home, &req, &cancel));
        // Control, edited and reopen launch together (the reopen's app starts at t=0).
        while fake.launches.lock().unwrap().len() < 3 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let t = Instant::now();
        cancel.cancel();
        let o = h.join().unwrap();
        // Every fork is destroyed under its launch, which stops instead of running out 5 s.
        assert!(
            t.elapsed() < Duration::from_millis(300),
            "cancel took {:?}",
            t.elapsed()
        );
        o
    });
    assert!(!o.verified);
    assert_eq!(o.result["verdict"], "cancelled");
    assert_eq!(
        o.result["display"][0]["text"],
        "Cancelled. Your original file was not changed. No new file was written."
    );
    assert_eq!(fake.live(), 0);
    assert_eq!(fake.destroyed.load(Ordering::SeqCst), 3);
    assert_eq!(fake.destroyed_under_call.load(Ordering::SeqCst), 3);
    assert!(next_to_original(&r).is_empty());
    assert_eq!(run_json(&o)["verdict"], "cancelled");
}

#[test]
fn control_and_edited_sessions_run_in_parallel() {
    let r = setup("parallel", &sample::original());
    let fake = Fake::new(&r.t, Faults::default());
    let o = go(&r, &fake, &test_recipe(&fake), 214, None);
    assert!(o.verified);
    let l = fake.launches.lock().unwrap();
    assert_eq!(l.len(), 3);
    let first = l.iter().map(|x| x.1).min().unwrap();
    let last = l.iter().map(|x| x.1).max().unwrap();
    assert!(
        last - first < Duration::from_millis(25),
        "{:?}",
        last - first
    );
    let closes = fake.closes.lock().unwrap();
    assert!(
        closes.iter().all(|(_, t)| *t > last),
        "a session closed before all launched"
    );
    // Every fork is torn down together at the end, after the reopen's read.
    let destroys = fake.destroys.lock().unwrap();
    assert_eq!(destroys.len(), 3);
    let last_call = fake.last_call.lock().unwrap().unwrap();
    assert!(
        destroys.iter().all(|(_, t)| *t >= last_call),
        "a fork was destroyed before the last tool call"
    );
    assert_eq!(fake.live(), 0);
}

#[test]
fn input_is_checked_before_any_fork_exists() {
    let mut truncated = sample::original();
    truncated.truncate(truncated.len() / 3);
    let mut corrupt = sample::original();
    corrupt[sample::VALUES_START + sample::BRIGHTNESS_OFFSET] ^= 0x55;
    let cases: Vec<(Vec<u8>, i64, &str)> = vec![
        (truncated, 214, "parse_error"),
        (corrupt, 214, "parse_error"),
        (sample::original(), 70_000, "invalid_argument"),
        (sample::original(), -1, "invalid_argument"),
        (sample::original(), 213, "no_change"),
    ];
    for (bytes, value, kind) in cases {
        let r = setup("pre", &bytes);
        let fake = Fake::new(&r.t, Faults::default());
        let o = go(&r, &fake, &test_recipe(&fake), value, None);
        assert_eq!(o.result["kind"], kind, "{:#}", o.result);
        assert_eq!(fake.created.load(Ordering::SeqCst), 0, "{kind}");
        assert!(next_to_original(&r).is_empty());
        assert_eq!(std::fs::read(&r.original).unwrap(), bytes);
    }
    // A recipe with a different fingerprint refuses the file; a different exe is refused too.
    let r = setup("device", &sample::original());
    let fake = Fake::new(&r.t, Faults::default());
    let mut unknown = test_recipe(&fake);
    unknown.fingerprints[0].schema_sha256 = "f".repeat(64);
    let o = go(&r, &fake, &unknown, 214, None);
    assert_eq!(o.result["kind"], "unknown_device");
    assert_eq!(
        o.result["display"][0]["text"],
        "This recipe hasn't been checked for this kind of file yet"
    );
    let mut recipe = test_recipe(&fake);
    recipe.app.exe_sha256 = "0".repeat(64);
    let o = go(&r, &fake, &recipe, 214, None);
    assert_eq!(o.result["kind"], "app_mismatch");
    assert_eq!(fake.created.load(Ordering::SeqCst), 0);
}

#[test]
fn original_changed_mid_run_blocks_egress() {
    let r = setup("c3", &sample::original());
    let fake = Fake::new(
        &r.t,
        Faults {
            touch_original: Some(r.original.clone()),
            ..Faults::default()
        },
    );
    let o = go(&r, &fake, &test_recipe(&fake), 214, None);
    assert_eq!(o.result["kind"], "stale_original", "{:#}", o.result);
    assert_eq!(
        o.result["display"][0]["text"],
        "Your file changed while VMMate was working"
    );
    assert!(next_to_original(&r).is_empty());
}

#[test]
fn a_session_continues_from_its_verified_copy_into_one_file() {
    let r = setup("session", &sample::original());
    let fake = Fake::new(&r.t, Faults::default());
    let recipe = test_recipe(&fake);
    let first = go(&r, &fake, &recipe, 214, None);
    assert!(first.verified);
    let id = first.result["session"]["id"].as_str().unwrap().to_string();
    let name = next_to_original(&r)[0].clone();
    let second = go(&r, &fake, &recipe, 0, Some(id.clone()));
    assert!(second.verified, "{:#}", second.result);
    // Still one file next to the original, now holding both changes.
    assert_eq!(next_to_original(&r), vec![name.clone()]);
    let out = std::fs::read(r.original.parent().unwrap().join(&name)).unwrap();
    assert_eq!(out, sample::edited_0());
    assert_eq!(second.result["session"]["steps"], 2);
    assert_eq!(second.result["output"]["replaced"], true);
    assert_eq!(second.result["display"][0]["text"], "2 settings changed");
    assert_eq!(
        second.result["display"][1]["text"],
        "Brightness: 213 → 214 %"
    );
    assert_eq!(second.result["display"][2]["text"], "Brightness: 214 → 0 %");
    // Each step was checked against its own input (Rule 1 on the first step's output).
    assert_eq!(
        run_json(&second)["input"]["sha256"],
        sha256_hex(&sample::edited_214())
    );
    assert_eq!(
        run_json(&second)["original_sha256"],
        sha256_hex(&sample::original())
    );
    assert_eq!(std::fs::read(&r.original).unwrap(), sample::original());

    // A session file edited outside vmmate is refused, and left alone.
    std::fs::write(r.original.parent().unwrap().join(&name), b"hand edit").unwrap();
    let third = go(&r, &fake, &recipe, 215, Some(id));
    assert_eq!(third.result["kind"], "session_changed");
    assert_eq!(
        std::fs::read(r.original.parent().unwrap().join(&name)).unwrap(),
        b"hand edit"
    );
    // Unknown and malformed session ids are refused before anything runs.
    assert_eq!(
        go(&r, &fake, &recipe, 1, Some("ffff".into())).result["kind"],
        "not_found"
    );
    assert_eq!(
        go(&r, &fake, &recipe, 1, Some("../x".into())).result["kind"],
        "invalid_argument"
    );
}

#[test]
fn inspect_reports_device_and_current_values() {
    let fake_dir = Tmp::new("inspect");
    let f = fake_dir.0.join("sample.vmset");
    std::fs::write(&f, sample::original()).unwrap();
    let fake = Fake::new(&fake_dir, Faults::default());
    let recipe = test_recipe(&fake);
    let v = runner::inspect(&recipe, &f);
    assert_eq!(v["supported"], true);
    assert_eq!(v["model"], 7);
    assert_eq!(v["fields"]["brightness"]["value"], 213);
    assert!(v["fields"]["brightness"].get("setting").is_none());
    let mut unknown = recipe.clone();
    unknown.fingerprints[0].schema_sha256 = "f".repeat(64);
    let v = runner::inspect(&unknown, &f);
    assert_eq!(
        (v["supported"].as_bool(), v["kind"].as_str()),
        (Some(false), Some("unknown_device"))
    );
    let _ = Path::new("");
}

/// JSON lines when stdout is not a terminal (`check_json`, progress steps, `summary_result`).
#[test]
fn summary_contract_shapes() {
    let r = setup("summary", &sample::original());
    let fake = Fake::new(&r.t, Faults::default());
    let recipe = test_recipe(&fake);
    let c = record::check_json(&runner::inspect(&recipe, &r.original), &recipe);
    assert_eq!(c["device"]["model"], "Sample Device");
    assert_eq!(c["model"], "7");
    assert_eq!(c["fields"][0]["key"], "brightness");
    assert_eq!(c["fields"][0]["current"], 213);
    assert_eq!(c["fields"][0]["dependents"], json!(["Use schedule"]));
    assert!(c["fields"][0].get("page").is_none());
    assert!(c["fields"][0].get("setting_id").is_none());
    assert!(c["fields"][0].get("file_dependents").is_none());

    let mut unknown = recipe.clone();
    unknown.fingerprints[0].schema_sha256 = "f".repeat(64);
    let c = record::check_json(&runner::inspect(&unknown, &r.original), &unknown);
    assert_eq!(c["error"]["kind"], "unknown_device");

    let steps = Mutex::new(Vec::new());
    let progress = |s: &str, n: Option<usize>| steps.lock().unwrap().push((s.to_string(), n));
    let req = Request {
        recipe: &recipe,
        file: r.original.clone(),
        field: "brightness".into(),
        value: 0,
        base: None,
        session: None,
        pinned: None,
        progress: Some(&progress),
    };
    let o = runner::run(&fake, &r.home, &req, &Cancel::new());
    let steps = steps.lock().unwrap().clone();
    let names: Vec<&str> = steps.iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(names, ["opening", "applying", "checking", "writing"]);
    assert_eq!(steps[2].1, Some(7));
    let v = record::summary_result(&o.result);
    assert_eq!(
        v["target"],
        json!({"label": "Brightness", "old": "213", "new": "0", "unit": "%"})
    );
    assert_eq!(
        v["dependents"],
        json!([{"label": "Use schedule", "old": "on", "new": "off"}])
    );
    assert_eq!(
        (v["settings_checked"].as_u64(), v["file_check"].as_bool()),
        (Some(7), Some(true))
    );
    assert!(v["output"].as_str().unwrap().ends_with(".vmset"));
    assert_eq!(v["session_changes"].as_array().unwrap().len(), 1);
    // The session addressed by its file and sha256 (--session-output/--session-sha256).
    let out = PathBuf::from(v["output"].as_str().unwrap());
    let sha = v["output_sha256"].as_str().unwrap();
    assert_eq!(
        record::session_for_output(&r.home, &out, sha).unwrap(),
        v["session_id"]
    );
    assert!(record::session_for_output(&r.home, &out, &"0".repeat(64)).is_err());
    // Failures carry kind, message, run id and the gap report.
    let mut bad = sample::original();
    bad.truncate(40);
    std::fs::write(&r.original, &bad).unwrap();
    let o = go(&r, &fake, &recipe, 214, None);
    let e = record::summary_result(&o.result);
    assert_eq!(e["error"]["kind"], "parse_error");
    assert!(
        e["error"]["run_id"]
            .as_str()
            .unwrap()
            .starts_with("recipe-")
    );
}

/// Remove what a run wrote next to the original (a second run in the same second would
/// otherwise collide with the first's stamped name).
fn clear_outputs(r: &Run) {
    for n in next_to_original(r) {
        std::fs::remove_file(r.original.parent().unwrap().join(n)).unwrap();
    }
}

#[test]
fn a_verified_run_lets_the_next_run_on_the_same_bytes_skip_the_control_fork() {
    let r = setup("ccache", &sample::original());
    let fake = Fake::new(&r.t, Faults::default());
    let recipe = test_recipe(&fake);
    let first = go(&r, &fake, &recipe, 214, None);
    assert!(first.verified, "{:#}", first.result);
    assert_eq!(first.result["control"], "session");
    assert_eq!(fake.created.load(Ordering::SeqCst), 3);
    clear_outputs(&r);
    let second = go(&r, &fake, &recipe, 214, None);
    assert!(second.verified, "{:#}", second.result);
    assert_eq!(second.result["control"], "cached");
    assert_eq!(run_json(&second)["control"], "cached");
    // Edited and reopen only; the same verdicts, GUI report and output bytes.
    assert_eq!(fake.created.load(Ordering::SeqCst), 5);
    assert_eq!(fake.live(), 0);
    assert_eq!(first.result["checks"], second.result["checks"]);
    assert_eq!(first.result["dependents"], second.result["dependents"]);
    assert_eq!(
        first.result["settings_checked"],
        second.result["settings_checked"]
    );
    let out = std::fs::read(r.original.parent().unwrap().join(&next_to_original(&r)[0])).unwrap();
    assert_eq!(out, sample::edited_214());
    assert!(run_json(&second)["timings_ms"]["control_session"].is_null());
    // Another value on the same bytes reuses it too (the control never edits).
    clear_outputs(&r);
    let third = go(&r, &fake, &recipe, 0, None);
    assert!(third.verified, "{:#}", third.result);
    assert_eq!(third.result["control"], "cached");
    assert_eq!(fake.created.load(Ordering::SeqCst), 7);
}

#[test]
fn a_failed_rule1_is_never_remembered() {
    let r = setup("ccache-r1", &sample::original());
    let bad = Fake::new(
        &r.t,
        Faults {
            control_rewrites: true,
            ..Faults::default()
        },
    );
    let recipe = test_recipe(&bad);
    let o = go(&r, &bad, &recipe, 214, None);
    assert_eq!(o.result["kind"], "rule1_failed");
    // The same app, engine and input again: the control session runs (and fails) again.
    let o = go(&r, &bad, &recipe, 214, None);
    assert_eq!(o.result["kind"], "rule1_failed");
    assert_eq!(o.result["control"], "session");
}

#[test]
fn a_cached_control_still_fails_a_gui_drift_in_the_reopen() {
    let r = setup("ccache-gui", &sample::original());
    let good = Fake::new(&r.t, Faults::default());
    let recipe = test_recipe(&good);
    assert!(go(&r, &good, &recipe, 214, None).verified);
    clear_outputs(&r);
    let drift = Fake::new(
        &r.t,
        Faults {
            gui_drift: true,
            ..Faults::default()
        },
    );
    let o = go(&r, &drift, &recipe, 214, None);
    assert_eq!(o.result["control"], "cached");
    assert_eq!(o.result["kind"], "gui_check_failed", "{:#}", o.result);
    assert!(next_to_original(&r).is_empty());
    // The failed run dropped the entry: the next run forks a real control session.
    let o = go(&r, &good, &recipe, 214, None);
    assert!(o.verified, "{:#}", o.result);
    assert_eq!(o.result["control"], "session");
}

#[test]
fn control_cache_entries_match_their_whole_key() {
    let t = Tmp::new("ccache-key");
    let home = t.0.join("home");
    let fake = Fake::new(&t, Faults::default());
    let recipe = test_recipe(&fake);
    let engine = fake.engine();
    let key = |input: &str, exe: &str| {
        control_cache::Key::new(&recipe, "brightness", exe, "b", &engine, input).unwrap()
    };
    let a = key(&"a".repeat(64), &"e".repeat(64));
    let set = vec![Setting {
        key: "Brightness".into(),
        value: "213".into(),
    }];
    assert!(control_cache::load(&home, &a).is_none());
    control_cache::store(&home, &a, &set);
    assert_eq!(control_cache::load(&home, &a), Some(set.clone()));
    // Another input, app build or engine is a miss.
    assert!(control_cache::load(&home, &key(&"b".repeat(64), &"e".repeat(64))).is_none());
    assert!(control_cache::load(&home, &key(&"a".repeat(64), &"f".repeat(64))).is_none());
    let other_engine = json!({"name": "fake", "dir": "fake-engine", "identity": "01"});
    let c = control_cache::Key::new(
        &recipe,
        "brightness",
        &"e".repeat(64),
        "b",
        &other_engine,
        &"a".repeat(64),
    )
    .unwrap();
    assert!(control_cache::load(&home, &c).is_none());
    // No engine identity: nothing is cached or trusted.
    assert!(
        control_cache::Key::new(&recipe, "brightness", "e", "b", &json!({"name": "x"}), "a")
            .is_none()
    );
    // An entry whose stored key differs from the one asked for (a planted or renamed
    // file) is refused even under the right name.
    let dir = home.join("cache/recipe-control");
    let entries: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(entries.len(), 1);
    let text = std::fs::read_to_string(&entries[0]).unwrap();
    std::fs::write(&entries[0], text.replace(&"e".repeat(64), &"f".repeat(64))).unwrap();
    assert!(control_cache::load(&home, &a).is_none());
    // A link in its place is never followed.
    std::fs::remove_file(&entries[0]).unwrap();
    let target = t.0.join("elsewhere.json");
    std::fs::write(&target, text).unwrap();
    std::os::unix::fs::symlink(&target, &entries[0]).unwrap();
    assert!(control_cache::load(&home, &a).is_none());
    // Files are private, and one others could read or write is refused.
    std::fs::remove_file(&entries[0]).unwrap();
    control_cache::store(&home, &a, &set);
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&entries[0]).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(control_cache::load(&home, &a).is_some());
    std::fs::set_permissions(&entries[0], std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(control_cache::load(&home, &a).is_none());
    std::fs::set_permissions(&entries[0], std::fs::Permissions::from_mode(0o600)).unwrap();
    control_cache::remove(&home, &a);
    assert!(control_cache::load(&home, &a).is_none());
    let dmode = std::fs::metadata(&dir).unwrap().permissions().mode();
    assert_eq!(dmode & 0o777, 0o700);
}

/// Runs `go` with the reopen gate pinned for this thread (`runner::REOPEN_START_FOR_TEST`).
fn go_with_gate(r: &Run, fake: &Fake, gate: runner::ReopenStart) -> runner::Outcome {
    runner::REOPEN_START_FOR_TEST.with(|c| c.set(Some(gate)));
    let o = go(r, fake, &test_recipe(fake), 214, None);
    runner::REOPEN_START_FOR_TEST.with(|c| c.set(None));
    o
}

#[test]
fn reopen_gate_values() {
    use runner::{ReopenStart, parse_reopen_start};
    assert_eq!(parse_reopen_start(None), (ReopenStart::AtStart, true));
    assert_eq!(
        parse_reopen_start(Some("parallel")),
        (ReopenStart::AtStart, true)
    );
    assert_eq!(
        parse_reopen_start(Some("close")),
        (ReopenStart::AtClose, true)
    );
    assert_eq!(
        parse_reopen_start(Some("after")),
        (ReopenStart::AfterSessions, true)
    );
    assert_eq!(
        parse_reopen_start(Some("later")),
        (ReopenStart::AtStart, false)
    );
}

#[test]
fn close_gate_starts_the_reopen_at_the_closes_and_destroys_each_session_after_its_result() {
    let r = setup("gate-close", &sample::original());
    let fake = Fake::new(&r.t, Faults::default());
    let o = go_with_gate(&r, &fake, runner::ReopenStart::AtClose);
    assert!(o.verified, "{:#}", o.result);
    let l = fake.launches.lock().unwrap();
    assert_eq!(l.len(), 3);
    let reopen = &l[2];
    let closes = fake.closes.lock().unwrap();
    for session in [&l[0].0, &l[1].0] {
        let closed = closes
            .iter()
            .find(|(e, _)| e == session)
            .unwrap_or_else(|| panic!("{session} never closed"));
        // the gate opens as the close step starts, a moment before its `close` call
        assert!(
            reopen.1 + Duration::from_millis(50) >= closed.1,
            "the reopen launched {:?} before {session} began closing",
            closed.1 - reopen.1
        );
    }
    // each session's fork goes once its close-write was read (after its result), before the
    // reopen's read: not at the run's end
    let destroys = fake.destroys.lock().unwrap();
    let last = fake.last_call_by_env.lock().unwrap();
    for session in [&l[0].0, &l[1].0] {
        let d = destroys
            .iter()
            .find(|(e, _)| e == session)
            .unwrap_or_else(|| panic!("{session} never destroyed"))
            .1;
        assert!(
            d >= last[session.as_str()],
            "{session} destroyed under a call"
        );
        assert!(
            d <= last[reopen.0.as_str()],
            "{session} destroyed only at the end"
        );
    }
    assert_eq!(fake.live(), 0);
}

#[test]
fn after_gate_starts_the_reopen_once_both_sessions_are_gone() {
    let r = setup("gate-after", &sample::original());
    let fake = Fake::new(&r.t, Faults::default());
    let o = go_with_gate(&r, &fake, runner::ReopenStart::AfterSessions);
    assert!(o.verified, "{:#}", o.result);
    let l = fake.launches.lock().unwrap();
    assert_eq!(l.len(), 3);
    let reopen = &l[2];
    let destroys = fake.destroys.lock().unwrap();
    for session in [&l[0].0, &l[1].0] {
        let d = destroys
            .iter()
            .find(|(e, _)| e == session)
            .unwrap_or_else(|| panic!("{session} never destroyed"))
            .1;
        // destroyed before its result was sent, so before the gate opened
        assert!(
            d < reopen.1,
            "{session} was still there when the reopen launched"
        );
    }
    assert_eq!(fake.live(), 0);
}

#[test]
fn a_panic_in_a_session_thread_tears_every_fork_down() {
    let r = setup("panic-session", &sample::original());
    let fake = Fake::new(
        &r.t,
        Faults {
            panic_at_close_write: true,
            ..Faults::default()
        },
    );
    let recipe = test_recipe(&fake);
    let p = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        go(&r, &fake, &recipe, 214, None)
    }));
    assert!(p.is_err(), "the injected panic did not surface");
    assert_eq!(fake.live(), 0);
    assert_eq!(fake.destroyed.load(Ordering::SeqCst), 3);
    assert!(next_to_original(&r).is_empty());
}

#[test]
fn a_panic_in_the_run_itself_tears_every_fork_down() {
    // The progress callback runs on the run's own thread (finish_sessions' "checking"), with
    // the reopen alive and nothing else that would destroy the forks.
    let r = setup("panic-run", &sample::original());
    let fake = Fake::new(&r.t, Faults::default());
    let recipe = test_recipe(&fake);
    let progress = |step: &str, _n: Option<usize>| {
        if step == "checking" {
            panic!("injected panic in the run");
        }
    };
    let req = Request {
        recipe: &recipe,
        file: r.original.clone(),
        field: "brightness".into(),
        value: 214,
        base: None,
        session: None,
        pinned: None,
        progress: Some(&progress),
    };
    let p = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runner::run(&fake, &r.home, &req, &Cancel::new())
    }));
    assert!(p.is_err(), "the injected panic did not surface");
    assert_eq!(fake.live(), 0);
    assert_eq!(fake.destroyed.load(Ordering::SeqCst), 3);
    assert!(next_to_original(&r).is_empty());
}
