//! vmmate's MCP launcher for the agent catalogs (block AC1, docs/agents/catalogs.md).
//!
//! Catalogs that need a self-contained server (an MCP Bundle, a registry package) start this small
//! binary instead of the app's CLI. It finds the installed app, checks it, and execs
//! `Contents/MacOS/vmmate mcp` with stdio inherited, so after the exec the client talks to the real
//! server on the same pipes: no relay, no copy, no extra hop per call. With no usable app it stays
//! up as a minimal JSON-RPC peer that answers every request with an error naming the download page,
//! so the person sees why in their agent instead of a server that died at start.
//!
//! On macOS the bundle's code signature is verified (`/usr/bin/codesign --verify --strict` against
//! [catalog::REQUIREMENT]: vmmate's bundle id, a Developer ID certificate, the team) before the exec.
//! Only a build with the off-by-default cargo feature `test-hooks` (tests/exec.rs) skips that and
//! honours [APP_VAR]; `scripts/agent-catalogs.py --launcher` refuses such a build. No network, no
//! self-update, no signing here: the release pipeline signs the launcher.

pub mod catalog;

use std::ffi::OsString;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// Feature `test-hooks` only: one app bundle to use instead of the standard places. When set and non-empty
/// it is the only candidate, so a wrong value fails loudly instead of falling back.
pub const APP_VAR: &str = "VMMATE_APP";

/// The largest Info.plist read (bytes). The real one is a few KB.
const PLIST_MAX: u64 = 1 << 20;
/// The largest JSON-RPC line the no-app path reads (bytes); a longer line is a parse error.
pub const LINE_MAX: u64 = 1 << 20;
/// JSON-RPC error code of the no-app answer (the implementation-defined server error range).
pub const NO_APP_CODE: i64 = -32000;
/// Written to stderr when the test hooks are used; agent-catalogs.py refuses a launcher holding it.
pub const TEST_HOOKS_MARKER: &str = "vmmate-mcplaunch test-hooks build";

/// Why a candidate app bundle was not used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Nothing at that path.
    Missing,
    /// Not a directory.
    NotBundle,
    /// Contents/Info.plist is missing, a symlink, too large, binary, or has no bundle id.
    NoBundleId,
    /// The bundle id is not vmmate's.
    WrongBundleId(String),
    /// CFBundleVersion is missing, not a number, or older than [catalog::MIN_BUNDLE_VERSION].
    TooOld,
    /// Contents/MacOS/vmmate is missing, not a regular executable file, or resolves outside the bundle.
    BadCli,
    /// The code signature does not satisfy [catalog::REQUIREMENT] (release builds on macOS).
    BadSignature,
}

impl Refusal {
    /// A stable short code for the error's data.
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::Missing => "missing",
            Refusal::NotBundle => "not_bundle",
            Refusal::NoBundleId => "no_bundle_id",
            Refusal::WrongBundleId(_) => "wrong_bundle_id",
            Refusal::TooOld => "too_old",
            Refusal::BadCli => "bad_cli",
            Refusal::BadSignature => "bad_signature",
        }
    }

    fn describe(&self) -> String {
        match self {
            Refusal::Missing => "not found".into(),
            Refusal::NotBundle => "not an app bundle".into(),
            Refusal::NoBundleId => "its Contents/Info.plist has no readable bundle id".into(),
            Refusal::WrongBundleId(id) => {
                format!("bundle id {id:?} is not {:?}", catalog::BUNDLE_ID)
            }
            Refusal::TooOld => format!(
                "its build is older than {} or unreadable",
                catalog::MIN_BUNDLE_VERSION
            ),
            Refusal::BadCli => format!(
                "{} is missing or not an executable file inside the bundle",
                catalog::CLI
            ),
            Refusal::BadSignature => "its code signature is not VMMate's".into(),
        }
    }
}

/// The app bundles to try, in order: `app_var` alone when set and non-empty, else the standard
/// places ([catalog::APPS]; a leading "~/" is `home`, skipped when `home` is unknown or relative).
pub fn candidates(app_var: Option<OsString>, home: Option<&Path>) -> Vec<PathBuf> {
    if let Some(v) = app_var.filter(|v| !v.is_empty()) {
        return vec![PathBuf::from(v)];
    }
    catalog::APPS
        .iter()
        .filter_map(|p| match p.strip_prefix("~/") {
            Some(rest) => home.filter(|h| h.is_absolute()).map(|h| h.join(rest)),
            None => Some(PathBuf::from(p)),
        })
        .collect()
}

