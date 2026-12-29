//! What a recipe run leaves behind and shows:
//! - `runs/recipe-<stamp>-<id>/run.json`: engine, recipe and installer versions and hashes,
//!   macOS version, step and phase timings, verdicts, the gap report, and input/output
//!   sha256 only. Never file bytes, never private values: every string is redacted with the
//!   values the recipe marks private (read from the input file) and whatever a window title
//!   shows after a marker such as `"Owner:"`.
//! - the result for the CLI, MCP and JSON lines when stdout is not a terminal, with
//!   `display` in order (headline, expected adjustments, proof, file, reassurance; or the
//!   failure headline, reassurance and action);
//! - multi-change sessions (`recipe-sessions/<id>.json`): paths and hashes only;
//! - pruning: run folders older than 30 days go, the newest 10 always stay.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Recipe;
use super::runner::{Failure, Gap, GuiChange, GuiReport, Request, StepTiming};
use crate::verify::{DependentChange, Egress, Ingress};

/// run.json format version.
pub const RECORD_SCHEMA: u32 = 1;
const KEEP_RUNS: usize = 10;
const MAX_AGE_MS: u64 = 30 * 24 * 3600 * 1000;
const REDACTED: &str = "<redacted>";

/// Everything learned during a run, filled in as it goes.
#[derive(Debug, Default)]
pub struct Facts {
    pub run_id: String,
    pub started_ms: u64,
    pub engine: Value,
    pub field: String,
    pub value: i64,
    pub base: Option<String>,
    pub session_id: Option<String>,
    pub file_name: String,
    pub original_sha256: Option<String>,
    pub input: Option<(String, usize)>,
    pub control_sha256: Option<String>,
    /// Where the control result came from: "session" (forked this run) or "cached"
    /// (control_cache.rs).
    pub control: Option<&'static str>,
    pub edited_sha256: Option<String>,
    pub fingerprint: Option<String>,
    pub old: Option<u64>,
    pub checks: BTreeMap<&'static str, &'static str>,
    pub file_dependents: Vec<DependentChange>,
    pub gui: Option<GuiReport>,
    pub egress: Option<Egress>,
    pub session: Option<Session>,
    pub timings: BTreeMap<String, f64>,
    pub steps: Vec<StepTiming>,
    pub failure: Option<Failure>,
}

impl Facts {
    pub fn new(run_id: &str, req: &Request, engine: Value) -> Self {
        Facts {
            run_id: run_id.to_string(),
            started_ms: crate::run::now_ms(),
            engine,
            field: req.field.clone(),
            value: req.value,
            base: req.base.clone(),
            session_id: req.session.clone(),
            file_name: req
                .file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            ..Facts::default()
        }
    }

    pub fn timing(&mut self, name: &str, ms: f64) {
        self.timings
            .insert(name.to_string(), (ms * 10.0).round() / 10.0);
    }

    pub fn check(&mut self, name: &'static str, verdict: &'static str) {
        self.checks.insert(name, verdict);
    }

    pub fn fail(&mut self, f: Failure) {
        self.failure = Some(f);
    }

