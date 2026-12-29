//! The recipe runner: replay a recipe deterministically, with no LLM in the loop.
//!
//! One run, in order:
//! 1. **Ingress and pre-checks** (nothing runs yet): read the user's file once and hash it
//!    (or, for a session's next step, its verified copy, which must still have the sha256
//!    VMMate wrote), check the fingerprint (unknown file kind / not a valid settings file), the
//!    field and the value's range, that the value differs from the current one, and the
//!    app's exe sha256 in the base.
//! 2. **Forks of the base, in parallel:** the control session (open, read the settings,
//!    close with no edit; skipped when a verified run on the same bytes, app, engine and
//!    recipe kept its result: `control_cache.rs`), the edited session (open, set the
//!    field, close and confirm), and the reopen fork, whose app starts at once and waits
//!    at its main window for the verified copy (`reopen_start`). The forks are torn down
//!    together at the run's end.
//! 3. **File checks** (`verify::verify`): fingerprint, Rule 1, Rule 2 on the one buffer
//!    each close wrote. A failure keeps `FAILED-do-not-use.<ext>` in the run directory.
//! 4. **Reopen:** the verified bytes go into the waiting fork, which opens them and reads
//!    the settings; the GUI check compares them with the control session's read (one rule
//!    with the file check: only the target and declared dependents with their
//!    expected values may change).
//! 5. **Egress:** the verified buffer next to the original (create_new), or replacing the
//!    session file (only if it still has the sha256 VMMate wrote), after the C3 re-check.
//!
//! A step that cannot find its window or control, an app that hangs, or an error dialog
//! stops the run with a gap report; the runner never guesses. Cancel kills and destroys
//! every fork at once and writes nothing next to the original. Every run writes run.json.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use super::control_cache;
use super::record::{self, Facts};
use super::{Cancel, Phase, Recipe, Step};
use crate::error::{Error, Result};
use crate::verify::{self, Ingress, VerifyError};

/// What the runner drives: VMMate's tools (MCP `dispatch` for the real runtime) and two
/// host facts.
pub trait Host: Sync {
    /// Run one tool with JSON arguments, as an agent would.
    fn call(&self, tool: &str, args: Value) -> Result<Value>;
    /// Host path of a `C:\` path inside a base (the app identity check).
    fn base_file(&self, base: &str, dos: &str) -> Result<PathBuf>;
    /// Engine name, directory name and identity hash (run.json).
    fn engine(&self) -> Value;
    /// Work every session's first launch would otherwise wait for, done once next to the
    /// forks (the real runtime: the sandbox self-test). Failures are left to the launch.
    fn prepare(&self) {}
    /// Build the recipe's missing base from its installer pin (`vmmate setup <app>`;
    /// design item 2: "the first time the user runs a recipe for that app").
    fn set_up_base(
        &self,
        installer: &str,
        base: &str,
        _cancel: &Cancel,
        _progress: &(dyn Fn(Value) + Sync),
    ) -> std::result::Result<Value, Failure> {
        Err(Failure::new(
            "not_found",
            format!("base {base} is missing and this host cannot set up {installer}"),
        ))
    }

    /// Refuse an agent-made base when a recipe picks its default base for the person.
    fn check_person_default_base(&self, _base: &str) -> Result<()> {
        Ok(())
    }
}

pub struct Request<'a> {
    pub recipe: &'a Recipe,
    pub file: PathBuf,
    pub field: String,
    pub value: i64,
    pub base: Option<String>,
    pub session: Option<String>,
    /// For an agent: the (device, inode) of the file the grant check opened; the file read
    /// must be that one (a path swapped since is refused).
    pub pinned: Option<(u64, u64)>,
    /// Progress callback (opening, applying, checking N settings, writing), called from any thread.
    pub progress: Option<&'a Progress<'a>>,
}

/// A progress callback: step name and, for "checking", the number of settings read.
pub type Progress<'a> = dyn Fn(&str, Option<usize>) + Sync + 'a;

pub struct Outcome {
    pub verified: bool,
    /// The result shown to the user (CLI, MCP, JSON lines), redacted.
    pub result: Value,
    pub run_dir: PathBuf,
}

/// Why a run did not produce a verified copy. `kind` is stable (run.json, result).
#[derive(Debug, Clone)]
pub struct Failure {
    pub kind: &'static str,
    pub message: String,
    pub gap: Option<Box<Gap>>,
}

impl Failure {
    pub fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Failure {
            kind,
            message: message.into(),
            gap: None,
        }
    }

    fn cancelled() -> Self {
        Failure::new("cancelled", "cancelled")
    }
}

impl From<VerifyError> for Failure {
    fn from(e: VerifyError) -> Self {
        Failure::new(e.kind(), e.to_string())
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::new(e.kind(), e.to_string())
    }
}

