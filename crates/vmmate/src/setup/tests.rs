//! `setup` against a scripted Inno Setup wizard (no engine): known pages only, licence and
//! unknown pages handed to a person or refused, completion checked on the host, every
//! environment destroyed, cancel at once.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::*;
use crate::error::{Error, Result};

const WIZARD: i64 = 10;
const MAIN: i64 = 20;

#[derive(Clone, Copy, Default)]
struct Script {
    /// A licence page after Welcome.
    licence: bool,
    /// An unknown page after Welcome (a person may click past it).
    unknown: bool,
    /// The folder page shows another folder.
    other_folder: bool,
    /// The pin is still pending.
    pending_pin: bool,
    /// What the person does on a handed-off page: finish the install, or close it.
    person_finishes: bool,
    /// The installer's launch takes this long (cancel test).
    slow_launch_ms: u64,
    /// An AI agent runs this setup.
    agent: bool,
    /// An unknown optional-offer page with a Decline button after Welcome.
    offer: bool,
    /// The offer page also speaks of licence terms.
    offer_terms: bool,
    /// The licence page never advances after Next is clicked.
    licence_stuck: bool,
}

struct Env {
    dir: PathBuf,
    /// Installer page index into PAGES, None when the wizard is closed.
    page: Option<usize>,
    main: bool,
    running: bool,
    /// Polls left before the person acts on a handed-off page.
    person_in: usize,
    /// Whether the accept radio button on the licence page was clicked.
    licence_radio: bool,
}

const PAGES: &[&str] = &[
    "Welcome to the Sample Settings Setup Wizard",
    "Select Destination Location",
    "Select Start Menu Folder",
    "Select Additional Tasks",
    "Ready to Install",
    "Completing the Sample Settings Setup Wizard",
];

struct Fake {
    root: PathBuf,
    script: Script,
    envs: Mutex<HashMap<String, Env>>,
    created: AtomicUsize,
    destroyed: AtomicUsize,
    clicks: Mutex<Vec<String>>,
    snapshots: Mutex<Vec<String>>,
}

impl Fake {
    fn new(name: &str, script: Script) -> Fake {
        let root = std::env::temp_dir().join(format!(
            "vmm-setup-{name}-{}-{}",
            std::process::id(),
            crate::env::new_id()
        ));
        std::fs::create_dir_all(root.join("home/bases/win64")).unwrap();
        Fake {
            root,
            script,
            envs: Mutex::default(),
            created: AtomicUsize::new(0),
            destroyed: AtomicUsize::new(0),
            clicks: Mutex::default(),
            snapshots: Mutex::default(),
        }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn opts(&self, hand_off: bool) -> Options {
        Options {
            base: "win64".into(),
            name: "sample-settings-test".into(),
            hand_off,
            manual: false,
            allow_pending_pin: false,
            verify: true,
            agent: self.script.agent,
            evidence: None,
            home: self.home(),
        }
    }

    fn live(&self) -> usize {
        self.envs.lock().unwrap().len()
    }

    fn controls(&self, page: &str, licence_radio: bool) -> Vec<Value> {
        let c = |h: i64, class: &str, title: &str| json!({"hwnd": h, "class": class, "title": title, "visible": true, "enabled": true});
        let mut v = vec![c(100, "TNewStaticText", page)];
        match page {
            "licence" if self.script.agent => {
                v.push(json!({"hwnd": 101, "class": "TNewRadioButton", "title": "I &accept the agreement", "visible": true, "enabled": true, "checked": licence_radio}));
                v.push(json!({"hwnd": 102, "class": "TNewRadioButton", "title": "I &do not accept the agreement", "visible": true, "enabled": true, "checked": !licence_radio}));
                v.push(c(103, "TNewButton", "&Next >"));
            }
            "licence" => {
                v.push(c(101, "TNewRadioButton", "I &accept the agreement"));
                v.push(c(102, "TNewRadioButton", "I &do not accept the agreement"));
                v.push(c(103, "TNewButton", "&Next >"));
            }
            "offer" => {
                v.push(c(
                    109,
                    "TNewStaticText",
                    if self.script.offer_terms {
                        "By clicking Accept you agree to the license terms"
                    } else {
                        "Try our browser too"
                    },
                ));
                v.push(c(108, "TNewButton", "&Decline"));
                v.push(c(103, "TNewButton", "&Next >"));
            }
            "unknown" => v.push(c(103, "TNewButton", "&Next >")),
            p if p.starts_with("Select Destination") => {
                v.push(c(104, "TEdit", ""));
                v.push(c(103, "TNewButton", "&Next >"));
            }
            p if p.starts_with("Ready") => v.push(c(105, "TNewButton", "&Install")),
            p if p.starts_with("Completing") => v.push(c(106, "TNewButton", "&Finish")),
            _ => v.push(c(103, "TNewButton", "&Next >")),
        }
        v.push(c(107, "TNewButton", "Cancel"));
        v
    }

    /// The page the wizard shows: the known ones, plus the scripted extra page after
    /// Welcome.
    fn page_name(&self, i: usize) -> &'static str {
        match i {
            1 if self.script.licence => "licence",
            1 if self.script.offer => "offer",
            1 if self.script.unknown => "unknown",
            _ => {
                let extra =
                    usize::from(self.script.licence || self.script.offer || self.script.unknown);
                PAGES[if i > 1 { i - extra } else { i }]
            }
        }
    }