    fn verdict(&self) -> &'static str {
        match &self.failure {
            None => "verified",
            Some(f) if f.kind == "cancelled" => "cancelled",
            Some(_) => "failed",
        }
    }

    /// run.json and the user-facing result, both redacted.
    pub fn finish(&self, recipe: &Recipe, secrets: &[String]) -> (Value, Value) {
        let installer = recipe
            .app
            .installer
            .as_deref()
            .and_then(crate::fetch::known)
            .map(|p| json!({"id": p.id, "url": p.url, "sha256": p.sha256, "pin_status": p.status}))
            .unwrap_or(Value::Null);
        let field = recipe.fields.get(&self.field);
        let change = match (field, self.old) {
            (Some(f), Some(old)) => {
                json!({"field": self.field, "label": f.label, "unit": f.unit, "old": old, "new": self.value})
            }
            _ => json!({"field": self.field, "new": self.value}),
        };
        let app = recipe.app.name.as_str();
        let file_deps: Vec<Value> = self
            .file_dependents
            .iter()
            .map(|d| json!({"name": d.name, "gui_label": d.gui_label, "old": d.old, "new": d.new, "label": format!("also changed by {app}: {}", d.name)}))
            .collect();
        let gui = self
            .gui
            .as_ref()
            .map(|g| json!({"checked": g.checked, "target": g.target, "dependents": g.dependents}));
        let failure = self.failure.as_ref();
        let run_json = json!({
            "schema": RECORD_SCHEMA,
            "run_id": self.run_id,
            "started_ms": self.started_ms,
            "vmmate": env!("CARGO_PKG_VERSION"),
            "macos": macos_version(),
            "recipe": {"name": recipe.name, "version": recipe.version, "schema": recipe.schema, "sha256": recipe.sha256},
            "engine": self.engine,
            "installer": installer,
            "app": {"name": recipe.app.name, "exe": recipe.app.exe, "exe_sha256": recipe.app.exe_sha256, "base": self.base.clone().unwrap_or_else(|| recipe.app.base.clone())},
            "request": {"field": self.field, "value": self.value, "session": self.session_id},
            "input": self.input.as_ref().map(|(s, n)| json!({"sha256": s, "bytes": n})),
            "original_sha256": self.original_sha256,
            "control_sha256": self.control_sha256,
            "control": self.control,
            "edited_sha256": self.edited_sha256,
            "output": self.egress.as_ref().map(|e| json!({"name": file_name(&e.path), "sha256": e.sha256, "bytes": e.bytes})),
            "fingerprint": self.fingerprint,
            "verdict": self.verdict(),
            "kind": failure.map(|f| f.kind),
            "message": failure.map(|f| f.message.clone()),
            "checks": self.checks,
            "change": change,
            "file_dependents": file_deps,
            "gui": gui,
            "timings_ms": self.timings,
            "steps": self.steps,
            "gap": failure.and_then(|f| f.gap.clone()),
        });
        let mut result = json!({
            "verified": failure.is_none(),
            "verdict": self.verdict(),
            "display": self.display(recipe),
            "change": run_json["change"],
            "dependents": self.dependents_json(&file_deps, app),
            "checks": self.checks,
            "fingerprint": self.fingerprint,
            "settings_checked": self.gui.as_ref().map(|g| g.checked),
            "run_id": self.run_id,
            "control": self.control,
            "timings_ms": self.timings,
            "s2_ms": self.timings.get("total"),
        });
        if let Some(e) = &self.egress {
            result["output"] = json!({
                "path": e.path, "name": file_name(&e.path),
                "dir": e.path.parent(), "sha256": e.sha256, "bytes": e.bytes,
                "replaced": self.session.as_ref().is_some_and(|s| s.changes.len() > 1),
            });
        }
        if let Some(s) = &self.session {
            result["session"] = json!({"id": s.id, "steps": s.changes.len(), "changes": s.changes});
        }
        if let Some(f) = failure {
            result["kind"] = json!(f.kind);
            result["message"] = json!(f.message);
            result["gap"] = json!(f.gap);
        }
        let mut run_json = run_json;
        redact(&mut run_json, secrets, &recipe.file.redact_after);
        redact(&mut result, secrets, &recipe.file.redact_after);
        (run_json, result)
    }

    /// GUI dependents (settings the user sees) first, then file-level ones.
    fn dependents_json(&self, file_deps: &[Value], app: &str) -> Vec<Value> {
        let mut v: Vec<Value> = self
            .gui
            .iter()
            .flat_map(|g| g.dependents.iter())
            .map(|d| json!({"label": d.label, "old": d.old, "new": d.new, "expected": true, "source": "gui", "text": dependent_line(d, app)}))
            .collect();
        v.extend(file_deps.iter().map(|d| {
            let mut d = d.clone();
            d["source"] = json!("file");
            d["expected"] = json!(true);
            d
        }));
        v
    }

    /// The ordered result (headline, expected adjustments, proof, file, reassurance).
    fn display(&self, recipe: &Recipe) -> Vec<Value> {
        let app = recipe.app.name.as_str();
        let line = |role: &str, text: String| json!({"role": role, "text": text});
        let Some(f) = &self.failure else {
            let mut out = Vec::new();
            let field = recipe.fields.get(&self.field);
            let unit = field.map(|f| f.unit.as_str()).unwrap_or("");
            let changes = self
                .session
                .as_ref()
                .map(|s| s.changes.clone())
                .unwrap_or_default();
            if changes.len() > 1 {
                out.push(line(
                    "headline",
                    format!("{} settings changed", changes.len()),
                ));
                for c in &changes {
                    out.push(line(
                        "change",
                        format!("{}: {} → {} {}", c.label, c.old, c.new, c.unit),
                    ));
                }
            } else {
                let label = field.map(|f| f.label.as_str()).unwrap_or(&self.field);
                out.push(line(
                    "headline",
                    format!("{label}: {} → {} {unit}", self.old.unwrap_or(0), self.value),
                ));
            }
            out.push(line("status", "Verified copy saved".into()));
            let deps = self
                .gui
                .as_ref()
                .map(|g| g.dependents.clone())
                .unwrap_or_default();
            for d in &deps {
                out.push(line("dependent", dependent_line(d, app)));
            }
            out.push(line(
                "proof",
                match deps.len() {
                    0 => "Only this setting changed".into(),
                    1 => format!("Only this setting changed (plus 1 expected adjustment by {app})"),
                    n => format!(
                        "Only this setting changed (plus {n} expected adjustments by {app})"
                    ),
                },
            ));
            out.push(line(
                "proof_detail",
                format!(
                    "Nothing else changed: {} settings checked, file check passed",
                    self.gui.as_ref().map_or(0, |g| g.checked)
                ),
            ));
            out.push(line(
                "note",
                "VMMate checks what changed in the file, not whether the value is right for your system.".into(),
            ));
            if let Some(e) = &self.egress {
                out.push(json!({"role": "file", "text": file_name(&e.path), "path": e.path, "dir": e.path.parent()}));
            }
            out.push(line(
                "reassurance",
                "Your original is unchanged. VMMate uploads nothing.".into(),
            ));
            return out;
        };
        if f.kind == "cancelled" {
            return vec![
                line(
                    "headline",
                    "Cancelled. Your original file was not changed. No new file was written."
                        .into(),
                ),
                line("action", "Start again".into()),
            ];
        }
        let (headline, action) = failure_copy(f.kind, app);
        vec![
            line("headline", headline),
            line(
                "reassurance",
                "Your original file was not changed. No new file was written.".into(),
            ),
            line("action", action),
            line("details", f.message.clone()),
        ]
    }
}