/// Where a step drifted from the recipe: enough for an agent (or a person, from a
/// pasted run.json) to see what the app showed instead.
#[derive(Debug, Clone, Serialize)]
pub struct Gap {
    pub phase: &'static str,
    /// 1-based step number within the session, and the session's step count.
    pub step: usize,
    pub of: usize,
    pub action: String,
    pub tool: &'static str,
    /// The tool's error kind, or `timeout`, `error_dialog`, `unexpected_value`, `ambiguous`.
    pub kind: String,
    pub message: String,
    /// The app's visible top-level windows when it stopped ("title (class)").
    pub windows: Vec<String>,
    pub after_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StepTiming {
    pub phase: &'static str,
    pub step: usize,
    pub action: String,
    pub ms: f64,
    /// When the step started, ms after the run's start (the run's timeline: which session
    /// waits on which, S2 critical path).
    pub at_ms: f64,
    /// The launch step's own phases (the `launch` tool's `timings_ms` and `window_ms`), for
    /// S2 timing work; none for other steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// One setting of the GUI read set: a stable key (its label) and the value shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Setting {
    pub key: String,
    pub value: String,
}

/// A labelled GUI change ("Use schedule: on → off").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GuiChange {
    pub label: String,
    pub old: String,
    pub new: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuiReport {
    pub checked: usize,
    pub target: GuiChange,
    pub dependents: Vec<GuiChange>,
}

/// Between two looks for a window or control (each one helper request, a few ms; 50 ms
/// before v1-perf2, which cost ~25 ms per wait on S2's critical path).
const POLL: Duration = Duration::from_millis(20);
const DEFAULT_WAIT_MS: u64 = 10_000;
const DEFAULT_READY_MS: u64 = 15_000;
const CLOSE_WRITE_MS: u64 = 15_000;
/// Between the two reads of the closed app's copy that must agree (was 150 ms before
/// v1-perf2). The close steps end once the app's main window is gone, after its save
/// handler wrote the file; the second read only guards against a write still in flight, and
/// a partial copy fails the file checks (Rule 1/2) rather than passing them.
const SETTLE: Duration = Duration::from_millis(50);

// ---- the GUI read set ----

fn rect(c: &Value) -> Option<[i64; 4]> {
    let v: Vec<i64> = c["rect"]
        .as_array()?
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    (v.len() == 4).then(|| [v[0], v[1], v[2], v[3]])
}

fn clean(s: &str) -> String {
    s.replace('&', "").trim().to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingKind {
    /// Value from get_text.
    Text,
    /// Value from `checked`.
    Check,
}

fn setting_kind(control: &Value) -> Option<SettingKind> {
    let c = control["class"].as_str().unwrap_or("").to_ascii_lowercase();
    if c.contains("checkbox")
        || c.contains("groupbutton")
        || c.contains("radiobutton")
        || (c == "button" && control.get("checked").is_some_and(|v| !v.is_null()))
    {
        Some(SettingKind::Check)
    } else if c.contains("edit") || c.contains("combobox") {
        Some(SettingKind::Text)
    } else {
        None
    }
}

fn is_label(class: &str) -> bool {
    let c = class.to_ascii_lowercase();
    c.contains("label") || c.contains("static") || c.ends_with("text")
}

/// The settings on a page, in window order, with keys that are stable across sessions:
/// a check box or radio button by its own text, an edit field by the label on its row to
/// the left (the way `find` pairs them), else by class and order; repeats get " #2", " #3".
/// Pure over `controls` output.
pub(super) fn settings_layout(controls: &[Value]) -> Vec<(String, SettingKind, Value)> {
    let visible: Vec<&Value> = controls
        .iter()
        .filter(|c| c["visible"].as_bool().unwrap_or(true))
        .collect();
    let mut out = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut unlabelled: HashMap<String, usize> = HashMap::new();
    for c in &visible {
        let class = c["class"].as_str().unwrap_or("");
        let Some(kind) = setting_kind(c) else {
            continue;
        };
        let base = match kind {
            SettingKind::Check => clean(c["title"].as_str().unwrap_or("")),
            SettingKind::Text => rect(c)
                .and_then(|f| {
                    visible
                        .iter()
                        .filter(|l| is_label(l["class"].as_str().unwrap_or("")))
                        .filter(|l| !clean(l["title"].as_str().unwrap_or("")).is_empty())
                        .filter_map(|l| {
                            let r = rect(l)?;
                            let overlap =
                                f[3].min(r[3]) - f[1].max(r[1]) >= (r[3] - r[1]).max(2) / 2;
                            (overlap && r[2] <= f[0] + 6).then_some((f[0] - r[2], *l))
                        })
                        .min_by_key(|(d, _)| *d)
                        .map(|(_, l)| clean(l["title"].as_str().unwrap_or("")))
                })
                .unwrap_or_default(),
        };
        let base = if base.is_empty() {
            let n = unlabelled.entry(class.to_string()).or_insert(0);
            *n += 1;
            format!("{class} {n}")
        } else {
            base
        };
        let n = seen.entry(base.clone()).or_insert(0);
        *n += 1;
        let key = if *n == 1 {
            base
        } else {
            format!("{base} #{n}")
        };
        out.push((key, kind, (*c).clone()));
    }
    out
}

fn checked_text(v: &Value) -> String {
    match v {
        Value::Bool(true) => "on".into(),
        Value::Bool(false) => "off".into(),
        Value::String(s) => s.clone(),
        _ => "unknown".into(),
    }
}

/// The value a field shows for a raw value (u16: the decimal number).
pub fn gui_text(value: u64) -> String {
    value.to_string()
}

/// The GUI rule: the same settings before and after; the target
/// shows the file's old value before (byte map ↔ GUI agreement) and the requested value
/// after; any other change must be a declared dependent showing its expected value.
pub fn gui_check(
    recipe: &Recipe,
    field: &str,
    old: u64,
    value: i64,
    before: &[Setting],
    after: &[Setting],
) -> std::result::Result<GuiReport, Failure> {
    let fail = |m: String| Failure::new("gui_check_failed", m);
    let f = &recipe.fields[field];
    let keys = |s: &[Setting]| s.iter().map(|x| x.key.clone()).collect::<Vec<_>>();
    if keys(before) != keys(after) {
        return Err(fail(format!(
            "the settings page changed shape after reopening ({} settings before, {} after)",
            before.len(),
            after.len()
        )));
    }
    let target = before
        .iter()
        .zip(after)
        .find(|(b, _)| b.key == f.label)
        .ok_or_else(|| fail(format!("{:?} is not among the settings read", f.label)))?;
    if target.0.value != gui_text(old) {
        return Err(fail(format!(
            "{} shows {} but the file holds {old}: the recipe's byte map disagrees with {}",
            f.label, target.0.value, recipe.app.name
        )));
    }
    if target.1.value != gui_text(value as u64) {
        return Err(fail(format!(
            "{} shows {} after reopening, expected {value}",
            f.label, target.1.value
        )));
    }
    let mut deps = Vec::new();
    for (b, a) in before.iter().zip(after) {
        if b.key == f.label || b.value == a.value {
            continue;
        }
        let declared: Vec<_> = f
            .dependents
            .iter()
            .filter(|d| d.gui_label.as_deref() == Some(b.key.as_str()))
            .collect();
        if declared.is_empty() {
            return Err(fail(format!(
                "{} changed {:?} from {} to {}, which this recipe does not expect",
                recipe.app.name, b.key, b.value, a.value
            )));
        }
        // Every relation with a GUI side so far is "zero when the target is zero": a check
        // box unticks, a number shows 0; otherwise the setting must not change.
        let expected = declared.iter().find_map(|d| match d.relation {
            verify::Relation::ZeroWhenTargetZero if value == 0 => {
                Some(if b.value == "on" || b.value == "off" {
                    "off".to_string()
                } else {
                    "0".to_string()
                })
            }
            _ => None,
        });
        match expected {
            Some(e) if e == a.value => deps.push(GuiChange {
                label: b.key.clone(),
                old: b.value.clone(),
                new: a.value.clone(),
            }),
            Some(e) => {
                return Err(fail(format!("{:?} shows {}, expected {e}", b.key, a.value)));
            }
            None => {
                return Err(fail(format!(
                    "{} changed {:?} from {} to {}; it may change only when {} is 0",
                    recipe.app.name, b.key, b.value, a.value, f.label
                )));
            }
        }
    }
    Ok(GuiReport {
        checked: before.len(),
        target: GuiChange {
            label: f.label.clone(),
            old: target.0.value.clone(),
            new: target.1.value.clone(),
        },
        dependents: deps,
    })
}

// ---- sessions ----

struct Ctx<'a> {
    host: &'a dyn Host,
    recipe: &'a Recipe,
    progress: Option<&'a Progress<'a>>,
    base: String,
    vars: HashMap<&'static str, String>,
    cancel: &'a Cancel,
    /// Set when the run stops early (a failed session, a failed check): other sessions stop.
    abort: AtomicBool,
    /// Forks alive now (destroyed on cancel/abort).
    live: Mutex<Vec<String>>,
    /// Per fork: tool calls in flight, and whether it is doomed (no new calls). A fork
    /// is destroyed even under a call: `env_destroy` dooms the environment first, the
    /// call stops at its next check and the directory goes once it has left (design 7A;
    /// before, a launch under a destroy re-created files and waited ~76 s).
    calls: Mutex<HashMap<String, (usize, bool)>>,
    /// Control and edited sessions that have not yet started their close steps.
    reading: AtomicUsize,
    /// When the reopen's app starts; with `AtStart` every fork is torn down at the run's end.
    start: ReopenStart,
    t0: Instant,
}

impl Ctx<'_> {
    fn stopped(&self) -> Option<Failure> {
        if self.cancel.is_cancelled() {
            Some(Failure::cancelled())
        } else if self.abort.load(Ordering::SeqCst) {
            Some(Failure::new("aborted", "another session failed"))
        } else {
            None
        }
    }

    /// A fork of the base; its id, and `env_create`'s own phases for the timeline.
    fn fork(&self) -> std::result::Result<(String, Value), Failure> {
        if let Some(f) = self.stopped() {
            return Err(f);
        }
        // ephemeral: the runtime records this controller as the fork's owner before it is made,
        // so a fork a crash leaves behind is destroyed by the next controller (fix-ctl, C1)
        let v = self
            .host
            .call("env_create", json!({"base": self.base, "ephemeral": true}))?;
        let id = v["env"]
            .as_str()
            .ok_or_else(|| Failure::new("io", "env_create returned no env id"))?
            .to_string();
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(id.clone());
        if let Some(f) = self.stopped() {
            self.destroy(&id);
            return Err(f);
        }
        Ok((id, v["timings_ms"].clone()))
    }

