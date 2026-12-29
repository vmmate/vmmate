//! `vmmate setup`: get a Mac from nothing to a working app base, through VMMate's own tools
//! (no python3 needed on a clean Mac).
//!
//! - `setup windows` (first launch): engine check (fetch + verify once an engine
//!   download is published) → `base_create` (if the base is missing) → `engine_warm` →
//!   `selftest`.
//! - `setup <app>` (3A): env_create from the Windows base → `fetch_installer` (the
//!   host downloads the publisher's installer, checks the approved sha256 pin, stages it
//!   read-only) → the installer opens visibly (display "desktop") and VMMate presses
//!   Next / Install / Finish on the pages it knows (decided 2026-10-14). For a
//!   person, a licence page or any page it doesn't know stops the driving: VMMate never
//!   accepts a licence for a person. When an AI agent runs setup (`Options::agent`, decided
//!   2026-12-25), it accepts the program's licence on the person's behalf (recorded
//!   and listed in `licences_accepted`) and declines optional offers, while any page VMMate
//!   doesn't know still stops (`needs_person`). Then a person finishes it (a terminal, or
//!   `--hand-off`: the menu-bar app tells the user to continue in the installer and waits),
//!   or the setup stops (`needs_person`).
//!   → completion checked on the host (the exe and the first-run folder) → first run →
//!   `base_snapshot` → a fresh fork of the new base opens the app (verify).
//!
//! Progress goes out as JSON values (`{"step": ...}`) to a callback: the CLI prints them
//! as lines for the status-bar app, the recipe runner forwards them, the MCP tool drops
//! them. Cancel destroys the environment at once (its running call stops).
//! Every environment this creates is destroyed.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::error::Error;
use crate::recipe::Cancel;

/// The Windows base first launch creates and apps install into, unless told otherwise
/// (the native reference engine's full base, 2026-10-16 native-only directive).
pub const DEFAULT_WINDOWS_BASE: &str = "win64-ref1-full";

/// How VMMate drives one publisher's installer and recognises a finished install.
#[derive(Debug)]
pub struct AppSetup {
    /// Installer pin id (`fetch::known`) and the CLI's app name.
    pub id: &'static str,
    /// App name as users know it.
    pub app: &'static str,
    /// The base the app's recipe forks by default.
    pub base: &'static str,
    /// Window class of the installer wizard.
    pub wizard_class: &'static str,
    /// Pages by a visible heading text (prefix) → the only button VMMate may press there.
    pub pages: &'static [(&'static str, &'static str)],
    /// Pages that show while the installer works (nothing to press; wait).
    pub busy: &'static [&'static str],
    /// The page that names the install folder, and the folder it must show.
    pub folder: Option<(&'static str, &'static str)>,
    /// A control text that marks a licence page (lowercase, `&` removed).
    pub licence_marker: &'static str,
    /// The app's exe (`C:\` path).
    pub exe: &'static str,
    /// Files and folders (prefix-relative) that prove the install finished.
    pub installed: &'static [&'static str],
    /// Window class of the app's main window (first run, verify).
    pub main_class: &'static str,
    /// A folder the first run fills; the first run ends when it stops changing.
    pub first_run_dir: Option<&'static str>,
    /// Runtimes installed (`install_dependency`, host-fetched and pinned) before the app's
    /// installer runs, so the base carries them (e.g. "webview2").
    pub dependencies: &'static [&'static str],
}

/// Test fixture app setup (Inno Setup wizard) for unit and recipe tests.
#[cfg(test)]
pub const SAMPLE: AppSetup = AppSetup {
    id: "sample-settings",
    app: "Sample Settings",
    base: "sample-settings-base",
    wizard_class: "TWizardForm",
    pages: &[
        ("Welcome to the", "Next"),
        ("Select Destination Location", "Next"),
        ("Select Start Menu Folder", "Next"),
        ("Select Additional Tasks", "Next"),
        ("Ready to Install", "Install"),
        ("Completing the", "Finish"),
    ],
    busy: &["Installing", "Preparing to Install"],
    folder: Some((
        "Select Destination Location",
        "C:\\Program Files\\Sample Settings",
    )),
    licence_marker: "accept the agreement",
    exe: "C:\\Program Files\\Sample Settings\\sample-settings.exe",
    installed: &[
        "drive_c/Program Files/Sample Settings/sample-settings.exe",
        "drive_c/users/Public/Sample Settings/Templates",
    ],
    main_class: "VMMateSampleSettings",
    first_run_dir: Some("drive_c/users/Public/Sample Settings/Templates"),
    dependencies: &[],
};

/// The apps `setup <app>` offers.
pub static APPS: &[&AppSetup] = &[];

/// `APPS`, plus the sample app in unit tests (never in a schema or a document).
pub(crate) fn apps() -> impl Iterator<Item = &'static AppSetup> {
    #[cfg(test)]
    let extra: &[&'static AppSetup] = &[&SAMPLE];
    #[cfg(not(test))]
    let extra: &[&'static AppSetup] = &[];
    APPS.iter().chain(extra).copied()
}

/// The setup for an installer pin id.
pub fn app(id: &str) -> Option<&'static AppSetup> {
    apps().find(|a| a.id == id)
}