/// Headline and primary action per failure kind.
pub fn failure_copy(kind: &str, app: &str) -> (String, String) {
    match kind {
        "parse_error" => (
            "This isn't a valid settings file".into(),
            "Choose another file".into(),
        ),
        "unknown_device" => (
            "This recipe hasn't been checked for this kind of file yet".into(),
            "Check for updates".into(),
        ),
        "stale_original" | "session_changed" => (
            "Your file changed while VMMate was working".into(),
            "Run again".into(),
        ),
        "rule1_failed" | "rule2_failed" | "gui_check_failed" => (
            format!("{app} changed more than expected"),
            "Copy diagnostics".into(),
        ),
        "step_failed" => (
            format!("{app} didn't respond as expected"),
            "Run again".into(),
        ),
        "app_mismatch" => (
            format!("This {app} isn't the version the recipe was checked with"),
            "Check for updates".into(),
        ),
        "invalid_argument" => (
            "That value can't be used for this setting".into(),
            "Change the value".into(),
        ),
        "no_change" => (
            "That setting already has this value".into(),
            "Change the value".into(),
        ),
        "exists" => (
            "A file with that name already exists".into(),
            "Run again".into(),
        ),
        "hash_mismatch" => (
            "The publisher released a new installer".into(),
            "Check for updates".into(),
        ),
        "download_failed" => ("Couldn't download".into(), "Try again".into()),
        "needs_person" | "not_set_up" | "setup_failed" | "pin_not_approved" => {
            (format!("{app} isn't set up yet"), format!("Set up {app}"))
        }
        "sandbox_unavailable" => (
            "VMMate can't run safely on this Mac yet".into(),
            "Copy diagnostics".into(),
        ),
        _ => ("Something went wrong".into(), "Copy diagnostics".into()),
    }
}