    /// Start a tool call on fork `id`; false if the fork is doomed.
    fn begin(&self, id: &str) -> bool {
        let mut c = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        let e = c.entry(id.to_string()).or_insert((0, false));
        if e.1 {
            return false;
        }
        e.0 += 1;
        true
    }

    fn end(&self, id: &str) {
        let mut c = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = c.get_mut(id) {
            e.0 = e.0.saturating_sub(1);
        }
    }

    /// Destroy a fork now, once: it takes no new call, a call running on it stops at
    /// once (`env_destroy` aborts it), and its directory is removed.
    fn destroy(&self, id: &str) {
        {
            let mut c = self.calls.lock().unwrap_or_else(|e| e.into_inner());
            c.entry(id.to_string()).or_insert((0, false)).1 = true;
        }
        let mine = {
            let mut l = self.live.lock().unwrap_or_else(|e| e.into_inner());
            let had = l.iter().any(|e| e == id);
            l.retain(|e| e != id);
            had
        };
        if mine {
            // Busy: a call on it outlived the destroy's drain; the fork stays doomed and the
            // destroy is asked again (fix-ctl, C2). A fork still left is ephemeral: the next
            // controller removes it.
            for _ in 0..3 {
                match self.host.call("env_destroy", json!({"env": id})) {
                    Err(Error::Busy(_)) => continue,
                    _ => break,
                }
            }
        }
    }

    /// Kill and destroy every fork now (cancel, a failure elsewhere, the run's end), in parallel.
    fn kill_all(&self) {
        let ids: Vec<String> = self.live.lock().unwrap_or_else(|e| e.into_inner()).clone();
        std::thread::scope(|sc| {
            for id in &ids {
                sc.spawn(move || self.destroy(id));
            }
        });
    }