fn known_apps_list() -> String {
    std::iter::once("windows")
        .chain(APPS.iter().map(|a| a.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What setup drives: VMMate's tools (MCP `dispatch` for the runtime), plus screenshots
/// for the evidence folder.
pub trait Tools: Sync {
    fn call(&self, tool: &str, args: Value) -> crate::error::Result<Value>;
    fn screenshot(&self, _env: &str, _hwnd: i64) -> Option<Vec<u8>> {
        None
    }
}

impl Tools for crate::runtime::Runtime {
    fn call(&self, tool: &str, args: Value) -> crate::error::Result<Value> {
        crate::mcp::dispatch(self, tool, &args).map(|o| o.json)
    }
    fn screenshot(&self, env: &str, hwnd: i64) -> Option<Vec<u8>> {
        crate::mcp::dispatch(
            self,
            "screenshot",
            &json!({"env": env, "hwnd": hwnd, "full": true}),
        )
        .ok()
        .and_then(|o| o.image_png)
    }
}

/// Why a setup ended without the base. `kind` is stable (CLI, MCP, the status-bar app).
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    /// `not_set_up` (the installer was cancelled or closed before it finished),
    /// `needs_person` (a licence or unknown page and nobody to hand it to), `cancelled`,
    /// `pin_not_approved`, `exists`, `step_failed`, or a VMMate error kind
    /// (`hash_mismatch`, `download_failed`, `engine_missing`, …).
    pub kind: String,
    pub message: String,
}

impl Failure {
    pub(crate) fn new(kind: &str, message: impl Into<String>) -> Self {
        Failure {
            kind: kind.into(),
            message: message.into(),
        }
    }

    pub fn json(&self) -> Value {
        json!({"kind": self.kind, "message": self.message})
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::new(e.kind(), e.to_string())
    }
}

type Res<T> = std::result::Result<T, Failure>;

/// Options of `setup <app>`.
pub struct Options {
    /// The Windows base to install into.
    pub base: String,
    /// The base to create.
    pub name: String,
    /// When a page needs a person and there is no terminal: wait for them to finish in the
    /// installer (the status-bar app) instead of stopping.
    pub hand_off: bool,
    /// Leave every installer page to the person.
    pub manual: bool,
    /// Fetch an installer whose pin is still pending (the person approved it). Passed to the
    /// installer tools as `allow_pending_pin`, which a release build honours only inside
    /// `mcp::with_person_pin_approval` (see `cli`'s `--approve-pin`).
    pub allow_pending_pin: bool,
    /// Open the app from the new base once (default on).
    pub verify: bool,
    /// An AI agent runs this setup: it accepts the program's licence for the person.
    pub agent: bool,
    /// Where screenshots of unknown pages, the first run and the check go.
    pub evidence: Option<PathBuf>,
    /// VMMate's home (bases live in `<home>/bases`).
    pub home: PathBuf,
}

const POLL: Duration = Duration::from_millis(250);
/// Polls a page must stay unknown before a person is asked (2 s): while the wizard switches
/// pages its labels can be read before they exist (the "Completing" page once read as just its
/// "Finish" button on the native engine).
const UNKNOWN_POLLS: u32 = 8;
/// Longest the driven installer may take.
const DRIVE_LIMIT: Duration = Duration::from_secs(600);
/// A page that does not move on after its button was pressed.
#[cfg(not(test))]
const STALL: Duration = Duration::from_secs(20);
#[cfg(test)]
const STALL: Duration = Duration::from_millis(600);
/// A person finishing the installer.
const PERSON_LIMIT: Duration = Duration::from_secs(3600);

/// One environment at a time, destroyed on cancel by a watcher (its running call stops).
struct Envs<'a> {
    tools: &'a dyn Tools,
    current: Mutex<Option<String>>,
    cancel: &'a Cancel,
    /// The app's id: every environment setup makes is that recipe's (fix-r14), so the base
    /// it snapshots is a recipe base by the controller's record.
    recipe: &'static str,
}

impl Envs<'_> {
    fn create(&self, base: &str) -> Res<(String, PathBuf)> {
        self.check()?;
        // offline whatever the person's default, and marked as the recipe's (fix-r14): the
        // installer, the first run and the verify fork must never let the app update itself or
        // contact its publisher (the installer is host-fetched and pinned; nothing here needs
        // the network), and the base it makes is a recipe base
        let e = self.tools.call(
            "env_create",
            json!({"base": base, "network": "off", "recipe": self.recipe}),
        )?;
        let id = e["env"]
            .as_str()
            .ok_or_else(|| Failure::new("io", "env_create returned no env id"))?
            .to_string();
        let dir = PathBuf::from(e["dir"].as_str().unwrap_or_default());
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
        if let Err(f) = self.check() {
            self.destroy();
            return Err(f);
        }
        Ok((id, dir))
    }

    fn destroy(&self) {
        let id = self
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(id) = id {
            let _ = self.tools.call("env_destroy", json!({"env": id}));
        }
    }

    fn check(&self) -> Res<()> {
        if self.cancel.is_cancelled() {
            Err(Failure::new(
                "cancelled",
                "setup cancelled; nothing was kept",
            ))
        } else {
            Ok(())
        }
    }

    /// A tool call; a failure because the environment was destroyed by a cancel is the
    /// cancel.
    fn call(&self, tool: &str, args: Value) -> Res<Value> {
        self.check()?;
        self.tools.call(tool, args).map_err(|e| match self.check() {
            Err(c) => c,
            Ok(()) => e.into(),
        })
    }

    fn sleep(&self, d: Duration) -> Res<()> {
        let end = Instant::now() + d;
        while Instant::now() < end {
            self.check()?;
            std::thread::sleep(Duration::from_millis(20).min(end - Instant::now()));
        }
        self.check()
    }
}

fn plain(t: &str) -> String {
    t.replace('&', "").trim().to_string()
}

fn texts(ctls: &[Value]) -> Vec<String> {
    ctls.iter()
        .filter_map(|c| c["title"].as_str())
        .map(plain)
        .filter(|t| !t.is_empty())
        .collect()
}

/// Which known page `ctls` (visible controls of the wizard) show: (heading, button), the
/// button None on a busy page; None for a page VMMate doesn't know.
pub fn page_of(spec: &AppSetup, ctls: &[Value]) -> Option<(&'static str, Option<&'static str>)> {
    let t = texts(ctls);
    for (head, button) in spec.pages {
        if t.iter().any(|x| x.starts_with(head)) {
            return Some((head, Some(button)));
        }
    }
    spec.busy
        .iter()
        .find(|b| t.iter().any(|x| x == *b))
        .map(|b| (*b, None))
}

/// Inno Setup's licence page ("I accept the agreement" / "I do not accept").
pub fn is_licence_page(spec: &AppSetup, ctls: &[Value]) -> bool {
    texts(ctls)
        .iter()
        .any(|t| t.to_lowercase().contains(spec.licence_marker))
}

fn installed(spec: &AppSetup, dir: &Path) -> bool {
    spec.installed.iter().all(|p| dir.join(p).exists())
}

struct Run<'a> {
    spec: &'static AppSetup,
    opts: &'a Options,
    envs: Envs<'a>,
    progress: &'a (dyn Fn(Value) + Sync),
    t0: Instant,
    licences: Mutex<Vec<Value>>,
}