fn dependent_line(d: &GuiChange, app: &str) -> String {
    format!(
        "Also changed by {app}: {} {} → {} (expected)",
        d.label, d.old, d.new
    )
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Replace every private value, and the word after each marker, in every string.
pub fn redact(v: &mut Value, secrets: &[String], after: &[String]) {
    match v {
        Value::String(s) => *s = redact_str(s, secrets, after),
        Value::Array(a) => a.iter_mut().for_each(|x| redact(x, secrets, after)),
        Value::Object(o) => o.values_mut().for_each(|x| redact(x, secrets, after)),
        _ => {}
    }
}

pub fn redact_str(s: &str, secrets: &[String], after: &[String]) -> String {
    let mut out = s.to_string();
    for sec in secrets.iter().filter(|x| x.len() >= 4) {
        out = out.replace(sec.as_str(), REDACTED);
    }
    for m in after.iter().filter(|m| !m.is_empty()) {
        let mut res = String::new();
        let mut rest = out.as_str();
        while let Some(i) = rest.find(m.as_str()) {
            let (head, tail) = rest.split_at(i + m.len());
            res.push_str(head);
            let spaces = tail.len() - tail.trim_start().len();
            res.push_str(&tail[..spaces]);
            let word = tail[spaces..]
                .find(|c: char| c.is_whitespace() || c == ')' || c == '"' || c == '\'')
                .unwrap_or(tail.len() - spaces);
            if word > 0 && &tail[spaces..spaces + word] != REDACTED {
                res.push_str(REDACTED);
            } else {
                res.push_str(&tail[spaces..spaces + word]);
            }
            rest = &tail[spaces + word..];
        }
        res.push_str(rest);
        out = res;
    }
    out
}

/// Rule 1 stays strict; when every differing byte lies in one or more declared volatile
/// ranges (`file.volatile`) or those sections' checksums, name them instead of a bare offset.
pub fn name_rule1_difference(recipe: &Recipe, original: &[u8], control: &[u8]) -> Option<String> {
    if original.len() != control.len() || recipe.file.volatile.is_empty() {
        return None;
    }
    let secs = crate::verify::sections(original).ok()?;
    let diffs: Vec<usize> = original
        .iter()
        .zip(control)
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, _)| i)
        .collect();
    if diffs.is_empty() {
        return None;
    }
    let mut hit = Vec::new();
    for v in &recipe.file.volatile {
        let Some(s) = secs.iter().find(|s| s.name == v.section) else {
            continue;
        };
        let Some(lo) = s.start.checked_add(v.offset as usize) else {
            continue;
        };
        let Some(hi) = lo.checked_add(usize::from(v.width)) else {
            continue;
        };
        if hi > s.end - 4 {
            continue;
        }
        let range = lo..hi;
        if diffs.iter().any(|i| range.contains(i)) {
            hit.push((v, range, (s.end - 4)..s.end));
        }
    }
    if hit.is_empty() {
        return None;
    }
    let all_explained = diffs.iter().all(|i| {
        hit.iter()
            .any(|(_, r, sum)| r.contains(i) || sum.contains(i))
    });
    if !all_explained {
        return None;
    }
    let names = hit
        .iter()
        .map(|(v, _, _)| format!("{} ({}+{:#x})", v.name, v.section, v.offset))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!("only the file's {names} and its checksum differ"))
}

// ---- sessions (design 3C) ----

/// One verified change of a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub run_id: String,
    pub field: String,
    pub label: String,
    pub unit: String,
    pub old: u64,
    pub new: u64,
    #[serde(default)]
    pub dependents: Vec<GuiChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub recipe: String,
    pub original_path: PathBuf,
    pub original_sha256: String,
    /// The one session file next to the original, and the sha256 VMMate last wrote.
    pub output_path: PathBuf,
    pub output_sha256: String,
    pub changes: Vec<Change>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

fn sessions_dir(home: &Path) -> PathBuf {
    home.join("recipe-sessions")
}