    fn report(&self, step: &str, n: Option<usize>) {
        if let Some(p) = self.progress {
            p(step, n);
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    /// `t` as ms after the run's start (`StepTiming::at_ms`).
    fn at(&self, t: Instant) -> f64 {
        (t.saturating_duration_since(self.t0).as_secs_f64() * 10_000.0).round() / 10.0
    }

    /// A timeline entry for work around a session's steps (fork, install, gate, wait).
    fn timing(&self, phase: Phase, action: &str, t: Instant, detail: Option<Value>) -> StepTiming {
        StepTiming {
            phase: phase.name(),
            step: 0,
            action: action.into(),
            ms: ms(t),
            at_ms: self.at(t),
            detail,
        }
    }
}

/// Tears every fork down when dropped: the run's end, an early return, and a panic in any
/// session thread or in the run itself (`thread::scope` re-raises it), so a caught panic
/// (MCP catches handler panics) never leaves app processes and wineservers behind.
struct Teardown<'c, 'a>(&'c Ctx<'a>);

impl Drop for Teardown<'_, '_> {
    fn drop(&mut self) {
        self.0.kill_all();
    }
}

/// A running session: its fork, the bindings made so far and the step timings.
struct Session<'c, 'a> {
    ctx: &'c Ctx<'a>,
    phase: Phase,
    env: String,
    binds: HashMap<String, Value>,
    timings: Vec<StepTiming>,
    total: usize,
    /// The last launch's phases, moved into its step timing.
    launch_detail: Option<Value>,
}

impl Session<'_, '_> {
    fn call(&self, tool: &str, mut args: Value) -> Result<Value> {
        if !self.ctx.begin(&self.env) {
            return Err(Error::NotFound(format!(
                "environment {} is being destroyed",
                self.env
            )));
        }
        args["env"] = json!(self.env);
        let r = self.ctx.host.call(tool, args);
        self.ctx.end(&self.env);
        r
    }

    fn hwnd(&self, name: &str) -> i64 {
        self.binds[name]["hwnd"].as_i64().unwrap_or(0)
    }

    fn visible_windows(&self) -> Vec<String> {
        self.call("windows", json!({}))
            .ok()
            .and_then(|v| v["windows"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .map(|w| {
                format!(
                    "{} ({}{})",
                    w["title"].as_str().unwrap_or(""),
                    w["class"].as_str().unwrap_or(""),
                    if w["hung"] == true { ", hung" } else { "" }
                )
            })
            .collect()
    }

    fn gap(&self, idx: usize, step: &Step, kind: &str, message: String) -> Failure {
        if let Some(f) = self.ctx.stopped() {
            return f;
        }
        Failure {
            kind: "step_failed",
            message: format!(
                "{} session, step {} ({}): {message}",
                self.phase.name(),
                idx + 1,
                step.describe()
            ),
            gap: Some(Box::new(Gap {
                phase: self.phase.name(),
                step: idx + 1,
                of: self.total,
                action: step.describe(),
                tool: step.tool(),
                kind: kind.to_string(),
                message,
                windows: self.visible_windows(),
                after_ms: self.ctx.elapsed_ms(),
            })),
        }
    }

    fn tool_gap(&self, idx: usize, step: &Step, e: Error) -> Failure {
        self.gap(idx, step, e.kind(), e.to_string())
    }

    /// A failure window on screen right now, if any.
    fn error_window(&self, wins: &[Value]) -> Option<String> {
        self.ctx
            .recipe
            .windows
            .iter()
            .filter(|(_, s)| s.fail)
            .find_map(|(name, s)| {
                wins.iter().find(|w| s.matches(w)).map(|w| {
                    format!(
                        "{} appeared ({:?}, [windows.{name}])",
                        w["class"].as_str().unwrap_or(""),
                        w["title"].as_str().unwrap_or("")
                    )
                })
            })
    }

    /// Poll `f` until it gives a value, the deadline passes, an error window shows or the
    /// run stops.
    fn poll<T>(
        &self,
        idx: usize,
        step: &Step,
        timeout_ms: u64,
        mut f: impl FnMut() -> Result<Option<T>>,
    ) -> std::result::Result<T, Failure> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut checks = 0u32;
        loop {
            if let Some(stop) = self.ctx.stopped() {
                return Err(stop);
            }
            match f() {
                Ok(Some(v)) => return Ok(v),
                Ok(None) => {}
                Err(e) => return Err(self.tool_gap(idx, step, e)),
            }
            checks += 1;
            // Error dialogs are checked every few polls (one `windows` call).
            if checks % 4 == 1
                && let Ok(w) = self.call("windows", json!({}))
                && let Some(m) = self.error_window(w["windows"].as_array().map_or(&[][..], |v| v))
            {
                return Err(self.gap(idx, step, "error_dialog", m));
            }
            if Instant::now() >= deadline {
                return Err(self.gap(
                    idx,
                    step,
                    "timeout",
                    format!("nothing after {timeout_ms} ms"),
                ));
            }
            std::thread::sleep(POLL);
        }
    }

    fn sync_args(sync: Option<bool>) -> Value {
        if sync.unwrap_or(true) {
            json!({"sync": true})
        } else {
            json!({})
        }
    }

    fn expand(&self, t: &str) -> String {
        // Templates were checked when the recipe loaded.
        let mut vars = self.ctx.vars.clone();
        if self.phase == Phase::Reopen {
            // The reopened file holds the requested value.
            vars.insert("current", self.ctx.vars["value"].clone());
        }
        super::expand(t, &vars).unwrap_or_else(|_| t.to_string())
    }

    /// Run one step. `ReadSettings` returns the read set.
    fn exec(
        &mut self,
        idx: usize,
        step: &Step,
    ) -> std::result::Result<Option<Vec<Setting>>, Failure> {
        let input = |s: &Self, tool: &str, hwnd: i64, extra: Value, sync: Option<bool>| {
            let mut a = Self::sync_args(sync);
            a["hwnd"] = json!(hwnd);
            // recipes drive dialogs by window: posted input, no foreground change
            if matches!(tool, "click" | "key" | "type") {
                a["focus"] = json!(false);
            }
            if let Value::Object(m) = extra {
                for (k, v) in m {
                    a[k] = v;
                }
            }
            s.call(tool, a)
                .map(|_| ())
                .map_err(|e| s.tool_gap(idx, step, e))
        };
        match step {
            Step::Launch { ready_ms, d3d_ec } => {
                let mut a = json!({"exe": self.ctx.recipe.app.exe, "ready_ms": ready_ms.unwrap_or(DEFAULT_READY_MS)});
                if let Some(ec) = d3d_ec {
                    a["d3d_ec"] = json!(ec);
                }
                let r = self
                    .call("launch", a)
                    .map_err(|e| self.tool_gap(idx, step, e))?;
                self.launch_detail = Some(
                    json!({"timings_ms": r.get("timings_ms"), "window_ms": r.get("window_ms")}),
                );
            }
            Step::WaitWindow {
                window,
                gone,
                timeout_ms,
            } => {
                let spec = &self.ctx.recipe.windows[window.as_str()];
                let w = self.poll(idx, step, timeout_ms.unwrap_or(DEFAULT_WAIT_MS), || {
                    let wins = match self.call("windows", json!({})) {
                        Ok(w) => w,
                        Err(Error::NotRunning(_)) if *gone => json!({"windows": []}),
                        Err(e) => return Err(e),
                    };
                    let list = wins["windows"].as_array().cloned().unwrap_or_default();
                    let hit = list.iter().find(|w| spec.matches(w)).cloned();
                    Ok(match (hit, *gone) {
                        (Some(w), false) => Some(Some(w)),
                        (None, true) => Some(None),
                        _ => None,
                    })
                })?;
                if let Some(w) = w {
                    self.binds.insert(window.clone(), w);
                }
            }
            Step::Find {
                window,
                label,
                bind,
                timeout_ms,
            } => {
                let hwnd = self.hwnd(window);
                let label = self.expand(label);
                let field = self.poll(idx, step, timeout_ms.unwrap_or(DEFAULT_WAIT_MS), || {
                    let r = self.call("find", json!({"hwnd": hwnd, "label": label}))?;
                    Ok(r["matches"]
                        .as_array()
                        .and_then(|m| m.first())
                        .map(|m| m["field"].clone()))
                })?;
                self.binds.insert(bind.clone(), field);
            }
            Step::Controls {
                window,
                class,
                ctrl_id,
                title,
                bind,
                timeout_ms,
            } => {
                let hwnd = self.hwnd(window);
                let mut ambiguous = 0;
                let hit = self.poll(idx, step, timeout_ms.unwrap_or(DEFAULT_WAIT_MS), || {
                    let r = self.call("controls", json!({"hwnd": hwnd}))?;
                    let hits: Vec<Value> = r["controls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|c| {
                            class.as_deref().is_none_or(|k| c["class"] == k)
                                && ctrl_id.is_none_or(|i| c["ctrl_id"] == i)
                                && title.as_deref().is_none_or(|t| {
                                    clean(c["title"].as_str().unwrap_or("")) == clean(t)
                                })
                        })
                        .cloned()
                        .collect();
                    ambiguous = hits.len();
                    Ok((hits.len() == 1).then(|| hits[0].clone()).or_else(|| {
                        // More than one is drift too: never pick one.
                        (hits.len() > 1).then_some(Value::Null)
                    }))
                })?;
                if hit.is_null() {
                    return Err(self.gap(
                        idx,
                        step,
                        "ambiguous",
                        format!("{ambiguous} controls match; the recipe expects exactly one"),
                    ));
                }
                self.binds.insert(bind.clone(), hit);
            }
            Step::Menu { window, path, sync } => {
                let path = self.expand(path);
                input(
                    self,
                    "menu",
                    self.hwnd(window),
                    json!({"path": path}),
                    *sync,
                )?;
            }
            Step::SetText {
                control,
                text,
                sync,
            } => {
                let text = self.expand(text);
                input(
                    self,
                    "set_text",
                    self.hwnd(control),
                    json!({"text": text}),
                    *sync,
                )?;
            }
            Step::Click { control, sync } => {
                input(self, "click", self.hwnd(control), json!({}), *sync)?;
            }
            Step::Key { control, key, sync } => {
                input(self, "key", self.hwnd(control), json!({"key": key}), *sync)?;
            }
            Step::Close { window, sync } => {
                input(self, "close", self.hwnd(window), json!({}), *sync)?;
            }
            Step::GetText { control, expect } => {
                let want = self.expand(expect);
                let got = self
                    .call("get_text", json!({"hwnd": self.hwnd(control)}))
                    .map_err(|e| self.tool_gap(idx, step, e))?;
                let got = got["text"].as_str().unwrap_or("").trim().to_string();
                if got != want {
                    return Err(self.gap(
                        idx,
                        step,
                        "unexpected_value",
                        format!("the field shows {got:?}, expected {want:?}"),
                    ));
                }
            }
            Step::ReadSettings { window } => {
                let r = self
                    .call("controls", json!({"hwnd": self.hwnd(window)}))
                    .map_err(|e| self.tool_gap(idx, step, e))?;
                let list = r["controls"].as_array().cloned().unwrap_or_default();
                let mut out = Vec::new();
                for (key, kind, c) in settings_layout(&list) {
                    let value = match kind {
                        SettingKind::Check => checked_text(&c["checked"]),
                        SettingKind::Text => self
                            .call("get_text", json!({"hwnd": c["hwnd"]}))
                            .map_err(|e| self.tool_gap(idx, step, e))?["text"]
                            .as_str()
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                    };
                    out.push(Setting { key, value });
                }
                if out.is_empty() {
                    return Err(self.gap(idx, step, "not_found", "no settings on the page".into()));
                }
                return Ok(Some(out));
            }
        }
        Ok(None)
    }

    /// Run steps in order, timing each; returns the read set if one was read.
    fn run(
        &mut self,
        steps: &[&Step],
        first: usize,
    ) -> std::result::Result<Option<Vec<Setting>>, Failure> {
        let mut read = None;
        for (i, s) in steps.iter().enumerate() {
            let idx = first + i;
            let edit_from = self.ctx.recipe.steps.start.len() + self.ctx.recipe.steps.open.len();
            if self.phase == Phase::Edited && idx == edit_from {
                self.ctx.report("applying", None);
            }
            // The session has read (control) or set (edited) what it needed: its close
            // steps start now (`ReopenStart::AtClose`).
            let steps = &self.ctx.recipe.steps;
            let close_from = match self.phase {
                Phase::Control => Some(edit_from + steps.read.len()),
                Phase::Edited => Some(edit_from + steps.edit.len()),
                Phase::Reopen => None,
            };
            if close_from == Some(idx) {
                self.ctx.reading.fetch_sub(1, Ordering::SeqCst);
            }
            if let Some(stop) = self.ctx.stopped() {
                return Err(stop);
            }
            let t = Instant::now();
            let r = self.exec(idx, s)?;
            self.timings.push(StepTiming {
                phase: self.phase.name(),
                step: idx + 1,
                action: s.describe(),
                ms: ms(t),
                at_ms: self.ctx.at(t),
                detail: self.launch_detail.take(),
            });
            if r.is_some() {
                read = r;
            }
        }
        Ok(read)
    }

    /// save = close_write: once the steps have closed the app, wait until the copy is
    /// stable (two reads `SETTLE` apart agree) and return it, read once (O_NOFOLLOW, capped).
    fn close_write_output(&mut self) -> std::result::Result<Vec<u8>, Failure> {
        let t = Instant::now();
        let path = &self.ctx.recipe.file.guest_path;
        let deadline = t + Duration::from_millis(CLOSE_WRITE_MS);
        let mut last: Option<(String, Value)> = None;
        loop {
            if let Some(stop) = self.ctx.stopped() {
                return Err(stop);
            }
            let r = self
                .call("collect_artifacts", json!({"paths": [path]}))
                .map_err(Failure::from)?;
            let a = r["artifacts"][0].clone();
            let now = (
                a["sha256"].as_str().unwrap_or("").to_string(),
                a["modified_ms"].clone(),
            );
            if !now.0.is_empty() && last.as_ref() == Some(&now) {
                let bytes = verify::read_output(Path::new(a["saved"].as_str().unwrap_or("")))?;
                if crate::util::sha256_hex(&bytes) != now.0 {
                    return Err(Failure::new(
                        "io",
                        "the saved copy changed while it was read",
                    ));
                }
                self.timings.push(StepTiming {
                    phase: self.phase.name(),
                    step: self.total + 1,
                    action: "close-write settled".into(),
                    ms: ms(t),
                    at_ms: self.ctx.at(t),
                    detail: None,
                });
                return Ok(bytes);
            }
            if Instant::now() >= deadline {
                return Err(Failure {
                    kind: "step_failed",
                    message: format!(
                        "{} session: the file {} writes on close did not settle in {CLOSE_WRITE_MS} ms",
                        self.phase.name(),
                        self.ctx.recipe.app.name
                    ),
                    gap: Some(Box::new(Gap {
                        phase: self.phase.name(),
                        step: self.total + 1,
                        of: self.total,
                        action: "close-write".into(),
                        tool: "collect_artifacts",
                        kind: "timeout".into(),
                        message: format!("{path} kept changing or never appeared"),
                        windows: self.visible_windows(),
                        after_ms: self.ctx.elapsed_ms(),
                    })),
                });
            }
            last = Some(now);
            std::thread::sleep(SETTLE);
        }
    }
}

fn ms(t: Instant) -> f64 {
    (t.elapsed().as_secs_f64() * 10_000.0).round() / 10.0
}

/// What a session hands back.
struct SessionOut {
    timings: Vec<StepTiming>,
    read: Option<Vec<Setting>>,
    output: Option<Vec<u8>>,
    fork_ms: f64,
    ms: f64,
}

/// The control or edited session, start to close-write, in its own fork. Its result goes to
/// `tx` once the close's copy is read. With the reopen started at t=0 (the default) the fork
/// stays until the run's end (`Teardown` takes every fork down at once, s2 lane): its app has
/// exited, and a teardown now (process sweeps, kills) would compete with the reopen's open and
/// read, which is the critical path. With a later reopen (`close`, `after`: the lower-memory
/// gates) it is destroyed here, after its result (`close`) or before it (`after`).
fn session(ctx: &Ctx, phase: Phase, input: &Path, tx: &mpsc::Sender<SessionResult>) {
    let t = Instant::now();
    let (env, fork_detail) = match ctx.fork() {
        Ok(f) => f,
        Err(f) => {
            let _ = tx.send((phase, Err((f, vec![]))));
            return;
        }
    };
    let fork_ms = ms(t);
    let seq = ctx.recipe.sequence(phase);
    let mut s = Session {
        ctx,
        phase,
        env: env.clone(),
        binds: HashMap::new(),
        timings: vec![ctx.timing(phase, "env_create", t, Some(fork_detail))],
        total: seq.len(),
        launch_detail: None,
    };
    let result = (|| {
        let ti = Instant::now();
        s.call(
            "install",
            json!({"path": input, "dest": ctx.recipe.file.guest_path}),
        )
        .map_err(Failure::from)?;
        s.timings.push(ctx.timing(phase, "install", ti, None));
        let read = s.run(&seq, 0)?;
        let output = s.close_write_output()?;
        Ok((read, output))
    })();
    let out = match result {
        Ok((read, output)) => Ok(SessionOut {
            timings: s.timings,
            read,
            output: Some(output),
            fork_ms,
            ms: ms(t),
        }),
        Err(f) => Err((f, s.timings)),
    };
    // `after`: the fork is gone before its result arrives (the reopen's app starts once
    // both results are in, so never next to a session's environment). `close`: the result
    // first, so the file checks and the verified copy do not wait for the teardown. A failed
    // run's `kill_all` may have taken the fork already (then the destroy is a no-op).
    match ctx.start {
        ReopenStart::AfterSessions => {
            ctx.destroy(&env);
            let _ = tx.send((phase, out));
        }
        ReopenStart::AtClose => {
            let _ = tx.send((phase, out));
            ctx.destroy(&env);
        }
        ReopenStart::AtStart => {
            let _ = tx.send((phase, out));
        }
    }
}

/// The reopen fork: fork at once, start the app (at once, or when `go` says the sessions
/// have ended), then wait for the verified copy (None: stop),
/// open it and read the settings.
fn reopen(
    ctx: &Ctx,
    verified: mpsc::Receiver<Option<PathBuf>>,
    go: Option<mpsc::Receiver<bool>>,
) -> std::result::Result<SessionOut, (Failure, Vec<StepTiming>)> {
    let t = Instant::now();
    let (env, fork_detail) = ctx.fork().map_err(|f| (f, vec![]))?;
    let fork_ms = ms(t);
    let mut timings = vec![ctx.timing(Phase::Reopen, "env_create", t, Some(fork_detail))];
    // Started late (`close`, `after`): the fork (files only, no process yet) is made now, its
    // app starts once the other sessions have ended (one environment less at the peak), or
    // with `AtClose` once they have all started closing.
    let at_close = ctx.start == ReopenStart::AtClose;
    let mut gated = 0.0;
    if let Some(go) = go {
        let g = Instant::now();
        let tick = Duration::from_millis(if at_close { 10 } else { 50 });
        let stop = loop {
            if at_close && ctx.reading.load(Ordering::SeqCst) == 0 {
                break ctx.stopped();
            }
            match go.recv_timeout(tick) {
                Ok(true) => break None,
                Ok(false) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Some(
                        ctx.stopped()
                            .unwrap_or(Failure::new("aborted", "not needed")),
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(stop) = ctx.stopped() {
                        break Some(stop);
                    }
                }
            }
        };
        if let Some(f) = stop {
            ctx.destroy(&env);
            return Err((f, vec![]));
        }
        gated = ms(g);
        timings.push(ctx.timing(Phase::Reopen, "gate", g, None));
    }
    let seq = ctx.recipe.sequence(Phase::Reopen);
    let n_start = ctx.recipe.steps.start.len();
    let mut s = Session {
        ctx,
        phase: Phase::Reopen,
        env: env.clone(),
        binds: HashMap::new(),
        timings,
        total: seq.len(),
        launch_detail: None,
    };
    let mut waited = 0.0;
    let result = (|| {
        s.run(&seq[..n_start], 0)?;
        let w = Instant::now();
        let path = loop {
            match verified.recv_timeout(Duration::from_millis(50)) {
                Ok(Some(p)) => break p,
                Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ctx
                        .stopped()
                        .unwrap_or(Failure::new("aborted", "not needed")));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(stop) = ctx.stopped() {
                        return Err(stop);
                    }
                }
            }
        };
        waited = ms(w);
        s.timings
            .push(ctx.timing(Phase::Reopen, "wait for the verified copy", w, None));
        let ti = Instant::now();
        s.call(
            "install",
            json!({"path": path, "dest": ctx.recipe.file.guest_path}),
        )
        .map_err(Failure::from)?;
        s.timings
            .push(ctx.timing(Phase::Reopen, "install", ti, None));
        s.run(&seq[n_start..], n_start)
    })();
    // The fork goes with the others at the run's end (`kill_all`, all at once, in parallel).
    match result {
        Ok(read) => Ok(SessionOut {
            timings: s.timings,
            read,
            output: None,
            fork_ms,
            ms: ms(t) - waited - gated,
        }),
        Err(f) => Err((f, s.timings)),
    }
}

