//! Recipes: a saved, versioned way to do one job in a Windows app, replayed with no LLM in
//! the loop.
//!
//! A recipe is a TOML file (`recipes/<name>.toml`) read into typed structs, every table
//! `deny_unknown_fields`, with a `schema` this VMMate must understand and a `version` that
//! is bumped whenever its steps, byte map or dependents change:
//! - `[app]`: the app identity (installer pin id, base, exe path and sha256);
//! - `[file]`: the user file the recipe edits and how it is saved (`close_write`);
//! - `[windows.*]`: the windows the steps expect (and the ones that mean failure);
//! - `[steps.*]`: the flow, written with VMMate's own tools (`launch`, `wait_window`,
//!   `find`, `controls`, `menu`, `set_text`, `click`, `key`, `get_text`, `close`) plus
//!   `read_settings` (the GUI read set);
//! - `[[fingerprints]]` and `[fields.*]`: the typed parameters with their ranges, byte map
//!   and declared dependents (what `verify.rs` checks).
//!
//! The runner (`runner.rs`) replays it: control and edited sessions in two forks, a reopen
//! of the edited result in a third fork, the GUI and file checks, then egress. `record.rs`
//! writes run.json (no file bytes, no private values) and the ordered result for JSON lines,
//! the CLI and the MCP tool.

pub mod control_cache;
pub mod record;
pub mod runner;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::verify::{Field, FileMap, Fingerprint};

/// The recipe format this VMMate reads. A newer recipe is refused, never half-read.
pub const SCHEMA: u32 = 1;