pub fn load_session(home: &Path, id: &str) -> Result<Session, Failure> {
    if id.is_empty() || id.len() > 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Failure {
            kind: "invalid_argument",
            message: format!("session {id:?} is not a session id"),
            gap: None,
        });
    }
    let p = sessions_dir(home).join(format!("{id}.json"));
    let bytes = std::fs::read(&p).map_err(|_| Failure {
        kind: "not_found",
        message: format!("no session {id}"),
        gap: None,
    })?;
    serde_json::from_slice(&bytes).map_err(|e| Failure {
        kind: "io",
        message: format!("session {id}: {e}"),
        gap: None,
    })
}

/// Record a verified step: a new session for a first change, else the next step.
pub fn save_session(
    home: &Path,
    existing: Option<Session>,
    recipe: &Recipe,
    original: &Ingress,
    out: &Egress,
    change: Change,
) -> Result<Session, Failure> {
    let now = crate::run::now_ms();
    let mut s = existing.unwrap_or_else(|| Session {
        id: crate::env::new_id(),
        recipe: recipe.name.clone(),
        original_path: original.path.clone(),
        original_sha256: original.sha256.clone(),
        output_path: out.path.clone(),
        output_sha256: String::new(),
        changes: vec![],
        created_ms: now,
        updated_ms: now,
    });
    s.output_sha256 = out.sha256.clone();
    s.updated_ms = now;
    s.changes.push(change);
    let dir = sessions_dir(home);
    let io = |e: String| Failure {
        kind: "io",
        message: e,
        gap: None,
    };
    std::fs::create_dir_all(&dir).map_err(|e| io(format!("create {}: {e}", dir.display())))?;
    crate::policy::write_durable(
        &dir.join(format!("{}.json", s.id)),
        serde_json::to_string_pretty(&s)
            .unwrap_or_default()
            .as_bytes(),
    )
    .map_err(|e| io(e.to_string()))?;
    Ok(s)
}

// ---- run folders ----