// ---- the run ----

/// A pre-run look at a file (format, model, and each field's current value), or why the
/// recipe refuses it. Reads the file once; runs nothing.
pub fn inspect(recipe: &Recipe, file: &Path) -> Value {
    let map = recipe.map();
    let ing = match verify::ingress(file) {
        Ok(i) => i,
        Err(e) => return json!({"supported": false, "kind": e.kind(), "message": e.to_string()}),
    };
    match verify::check_fingerprint(&map, &ing.bytes) {
        Ok(fp) => {
            let fields: BTreeMap<&String, Value> = recipe
                .fields
                .iter()
                .map(|(name, f)| {
                    let v = verify::read_field(&map, name, &ing.bytes).ok();
                    let deps: Vec<Value> = f
                        .dependents
                        .iter()
                        .map(|d| json!({"name": d.name, "gui_label": d.gui_label}))
                        .collect();
                    (
                        name,
                        json!({"label": f.label, "unit": f.unit, "min": f.min, "max": f.max, "value": v, "dependents": deps}),
                    )
                })
                .collect();
            json!({"supported": true, "device": fp.device, "format_version": fp.format_version, "model": fp.model, "fields": fields, "sha256": ing.sha256})
        }
        Err(e) => json!({"supported": false, "kind": e.kind(), "message": e.to_string()}),
    }
}