/// The CFBundleIdentifier of an XML property list, or None: the `<string>` right after the first
/// `<key>CFBundleIdentifier</key>`. A binary plist and an id with markup or entities are refused
/// (a bundle id never needs one). A cheap filter only: the signature check is the trust check.
pub fn plist_bundle_id(text: &str) -> Option<String> {
    plist_string(text, "CFBundleIdentifier")
}

/// The CFBundleVersion of an XML property list as a number (package.sh writes a UTC build stamp,
/// YYYYMMDDHHMM), or None.
pub fn plist_build(text: &str) -> Option<u64> {
    let v = plist_string(text, "CFBundleVersion")?;
    v.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| v.parse().ok())
        .flatten()
}

fn plist_string(text: &str, key: &str) -> Option<String> {
    if text.starts_with("bplist") {
        return None;
    }
    let key = format!("<key>{key}</key>");
    let at = text.find(&key)? + key.len();
    let rest = text[at..].trim_start().strip_prefix("<string>")?;
    let id = rest[..rest.find("</string>")?].trim();
    (!id.is_empty() && !id.contains(['&', '<', '>'])).then(|| id.to_string())
}

/// Checks one candidate bundle; on success, the CLI to exec (its real path, inside the bundle).
/// `signed` checks the bundle's code signature (see [verify_signature]).
pub fn check_app(app: &Path, signed: &dyn Fn(&Path) -> bool) -> Result<PathBuf, Refusal> {
    let meta = std::fs::metadata(app).map_err(|_| Refusal::Missing)?;
    if !meta.is_dir() {
        return Err(Refusal::NotBundle);
    }
    let root = std::fs::canonicalize(app).map_err(|_| Refusal::Missing)?;
    check_plist(&root)?;
    let cli = std::fs::canonicalize(root.join(catalog::CLI)).map_err(|_| Refusal::BadCli)?;
    if !cli.starts_with(&root) {
        return Err(Refusal::BadCli);
    }
    let m = std::fs::metadata(&cli).map_err(|_| Refusal::BadCli)?;
    if !m.is_file() || !is_executable(&m) {
        return Err(Refusal::BadCli);
    }
    if !signed(&root) {
        return Err(Refusal::BadSignature);
    }
    check_plist(&root)?;
    let after = std::fs::metadata(&cli).map_err(|_| Refusal::BadCli)?;
    if file_id(&after) != file_id(&m) {
        return Err(Refusal::BadCli);
    }
    Ok(cli)
}

/// Contents/Info.plist: a regular file (not a symlink) of at most [PLIST_MAX] bytes with vmmate's
/// bundle id and a build no older than [catalog::MIN_BUNDLE_VERSION]. [check_app] runs it before and
/// again after the signature check, so a plist swapped in between is refused.
fn check_plist(root: &Path) -> Result<(), Refusal> {
    let plist = root.join("Contents/Info.plist");
    match std::fs::symlink_metadata(&plist) {
        Ok(m) if m.is_file() && m.len() <= PLIST_MAX => {}
        _ => return Err(Refusal::NoBundleId),
    }
    let mut raw = Vec::new();
    std::fs::File::open(&plist)
        .and_then(|f| f.take(PLIST_MAX).read_to_end(&mut raw))
        .map_err(|_| Refusal::NoBundleId)?;
    let id = std::str::from_utf8(&raw)
        .ok()
        .and_then(plist_bundle_id)
        .ok_or(Refusal::NoBundleId)?;
    if id != catalog::BUNDLE_ID {
        return Err(Refusal::WrongBundleId(id));
    }
    if std::str::from_utf8(&raw)
        .ok()
        .and_then(plist_build)
        .is_none_or(|b| b < catalog::MIN_BUNDLE_VERSION)
    {
        return Err(Refusal::TooOld);
    }
    Ok(())
}

/// The file's identity (device, inode), so a CLI swapped during the signature check is refused.
#[cfg(unix)]
fn file_id(m: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}