impl Run<'_> {
    fn say(&self, v: Value) {
        (self.progress)(v);
    }

    fn shot(&self, env: &str, hwnd: i64, name: &str) -> Option<String> {
        let dir = self.opts.evidence.as_ref()?;
        let png = self.envs.tools.screenshot(env, hwnd)?;
        let p = dir.join(name);
        std::fs::write(&p, png).ok()?;
        Some(p.to_string_lossy().into_owned())
    }

    fn windows(&self, env: &str) -> Res<Vec<Value>> {
        match self.envs.call("windows", json!({"env": env})) {
            Ok(w) => Ok(w["windows"].as_array().cloned().unwrap_or_default()),
            Err(e) if e.kind == "not_running" => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn find_window(&self, env: &str, class: &str) -> Res<Option<Value>> {
        Ok(self
            .windows(env)?
            .into_iter()
            .find(|w| w["class"].as_str() == Some(class)))
    }

    fn visible_controls(&self, env: &str, hwnd: i64) -> Res<Vec<Value>> {
        let c = self
            .envs
            .call("controls", json!({"env": env, "hwnd": hwnd}))?;
        Ok(c["controls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["visible"].as_bool().unwrap_or(true))
            .cloned()
            .collect())
    }

    fn run_state(&self, env: &str) -> Res<String> {
        let s = self.envs.call("status", json!({"env": env}))?;
        Ok(s["status"][0]["state"].as_str().unwrap_or("").to_string())
    }

    fn wait_window(&self, env: &str, class: &str, tries: usize) -> Res<Option<Value>> {
        for _ in 0..tries {
            if let Some(w) = self.find_window(env, class)? {
                return Ok(Some(w));
            }
            self.envs.sleep(Duration::from_millis(500))?;
        }
        Ok(None)
    }

    /// Press the known button on known pages. Ok(true): installed; Ok(false): a person is
    /// needed (licence or unknown page, or an unexpected folder).
    fn drive(&self, env: &str, dir: &Path) -> Res<bool> {
        let spec = self.spec;
        if self.wait_window(env, spec.wizard_class, 60)?.is_none() {
            return Err(Failure::new(
                "step_failed",
                format!("the {} installer window never appeared", spec.app),
            ));
        }
        let t0 = Instant::now();
        let mut seen: Vec<&str> = Vec::new();
        let mut last: Option<(&str, Instant)> = None;
        let mut unknown_polls = 0u32;
        let mut licence_options_pressed: Vec<i64> = Vec::new();
        let mut licence_pressed: Option<(Vec<String>, Instant)> = None;
        let mut last_decline: Option<(Vec<String>, Instant)> = None;
        loop {
            if t0.elapsed() > DRIVE_LIMIT {
                return Err(Failure::new(
                    "step_failed",
                    "the installer did not finish within 10 minutes",
                ));
            }
            let Some(w) = self.find_window(env, spec.wizard_class)? else {
                break;
            };
            let hwnd = w["hwnd"].as_i64().unwrap_or(0);
            let w_title = w["title"].as_str().unwrap_or("");
            let ctls = self.visible_controls(env, hwnd)?;
            let page_texts = texts(&ctls);
            if is_licence_page(spec, &ctls) {
                // a page that also has a Decline button may be an optional offer: a person decides
                if self.opts.agent && crate::licence::decline_button(&ctls).is_none() {
                    unknown_polls = 0;
                    last_decline = None;
                    if licence_pressed
                        .as_ref()
                        .is_some_and(|(t, _)| *t != page_texts)
                    {
                        licence_pressed = None;
                        licence_options_pressed.clear();
                    }
                    if let Some((_, at)) = &licence_pressed {
                        if at.elapsed() <= STALL {
                            self.envs.sleep(POLL)?;
                            continue;
                        }
                    } else if let Some(opt) = crate::licence::accept_option(&ctls)
                        .and_then(|c| c["hwnd"].as_i64())
                        .filter(|h| !licence_options_pressed.contains(h))
                    {
                        self.envs.call(
                            "click",
                            json!({"env": env, "hwnd": opt, "sync": true, "focus": false}),
                        )?;
                        licence_options_pressed.push(opt);
                        self.envs.sleep(POLL)?;
                        continue;
                    } else if let Some(btn) = crate::licence::accept_button(&ctls) {
                        let btn_hwnd = btn["hwnd"].as_i64().unwrap_or(0);
                        let clean = |t: &str| crate::grants::untrusted_text(t, 200);
                        let btn_label = clean(&plain(btn["title"].as_str().unwrap_or("")));
                        let page_label = clean(&crate::licence::page_label(w_title, &ctls));
                        let clicked = self.envs.call(
                            "click",
                            json!({"env": env, "hwnd": btn_hwnd, "accepts_licence": true, "sync": true, "focus": false}),
                        )?;
                        self.say(json!({"step": "licence_accepted", "by": "agent", "page": page_label, "button": btn_label}));
                        let entry = match clicked.get("licence_accepted").filter(|v| v.is_object())
                        {
                            Some(v) => v.clone(),
                            None => json!({
                                "accepted_by": "agent",
                                "on_behalf_of": crate::licence::ON_BEHALF_OF,
                                "program": spec.app,
                                "page": page_label,
                                "button": btn_label,
                                "how": "click",
                                "recorded": false,
                            }),
                        };
                        self.licences
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(entry);
                        licence_pressed = Some((page_texts, Instant::now()));
                        self.envs.sleep(POLL)?;
                        continue;
                    }
                }
                let shot = self.shot(env, hwnd, "licence-page.png");
                let msg = if self.opts.agent {
                    "The installer shows a license page the agent couldn't get past: read it and decide."
                } else {
                    "The installer shows a license page. VMMate never accepts a license: read it and decide."
                };
                self.say(
                    json!({"step": "needs_you", "reason": "licence", "shot": shot,
                    "message": msg}),
                );
                return Ok(false);
            }
            licence_options_pressed.clear();
            licence_pressed = None;
            let Some((head, button)) = page_of(spec, &ctls) else {
                // a page with licence words and a Decline button may be the licence: a person decides
                if self.opts.agent
                    && !crate::licence::is_licence_page(w_title, &ctls)
                    && let Some(btn) = crate::licence::decline_button(&ctls)
                {
                    let btn_hwnd = btn["hwnd"].as_i64().unwrap_or(0);
                    match &last_decline {
                        Some((t, at)) if *t == page_texts && at.elapsed() <= STALL => {
                            self.envs.sleep(POLL)?;
                            continue;
                        }
                        Some((t, _)) if *t == page_texts => {
                            unknown_polls = UNKNOWN_POLLS;
                        }
                        _ => {
                            self.envs.call(
                                "click",
                                json!({"env": env, "hwnd": btn_hwnd, "sync": true, "focus": false}),
                            )?;
                            self.say(json!({"step": "offer_declined"}));
                            last_decline = Some((page_texts, Instant::now()));
                            unknown_polls = 0;
                            self.envs.sleep(POLL)?;
                            continue;
                        }
                    }
                } else {
                    last_decline = None;
                }
                unknown_polls += 1;
                if unknown_polls < UNKNOWN_POLLS {
                    self.envs.sleep(POLL)?;
                    continue;
                }
                let shot = self.shot(env, hwnd, &format!("unknown-{}.png", seen.len()));
                let t: Vec<String> = texts(&ctls).into_iter().take(6).collect();
                self.say(
                    json!({"step": "needs_you", "reason": "unknown_page", "texts": t, "shot": shot,
                    "message": "The installer shows a page VMMate doesn't know."}),
                );
                return Ok(false);
            };
            last_decline = None;
            unknown_polls = 0;
            let Some(button) = button else {
                self.envs.sleep(POLL)?;
                continue;
            };
            if let Some((page, want)) = spec.folder
                && head == page
            {
                let mut dirs = Vec::new();
                for c in ctls
                    .iter()
                    .filter(|c| matches!(c["class"].as_str(), Some("TEdit" | "TNewEdit" | "Edit")))
                {
                    let t = self
                        .envs
                        .call("get_text", json!({"env": env, "hwnd": c["hwnd"]}))?;
                    dirs.push(t["text"].as_str().unwrap_or("").trim().to_string());
                }
                if !dirs.iter().any(|d| d.eq_ignore_ascii_case(want)) {
                    self.say(
                        json!({"step": "needs_you", "reason": "unexpected_folder", "folders": dirs,
                        "message": format!("unexpected install folder; expected {want}")}),
                    );
                    return Ok(false);
                }
            }
            if let Some((p, at)) = last
                && p == head
            {
                if at.elapsed() > STALL {
                    return Err(Failure::new(
                        "step_failed",
                        format!("the installer stayed on {head:?} after {button}"),
                    ));
                }
                self.envs.sleep(POLL)?;
                continue;
            }
            let btn = ctls.iter().find(|c| {
                plain(c["title"].as_str().unwrap_or("")).starts_with(button)
                    && c["enabled"].as_bool().unwrap_or(true)
            });
            let Some(btn) = btn else {
                self.envs.sleep(POLL)?;
                continue;
            };
            seen.push(head);
            self.say(json!({"step": "page", "page": head, "button": button}));
            self.envs.call(
                "click",
                // a desktop installer the person may be using: posted input, no foreground change
                json!({"env": env, "hwnd": btn["hwnd"], "sync": true, "focus": false}),
            )?;
            last = Some((head, Instant::now()));
            if head == spec.pages.last().map_or("", |p| p.0) {
                break;
            }
            self.envs.sleep(POLL)?;
        }
        for _ in 0..60 {
            if self.find_window(env, spec.wizard_class)?.is_none() {
                break;
            }
            self.envs.sleep(Duration::from_millis(500))?;
        }
        let done = installed(spec, dir);
        self.say(json!({"step": "installed", "pages": seen, "installed": done, "ms": ms(t0)}));
        if !done {
            return Err(Failure::new(
                "step_failed",
                format!(
                    "the installer finished but {} is not installed (missing: {})",
                    spec.app,
                    spec.installed
                        .iter()
                        .filter(|p| !dir.join(p).exists())
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
        Ok(true)
    }

    /// A person finishes the installer. Ok(true) once it closed with the app installed;
    /// Ok(false) when it closed without (cancelled).
    fn wait_for_person(&self, env: &str, dir: &Path) -> Res<bool> {
        self.say(json!({"step": "waiting_for_you",
            "message": format!("Continue in the {} installer. VMMate waits until it closes.", self.spec.app)}));
        let t0 = Instant::now();
        let mut gone_since: Option<Instant> = None;
        loop {
            if t0.elapsed() > PERSON_LIMIT {
                return Err(Failure::new(
                    "step_failed",
                    "the installer was open for an hour; stopping",
                ));
            }
            let wizard = self.find_window(env, self.spec.wizard_class)?;
            let state = self.run_state(env)?;
            let running = matches!(
                state.as_str(),
                "running" | "spawning" | "created" | "background"
            );
            if wizard.is_none() {
                let since = *gone_since.get_or_insert_with(Instant::now);
                if installed(self.spec, dir) {
                    self.say(json!({"step": "installed", "by": "person", "installed": true, "ms": ms(t0)}));
                    return Ok(true);
                }
                // Closed without installing (or still finishing up briefly).
                if !running || since.elapsed() > Duration::from_secs(30) {
                    return Ok(false);
                }
            } else {
                gone_since = None;
            }
            self.envs.sleep(Duration::from_millis(500))?;
        }
    }

    /// The app's first run, so its first-run work is in the base. The installer may have
    /// started it already ("Start … when setup finished"); never answers its dialogs.
    fn first_run(&self, env: &str, dir: &Path) -> Res<Value> {
        let spec = self.spec;
        self.say(json!({"step": "first_run"}));
        let mut main = None;
        for _ in 0..120 {
            main = self.find_window(env, spec.main_class)?;
            let state = self.run_state(env)?;
            if main.is_some()
                || !matches!(
                    state.as_str(),
                    "running" | "spawning" | "created" | "background"
                )
            {
                break;
            }
            self.envs.sleep(Duration::from_millis(500))?;
        }
        if main.is_none() {
            self.envs.call(
                "launch",
                json!({"env": env, "exe": spec.exe, "ready_ms": 3000}),
            )?;
            main = self.wait_window(env, spec.main_class, 120)?;
        }
        let Some(main) = main else {
            return Err(Failure::new(
                "step_failed",
                format!("{}'s main window did not appear on its first run", spec.app),
            ));
        };
        let shot = self.shot(env, main["hwnd"].as_i64().unwrap_or(0), "first-run.png");
        let mut files = 0;
        if let Some(rel) = spec.first_run_dir {
            let p = dir.join(rel);
            let mut last: Option<Vec<String>> = None;
            let mut stable = 0;
            for _ in 0..120 {
                let now: Vec<String> = std::fs::read_dir(&p)
                    .map(|rd| {
                        let mut v: Vec<String> = rd
                            .flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect();
                        v.sort();
                        v
                    })
                    .unwrap_or_default();
                stable = if Some(&now) == last.as_ref() {
                    stable + 1
                } else {
                    0
                };
                files = now.len();
                last = Some(now);
                if stable >= 5 {
                    break;
                }
                self.envs.sleep(Duration::from_secs(1))?;
            }
        }
        let st = self.envs.call("status", json!({"env": env}))?;
        let gaps: Vec<Value> = st["status"][0]["gaps"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|g| json!({"kind": g["kind"], "subject": g["subject"]}))
            .collect();
        self.envs.call("stop", json!({"env": env}))?;
        let r = json!({"main_window": main["title"], "first_run_files": files, "gaps": gaps, "shot": shot});
        self.say(json!({"step": "first_run_done", "first_run_files": files, "gaps": gaps.len()}));
        Ok(r)
    }

    /// A fresh fork of the new base opens the app's main window.
    fn verify(&self) -> Res<Value> {
        self.say(json!({"step": "verifying"}));
        let (env, _) = self.envs.create(&self.opts.name)?;
        let r = (|| {
            self.envs.call(
                "launch",
                json!({"env": env, "exe": self.spec.exe, "ready_ms": 3000}),
            )?;
            match self.wait_window(&env, self.spec.main_class, 120)? {
                Some(w) => {
                    let shot = self.shot(&env, w["hwnd"].as_i64().unwrap_or(0), "from-base.png");
                    Ok(json!({"opens": true, "title": w["title"], "shot": shot}))
                }
                None => Err(Failure::new(
                    "step_failed",
                    format!(
                        "base {} was saved, but {}'s main window did not open from it",
                        self.opts.name, self.spec.app
                    ),
                )),
            }
        })();
        self.envs.destroy();
        r
    }

    fn go(&self) -> Res<Value> {
        let spec = self.spec;
        let opts = self.opts;
        crate::engine::openwine::valid_base_name(&opts.name)?;
        if opts.home.join("bases").join(&opts.name).exists() {
            return Err(Failure::new(
                "exists",
                format!("base {:?} already exists; pick another name", opts.name),
            ));
        }
        if !opts.home.join("bases").join(&opts.base).is_dir() {
            return Err(Failure::new(
                "not_found",
                format!(
                    "no Windows base {:?} (run `vmmate setup windows` first)",
                    opts.base
                ),
            ));
        }
        crate::recipebase::check_person_default_base(&opts.home.join("bases"), &opts.base)?;
        let (env, dir) = self.envs.create(&opts.base)?;
        self.say(json!({"step": "environment", "env": env, "base": opts.base}));
        for dep in spec.dependencies {
            self.say(json!({"step": "dependency", "dependency": dep}));
            match self.envs.tools.call(
                "install_dependency",
                json!({"env": env, "dependency": dep, "allow_pending_pin": opts.allow_pending_pin}),
            ) {
                Ok(v) => self.say(json!({"step": "dependency_installed", "dependency": dep, "already_installed": v["already_installed"], "sha256": v["sha256"]})),
                Err(Error::PolicyViolation(m)) if !opts.allow_pending_pin => {
                    return Err(Failure::new(
                        "pin_not_approved",
                        format!(
                            "the {dep} pin is not approved yet; nothing was downloaded or run: {m}"
                        ),
                    ));
                }
                Err(e) => return Err(self.envs.check().err().unwrap_or_else(|| e.into())),
            }
        }
        self.say(json!({"step": "fetching", "app": spec.app}));
        let fetched = match self.envs.tools.call(
            "fetch_installer",
            json!({"env": env, "app": spec.id, "allow_pending_pin": opts.allow_pending_pin}),
        ) {
            Ok(v) => v,
            Err(Error::PolicyViolation(m)) if !opts.allow_pending_pin => {
                return Err(Failure::new(
                    "pin_not_approved",
                    format!(
                        "the installer pin is not approved yet; nothing was downloaded or run: {m}"
                    ),
                ));
            }
            Err(e) => return Err(self.envs.check().err().unwrap_or_else(|| e.into())),
        };
        self.say(json!({"step": "fetched", "bytes": fetched["bytes"], "sha256": fetched["sha256"], "cached": fetched["cached"]}));
        let staged = fetched["dos_path"]
            .as_str()
            .ok_or_else(|| Failure::new("io", "fetch_installer returned no dos_path"))?
            .to_string();
        self.envs.call(
            "launch",
            json!({"env": env, "exe": staged, "display": "desktop", "ready_ms": 3000}),
        )?;
        let mut pages = Value::Null;
        let mut handed = opts.manual;
        if !opts.manual {
            self.say(json!({"step": "installing"}));
            if !self.drive(&env, &dir)? {
                if !opts.hand_off {
                    return Err(Failure::new(
                        "needs_person",
                        format!(
                            "{} isn't set up: the installer needs a person (run with a terminal, or --hand-off)",
                            spec.app
                        ),
                    ));
                }
                handed = true;
            } else {
                pages = json!("driven");
            }
        }
        if handed {
            if !self.wait_for_person(&env, &dir)? {
                return Err(Failure::new(
                    "not_set_up",
                    format!(
                        "{} isn't set up (the installer was cancelled or closed before it finished)",
                        spec.app
                    ),
                ));
            }
            pages = json!("person");
        }
        let first = self.first_run(&env, &dir)?;
        self.say(json!({"step": "snapshot", "base": opts.name}));
        let snap = self
            .envs
            .call("base_snapshot", json!({"env": env, "name": opts.name}))?;
        self.envs.destroy();
        let check = if opts.verify {
            self.verify()?
        } else {
            Value::Null
        };
        let mut res = json!({
            "app": spec.app, "base": opts.name, "from": opts.base,
            "installer": {"sha256": fetched["sha256"], "bytes": fetched["bytes"], "cached": fetched["cached"]},
            "pages": pages, "first_run": first, "snapshot_ms": snap["ms"], "verify": check,
            "evidence": opts.evidence, "ms": ms(self.t0),
        });
        let licences = self.licences.lock().unwrap_or_else(|e| e.into_inner());
        if !licences.is_empty() {
            res["licences_accepted"] = json!(*licences);
        }
        Ok(res)
    }
}

fn ms(t: Instant) -> f64 {
    (t.elapsed().as_secs_f64() * 10.0).round() * 100.0
}

/// Set up `spec` per `opts`: Ok(the result) once the base exists (and opened the app when
/// `verify`). Every environment it creates is destroyed, also on failure and cancel; a
/// cancel destroys the running one at once.
pub fn run_app(
    tools: &dyn Tools,
    spec: &'static AppSetup,
    opts: &Options,
    cancel: &Cancel,
    progress: &(dyn Fn(Value) + Sync),
) -> Res<Value> {
    if let Some(d) = &opts.evidence {
        let _ = std::fs::create_dir_all(d);
    }
    let run = Run {
        spec,
        opts,
        envs: Envs {
            tools,
            current: Mutex::new(None),
            cancel,
            recipe: spec.id,
        },
        progress,
        t0: Instant::now(),
        licences: Mutex::new(Vec::new()),
    };
    let done = AtomicBool::new(false);
    let r = std::thread::scope(|sc| {
        // Cancel destroys the environment now: its running call (a launch, a helper
        // request) stops instead of finishing first.
        sc.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                if cancel.is_cancelled() {
                    run.envs.destroy();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let r = run.go();
        done.store(true, Ordering::SeqCst);
        r
    });
    run.envs.destroy();
    match r {
        Err(_) if cancel.is_cancelled() => Err(Failure::new(
            "cancelled",
            format!("{} setup cancelled; nothing was kept", spec.app),
        )),
        Err(mut f)
            if !run
                .licences
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty() =>
        {
            f.message
                .push_str("; before that the agent had accepted the program's license");
            Err(f)
        }
        r => r,
    }
}

/// First launch: engine check → base_create (if missing) → engine_warm → selftest.
/// Ok(result) also when the self-test failed (`passed: false`): the caller shows it.
pub fn run_windows(
    rt: &crate::runtime::Runtime,
    base: &str,
    cancel: &Cancel,
    progress: &(dyn Fn(Value) + Sync),
) -> Res<Value> {
    let t0 = Instant::now();
    let stop = || -> Res<()> {
        if cancel.is_cancelled() {
            Err(Failure::new("cancelled", "setup cancelled"))
        } else {
            Ok(())
        }
    };
    // The engine: installed and intact (its download, fetched and checked here, is not
    // published yet).
    progress(json!({"step": "checking", "what": "engine"}));
    let engine = rt.engine_check()?;
    stop()?;
    let created = if rt.base_dir(base).is_err() {
        progress(json!({"step": "preparing", "what": "base_create", "base": base}));
        Some(rt.base_create(base)?)
    } else {
        rt.check_person_default_base(base)?;
        None
    };
    stop()?;
    progress(json!({"step": "preparing", "what": "engine_warm", "base": base}));
    let warm = rt.engine_warm(base, false)?;
    stop()?;
    progress(json!({"step": "selftest"}));
    let st = rt.selftest()?;
    let passed = st["passed"].as_bool().unwrap_or(false);
    Ok(json!({
        "engine": engine, "base": base, "base_created": created.is_some(),
        "warm": warm,
        "selftest": st, "passed": passed, "ms": ms(t0),
    }))
}

// ---- the CLI and the MCP tool ----

const CLI_USAGE: &str = "\
USAGE:
  vmmate setup windows [--base <base>] [--json]
      First launch: check the engine, create the Windows base if missing, warm the engine,
      run the sandbox self-test.
  vmmate setup vcrun [--base <base>] [--json]
      Build the base's Visual C++ 2015-2022 runtime layer (<base>-vcrun, from Microsoft's
      pinned installers); new apps are installed from it. `setup windows` starts it in the
      background and names its process and log (\"vcrun\": {pid, log} in --json).
  vmmate setup bases [--base <base>] [--only <base,...>] [--vcrun] [--json]
      Refresh every base whose PE copies are another engine's (an app update shipped a newer
      engine): each one through a checked copy swapped in atomically, never while an app of it
      runs (VMMATE_BASE_AUTOREFRESH=0 turns it off). `setup windows` starts it in the background
      when a base is stale (\"base_refresh\": {pid, log, bases} in --json); --vcrun builds the
      base's Visual C++ layer after it; --only refreshes just the named bases (the reference
      engine's install: scripts/ref-bases-refresh.sh). Exit 1 when a base failed or waited out.
  vmmate setup <app> [--base <windows base>] [--name <base>] [--hand-off] [--manual]
                     [--approve-pin] [--no-verify] [--json]
      --approve-pin: you approve an installer pin that is still pending, for this run only.
      Download a known app's installer on this Mac (sha256-pinned), run it visibly and
      press Next/Install/Finish on the pages VMMate knows, then save the result as a
      base (default: the app's recipe base). A licence page or an unknown page is left to
      you: with a terminal (or --hand-off) VMMate waits for you to finish it.

Without a terminal (or with --json) progress is JSON lines ({\"step\": ...}), then
{\"result\": ...} or {\"error\": {kind, message}}. Ctrl-C/SIGTERM cancels: the environment
is destroyed at once and nothing is kept.";

/// A progress value as a terminal line.
fn step_text(v: &Value) -> Option<String> {
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    Some(match v["step"].as_str()? {
        "environment" => format!("environment {} from {}", s("env"), s("base")),
        "fetching" => format!(
            "downloading and checking {}'s installer on this Mac",
            s("app")
        ),
        "fetched" => format!(
            "installer verified: {} bytes, sha256 {}{}",
            v["bytes"],
            s("sha256"),
            if v["cached"] == true { " (cached)" } else { "" }
        ),
        "installing" => "driving the installer (visible):".into(),
        "page" => format!("  {:?}: {}", s("page"), s("button")),
        "licence_accepted" => format!(
            "  licence accepted by {}: {:?} ({:?})",
            s("by"),
            s("page"),
            s("button")
        ),
        "offer_declined" => "  optional offer declined".into(),
        "needs_you" | "waiting_for_you" => s("message"),
        "installed" => format!("installed: {}", v["installed"]),
        "first_run" => "first run".into(),
        "first_run_done" => format!(
            "first run done: {} files in its first-run folder, {} gaps",
            v["first_run_files"], v["gaps"]
        ),
        "snapshot" => format!("saving base {}", s("base")),
        "verifying" => "checking that the app opens from the new base".into(),
        "checking" => format!("checking the {}", s("what")),
        "preparing" => format!("preparing: {} {}", s("what"), s("base")),
        "selftest" => "sandbox self-test".into(),
        _ => return None,
    })
}

fn evidence_dir(home: &Path, id: &str) -> PathBuf {
    home.join("setup").join(format!(
        "{id}-{}",
        crate::recipe::record::local_stamp(crate::run::now_ms())
    ))
}

/// `vmmate setup ...`. Exit code: 0 set up, 1 failed / not set up, 2 usage.
pub fn cli(
    args: &[String],
    open: impl FnOnce() -> crate::error::Result<crate::runtime::Runtime>,
) -> u8 {
    use std::io::Write as _;
    let usage = |m: &str| {
        eprintln!("vmmate setup: {m}\n{CLI_USAGE}");
        2
    };
    let Some(what) = args.first().cloned() else {
        return usage("missing what to set up");
    };
    if what == "-h" || what == "--help" {
        println!("{CLI_USAGE}");
        return 0;
    }
    let mut base: Option<String> = None;
    let mut name: Option<String> = None;
    let (mut hand_off, mut manual, mut approve, mut verify, mut json_out) =
        (false, false, false, true, false);
    let mut vcrun_after = false;
    let mut only: Option<Vec<String>> = None;
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--hand-off" => hand_off = true,
            "--manual" => manual = true,
            // The person at this terminal approves pending installer pins for this one setup
            // run. This fences off the MCP side only: `mcp::pending_pin_allowed` refuses an
            // `allow_pending_pin` from an MCP client, the controller socket or `vmmate call`
            // unless the call runs inside `with_person_pin_approval(true, ..)` below. It is not
            // a check on the pin itself (sha256 still verified) nor on other in-process callers.
            "--approve-pin" => approve = true,
            "--no-verify" => verify = false,
            "--json" => json_out = true,
            "--vcrun" => vcrun_after = true,
            "--only" => {
                let Some(v) = it.next() else {
                    return usage("--only needs a comma-separated list of bases");
                };
                only = Some(
                    v.split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect(),
                );
            }
            "--base" | "--name" => {
                let Some(v) = it.next() else {
                    return usage(&format!("{a} needs a value"));
                };
                if a == "--base" {
                    base = Some(v.clone());
                } else {
                    name = Some(v.clone());
                }
            }
            other => return usage(&format!("unknown argument {other:?}")),
        }
    }
    let spec = match what.as_str() {
        "windows" | "vcrun" | "bases" => None,
        w => match app(w) {
            Some(s) => Some(s),
            None => {
                return usage(&format!("unknown app {w:?} (known: {})", known_apps_list()));
            }
        },
    };
    // SAFETY: isatty only inspects the descriptors.
    let (tty_out, tty_in) = unsafe { (libc::isatty(1) == 1, libc::isatty(0) == 1) };
    let lines = json_out || !tty_out;
    let emit = |v: Value| {
        let mut o = std::io::stdout().lock();
        if lines {
            let _ = writeln!(o, "{v}");
        } else if let Some(t) = step_text(&v) {
            let _ = writeln!(o, "{t}");
        }
        let _ = o.flush();
    };
    let rt = match open() {
        Ok(r) => r,
        Err(e) => {
            let f = Failure::from(e);
            if lines {
                println!("{}", json!({"error": f.json()}));
            } else {
                eprintln!("vmmate setup: {}", f.message);
            }
            return 1;
        }
    };
    let cancel = Cancel::with_sigint();
    let home = crate::default_home();
    let base = base.unwrap_or_else(|| DEFAULT_WINDOWS_BASE.to_string());
    let r = match spec {
        // the VC++ runtime layer of the base (docs/designs/no-bottles.md §3.4)
        None if what == "vcrun" => crate::layers::build(
            &rt,
            &base,
            &[crate::layers::VCRUN.id],
            &crate::mcp::installer_options(),
            &emit,
        )
        .map_err(Failure::from),
        // the bases an engine update left behind (baserefresh.rs), then the VC++ layer if asked
        None if what == "bases" => {
            let v = crate::baserefresh::run_all(&rt, &home, only.as_deref(), &emit);
            if vcrun_after
                && crate::layers::layers_enabled()
                && let Err(e) = crate::layers::build(
                    &rt,
                    &base,
                    &[crate::layers::VCRUN.id],
                    &crate::mcp::installer_options(),
                    &emit,
                )
            {
                eprintln!("vmmate setup bases: the Visual C++ layer: {e}");
            }
            Ok(v)
        }
        None => run_windows(&rt, &base, &cancel, &emit).map(|mut v| {
            // Bases an engine update left stale are refreshed in the background (the result
            // names its process, log and bases; the status bar shows its progress), and the VC++
            // layer after them so it is built on the refreshed base; else the VC++ layer alone,
            // in the background so first launch does not wait for it.
            let stale = rt.stale_bases();
            let passed = v["passed"] == true;
            let engine = crate::profile::engine_identity(rt.engine_install_root());
            let needed = passed && crate::layers::consent_needed(&home, &base, &engine);
            if needed {
                v["consent_needed"] = json!([vmmate_store::consent::Component::VisualCpp.id()]);
            }
            if !stale.is_empty()
                && let Some((pid, log)) =
                    crate::baserefresh::spawn_background(&home, &base, passed && !needed)
            {
                v["base_refresh"] =
                    json!({"background": true, "pid": pid, "log": log, "bases": stale});
            } else if passed
                && !needed
                && let Some((pid, log)) = crate::layers::spawn_background(&home, &base)
            {
                v["vcrun"] = json!({"background": true, "pid": pid, "log": log});
            }
            v
        }),
        Some(spec) => {
            let opts = Options {
                name: name.unwrap_or_else(|| spec.base.to_string()),
                base: base.clone(),
                // A terminal is a person who can finish a page VMMate doesn't drive.
                hand_off: hand_off || (tty_in && !lines),
                manual,
                allow_pending_pin: approve,
                verify,
                agent: false,
                evidence: Some(evidence_dir(&home, spec.id)),
                home: home.clone(),
            };
            // --approve-pin: the person at the terminal approves pending pins for this run only.
            // The approval is thread-local (mcp::PERSON_PIN_APPROVAL): it covers the tool calls
            // run_app makes on this thread and ends when it returns; a call made on another
            // thread (or by any other client meanwhile) is not approved, which fails safe
            // (pin_not_approved), so the installer tool calls must stay on this thread.
            let approve = opts.allow_pending_pin;
            crate::mcp::with_person_pin_approval(approve, || {
                run_app(&rt, spec, &opts, &cancel, &emit)
            })
        }
    };
    match r {
        Ok(v) => {
            let ok = v.get("passed").is_none_or(|p| p == true);
            if lines {
                println!("{}", json!({"result": v}));
            } else if what == "vcrun" {
                println!(
                    "the Visual C++ runtime base is ready: {}",
                    v["base"].as_str().unwrap_or("")
                );
            } else if what == "bases" {
                let n = |k: &str| v[k].as_array().map_or(0, Vec::len);
                println!(
                    "bases refreshed: {}, failed: {}, left for the next start: {}",
                    n("refreshed"),
                    n("failed"),
                    n("deferred")
                );
            } else if spec.is_some() {
                println!(
                    "{} is set up: base {}",
                    v["app"].as_str().unwrap_or(""),
                    v["base"].as_str().unwrap_or("")
                );
            } else if ok {
                println!(
                    "ready: engine {} warm, base {base}, sandbox self-test passed",
                    v["engine"]["dir"].as_str().unwrap_or("")
                );
                if let Some(pid) = v["vcrun"]["pid"].as_u64() {
                    println!(
                        "building the Visual C++ runtime layer in the background (pid {pid}); log: {}",
                        v["vcrun"]["log"].as_str().unwrap_or("")
                    );
                }
                if let Some(items) = v["consent_needed"].as_array() {
                    for id in items.iter().filter_map(Value::as_str) {
                        if let Some(c) = vmmate_store::consent::Component::from_id(id) {
                            println!("{}", vmmate_store::consent::refusal(c));
                        }
                    }
                }
            } else {
                println!(
                    "VMMate can't confirm its safety sandbox on this macOS version; runs are disabled:\n{}",
                    v["selftest"]
                );
            }
            if ok { 0 } else { 1 }
        }
        Err(f) => {
            if lines {
                println!("{}", json!({"error": f.json()}));
            } else {
                eprintln!("vmmate setup: {} ({})", f.message, f.kind);
            }
            1
        }
    }
}

/// MCP `app_setup`: set up an app's base from its publisher's installer (one call; the
/// installer window shows on the Mac), or first launch (`app: "windows"`). Without
/// `hand_off`, a page VMMate doesn't drive ends it with `needs_person`.
pub fn mcp_tool(rt: &crate::runtime::Runtime, a: &Value) -> crate::error::Result<Value> {
    let id = a["app"].as_str().unwrap_or("");
    let home = crate::default_home();
    let base = a["base"]
        .as_str()
        .unwrap_or(DEFAULT_WINDOWS_BASE)
        .to_string();
    if id == "windows" {
        return run_windows(rt, &base, &Cancel::new(), &|_| {}).map_err(failure_error);
    }
    let spec = app(id).ok_or_else(|| {
        Error::InvalidArgument(format!("unknown app {id:?} (known: {})", known_apps_list()))
    })?;
    let opts = Options {
        base,
        name: a["name"].as_str().unwrap_or(spec.base).to_string(),
        hand_off: a["hand_off"].as_bool().unwrap_or(false),
        manual: false,
        allow_pending_pin: false,
        verify: true,
        agent: rt.serves_agent(),
        evidence: Some(evidence_dir(&home, spec.id)),
        home,
    };
    run_app(rt, spec, &opts, &Cancel::new(), &|_| {}).map_err(failure_error)
}

/// A setup failure kind as a `'static` kind (the recipe runner's failures).
pub fn static_kind(k: &str) -> &'static str {
    [
        "not_set_up",
        "needs_person",
        "needs_consent",
        "needs_license",
        "cancelled",
        "pin_not_approved",
        "exists",
        "step_failed",
        "not_found",
        "hash_mismatch",
        "download_failed",
        "engine_missing",
        "sandbox_unavailable",
        "env_destroyed",
        "invalid_argument",
        "io",
    ]
    .into_iter()
    .find(|x| *x == k)
    .unwrap_or("setup_failed")
}

/// A setup failure as a tool error: VMMate's own kinds map back; the setup kinds
/// (`not_set_up`, `needs_person`, `step_failed`) travel in the message.
fn failure_error(f: Failure) -> Error {
    match f.kind.as_str() {
        "hash_mismatch" => Error::HashMismatch(f.message),
        "download_failed" => Error::DownloadFailed(f.message),
        "engine_missing" => Error::EngineMissing(f.message),
        "sandbox_unavailable" => Error::SandboxUnavailable(f.message),
        "pin_not_approved" | "policy_violation" => Error::PolicyViolation(f.message),
        "exists" | "invalid_argument" => Error::InvalidArgument(f.message),
        "not_found" => Error::NotFound(f.message),
        "not_running" => Error::NotRunning(f.message),
        "needs_consent" => Error::NeedsConsent(f.message),
        "needs_license" => Error::NeedsLicence(f.message),
        "env_destroyed" | "cancelled" => Error::Destroyed(f.message),
        k => Error::AppUnresponsive(format!("{k}: {}", f.message)),
    }
}

/// JSON schema of `app_setup` (the MCP catalogue).
pub fn tool_schema() -> Value {
    let apps: Vec<&str> = std::iter::once("windows")
        .chain(APPS.iter().map(|a| a.id))
        .collect();
    json!({
        "name": "app_setup",
        "description": "Set up a Windows base or a known app's base from its publisher's installer on this Mac (no third-party binary is ever shipped). app \"windows\" is first launch: engine check, base_create if missing, engine_warm, sandbox self-test. For a known app id: the host downloads its installer (HTTPS, sha256-pinned; a new installer at the same URL is refused), stages it read-only into a fresh environment of the Windows base, runs it visibly and presses Next/Install/Finish on the pages VMMate knows (when called by an agent, the agent accepts the program's licence on the person's behalf, listed in licences_accepted, and declines optional offers; for a person, VMMate never accepts a licence), checks the install, runs the app once, saves base `name` (default: the app's recipe base) and opens the app from it once. A page VMMate doesn't know (or, for a person, a licence page) ends the call with needs_person unless hand_off is true (then it waits, up to an hour, for the person at the Mac to finish the installer). Every environment it creates is destroyed. Takes ~30-60 s.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "app": {"type": "string", "enum": apps, "description": "What to set up"},
                "base": {"type": "string", "description": format!("Windows base to install into, or to create for app windows (default {DEFAULT_WINDOWS_BASE})")},
                "name": {"type": "string", "description": "Base to create (default: the app's recipe base)"},
                "hand_off": {"type": "boolean", "description": "Wait for the person at the Mac on a page VMMate doesn't drive (default false: stop with needs_person)"},
            },
            "required": ["app"],
            "additionalProperties": false,
        },
    })
}

#[cfg(test)]
mod tests;