/// Run a recipe once. Never panics on bad input; always writes run.json.
pub fn run(host: &dyn Host, home: &Path, req: &Request, cancel: &Cancel) -> Outcome {
    let t0 = Instant::now();
    let runs_root = home.join("runs");
    record::prune(&runs_root, crate::run::now_ms());
    let stamp = record::local_stamp(crate::run::now_ms());
    let run_id = format!("recipe-{stamp}-{}", &crate::env::new_id()[..8]);
    let run_dir = runs_root.join(&run_id);
    let mut facts = Facts::new(&run_id, req, host.engine());
    let mut secrets: Vec<String> = Vec::new();
    let r = std::fs::create_dir_all(&run_dir)
        .and_then(|_| record::write_owner(&run_dir))
        .map_err(|e| Failure::new("io", format!("create {}: {e}", run_dir.display())))
        .and_then(|_| {
            drive(
                host,
                home,
                req,
                cancel,
                &run_dir,
                &stamp,
                &mut facts,
                &mut secrets,
                t0,
            )
        });
    facts.timing("total", t0.elapsed().as_secs_f64() * 1000.0);
    let verified = r.is_ok();
    if let Err(f) = r {
        facts.fail(f);
    }
    // The input copy existed only to be installed into the forks.
    let _ = std::fs::remove_file(run_dir.join(record::INPUT_FILE));
    let (run_json, result) = facts.finish(req.recipe, &secrets);
    let _ = crate::policy::write_durable(
        &run_dir.join("run.json"),
        serde_json::to_string_pretty(&run_json)
            .unwrap_or_default()
            .as_bytes(),
    );
    Outcome {
        verified,
        result,
        run_dir,
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> std::result::Result<(), Failure> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(path)
        .map_err(|e| Failure::new("io", format!("create {}: {e}", path.display())))?;
    f.write_all(bytes)
        .map_err(|e| Failure::new("io", format!("write {}: {e}", path.display())))
}

#[allow(
    clippy::too_many_arguments,
    reason = "the parameters are independent inputs of one operation; a struct would only rename them"
)]
fn drive(
    host: &dyn Host,
    home: &Path,
    req: &Request,
    cancel: &Cancel,
    run_dir: &Path,
    stamp: &str,
    facts: &mut Facts,
    secrets: &mut Vec<String>,
    t0: Instant,
) -> std::result::Result<(), Failure> {
    let recipe = req.recipe;
    let map = recipe.map();
    let phase_t = Instant::now();

    // 1. Ingress and pre-checks: nothing runs before these pass.
    let field = recipe.check_value(&req.field, req.value)?;
    let sess_in = match &req.session {
        Some(id) => Some(record::load_session(home, id)?),
        None => None,
    };
    let (original, input) = match &sess_in {
        None => {
            let ing = verify::ingress(&req.file)?;
            if req.pinned.is_some_and(|p| p != ing.file_id) {
                return Err(VerifyError::StaleOriginal.into());
            }
            let input = ing.bytes.clone();
            (ing, input)
        }
        Some(s) => {
            if s.recipe != recipe.name {
                return Err(Failure::new(
                    "invalid_argument",
                    format!("session {} belongs to recipe {}", s.id, s.recipe),
                ));
            }
            let orig = verify::ingress(&s.original_path)?;
            if orig.sha256 != s.original_sha256 {
                return Err(VerifyError::StaleOriginal.into());
            }
            let cur = verify::ingress(&s.output_path).map_err(|_| VerifyError::SessionChanged)?;
            if cur.sha256 != s.output_sha256 {
                return Err(VerifyError::SessionChanged.into());
            }
            (orig, cur.bytes)
        }
    };
    facts.original_sha256 = Some(original.sha256.clone());
    facts.input = Some((crate::util::sha256_hex(&input), input.len()));
    for p in &recipe.file.private {
        let v = match p.encoding {
            super::Encoding::U16LenAscii => {
                verify::read_u16_len_ascii(&input, &p.section, p.offset)
            }
        };
        secrets.extend(v);
    }
    let fp = verify::check_fingerprint(&map, &input)?;
    facts.fingerprint = Some(if fp.device.is_empty() {
        format!("format {} model {}", fp.format_version, fp.model)
    } else {
        fp.device.clone()
    });
    facts.check("fingerprint", "pass");
    let old = verify::read_field(&map, &req.field, &input)?;
    if old == req.value as u64 {
        return Err(Failure::new(
            "no_change",
            format!(
                "{} is already {old} {}; nothing to change",
                field.label, field.unit
            ),
        ));
    }
    facts.old = Some(old);
    let base = req.base.clone().unwrap_or_else(|| recipe.app.base.clone());
    let exe = match (
        host.base_file(&base, &recipe.app.exe),
        &recipe.app.installer,
    ) {
        // No base yet: build it from the app's installer first (a visible installer that
        // VMMate drives; a page it doesn't know stops the run).
        (Err(Error::NotFound(_)), Some(installer)) => {
            if let Some(p) = req.progress {
                p("setting_up", None);
            }
            let t = Instant::now();
            host.set_up_base(installer, &base, cancel, &|_| {})?;
            facts.timing("setup", ms(t));
            host.base_file(&base, &recipe.app.exe)?
        }
        (r, _) => r?,
    };
    let exe_sha = crate::util::sha256_guest_file(&exe).map_err(|e| {
        Failure::new(
            "app_mismatch",
            format!("{} in base {base}: {e}", recipe.app.exe),
        )
    })?;
    if exe_sha != recipe.app.exe_sha256 {
        return Err(Failure::new(
            "app_mismatch",
            format!(
                "{} in base {base} has sha256 {exe_sha}; this recipe was checked against {}",
                recipe.app.name, recipe.app.exe_sha256
            ),
        ));
    }
    let input_path = run_dir.join(record::INPUT_FILE);
    write_file(&input_path, &input)?;
    // The control result a verified run kept for exactly these bytes, app, engine and
    // recipe (control_cache.rs): no control fork this time.
    let ckey = control_cache::Key::new(
        recipe,
        &req.field,
        &exe_sha,
        &base,
        &host.engine(),
        &crate::util::sha256_hex(&input),
    );
    let cached = ckey
        .as_ref()
        .filter(|_| control_cache_on())
        .and_then(|k| control_cache::load(home, k));
    let cached_used = cached.is_some();
    facts.control = Some(if cached.is_some() {
        "cached"
    } else {
        "session"
    });
    facts.timing("precheck", ms(phase_t));
    if let Some(p) = req.progress {
        p("opening", None);
    }

    // 2. Forks in parallel: control (unless cached), edited, and the reopen fork starting
    // the app.
    let mut vars: HashMap<&'static str, String> = HashMap::new();
    vars.insert("value", req.value.to_string());
    vars.insert("current", gui_text(old));
    vars.insert("label", field.label.clone());
    vars.insert("file", recipe.file.guest_path.clone());
    let ctx = Ctx {
        host,
        recipe,
        progress: req.progress,
        base: base.clone(),
        vars,
        cancel,
        abort: AtomicBool::new(false),
        reading: AtomicUsize::new(if cached.is_some() { 1 } else { 2 }),
        start: reopen_start(),
        live: Mutex::new(Vec::new()),
        calls: Mutex::new(HashMap::new()),
        t0,
    };
    let teardown = Teardown(&ctx);
    let outcome = std::thread::scope(|sc| {
        let (tx_s, rx_s) = mpsc::channel();
        let (tx_v, rx_v) = mpsc::channel::<Option<PathBuf>>();
        let (tx_r, rx_r) = mpsc::channel();
        let (tx_go, rx_go) = mpsc::channel::<bool>();
        let ctx = &ctx;
        let input_path = &input_path;
        let phases: &[Phase] = if cached.is_some() {
            &[Phase::Edited]
        } else {
            &[Phase::Control, Phase::Edited]
        };

        sc.spawn(|| ctx.host.prepare());
        for &phase in phases {
            let tx = tx_s.clone();
            sc.spawn(move || session(ctx, phase, input_path, &tx));
        }
        drop(tx_s);
        let go = (ctx.start != ReopenStart::AtStart).then_some(rx_go);
        sc.spawn(move || tx_r.send((Phase::Reopen, reopen(ctx, rx_v, go))));
        let r = finish_sessions(
            ctx,
            facts,
            req,
            &map,
            &original,
            &input,
            old,
            run_dir,
            Channels {
                sessions: &rx_s,
                verified: &tx_v,
                reopen: &rx_r,
                go: &tx_go,
            },
            cached,
        );
        if r.is_err() {
            ctx.abort.store(true, Ordering::SeqCst);
            let _ = tx_v.send(None);
            let _ = tx_go.send(false);
            ctx.kill_all();
        }
        r
    });
    // A failure on a cached control result: forget it, the next run forks a real control
    // session (a stale entry fails closed once, never twice).
    if outcome.is_err()
        && cached_used
        && let Some(k) = &ckey
    {
        control_cache::remove(home, k);
    }
    // (an early return tears the forks down: `teardown`'s drop)
    let (verified, control_read) = outcome?;

    // 5. Egress: the verified buffer, after the C3 re-check (inside egress). It comes before
    // the forks' teardown: it reads only the verified bytes and the user's original, nothing
    // of the forks, so the copy is next to the original ~0.1 s earlier.
    if let Some(p) = req.progress {
        p("writing", None);
    }
    let t = Instant::now();
    if let Some(f) = ctx.stopped() {
        return Err(f);
    }
    let report = verified.report().clone();
    let gui = facts.gui.clone();
    let out = match &sess_in {
        None => {
            let dest = verify::output_path(&original.path, stamp);
            verify::egress(&original, &verified, &dest)?
        }
        Some(s) => verify::egress_replace(&original, &verified, &s.output_path, &s.output_sha256)?,
    };
    facts.check("original_recheck", "pass");
    facts.timing("egress", ms(t));
    let change = record::Change {
        run_id: facts.run_id.clone(),
        field: req.field.clone(),
        label: report.label.clone(),
        unit: report.unit.clone(),
        old: report.old,
        new: report.new,
        dependents: gui
            .as_ref()
            .map(|g| g.dependents.clone())
            .unwrap_or_default(),
    };
    let sess = record::save_session(home, sess_in, recipe, &original, &out, change)?;
    facts.egress = Some(out);
    facts.session = Some(sess);
    facts.timing("to_result", t0.elapsed().as_secs_f64() * 1000.0);
    // Every fork still alive goes now, in parallel (the default keeps all three to here).
    let t = Instant::now();
    drop(teardown);
    facts.timing("teardown", ms(t));
    // Every check passed: the next run on these bytes needs no control fork.
    if let (Some(k), Some(read)) = (&ckey, control_read) {
        control_cache::store(home, k, &read);
    }
    Ok(())
}