/// Longest recipe file accepted.
const MAX_RECIPE_BYTES: u64 = 256 << 10;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub schema: u32,
    pub name: String,
    pub version: u32,
    #[serde(default)]
    pub title: String,
    pub app: App,
    pub file: FileSpec,
    pub windows: BTreeMap<String, WindowSpec>,
    pub steps: Steps,
    pub fingerprints: Vec<Fingerprint>,
    pub fields: BTreeMap<String, Field>,
    /// sha256 of the recipe file's bytes (run.json).
    #[serde(skip)]
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct App {
    pub name: String,
    /// Installer pin id in `fetch.rs` (host-side download, sha256-pinned).
    #[serde(default)]
    pub installer: Option<String>,
    /// Default base the runner forks (overridable per run).
    pub base: String,
    pub exe: String,
    pub exe_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Sections,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveMode {
    /// The app writes the opened file back when it closes.
    CloseWrite,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSpec {
    pub kind: FileKind,
    pub save: SaveMode,
    /// Where the copy is placed inside each fork (`C:\...`).
    pub guest_path: String,
    /// Window-title markers whose following word is redacted (e.g. `"Owner:"`).
    #[serde(default)]
    pub redact_after: Vec<String>,
    /// Values read from the input file that never reach run.json or a gap report.
    #[serde(default)]
    pub private: Vec<Private>,
    /// Ranges the app may refresh on close (e.g. a save timestamp), named if Rule 1 fails.
    #[serde(default)]
    pub volatile: Vec<Volatile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Volatile {
    pub name: String,
    pub section: String,
    pub offset: u32,
    pub width: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Encoding {
    /// u16 little-endian length, then that many ASCII bytes.
    U16LenAscii,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Private {
    pub name: String,
    pub section: String,
    pub offset: u32,
    pub encoding: Encoding,
}

/// A window a step waits for: exact class and/or case-insensitive title substring.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSpec {
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// Seeing it while any step waits stops the run (an error dialog).
    #[serde(default)]
    pub fail: bool,
}

impl WindowSpec {
    pub fn matches(&self, w: &Value) -> bool {
        let class_ok = self.class.as_deref().is_none_or(|c| {
            w["class"]
                .as_str()
                .is_some_and(|x| x.eq_ignore_ascii_case(c))
        });
        let title_ok = self.title.as_deref().is_none_or(|t| {
            w["title"]
                .as_str()
                .is_some_and(|x| x.to_lowercase().contains(&t.to_lowercase()))
        });
        class_ok && title_ok
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Steps {
    /// App start until it is ready for a file.
    pub start: Vec<Step>,
    /// Open the copy; ends with the target field bound.
    pub open: Vec<Step>,
    /// Set the field (edited session only).
    pub edit: Vec<Step>,
    /// Close without an edit (control session).
    pub close: Vec<Step>,
    /// Close after the edit, saving it.
    pub close_edited: Vec<Step>,
    /// The GUI read set (control session before closing, and the reopen).
    pub read: Vec<Step>,
}

/// One step, written with VMMate's tools. `in`/`control` name a binding made earlier;
/// `wait_window` binds its window under the window's name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Launch {
        #[serde(default)]
        ready_ms: Option<u64>,
        /// x64 apps on a native arm64 engine: vmmate's ARM64EC Direct3D (true) or the x86-64
        /// build (false); unset: the controller's choice (the launch tool's `d3d_ec`).
        #[serde(default)]
        d3d_ec: Option<bool>,
    },
    WaitWindow {
        window: String,
        #[serde(default)]
        gone: bool,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Find {
        #[serde(rename = "in")]
        window: String,
        label: String,
        bind: String,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Controls {
        #[serde(rename = "in")]
        window: String,
        #[serde(default)]
        class: Option<String>,
        #[serde(default)]
        ctrl_id: Option<i64>,
        #[serde(default)]
        title: Option<String>,
        bind: String,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Menu {
        #[serde(rename = "in")]
        window: String,
        path: String,
        #[serde(default)]
        sync: Option<bool>,
    },
    SetText {
        control: String,
        text: String,
        #[serde(default)]
        sync: Option<bool>,
    },
    Click {
        control: String,
        #[serde(default)]
        sync: Option<bool>,
    },
    Key {
        control: String,
        key: String,
        #[serde(default)]
        sync: Option<bool>,
    },
    GetText {
        control: String,
        expect: String,
    },
    Close {
        #[serde(rename = "in")]
        window: String,
        #[serde(default)]
        sync: Option<bool>,
    },
    ReadSettings {
        #[serde(rename = "in")]
        window: String,
    },
}

impl Step {
    pub fn tool(&self) -> &'static str {
        match self {
            Step::Launch { .. } => "launch",
            Step::WaitWindow { .. } => "wait_window",
            Step::Find { .. } => "find",
            Step::Controls { .. } => "controls",
            Step::Menu { .. } => "menu",
            Step::SetText { .. } => "set_text",
            Step::Click { .. } => "click",
            Step::Key { .. } => "key",
            Step::GetText { .. } => "get_text",
            Step::Close { .. } => "close",
            Step::ReadSettings { .. } => "read_settings",
        }
    }

    /// Short human description for timings and gap reports ("wait_window main").
    pub fn describe(&self) -> String {
        match self {
            Step::Launch { .. } => "launch".into(),
            Step::WaitWindow { window, gone, .. } => {
                format!("wait_window {window}{}", if *gone { " gone" } else { "" })
            }
            Step::Find { window, label, .. } => format!("find {label:?} in {window}"),
            Step::Controls {
                window,
                class,
                ctrl_id,
                title,
                ..
            } => format!(
                "controls in {window} ({})",
                [
                    class.as_ref().map(|c| format!("class {c}")),
                    ctrl_id.map(|i| format!("id {i}")),
                    title.as_ref().map(|t| format!("title {t:?}")),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(", ")
            ),
            Step::Menu { path, .. } => format!("menu {path:?}"),
            Step::SetText { control, .. } => format!("set_text {control}"),
            Step::Click { control, .. } => format!("click {control}"),
            Step::Key { control, key, .. } => format!("key {key} on {control}"),
            Step::GetText {
                control, expect, ..
            } => format!("get_text {control} (expect {expect})"),
            Step::Close { window, .. } => format!("close {window}"),
            Step::ReadSettings { window } => format!("read_settings {window}"),
        }
    }

    /// Bindings this step reads.
    fn uses(&self) -> Vec<&str> {
        match self {
            Step::Launch { .. } | Step::WaitWindow { .. } => vec![],
            Step::Find { window, .. }
            | Step::Controls { window, .. }
            | Step::Menu { window, .. }
            | Step::Close { window, .. }
            | Step::ReadSettings { window } => vec![window],
            Step::SetText { control, .. }
            | Step::Click { control, .. }
            | Step::Key { control, .. }
            | Step::GetText { control, .. } => vec![control],
        }
    }

    /// Binding this step makes.
    fn binds(&self) -> Option<&str> {
        match self {
            Step::WaitWindow {
                window,
                gone: false,
                ..
            } => Some(window),
            Step::Find { bind, .. } | Step::Controls { bind, .. } => Some(bind),
            _ => None,
        }
    }

    /// Template strings in this step.
    fn templates(&self) -> Vec<&str> {
        match self {
            Step::Find { label, .. } => vec![label],
            Step::SetText { text, .. } => vec![text],
            Step::GetText { expect, .. } => vec![expect],
            Step::Menu { path, .. } => vec![path],
            _ => vec![],
        }
    }
}

/// Which session a step sequence belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Open + read + close with no edit (Rule 1, the GUI "before").
    Control,
    /// Open + edit + close (the output).
    Edited,
    /// The edited output opened in a fresh fork and read (the GUI "after").
    Reopen,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Control => "control",
            Phase::Edited => "edited",
            Phase::Reopen => "reopen",
        }
    }
}

/// Template placeholders a step may use.
pub const PLACEHOLDERS: &[&str] = &["value", "current", "label", "file"];

/// Replace `{name}` placeholders; an unknown one is an error (never sent to the app).
pub fn expand(template: &str, vars: &HashMap<&str, String>) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after.find('}').ok_or_else(|| {
            Error::InvalidArgument(format!("unclosed {{ in recipe text {template:?}"))
        })?;
        let name = &after[..close];
        let v = vars.get(name).ok_or_else(|| {
            Error::InvalidArgument(format!(
                "recipe text {template:?} uses {{{name}}}; known: {}",
                PLACEHOLDERS.join(", ")
            ))
        })?;
        out.push_str(v);
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn bad(m: impl Into<String>) -> Error {
    Error::InvalidArgument(format!("recipe: {}", m.into()))
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl Recipe {
    /// Parse and validate recipe text. `sha256` is the file's hash, kept for run.json.
    pub fn parse(text: &str) -> Result<Recipe> {
        // The schema first, so a newer recipe says so instead of failing on a new key.
        #[derive(Deserialize)]
        struct Head {
            schema: Option<u32>,
        }
        let head: Head = toml::from_str(text).map_err(|e| bad(e.to_string()))?;
        match head.schema {
            Some(SCHEMA) => {}
            Some(n) => {
                return Err(bad(format!(
                    "schema {n} is not one this VMMate reads (it reads schema {SCHEMA}); update VMMate"
                )));
            }
            None => return Err(bad("missing `schema`")),
        }
        let mut r: Recipe = toml::from_str(text).map_err(|e| bad(e.to_string()))?;
        r.sha256 = crate::util::sha256_hex(text.as_bytes());
        r.validate()?;
        Ok(r)
    }

    pub fn load(path: &Path) -> Result<Recipe> {
        use std::io::Read;
        let f = std::fs::File::open(path).map_err(|e| Error::io_path("open recipe", path, e))?;
        let mut text = String::new();
        f.take(MAX_RECIPE_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|e| Error::io_path("read recipe", path, e))?;
        if text.len() as u64 > MAX_RECIPE_BYTES {
            return Err(bad(format!(
                "{} is larger than {MAX_RECIPE_BYTES} bytes",
                path.display()
            )));
        }
        Recipe::parse(&text).map_err(|e| Error::InvalidArgument(format!("{}: {e}", path.display())))
    }

    /// The part the verifier reads.
    pub fn map(&self) -> FileMap {
        FileMap {
            fingerprints: self.fingerprints.clone(),
            fields: self.fields.clone(),
        }
    }

    /// The step sequence of one session.
    pub fn sequence(&self, phase: Phase) -> Vec<&Step> {
        let s = &self.steps;
        let parts: [&[Step]; 4] = match phase {
            Phase::Control => [&s.start, &s.open, &s.read, &s.close],
            Phase::Edited => [&s.start, &s.open, &s.edit, &s.close_edited],
            Phase::Reopen => [&s.start, &s.open, &s.read, &[]],
        };
        parts.into_iter().flatten().collect()
    }

    fn validate(&self) -> Result<()> {
        let name_ok = |s: &str| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        };
        if !name_ok(&self.name) {
            return Err(bad(format!("name {:?} must be [a-z0-9_-]", self.name)));
        }
        if self.version == 0 {
            return Err(bad("version starts at 1"));
        }
        if !is_hex64(&self.app.exe_sha256) {
            return Err(bad("app.exe_sha256 must be 64 lowercase hex digits"));
        }
        crate::engine::openwine::valid_base_name(&self.app.base)
            .map_err(|e| bad(format!("app.base: {e}")))?;
        for (what, p) in [
            ("app.exe", &self.app.exe),
            ("file.guest_path", &self.file.guest_path),
        ] {
            if !p.to_ascii_uppercase().starts_with("C:\\") || p.contains("..") {
                return Err(bad(format!(
                    "{what} must be an absolute C:\\ path, got {p:?}"
                )));
            }
        }
        if let Some(id) = &self.app.installer
            && crate::fetch::known(id).is_none()
        {
            return Err(bad(format!(
                "app.installer {id:?} is not a known installer pin"
            )));
        }
        if self.fingerprints.is_empty() {
            return Err(bad("at least one [[fingerprints]] entry is required"));
        }
        if self.fields.is_empty() {
            return Err(bad("at least one [fields.*] entry is required"));
        }
        for (name, f) in &self.fields {
            if !name_ok(name) {
                return Err(bad(format!("field name {name:?} must be [a-z0-9_-]")));
            }
            let ty_max = match f.ty {
                crate::verify::FieldType::U16 => i64::from(u16::MAX),
            };
            if f.min < 0 || f.max > ty_max || f.min > f.max {
                return Err(bad(format!(
                    "field {name}: range {}..={} does not fit its type (0..={ty_max})",
                    f.min, f.max
                )));
            }
            for d in &f.dependents {
                if d.name.is_empty() {
                    return Err(bad(format!("field {name}: a dependent has no name")));
                }
            }
        }
        for (name, w) in &self.windows {
            if w.class.is_none() && w.title.is_none() {
                return Err(bad(format!("window {name} needs a class and/or a title")));
            }
        }
        for p in &self.file.private {
            if p.name.is_empty() {
                return Err(bad("a [[file.private]] entry has no name"));
            }
        }
        for v in &self.file.volatile {
            if v.name.is_empty() {
                return Err(bad("a [[file.volatile]] entry has no name"));
            }
            if v.section.is_empty() {
                return Err(bad(format!("volatile {:?}: section is empty", v.name)));
            }
            if v.width == 0 || v.width > 8 {
                return Err(bad(format!(
                    "volatile {:?}: width {} must be 1..=8",
                    v.name, v.width
                )));
            }
        }
        for phase in [Phase::Control, Phase::Edited, Phase::Reopen] {
            self.validate_sequence(phase)?;
        }
        Ok(())
    }

    /// Every binding is made before it is used, windows exist, templates and keys are
    /// known, the app is launched first and only once, and reads happen where they must.
    fn validate_sequence(&self, phase: Phase) -> Result<()> {
        let seq = self.sequence(phase);
        let at = |i: usize, s: &Step| format!("{} step {} ({})", phase.name(), i + 1, s.describe());
        if !matches!(seq.first(), Some(Step::Launch { .. })) {
            return Err(bad("[[steps.start]] must begin with a launch step"));
        }
        let mut bound: Vec<&str> = Vec::new();
        let mut reads = 0;
        let vars: HashMap<&str, String> =
            PLACEHOLDERS.iter().map(|p| (*p, String::new())).collect();
        for (i, s) in seq.iter().enumerate() {
            if i > 0 && matches!(s, Step::Launch { .. }) {
                return Err(bad(format!("{}: only one launch per session", at(i, s))));
            }
            for u in s.uses() {
                if !bound.contains(&u) {
                    return Err(bad(format!(
                        "{}: `{u}` is not bound by an earlier step",
                        at(i, s)
                    )));
                }
            }
            if let Step::WaitWindow { window, .. } = s {
                match self.windows.get(window.as_str()) {
                    None => return Err(bad(format!("{}: no [windows.{window}]", at(i, s)))),
                    Some(w) if w.fail => {
                        return Err(bad(format!(
                            "{}: [windows.{window}] is a failure window",
                            at(i, s)
                        )));
                    }
                    Some(_) => {}
                }
            }
            if let Step::Key { key, .. } = s {
                crate::mcp::keys::parse(key).map_err(|e| bad(format!("{}: {e}", at(i, s))))?;
            }
            if let Step::Controls {
                class,
                ctrl_id,
                title,
                ..
            } = s
                && class.is_none()
                && ctrl_id.is_none()
                && title.is_none()
            {
                return Err(bad(format!("{}: needs class, ctrl_id or title", at(i, s))));
            }
            for t in s.templates() {
                expand(t, &vars).map_err(|e| bad(format!("{}: {e}", at(i, s))))?;
            }
            if matches!(s, Step::ReadSettings { .. }) {
                reads += 1;
            }
            if let Some(b) = s.binds() {
                bound.push(b);
            }
        }
        let want_reads = usize::from(phase != Phase::Edited);
        if reads != want_reads {
            return Err(bad(format!(
                "the {} session must read the settings {want_reads} time(s), found {reads} ([[steps.read]])",
                phase.name()
            )));
        }
        if phase != Phase::Edited && !self.steps.edit.is_empty() && self.steps.read.is_empty() {
            return Err(bad("[[steps.read]] is required"));
        }
        if !bound.contains(&"field") {
            return Err(bad("[[steps.open]] must bind `field` (the target field)"));
        }
        Ok(())
    }

    /// A field and a value checked against its type and range before anything runs.
    pub fn check_value(
        &self,
        field: &str,
        value: i64,
    ) -> std::result::Result<&Field, crate::verify::VerifyError> {
        crate::verify::check_value(&self.map(), field, value)?;
        self.fields
            .get(field)
            .ok_or_else(|| crate::verify::VerifyError::UnknownField(field.into()))
    }
}

/// Where recipes are looked up, in order: `VMMATE_RECIPES`, `<home>/recipes`, the app
/// bundle (`../Resources/recipes` next to the binary), and the dev tree.
pub fn search_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os("VMMATE_RECIPES") {
        dirs.push(PathBuf::from(d));
    }
    dirs.push(home.join("recipes"));
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin) = exe.parent()
    {
        dirs.push(bin.join("../Resources/recipes"));
        dirs.push(bin.join("recipes"));
        dirs.push(bin.join("../../recipes"));
    }
    dirs
}

/// A recipe by name (`my-recipe`) or by path (`*.toml`).
pub fn find(home: &Path, name: &str) -> Result<PathBuf> {
    if name.ends_with(".toml") {
        return Ok(PathBuf::from(name));
    }
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(Error::InvalidArgument(format!(
            "recipe name {name:?} must be [a-z0-9_-]"
        )));
    }
    let dirs = search_dirs(home);
    dirs.iter()
        .map(|d| d.join(format!("{name}.toml")))
        .find(|p| p.is_file())
        .ok_or_else(|| {
            Error::NotFound(format!(
                "no recipe {name:?} in {}",
                dirs.iter()
                    .map(|d| d.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })
}

// ---- cancellation (design 7A / D15) ----

/// Set by SIGINT in the CLI.
static SIGINT: AtomicBool = AtomicBool::new(false);

/// A run's cancel switch. Cancelling kills and destroys the run's environments and writes
/// nothing next to the original.
#[derive(Debug, Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    sigint: bool,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Also cancelled by Ctrl-C or SIGTERM (installs the handlers).
    pub fn with_sigint() -> Self {
        extern "C" fn on_signal(_: libc::c_int) {
            SIGINT.store(true, Ordering::SeqCst);
        }
        for sig in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
            unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
        }
        Self {
            flag: Arc::default(),
            sigint: true,
        }
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst) || (self.sigint && SIGINT.load(Ordering::SeqCst))
    }
}

/// Recipe runs started by MCP calls, by JSON-RPC request id, for `notifications/cancelled`.
fn mcp_runs() -> &'static Mutex<HashMap<String, Cancel>> {
    static RUNS: OnceLock<Mutex<HashMap<String, Cancel>>> = OnceLock::new();
    RUNS.get_or_init(Mutex::default)
}