#[cfg(not(unix))]
fn file_id(_: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

#[cfg(unix)]
fn is_executable(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

/// Whether `bundle`'s code signature satisfies [catalog::REQUIREMENT]: Apple's own
/// `/usr/bin/codesign` (absolute path, empty environment), strict, every architecture.
pub fn verify_signature(bundle: &Path) -> bool {
    std::process::Command::new("/usr/bin/codesign")
        .env_clear()
        .arg("--verify")
        .arg("--strict")
        .arg("--deep")
        .arg(format!("-R={}", catalog::REQUIREMENT))
        .arg(bundle)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The first usable app's CLI, or every candidate with why it was refused.
pub fn find_cli(
    cands: &[PathBuf],
    signed: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, Vec<(PathBuf, Refusal)>> {
    let mut refused = Vec::new();
    for c in cands {
        match check_app(c, signed) {
            Ok(cli) => return Ok(cli),
            Err(r) => refused.push((c.clone(), r)),
        }
    }
    Err(refused)
}

/// The environment the app's server gets: this one without the product's own variables
/// (`VMMATE_*`, which switch the controller's behaviour, some of them its agent
/// guards), except the data home ([catalog::ENV_KEEP]). A catalog entry has no reason to set them.
/// Nor the agent host's secrets (vmmate-envscrub's denylist: CAPY_API_KEY, *_TOKEN, ...).
pub fn server_env<I: IntoIterator<Item = (OsString, OsString)>>(
    vars: I,
) -> Vec<(OsString, OsString)> {
    vars.into_iter()
        .filter(|(k, _)| !vmmate_envscrub::is_secret(k))
        .filter(|(k, _)| {
            let k = k.as_encoded_bytes();
            let product = k.starts_with(b"VMMATE_");
            !product || catalog::ENV_KEEP.iter().any(|keep| keep.as_bytes() == k)
        })
        .collect()
}

/// The error message and data the no-app path answers with.
pub fn no_app_error(refused: &[(PathBuf, Refusal)]) -> (String, Value) {
    let tried: Vec<String> = refused
        .iter()
        .map(|(p, r)| format!("{}: {}", p.display(), r.describe()))
        .collect();
    let message = format!(
        "{} is not installed where this MCP server looks ({}). Install {} from {}, then restart this MCP server.",
        catalog::PRODUCT,
        if tried.is_empty() {
            "no place to look".to_string()
        } else {
            tried.join("; ")
        },
        catalog::PRODUCT,
        catalog::DOWNLOAD_PAGE,
    );
    let data = json!({
        "download": catalog::DOWNLOAD_PAGE,
        "checked": refused
            .iter()
            .map(|(p, r)| json!({"path": p.display().to_string(), "reason": r.code()}))
            .collect::<Vec<_>>(),
    });
    (message, data)
}

/// The no-app JSON-RPC peer. Per input line: a request (an object with a method and a string or
/// number id) gets the error; a notification or a response gets nothing; a batch (an array), or a
/// method with an id that is an object, an array or null, gets an Invalid Request error with id null; a line that is not JSON or is longer than [LINE_MAX] gets a
/// Parse error with id null. Returns Ok at end of input.
pub fn serve_errors<R: BufRead, W: Write>(
    mut input: R,
    mut out: W,
    message: &str,
    data: &Value,
) -> std::io::Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut input)
            .take(LINE_MAX + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        let too_long = line.len() as u64 > LINE_MAX;
        if too_long && line.last() != Some(&b'\n') {
            skip_line(&mut input)?;
        }
        let text = String::from_utf8_lossy(&line);
        if !too_long && text.trim().is_empty() {
            continue;
        }
        let parsed = if too_long {
            None
        } else {
            serde_json::from_str::<Value>(text.trim()).ok()
        };
        let reply = match parsed {
            None => error_reply(&Value::Null, -32700, "Parse error", None),
            Some(Value::Array(_)) => error_reply(
                &Value::Null,
                -32600,
                "Invalid Request: batches are not supported",
                None,
            ),
            Some(msg) => match (msg.get("id"), msg.get("method")) {
                (Some(id), Some(_)) if id.is_string() || id.is_number() => {
                    error_reply(id, NO_APP_CODE, message, Some(data))
                }
                (Some(_), Some(_)) => error_reply(
                    &Value::Null,
                    -32600,
                    "Invalid Request: id must be a string or a number",
                    None,
                ),
                _ => continue,
            },
        };
        serde_json::to_writer(&mut out, &reply)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
}

fn error_reply(id: &Value, code: i64, message: &str, data: Option<&Value>) -> Value {
    let mut err = json!({"code": code, "message": message});
    if let Some(d) = data {
        err["data"] = d.clone();
    }
    json!({"jsonrpc": "2.0", "id": id, "error": err})
}

/// Reads and drops the rest of an overlong line.
fn skip_line<R: BufRead>(input: &mut R) -> std::io::Result<()> {
    loop {
        let buf = input.fill_buf()?;
        if buf.is_empty() {
            return Ok(());
        }
        if let Some(i) = buf.iter().position(|&b| b == b'\n') {
            input.consume(i + 1);
            return Ok(());
        }
        let n = buf.len();
        input.consume(n);
    }
}

#[cfg(test)]
mod tests;