/// `VMMATE_RECIPE_CONTROL_CACHE=0` turns the control cache off (every run forks its
/// control session, as before v1-perf).
fn control_cache_on() -> bool {
    std::env::var_os("VMMATE_RECIPE_CONTROL_CACHE").is_none_or(|v| v != "0")
}

/// When the reopen fork's app starts (its fork, files only, is made at t=0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReopenStart {
    /// At t=0, next to the sessions.
    AtStart,
    /// Once the control and edited sessions have read or set what they need and started
    /// their close steps: the reopen's app starts while they close and save.
    AtClose,
    /// Once the control and edited sessions have ended: one app environment less
    /// at the peak, for the reopen's whole session on the critical path.
    AfterSessions,
}

/// The default (s2 lane): at t=0, so the reopen's app is up and waiting
/// when the verified copy is ready and only its open and read are left on the critical path
/// (S2 on ref1 at load ~4-5: 4.7 -> 3.6 s on a first run, 4.6 -> 3.6 s on a repeat run, for
/// about 90 MB more peak: a first run ~490 MB, a repeat run ~325 MB). Starting it at the sessions' open or window
/// steps reached the same peak (three apps up at the sessions' page load), no faster.
/// `VMMATE_RECIPE_REOPEN`: `close` once the sessions are closing (v1-perf2's default, ~100 MB
/// less peak, S2 ~4.8-5.7 s on ref10's ref1), `after` after the sessions (v1-perf's).
/// Values: `parallel` (or unset: the default), `close`, `after`; any other value warns once on
/// stderr and runs the default.
fn reopen_start() -> ReopenStart {
    #[cfg(test)]
    if let Some(s) = REOPEN_START_FOR_TEST.with(std::cell::Cell::get) {
        return s;
    }
    let v = std::env::var("VMMATE_RECIPE_REOPEN").ok();
    let (start, known) = parse_reopen_start(v.as_deref());
    if !known {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            eprintln!(
                "vmmate: VMMATE_RECIPE_REOPEN={:?} is not parallel, close or after; using parallel",
                v.unwrap_or_default()
            );
        });
    }
    start
}