/// `YYYYMMDD-HHMMSS` in local time (file names, design 3C).
pub fn local_stamp(ms: u64) -> String {
    let t = (ms / 1000) as libc::time_t;
    // SAFETY: tm is plain data; localtime_r fills it from a valid time_t.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `t` and `tm` are locals; localtime_r is thread-safe
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Design 7B: recipe run folders older than 30 days are removed, keeping the newest 10.
/// Only `recipe-*` folders; app run records are not touched.
pub fn prune(runs_root: &Path, now_ms: u64) -> usize {
    prune_inputs(runs_root, now_ms);
    let Ok(rd) = std::fs::read_dir(runs_root) else {
        return 0;
    };
    let mut dirs: Vec<(u64, PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("recipe-"))
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            let t = m
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?;
            m.is_dir().then(|| (t.as_millis() as u64, e.path()))
        })
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    let mut removed = 0;
    for (t, p) in dirs.into_iter().skip(KEEP_RUNS) {
        if now_ms.saturating_sub(t) > MAX_AGE_MS && std::fs::remove_dir_all(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The process running a recipe run, in its directory (`OWNER_FILE`): pid and start time.
pub const OWNER_FILE: &str = "owner.json";
/// The copy of the person's file a run installs into its forks.
pub const INPUT_FILE: &str = "input.dat";
/// A run without an owner record whose input copy is this old is over.
const ORPHAN_INPUT_AGE_MS: u64 = 24 * 3600 * 1000;

/// Record this process as the owner of the run in `run_dir` (fix-ctl, review C1).
pub fn write_owner(run_dir: &Path) -> std::io::Result<()> {
    let me = std::process::id() as i32;
    let start = crate::run::process_start(me).unwrap_or((0, 0));
    std::fs::write(
        run_dir.join(OWNER_FILE),
        json!({"pid": me, "start": [start.0, start.1]}).to_string(),
    )
}

/// The run's owner is still running: its recorded pid with its recorded start time.
fn owner_alive(run_dir: &Path) -> Option<bool> {
    let b = std::fs::read(run_dir.join(OWNER_FILE)).ok()?;
    if b.len() > 4096 {
        return Some(false);
    }
    let v: Value = serde_json::from_slice(&b).ok()?;
    let pid = v["pid"].as_i64().and_then(|p| i32::try_from(p).ok())?;
    let start = (v["start"][0].as_u64()?, v["start"][1].as_u64()?);
    Some(crate::run::process_start(pid) == Some(start))
}

/// Remove every regular file named `input.*` directly inside a dead run's folder (runs whose
/// controller died before the run's end removed them, or finished runs): runs with `run.json`,
/// runs whose owner is gone, or, without an owner record, files older than a day. A run still
/// going (its owner alive) keeps its copy. Returns how many were removed.
pub fn prune_inputs(runs_root: &Path, now_ms: u64) -> usize {
    let Ok(rd) = std::fs::read_dir(runs_root) else {
        return 0;
    };
    let mut n = 0;
    for e in rd.flatten() {
        if !e.file_name().to_string_lossy().starts_with("recipe-") {
            continue;
        }
        let dir = e.path();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let inputs: Vec<(PathBuf, std::fs::Metadata)> = entries
            .flatten()
            .filter_map(|fe| {
                let name = fe.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with("input.") || name.len() <= "input.".len() {
                    return None;
                }
                let path = fe.path();
                let m = std::fs::symlink_metadata(&path).ok()?;
                m.is_file().then_some((path, m))
            })
            .collect();
        if inputs.is_empty() {
            continue;
        }
        let finished = dir.join("run.json").exists();
        let owner = if finished { None } else { owner_alive(&dir) };
        if !finished && owner == Some(true) {
            continue;
        }
        for (input, m) in inputs {
            if !finished && owner.is_none() {
                let t = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis() as u64);
                if now_ms.saturating_sub(t) < ORPHAN_INPUT_AGE_MS {
                    continue;
                }
            }
            if std::fs::remove_file(&input).is_ok() {
                n += 1;
            }
        }
    }
    n
}

/// macOS ProductVersion, from SystemVersion.plist.
pub fn macos_version() -> String {
    let text = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist")
        .unwrap_or_default();
    text.split("<key>ProductVersion</key>")
        .nth(1)
        .and_then(|r| r.split("<string>").nth(1))
        .and_then(|r| r.split("</string>").next())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Find the session whose file is `output`; it must still have `sha256` (what VMMate
/// wrote), else the session file was changed outside VMMate.
pub fn session_for_output(
    home: &Path,
    output: &Path,
    sha256: &str,
) -> crate::error::Result<String> {
    use crate::error::Error;
    let want = std::fs::canonicalize(output).unwrap_or_else(|_| output.to_path_buf());
    let rd = std::fs::read_dir(sessions_dir(home))
        .map_err(|_| Error::NotFound(format!("no session for {}", output.display())))?;
    let mut found: Option<Session> = None;
    for e in rd.flatten() {
        let Ok(bytes) = std::fs::read(e.path()) else {
            continue;
        };
        let Ok(s) = serde_json::from_slice::<Session>(&bytes) else {
            continue;
        };
        let p = std::fs::canonicalize(&s.output_path).unwrap_or_else(|_| s.output_path.clone());
        if p == want && found.as_ref().is_none_or(|f| f.updated_ms < s.updated_ms) {
            found = Some(s);
        }
    }
    let s = found.ok_or_else(|| Error::NotFound(format!("no session for {}", output.display())))?;
    if s.output_sha256 != sha256 {
        return Err(Error::InvalidArgument(format!(
            "{} no longer has the sha256 VMMate wrote; start a new change from your original",
            output.display()
        )));
    }
    Ok(s.id)
}

/// `recipe check --file` (JSON lines when stdout is not a terminal): the device/model and
/// each field with its range and current value, or `{"error":{kind,message}}`.
pub fn check_json(inspect: &Value, recipe: &Recipe) -> Value {
    if inspect["supported"] != true {
        return json!({"error": {"kind": inspect["kind"], "message": inspect["message"]}});
    }
    let fields: Vec<Value> = recipe
        .fields
        .iter()
        .map(|(key, f)| {
            let mut deps: Vec<&str> = f
                .dependents
                .iter()
                .filter_map(|d| d.gui_label.as_deref())
                .collect();
            deps.dedup();
            let fi = &inspect["fields"][key];
            json!({
                "key": key, "label": f.label, "unit": f.unit, "min": f.min, "max": f.max,
                "decimals": 0, "current": fi["value"], "dependents": deps,
            })
        })
        .collect();
    json!({
        "device": {"model": inspect["device"].as_str().unwrap_or("").split(" (").next()},
        "model": inspect["model"].to_string(),
        "fields": fields,
    })
}

/// JSON lines when stdout is not a terminal: the change, dependents, proof, file and session
/// changes; or `{"error":{kind,message,run_id,gap_report}}`.
pub fn summary_result(v: &Value) -> Value {
    if v["verified"] != true {
        return json!({"error": {
            "kind": v["kind"], "message": v["message"], "run_id": v["run_id"], "gap_report": v["gap"],
        }});
    }
    let unit = v["change"]["unit"].as_str().unwrap_or("");
    let num = |x: &Value| match x {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => String::new(),
    };
    let target = json!({"label": v["change"]["label"], "old": num(&v["change"]["old"]), "new": num(&v["change"]["new"]), "unit": unit});
    let dependents: Vec<Value> = v["dependents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["source"] == "gui")
        .map(|d| json!({"label": d["label"], "old": d["old"], "new": d["new"]}))
        .collect();
    let session_changes: Vec<Value> = v["session"]["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| json!({"label": c["label"], "old": num(&c["old"]), "new": num(&c["new"]), "unit": c["unit"]}))
        .collect();
    let settings_checked = v["settings_checked"].clone();
    json!({
        "run_id": v["run_id"],
        "target": target,
        "dependents": dependents,
        "settings_checked": settings_checked,
        "file_check": v["checks"]["rule1"] == "pass" && v["checks"]["rule2"] == "pass",
        "output": v["output"]["path"],
        "output_sha256": v["output"]["sha256"],
        "timings_ms": v["timings_ms"],
        "session_changes": session_changes,
        "session_id": v["session"]["id"],
    })
}

/// The result as text for the terminal: the display lines, then the details.
pub fn render_text(v: &Value) -> String {
    let mut out = String::new();
    for l in v["display"].as_array().into_iter().flatten() {
        let text = l["text"].as_str().unwrap_or("");
        match l["role"].as_str().unwrap_or("") {
            "headline" => out.push_str(&format!("{text}\n")),
            "file" => out.push_str(&format!("  {}\n", l["path"].as_str().unwrap_or(text))),
            "details" => out.push_str(&format!("  details: {text}\n")),
            "action" => out.push_str(&format!("  next: {text}\n")),
            _ => out.push_str(&format!("  {text}\n")),
        }
    }
    if let Some(g) = v.get("gap").filter(|g| !g.is_null()) {
        out.push_str(&format!(
            "  gap: {} step {}/{} ({}): {} [{}]\n",
            g["phase"].as_str().unwrap_or(""),
            g["step"],
            g["of"],
            g["action"].as_str().unwrap_or(""),
            g["message"].as_str().unwrap_or(""),
            g["kind"].as_str().unwrap_or("")
        ));
        for w in g["windows"].as_array().into_iter().flatten() {
            out.push_str(&format!("    window: {}\n", w.as_str().unwrap_or("")));
        }
    }
    if let Some(s) = v.get("session").filter(|s| !s.is_null()) {
        out.push_str(&format!(
            "  session {} ({} change(s)); continue with --session {}\n",
            s["id"].as_str().unwrap_or(""),
            s["steps"],
            s["id"].as_str().unwrap_or("")
        ));
    }
    out.push_str(&format!(
        "  run {} in {:.1} s (runs/{}/run.json)\n",
        v["run_id"].as_str().unwrap_or(""),
        v["s2_ms"].as_f64().unwrap_or(0.0) / 1000.0,
        v["run_id"].as_str().unwrap_or("")
    ));
    out
}

#[allow(
    dead_code,
    reason = "never called: a compile-time check that Gap stays serializable"
)]
fn _gap_is_serializable(g: &Gap) -> Value {
    json!(g)
}