    fn last_page(&self) -> usize {
        PAGES.len() - 1
            + usize::from(self.script.licence || self.script.offer || self.script.unknown)
    }

    fn install(dir: &std::path::Path) {
        for p in SAMPLE.installed {
            let p = dir.join(p);
            if p.extension().is_some() {
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, b"exe").unwrap();
            } else {
                std::fs::create_dir_all(&p).unwrap();
                std::fs::write(p.join("a.tpl"), b"x").unwrap();
            }
        }
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Tools for Fake {
    fn call(&self, tool: &str, a: Value) -> Result<Value> {
        let id = a["env"].as_str().unwrap_or("").to_string();
        if tool == "env_create" {
            let base = a["base"].as_str().unwrap();
            assert!(
                self.home().join("bases").join(base).is_dir(),
                "env_create from missing base {base}"
            );
            // fix-r14: setup's environments are offline whatever the person's default
            assert_eq!(a["network"], "off", "setup made an environment online: {a}");
            assert!(
                a["recipe"].is_string(),
                "setup's environment not marked: {a}"
            );
            let n = self.created.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("e{n}");
            let dir = self.root.join(&id);
            std::fs::create_dir_all(&dir).unwrap();
            // A fork of the new base has the app installed.
            if base == "sample-settings-test" {
                Fake::install(&dir);
            }
            self.envs.lock().unwrap().insert(
                id.clone(),
                Env {
                    dir: dir.clone(),
                    page: None,
                    main: false,
                    running: false,
                    person_in: 20, // after the 8-poll unknown-page settle (UNKNOWN_POLLS) and the hand-off
                    licence_radio: false,
                },
            );
            return Ok(json!({"env": id, "dir": dir}));
        }
        if tool == "env_destroy" {
            if self.envs.lock().unwrap().remove(&id).is_some() {
                self.destroyed.fetch_add(1, Ordering::SeqCst);
            }
            return Ok(json!({"destroyed": true}));
        }
        if tool == "launch" && a["exe"].as_str().unwrap().contains("staged") {
            let until = Instant::now() + Duration::from_millis(self.script.slow_launch_ms);
            while Instant::now() < until {
                if !self.envs.lock().unwrap().contains_key(&id) {
                    return Err(Error::Destroyed(id));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let mut envs = self.envs.lock().unwrap();
        let Some(e) = envs.get_mut(&id) else {
            return Err(Error::Destroyed(id));
        };
        Ok(match tool {
            "fetch_installer" => {
                if self.script.pending_pin && a["allow_pending_pin"] != true {
                    return Err(Error::PolicyViolation("pin pending".into()));
                }
                json!({"dos_path": "C:\\vmmate\\staged\\sample-settings-setup.exe", "bytes": 1, "sha256": "ab", "cached": true})
            }
            "install_dependency" => {
                if self.script.pending_pin && a["allow_pending_pin"] != true {
                    return Err(Error::PolicyViolation("pin pending".into()));
                }
                assert!(
                    e.page.is_none(),
                    "a dependency installs before the app's installer"
                );
                let dep = a["dependency"].as_str().unwrap();
                self.clicks
                    .lock()
                    .unwrap()
                    .push(format!("dependency {dep}"));
                json!({"dependency": dep, "sha256": "cd", "exit_code": 0})
            }
            "launch" => {
                e.running = true;
                if a["exe"].as_str().unwrap().contains("staged") {
                    assert_eq!(a["display"], "desktop", "the installer runs visibly");
                    e.page = Some(0);
                } else {
                    e.main = true;
                }
                json!({"state": "running"})
            }
            "windows" => {
                let mut w = vec![];
                if e.page.is_some() {
                    w.push(json!({"hwnd": WIZARD, "class": "TWizardForm", "title": "Setup - Sample Settings"}));
                }
                if e.main {
                    w.push(json!({"hwnd": MAIN, "class": "VMMateSampleSettings", "title": "Sample Settings"}));
                }
                // A person acting on a handed-off page.
                if let Some(p) = e.page
                    && matches!(self.page_name(p), "licence" | "unknown")
                {
                    if e.person_in == 0 {
                        e.page = None;
                        if self.script.person_finishes {
                            Fake::install(&e.dir);
                            e.main = true;
                        } else {
                            e.running = false;
                        }
                    } else {
                        e.person_in -= 1;
                    }
                }
                json!({"windows": w})
            }
            "controls" => {
                json!({"controls": self.controls(self.page_name(e.page.unwrap()), e.licence_radio)})
            }
            "get_text" => {
                json!({"text": if self.script.other_folder { "C:\\Elsewhere" } else { "C:\\Program Files\\Sample Settings" }})
            }
            "click" => {
                let p = e.page.unwrap();
                let name = self.page_name(p);
                let hwnd = a["hwnd"].as_i64().unwrap_or(0);
                if !self.script.agent {
                    self.clicks.lock().unwrap().push(name.to_string());
                    assert!(
                        !matches!(name, "licence" | "unknown"),
                        "vmmate clicked on a page it doesn't know: {name}"
                    );
                } else {
                    assert_ne!(
                        name, "unknown",
                        "vmmate clicked on a page it doesn't know: {name}"
                    );
                    if name == "licence" {
                        if hwnd == 101 {
                            self.clicks
                                .lock()
                                .unwrap()
                                .push("licence:radio".to_string());
                            e.licence_radio = true;
                            return Ok(json!({}));
                        }
                        assert_eq!(
                            hwnd, 103,
                            "expected Next button on licence page, got {hwnd}"
                        );
                        assert!(e.licence_radio, "Next clicked before accept radio");
                        assert_eq!(a["accepts_licence"], true);
                        self.clicks.lock().unwrap().push("licence:next".to_string());
                        if !self.script.licence_stuck {
                            e.page = Some(p + 1);
                        }
                        return Ok(json!({
                            "licence_accepted": {
                                "accepted_by": "agent",
                                "on_behalf_of": crate::licence::ON_BEHALF_OF,
                                "program": "sample-settings-setup.exe",
                                "page": "I accept the agreement",
                                "button": "Next >",
                                "how": "click",
                                "recorded": true,
                            }
                        }));
                    }
                    if name == "offer" {
                        assert_eq!(
                            hwnd, 108,
                            "expected Decline button on offer page, got {hwnd}"
                        );
                        self.clicks
                            .lock()
                            .unwrap()
                            .push("offer:decline".to_string());
                        e.page = Some(p + 1);
                        return Ok(json!({}));
                    }
                    self.clicks.lock().unwrap().push(name.to_string());
                }
                if name.starts_with("Ready") {
                    Fake::install(&e.dir);
                }
                if p == self.last_page() {
                    e.page = None;
                    e.main = true; // "Start Sample Settings when setup finished"
                } else {
                    e.page = Some(p + 1);
                }
                json!({})
            }
            "status" => {
                json!({"status": [{"state": if e.running { "running" } else { "exited" }, "gaps": []}]})
            }
            "stop" => {
                e.running = false;
                e.main = false;
                json!({})
            }
            "base_snapshot" => {
                let name = a["name"].as_str().unwrap();
                std::fs::create_dir_all(self.home().join("bases").join(name)).unwrap();
                self.snapshots.lock().unwrap().push(name.to_string());
                json!({"base": name, "ms": 80.0})
            }
            t => panic!("unexpected tool {t}"),
        })
    }
}

fn run(
    fake: &Fake,
    opts: &Options,
    cancel: &Cancel,
) -> (std::result::Result<Value, Failure>, Vec<Value>) {
    run_spec(fake, &SAMPLE, opts, cancel)
}

fn run_spec(
    fake: &Fake,
    spec: &'static AppSetup,
    opts: &Options,
    cancel: &Cancel,
) -> (std::result::Result<Value, Failure>, Vec<Value>) {
    let steps = Mutex::new(Vec::new());
    let r = run_app(fake, spec, opts, cancel, &|v| steps.lock().unwrap().push(v));
    (r, steps.into_inner().unwrap())
}

/// An app that needs a runtime (WebView2) gets it from `install_dependency` before its own
/// installer runs, so the saved base carries it; a pending dependency pin stops everything.
#[test]
fn dependencies_install_before_the_installer() {
    const WITH_DEP: AppSetup = AppSetup {
        dependencies: &["webview2"],
        ..SAMPLE
    };
    let fake = Fake::new("deps", Script::default());
    let (r, steps) = run_spec(&fake, &WITH_DEP, &fake.opts(false), &Cancel::new());
    r.unwrap();
    assert_eq!(fake.clicks.lock().unwrap()[0], "dependency webview2");
    let names = step_names(&steps);
    let dep = names
        .iter()
        .position(|n| n == "dependency_installed")
        .unwrap();
    let fetch = names.iter().position(|n| n == "fetching").unwrap();
    assert!(dep < fetch, "{names:?}");
    assert_eq!(fake.live(), 0);

    let fake = Fake::new(
        "deps-pin",
        Script {
            pending_pin: true,
            ..Script::default()
        },
    );
    let (r, _) = run_spec(&fake, &WITH_DEP, &fake.opts(false), &Cancel::new());
    assert_eq!(r.unwrap_err().kind, "pin_not_approved");
    assert!(fake.clicks.lock().unwrap().is_empty());
    assert_eq!(fake.live(), 0);
}

fn step_names(steps: &[Value]) -> Vec<String> {
    steps
        .iter()
        .map(|s| s["step"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn drives_the_six_known_pages_and_saves_a_verified_base() {
    let fake = Fake::new("drive", Script::default());
    let (r, steps) = run(&fake, &fake.opts(false), &Cancel::new());
    let r = r.unwrap();
    assert_eq!(r["base"], "sample-settings-test");
    assert_eq!(r["pages"], "driven");
    assert_eq!(r["verify"]["opens"], true);
    assert_eq!(
        *fake.clicks.lock().unwrap(),
        PAGES.iter().map(|s| s.to_string()).collect::<Vec<_>>()
    );
    let names = step_names(&steps);
    let order = [
        "environment",
        "fetching",
        "fetched",
        "installing",
        "page",
        "installed",
        "first_run",
        "first_run_done",
        "snapshot",
        "verifying",
    ];
    let mut at = 0;
    for want in order {
        at += names[at..]
            .iter()
            .position(|n| n == want)
            .unwrap_or_else(|| panic!("{want} missing or out of order: {names:?}"));
    }
    assert_eq!(names.iter().filter(|n| *n == "page").count(), 6);
    // The install env and the verify env, both destroyed.
    assert_eq!(fake.created.load(Ordering::SeqCst), 2);
    assert_eq!(fake.live(), 0);
}

#[test]
fn a_licence_page_is_never_clicked_and_needs_a_person() {
    let fake = Fake::new(
        "licence",
        Script {
            licence: true,
            ..Script::default()
        },
    );
    let (r, steps) = run(&fake, &fake.opts(false), &Cancel::new());
    let f = r.unwrap_err();
    assert_eq!(f.kind, "needs_person");
    assert!(
        steps
            .iter()
            .any(|s| s["step"] == "needs_you" && s["reason"] == "licence")
    );
    assert_eq!(*fake.clicks.lock().unwrap(), vec![PAGES[0].to_string()]);
    assert!(fake.snapshots.lock().unwrap().is_empty());
    assert_eq!(fake.live(), 0);
}

#[test]
fn hand_off_waits_for_the_person_then_finishes() {
    let fake = Fake::new(
        "handoff",
        Script {
            unknown: true,
            person_finishes: true,
            ..Script::default()
        },
    );
    let (r, steps) = run(&fake, &fake.opts(true), &Cancel::new());
    let r = r.unwrap();
    assert_eq!(r["pages"], "person");
    let names = step_names(&steps);
    assert!(names.contains(&"needs_you".to_string()));
    assert!(names.contains(&"waiting_for_you".to_string()));
    assert_eq!(
        *fake.snapshots.lock().unwrap(),
        vec!["sample-settings-test"]
    );
    assert_eq!(fake.live(), 0);
}

#[test]
fn a_person_closing_the_installer_leaves_it_not_set_up() {
    let fake = Fake::new(
        "closed",
        Script {
            unknown: true,
            person_finishes: false,
            ..Script::default()
        },
    );
    let (r, _) = run(&fake, &fake.opts(true), &Cancel::new());
    assert_eq!(r.unwrap_err().kind, "not_set_up");
    assert!(fake.snapshots.lock().unwrap().is_empty());
    assert_eq!(fake.live(), 0);
}

#[test]
fn another_install_folder_is_not_driven() {
    let fake = Fake::new(
        "folder",
        Script {
            other_folder: true,
            ..Script::default()
        },
    );
    let (r, steps) = run(&fake, &fake.opts(false), &Cancel::new());
    assert_eq!(r.unwrap_err().kind, "needs_person");
    assert!(steps.iter().any(|s| s["reason"] == "unexpected_folder"));
    assert_eq!(fake.live(), 0);
}

#[test]
fn a_pending_pin_downloads_nothing() {
    let fake = Fake::new(
        "pin",
        Script {
            pending_pin: true,
            ..Script::default()
        },
    );
    let (r, _) = run(&fake, &fake.opts(false), &Cancel::new());
    assert_eq!(r.unwrap_err().kind, "pin_not_approved");
    assert_eq!(fake.live(), 0);
}

#[test]
fn an_existing_base_is_never_overwritten() {
    let fake = Fake::new("exists", Script::default());
    std::fs::create_dir_all(fake.home().join("bases/sample-settings-test")).unwrap();
    let (r, _) = run(&fake, &fake.opts(false), &Cancel::new());
    assert_eq!(r.unwrap_err().kind, "exists");
    assert_eq!(fake.created.load(Ordering::SeqCst), 0);
}

#[test]
fn cancel_destroys_the_environment_at_once() {
    let fake = Fake::new(
        "cancel",
        Script {
            slow_launch_ms: 5_000,
            ..Script::default()
        },
    );
    let cancel = Cancel::new();
    let opts = fake.opts(false);
    let (r, took) = std::thread::scope(|sc| {
        let h = sc.spawn(|| run(&fake, &opts, &cancel));
        while fake.live() == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        let t = Instant::now();
        cancel.cancel();
        let (r, _) = h.join().unwrap();
        (r, t.elapsed())
    });
    assert_eq!(r.unwrap_err().kind, "cancelled");
    assert!(took < Duration::from_millis(300), "cancel took {took:?}");
    assert_eq!(fake.live(), 0);
    assert!(fake.snapshots.lock().unwrap().is_empty());
}

#[test]
fn pages_are_recognised_by_their_headings_only() {
    let c = |t: &str| json!({"title": t, "class": "TNewStaticText", "visible": true});
    assert_eq!(
        page_of(
            &SAMPLE,
            &[c("&Welcome to the Sample Settings Setup Wizard")]
        ),
        Some(("Welcome to the", Some("Next")))
    );
    assert_eq!(
        page_of(&SAMPLE, &[c("Installing")]),
        Some(("Installing", None))
    );
    assert_eq!(page_of(&SAMPLE, &[c("License Agreement")]), None);
    assert!(is_licence_page(&SAMPLE, &[c("I &accept the agreement")]));
    assert!(!is_licence_page(&SAMPLE, &[c("Ready to Install")]));
    assert!(app("sample-settings").is_some() && app("other").is_none());
    // The recipe's installer pin has a setup, and its base is the recipe's.
    let r = crate::recipe::Recipe::load(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/recipe/sample-set.toml"),
    )
    .unwrap();
    let s = app(r.app.installer.as_deref().unwrap()).unwrap();
    assert_eq!(s.base, r.app.base);
    assert_eq!(s.exe, r.app.exe);
}

#[test]
fn agent_setup_accepts_licence_radio_then_next_and_records_it() {
    let fake = Fake::new(
        "agent-licence",
        Script {
            agent: true,
            licence: true,
            ..Script::default()
        },
    );
    let (r, steps) = run(&fake, &fake.opts(false), &Cancel::new());
    let r = r.unwrap();
    assert_eq!(r["pages"], "driven");
    let accepted = r["licences_accepted"].as_array().unwrap();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0]["accepted_by"], "agent");
    assert_eq!(accepted[0]["recorded"], true);
    let clicks = fake.clicks.lock().unwrap().clone();
    let radio = clicks.iter().position(|c| c == "licence:radio").unwrap();
    let next = clicks.iter().position(|c| c == "licence:next").unwrap();
    assert!(radio < next, "{clicks:?}");
    assert!(
        steps
            .iter()
            .any(|s| s["step"] == "licence_accepted" && s["by"] == "agent")
    );
    assert_eq!(fake.live(), 0);
}

#[test]
fn agent_setup_at_unknown_page_still_needs_a_person() {
    let fake = Fake::new(
        "agent-unknown",
        Script {
            agent: true,
            unknown: true,
            ..Script::default()
        },
    );
    let (r, steps) = run(&fake, &fake.opts(false), &Cancel::new());
    assert_eq!(r.unwrap_err().kind, "needs_person");
    assert!(
        steps
            .iter()
            .any(|s| s["step"] == "needs_you" && s["reason"] == "unknown_page")
    );
    assert_eq!(fake.live(), 0);
}

#[test]
fn agent_setup_declines_optional_offer_page() {
    let fake = Fake::new(
        "agent-offer",
        Script {
            agent: true,
            offer: true,
            ..Script::default()
        },
    );
    let (r, steps) = run(&fake, &fake.opts(false), &Cancel::new());
    let r = r.unwrap();
    assert_eq!(r["pages"], "driven");
    assert!(r.get("licences_accepted").is_none());
    assert!(
        fake.clicks
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "offer:decline")
    );
    assert!(steps.iter().any(|s| s["step"] == "offer_declined"));
    assert_eq!(fake.live(), 0);
}

#[test]
fn agent_setup_stalled_licence_page_needs_a_person() {
    let fake = Fake::new(
        "agent-licence-stuck",
        Script {
            agent: true,
            licence: true,
            licence_stuck: true,
            ..Script::default()
        },
    );
    let (r, steps) = run(&fake, &fake.opts(false), &Cancel::new());
    let e = r.unwrap_err();
    assert_eq!(e.kind, "needs_person");
    assert!(
        e.message
            .contains("agent had accepted the program's license"),
        "{}",
        e.message
    );
    assert!(
        steps
            .iter()
            .any(|s| s["step"] == "needs_you" && s["reason"] == "licence")
    );
    assert!(fake.snapshots.lock().unwrap().is_empty());
    assert_eq!(fake.live(), 0);
}

#[test]
fn agent_setup_leaves_an_offer_with_terms_to_a_person() {
    let fake = Fake::new(
        "agent-offer-terms",
        Script {
            agent: true,
            offer: true,
            offer_terms: true,
            ..Script::default()
        },
    );
    let (r, _) = run(&fake, &fake.opts(false), &Cancel::new());
    assert_eq!(r.unwrap_err().kind, "needs_person");
    let clicks = fake.clicks.lock().unwrap().clone();
    assert!(!clicks.iter().any(|c| c.starts_with("offer")), "{clicks:?}");
    assert_eq!(fake.live(), 0);
}