/// `VMMATE_RECIPE_REOPEN`'s value: the gate, and whether the value was one of ours.
pub(super) fn parse_reopen_start(v: Option<&str>) -> (ReopenStart, bool) {
    match v {
        None | Some("parallel") => (ReopenStart::AtStart, true),
        Some("close") => (ReopenStart::AtClose, true),
        Some("after") => (ReopenStart::AfterSessions, true),
        Some(_) => (ReopenStart::AtStart, false),
    }
}

#[cfg(test)]
thread_local! {
    /// Tests pin the gate per thread (the process environment would race between tests);
    /// `drive` reads it on the calling thread.
    pub(super) static REOPEN_START_FOR_TEST: std::cell::Cell<Option<ReopenStart>> =
        const { std::cell::Cell::new(None) };
}

/// The channels between the run and its session threads.
struct Channels<'a> {
    /// Control and edited results.
    sessions: &'a mpsc::Receiver<SessionResult>,
    /// The verified copy for the reopen (None: stop).
    verified: &'a mpsc::Sender<Option<PathBuf>>,
    /// The reopen's result.
    reopen: &'a mpsc::Receiver<SessionResult>,
    /// Start a late reopen fork (true) or give it up (false).
    go: &'a mpsc::Sender<bool>,
}

type SessionResult = (
    Phase,
    std::result::Result<SessionOut, (Failure, Vec<StepTiming>)>,
);

/// A session result into the facts (timings), or its failure.
fn take(facts: &mut Facts, r: SessionResult) -> std::result::Result<SessionOut, Failure> {
    match r.1 {
        Ok(o) => {
            facts.steps.extend(o.timings.iter().cloned());
            facts.timing(&format!("{}_fork", r.0.name()), o.fork_ms);
            facts.timing(&format!("{}_session", r.0.name()), o.ms);
            Ok(o)
        }
        Err((f, timings)) => {
            facts.steps.extend(timings);
            Err(f)
        }
    }
}

/// Wait for a session result; on cancel, kill every fork at once (the session then ends).
fn wait(ctx: &Ctx, rx: &mpsc::Receiver<SessionResult>) -> SessionResult {
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(v) => return v,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return (
                    Phase::Control,
                    Err((
                        Failure::new("io", "a session ended without a result"),
                        vec![],
                    )),
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if ctx.cancel.is_cancelled() {
                    ctx.kill_all();
                }
            }
        }
    }
}

/// Sanitised file extension for run-directory copies: ASCII alphanumeric, 1..=16 chars, else `"dat"`.
fn safe_ext(path: &Path) -> &str {
    path.extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 16 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("dat")
}

/// Wait for the control and edited sessions, verify the file, hand the verified copy to the
/// reopen fork and check the GUI. The first failure stops the run (the caller kills the
/// other forks); an "aborted" from a session stopped that way is never the reported cause.
/// `cached`: the control session's read from the control cache; its close then counts as
/// byte-identical to the input (what the cached run's Rule 1 established). Returns the
/// verified copy and, when the control session ran in this run, its read (to cache).
#[allow(
    clippy::too_many_arguments,
    reason = "the parameters are independent inputs of one operation; a struct would only rename them"
)]
fn finish_sessions(
    ctx: &Ctx,
    facts: &mut Facts,
    req: &Request,
    map: &verify::FileMap,
    original: &Ingress,
    input: &[u8],
    old: u64,
    run_dir: &Path,
    ch: Channels,
    cached: Option<Vec<Setting>>,
) -> std::result::Result<(verify::Verified, Option<Vec<Setting>>), Failure> {
    let ext = safe_ext(&original.path);
    let verified_name = format!("verified.{ext}");
    let failed_name = format!("FAILED-do-not-use.{ext}");
    let t = Instant::now();
    let from_cache = cached.is_some();
    let mut control = cached.map(|read| SessionOut {
        timings: vec![],
        read: Some(read),
        output: Some(input.to_vec()),
        fork_ms: 0.0,
        ms: 0.0,
    });
    let mut edited = None;
    for _ in 0..if from_cache { 1 } else { 2 } {
        let r = wait(ctx, ch.sessions);
        let phase = r.0;
        match take(facts, r) {
            Ok(o) if phase == Phase::Control => control = Some(o),
            Ok(o) => edited = Some(o),
            Err(f) => {
                ctx.abort.store(true, Ordering::SeqCst);
                let _ = ch.verified.send(None);
                let _ = ch.go.send(false);
                ctx.kill_all();
                // Collect the other session's timings; its error is a consequence.
                if !from_cache && let Ok(r) = ch.sessions.recv_timeout(Duration::from_secs(30)) {
                    let _ = take(facts, r);
                }
                return Err(f);
            }
        }
    }
    let (Some(control), Some(edited)) = (control, edited) else {
        return Err(Failure::new("io", "a session ended without a result"));
    };
    facts.timing("sessions", ms(t));
    let _ = ch.go.send(true);
    ctx.report("checking", control.read.as_ref().map(Vec::len));
    let control_bytes = control.output.unwrap_or_default();
    let edited_bytes = edited.output.unwrap_or_default();
    facts.control_sha256 = Some(crate::util::sha256_hex(&control_bytes));
    facts.edited_sha256 = Some(crate::util::sha256_hex(&edited_bytes));

    // 3. File checks on the one buffer each close wrote.
    let t = Instant::now();
    let verified = verify::verify(
        map,
        &req.field,
        req.value,
        input,
        &control_bytes,
        edited_bytes.clone(),
    );
    facts.timing("verify_file", ms(t));
    let verified = match verified {
        Ok(v) => {
            facts.check("rule1", "pass");
            facts.check("rule2", "pass");
            facts.file_dependents = v.report().dependents.clone();
            v
        }
        Err(e) => {
            match &e {
                VerifyError::OpenCloseChanged { .. } => {
                    facts.check("rule1", "fail");
                    let named = record::name_rule1_difference(ctx.recipe, input, &control_bytes);
                    let _ = write_file(&run_dir.join(&failed_name), &edited_bytes);
                    let mut f = Failure::from(e);
                    if let Some(n) = named {
                        f.message = format!("{} ({n})", f.message);
                    }
                    return Err(f);
                }
                _ => {
                    if verify::rule1(input, &control_bytes).is_ok() {
                        facts.check("rule1", "pass");
                    }
                    facts.check("rule2", "fail");
                }
            }
            let _ = write_file(&run_dir.join(&failed_name), &edited_bytes);
            return Err(e.into());
        }
    };

    // 4. Reopen the verified bytes in the fresh fork and compare the settings.
    let t = Instant::now();
    let verified_path = run_dir.join(&verified_name);
    write_file(&verified_path, verified.bytes())?;
    let _ = ch.verified.send(Some(verified_path));
    let after = take(facts, wait(ctx, ch.reopen))?;
    facts.timing("reopen_wait", ms(t));
    let before = control
        .read
        .ok_or_else(|| Failure::new("gui_check_failed", "the control session read no settings"))?;
    let control_read = (!from_cache).then(|| before.clone());
    let after = after
        .read
        .ok_or_else(|| Failure::new("gui_check_failed", "the reopen read no settings"))?;
    match gui_check(ctx.recipe, &req.field, old, req.value, &before, &after) {
        Ok(g) => {
            facts.check("gui", "pass");
            facts.gui = Some(g);
        }
        Err(f) => {
            facts.check("gui", "fail");
            let _ = std::fs::rename(run_dir.join(&verified_name), run_dir.join(&failed_name));
            return Err(f);
        }
    }
    Ok((verified, control_read))
}