thread_local! {
    /// The JSON-RPC id of the tools/call this thread is serving (set by `mcp::handle`).
    static REQUEST: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` as the handler of request `id` (so a recipe run in it can be cancelled).
pub fn with_request<T>(id: &Value, f: impl FnOnce() -> T) -> T {
    REQUEST.with(|r| *r.borrow_mut() = Some(id.to_string()));
    let out = f();
    REQUEST.with(|r| *r.borrow_mut() = None);
    out
}

/// MCP `notifications/cancelled`: cancel the recipe run serving that request, if any.
pub fn cancel_request(id: &Value) -> bool {
    let runs = mcp_runs().lock().unwrap_or_else(|e| e.into_inner());
    match runs.get(&id.to_string()) {
        Some(c) => {
            c.cancel();
            true
        }
        None => false,
    }
}

// ---- entry points: MCP tool and CLI ----

/// The runtime as the runner's host: tools through `mcp::dispatch`, so the recipe drives the
/// app exactly as an agent would.
impl runner::Host for crate::runtime::Runtime {
    fn call(&self, tool: &str, args: Value) -> Result<Value> {
        // a recipe fork: ephemeral, owned by this controller (`env_create_ephemeral`; not an
        // MCP argument, so an agent cannot ask for it)
        if tool == "env_create" && args["ephemeral"] == Value::Bool(true) {
            let base = args["base"].as_str().ok_or_else(|| {
                crate::error::Error::InvalidArgument("env_create: no base".into())
            })?;
            return self.env_create_ephemeral(base);
        }
        crate::mcp::dispatch(self, tool, &args).map(|o| o.json)
    }

    fn base_file(&self, base: &str, dos: &str) -> Result<PathBuf> {
        crate::engine::dos_to_host(&self.base_dir(base)?, dos)
    }

    fn engine(&self) -> Value {
        self.engine_info()
    }

    fn prepare(&self) {
        // The sandbox self-test the first spawn waits for (~0.12 s), while the forks are made.
        let _ = crate::policy::require_selftest(&self.home().join("tmp"));
    }

    fn set_up_base(
        &self,
        installer: &str,
        base: &str,
        cancel: &Cancel,
        progress: &(dyn Fn(Value) + Sync),
    ) -> std::result::Result<Value, runner::Failure> {
        let spec = crate::setup::app(installer).ok_or_else(|| {
            runner::Failure::new(
                "not_found",
                format!("base {base} is missing and VMMate has no setup for {installer}"),
            )
        })?;
        let home = crate::default_home();
        let opts = crate::setup::Options {
            base: crate::setup::DEFAULT_WINDOWS_BASE.to_string(),
            name: base.to_string(),
            hand_off: false,
            manual: false,
            allow_pending_pin: false,
            verify: true,
            agent: self.serves_agent(),
            evidence: Some(home.join("setup").join(format!(
                "{installer}-{}",
                record::local_stamp(crate::run::now_ms())
            ))),
            home,
        };
        crate::setup::run_app(self, spec, &opts, cancel, progress)
            .map_err(|f| runner::Failure::new(crate::setup::static_kind(&f.kind), f.message))
    }

    fn check_person_default_base(&self, base: &str) -> Result<()> {
        crate::runtime::Runtime::check_person_default_base(self, base)
    }
}

/// Arguments of `recipe_run` (MCP) and `vmmate recipe run` (CLI).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunArgs {
    pub recipe: String,
    pub file: PathBuf,
    pub field: String,
    pub value: i64,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    /// A session addressed by its file and the sha256 vmmate wrote.
    #[serde(default)]
    pub session_output: Option<PathBuf>,
    #[serde(default)]
    pub session_sha256: Option<String>,
}

/// Run a recipe from parsed arguments; the result JSON (ordered `display` first) and
/// whether it verified.
pub fn run_with(
    host: &dyn runner::Host,
    home: &Path,
    args: &RunArgs,
    cancel: &Cancel,
    progress: Option<&runner::Progress<'_>>,
) -> Result<(Value, bool)> {
    run_pinned(host, home, args, cancel, progress, None)
}

/// [`run_with`], reading the user's file only if it is still the object `pinned` names.
fn run_pinned(
    host: &dyn runner::Host,
    home: &Path,
    args: &RunArgs,
    cancel: &Cancel,
    progress: Option<&runner::Progress<'_>>,
    pinned: Option<(u64, u64)>,
) -> Result<(Value, bool)> {
    let path = find(home, &args.recipe)?;
    let recipe = Recipe::load(&path)?;
    if args.base.is_none() {
        host.check_person_default_base(&recipe.app.base)?;
    }
    let session = match (&args.session, &args.session_output, &args.session_sha256) {
        (Some(id), None, None) => Some(id.clone()),
        (None, Some(out), Some(sha)) => Some(record::session_for_output(home, out, sha)?),
        (None, None, None) => None,
        _ => {
            return Err(Error::InvalidArgument(
                "give a session id, or the session file and its sha256 together".into(),
            ));
        }
    };
    let req = runner::Request {
        recipe: &recipe,
        file: args.file.clone(),
        field: args.field.clone(),
        value: args.value,
        base: args.base.clone(),
        session,
        pinned,
        progress,
    };
    let out = runner::run(host, home, &req, cancel);
    Ok((out.result, out.verified))
}

/// MCP `recipe_run`: a recipe run as one tool call. A failed verification is a normal
/// result (`verified: false` with the reason and the gap report), not a tool error.
pub fn mcp_tool(rt: &crate::runtime::Runtime, a: &Value) -> Result<Value> {
    let args: RunArgs = serde_json::from_value(a.clone())
        .map_err(|e| Error::InvalidArgument(format!("recipe_run: {e}")))?;
    let mut pinned = None;
    if rt.serves_agent() {
        // An agent names recipes, not files: no arbitrary .toml read by the controller.
        if args.recipe.ends_with(".toml") || args.recipe.contains('/') {
            return Err(Error::InvalidArgument(
                "recipe_run takes a recipe name (e.g. my-recipe), not a path".into(),
            ));
        }
        // The user's file is read and the verified copy written next to it: both only inside
        // a source the user shared with outputs.
        let store = crate::grants::Store::new(rt.home());
        let (fd, _) = store.open_for_agent(&args.file, true)?;
        pinned = Some(crate::grants::fd_id(&fd)?);
        if let Some(out) = &args.session_output {
            store.agent_pregate(out, true)?;
        }
        // A session continues from files an earlier run (perhaps the person's own) read and
        // wrote: the original and the session copy must be inside such a source too.
        let home = crate::default_home();
        let session = match (&args.session, &args.session_output, &args.session_sha256) {
            (Some(id), None, None) => Some(id.clone()),
            (None, Some(out), Some(sha)) => Some(record::session_for_output(&home, out, sha)?),
            _ => None,
        };
        if let Some(id) = session {
            let s = record::load_session(&home, &id).map_err(|f| Error::NotFound(f.message))?;
            for p in [&s.original_path, &s.output_path] {
                store.open_for_agent(p, true)?;
            }
        }
    }
    let cancel = Cancel::new();
    let key = REQUEST.with(|r| r.borrow().clone());
    if let Some(k) = &key {
        mcp_runs()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(k.clone(), cancel.clone());
    }
    let out = run_pinned(rt, &crate::default_home(), &args, &cancel, None, pinned);
    if let Some(k) = &key {
        mcp_runs()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(k);
    }
    out.map(|(v, _)| v)
}

/// JSON schema of `recipe_run` (the MCP catalogue).
pub fn tool_schema() -> Value {
    json!({
        "name": "recipe_run",
        "description": "Run a saved recipe: change one setting in a copy of a user's file with a Windows app, then verify it before anything is written. A saved recipe opens a copy of the file in the app in two forks of the recipe's base (a control close with no edit, and the edited close), reopens the edited result in a fresh fork and reads every setting on the page before vs after, then checks the file: Rule 1 (the control close is byte-identical to the original), Rule 2 (only the target's bits and its declared dependents changed, each to its expected value) and the file fingerprint. Only then is the verified copy written next to the original as <name>.vmmate-<YYYYMMDD-HHMMSS>.<ext> (never overwriting; the original is never modified and is re-checked before the write). Nothing is uploaded anywhere. The result lists `display` in the order to show it (headline, expected adjustments, proof, file, reassurance), verdicts, per-phase timings and, on failure, the reason and a gap report; every run writes ~/.vmmate/runs/recipe-<id>/run.json (hashes only, never file bytes or private values). `session` continues a multi-change session from its last verified copy. Cancel the MCP request to stop at once: the forks are killed and nothing is written.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "recipe": {"type": "string", "description": "Recipe name (e.g. my-recipe) or a path to a .toml recipe"},
                "file": {"type": "string", "description": "Absolute path of the user's file on this Mac; read once, never modified"},
                "field": {"type": "string", "description": "Field to change, as named in the recipe"},
                "value": {"type": "integer", "description": "New value, checked against the field's type and range before anything runs"},
                "base": {"type": "string", "description": "Base to fork instead of the recipe's (app.base)"},
                "session": {"type": "string", "description": "Session id from an earlier result: apply this change to that session's verified copy and replace it (only if it still has the sha256 VMMate wrote)"},
            },
            "required": ["recipe", "file", "field", "value"],
            "additionalProperties": false,
        },
    })
}

const CLI_USAGE: &str = "\
USAGE:
  vmmate recipe run <recipe> --file <file> --field <field> --value <n> [--base <base>] [--session <id>] [--json]
  vmmate recipe inspect <recipe> --file <file>
  vmmate recipe check <recipe>

<recipe> is a name (e.g. my-recipe) looked up in $VMMATE_RECIPES, ~/.vmmate/recipes,
next to the binary and in the dev tree, or a path to a .toml file. VMMate ships no built-in recipes.
Ctrl-C cancels a run at once: its environments are killed and nothing is written next to your file.";

/// Positional name, `--flag value` pairs, and `--json`.
type Flags = (Option<String>, HashMap<String, String>, bool);

fn take_flags(args: &[String]) -> std::result::Result<Flags, String> {
    let mut positional = None;
    let mut flags = HashMap::new();
    let mut json_out = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => json_out = true,
            f if f.starts_with("--") => {
                let v = it.next().ok_or_else(|| format!("{f} needs a value"))?;
                if flags.insert(f[2..].to_string(), v.clone()).is_some() {
                    return Err(format!("{f} given twice"));
                }
            }
            p if positional.is_none() => positional = Some(p.to_string()),
            p => return Err(format!("unexpected argument {p:?}")),
        }
    }
    Ok((positional, flags, json_out))
}

/// `vmmate recipe ...`. Returns the process exit code: 0 verified / ok, 1 failed or
/// refused, 2 usage.
pub fn cli(args: &[String], open: impl FnOnce() -> Result<crate::runtime::Runtime>) -> u8 {
    let home = crate::default_home();
    let usage = |m: &str| {
        eprintln!("vmmate recipe: {m}\n{CLI_USAGE}");
        2
    };
    let Some(cmd) = args.first() else {
        return usage("missing command");
    };
    let (name, mut flags, json_out) = match take_flags(&args[1..]) {
        Ok(v) => v,
        Err(e) => return usage(&e),
    };
    let Some(name) = name else {
        return usage("missing <recipe>");
    };
    let load = || find(&home, &name).and_then(|p| Recipe::load(&p));
    match cmd.as_str() {
        "check" if flags.contains_key("file") => {
            let file = flags.remove("file").unwrap_or_default();
            let v = match load() {
                Ok(r) => record::check_json(&runner::inspect(&r, Path::new(&file)), &r),
                Err(e) => json!({"error": {"kind": e.kind(), "message": e.to_string()}}),
            };
            println!("{v}");
            if v.get("error").is_some() { 1 } else { 0 }
        }
        "check" => match load() {
            Ok(r) => {
                println!(
                    "{}",
                    json!({"recipe": r.name, "version": r.version, "schema": r.schema, "sha256": r.sha256, "fields": r.fields.keys().collect::<Vec<_>>(), "ok": true})
                );
                0
            }
            Err(e) => {
                eprintln!("vmmate recipe: {e}");
                1
            }
        },
        "inspect" => {
            let Some(file) = flags.remove("file") else {
                return usage("inspect needs --file");
            };
            match load().map(|r| runner::inspect(&r, Path::new(&file))) {
                Ok(v) => {
                    let ok = v["supported"] == true;
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    if ok { 0 } else { 1 }
                }
                Err(e) => {
                    eprintln!("vmmate recipe: {e}");
                    1
                }
            }
        }
        "run" => {
            let (Some(file), Some(field), Some(value)) = (
                flags.remove("file"),
                flags.remove("field"),
                flags.remove("value"),
            ) else {
                return usage("run needs --file, --field and --value");
            };
            let Ok(value) = value.trim().parse::<i64>() else {
                return usage(&format!("--value {value:?} is not a whole number"));
            };
            let run_args = RunArgs {
                recipe: name.clone(),
                file: PathBuf::from(file),
                field,
                value,
                base: flags.remove("base"),
                session: flags.remove("session"),
                session_output: flags.remove("session-output").map(PathBuf::from),
                session_sha256: flags.remove("session-sha256"),
            };
            if let Some(k) = flags.keys().next() {
                return usage(&format!("unknown flag --{k}"));
            }
            let rt = match open() {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("vmmate: {e}");
                    return 1;
                }
            };
            // Not a terminal and no --json: JSON lines when stdout is not a terminal
            // (progress steps, then the summary result).
            // SAFETY: isatty only inspects the descriptor.
            let lines = !json_out && unsafe { libc::isatty(1) } == 0;
            let progress = |step: &str, n: Option<usize>| {
                let mut v = json!({"step": step});
                if let Some(n) = n {
                    v["settings"] = json!(n);
                }
                println!("{v}");
            };
            let progress: Option<&runner::Progress<'_>> =
                if lines { Some(&progress) } else { None };
            match run_with(&rt, &home, &run_args, &Cancel::with_sigint(), progress) {
                Ok((v, verified)) => {
                    if lines {
                        println!("{}", record::summary_result(&v));
                    } else if json_out {
                        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    } else {
                        print!("{}", record::render_text(&v));
                    }
                    if verified { 0 } else { 1 }
                }
                Err(e) => {
                    if lines {
                        println!(
                            "{}",
                            json!({"error": {"kind": e.kind(), "message": e.to_string(), "run_id": null}})
                        );
                    } else if json_out {
                        println!(
                            "{}",
                            json!({"verified": false, "error": crate::mcp::error_json(&e)})
                        );
                    } else {
                        eprintln!("vmmate recipe: {e}");
                    }
                    1
                }
            }
        }
        other => usage(&format!("unknown command {other:?}")),
    }
}

#[cfg(test)]
mod tests;
