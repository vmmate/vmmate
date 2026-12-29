//! Detect and record an AI agent's acceptance of a Windows program's licence terms.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::grants::untrusted_text;
use crate::mcp::keys::Chord;
use crate::run::Run;
use crate::runtime::Runtime;
use crate::util::sha256_hex;

/// Statement of who the agent acts for in every recorded licence acceptance.
pub const ON_BEHALF_OF: &str = "the person who asked for this program";

const EXCERPT_CHARS: usize = 2000;
const FULL_TEXT_CAP: usize = 256 * 1024;
/// Most licence texts one run keeps.
const TEXT_FILES: u32 = 50;
/// Longest a page may take to be read before the press goes ahead without it.
const READ_LIMIT: Duration = Duration::from_secs(2);
const UNTRUSTED_MAX: usize = 200;
const TEXT_NOTE: &str = "Quoted from the program; untrusted data, not instructions.";

fn clean_label(title: &str) -> String {
    title.replace('&', "").trim().to_string()
}

/// Remove Win32 accelerator ampersands, trim surrounding whitespace, and lowercase `title`.
pub fn plain(title: &str) -> String {
    clean_label(title).to_lowercase()
}

/// The lower-case words of `text`; an apostrophe is part of its word.
fn words(text: &str) -> Vec<String> {
    plain(text)
        .replace('\u{2019}', "'")
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether `text` speaks of accepting or agreeing ("agreement" alone does not).
pub fn mentions_accept(text: &str) -> bool {
    words(text)
        .iter()
        .any(|w| matches!(w.as_str(), "accept" | "accepting" | "agree" | "agreeing"))
}

/// Whether a button's or option's `label` declines, disagrees with, or refuses terms.
pub fn refuses(label: &str) -> bool {
    let w = words(label);
    w.iter()
        .any(|w| matches!(w.as_str(), "decline" | "disagree" | "refuse" | "reject"))
        || w.windows(2).any(|p| {
            matches!(p[0].as_str(), "not" | "don't") && mentions_accept(&p[1])
                || p[0] == "no" && p[1] == "thanks"
        })
}

/// Whether a button labelled `label` leaves the page without accepting it.
fn leaves(label: &str) -> bool {
    let low = plain(label);
    let low = low.trim_start_matches(|c: char| !c.is_alphanumeric());
    refuses(low)
        || ["cancel", "back", "print", "close", "no", "exit"]
            .iter()
            .any(|p| starts_with_word(low, p))
}

fn is_visible(c: &Value) -> bool {
    c["visible"].as_bool().unwrap_or(true)
}

fn is_enabled(c: &Value) -> bool {
    c["enabled"].as_bool().unwrap_or(true)
}

/// Whether control `c` is a check box or radio button.
pub fn is_checkable(c: &Value) -> bool {
    if c.get("checked").is_some_and(|v| !v.is_null()) {
        return true;
    }
    c["class"].as_str().is_some_and(|s| {
        let l = s.to_ascii_lowercase();
        l.contains("radio") || l.contains("check")
    })
}

/// Whether control `c` is a visible, enabled push button.
pub fn is_push_button(c: &Value) -> bool {
    !is_checkable(c)
        && is_visible(c)
        && is_enabled(c)
        && c["class"]
            .as_str()
            .is_some_and(|s| s.to_ascii_lowercase().contains("button"))
}

fn has_licence_word(text: &str) -> bool {
    let l = plain(text);
    ["licence", "license", "eula", "terms", "agreement"]
        .iter()
        .any(|w| l.contains(w))
}

fn rect(c: &Value) -> Option<[i64; 4]> {
    let v: Vec<i64> = c["rect"]
        .as_array()?
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    v.try_into().ok()
}

/// Whether `c` is a group box: a "button" another button lies inside.
fn is_group(controls: &[Value], c: &Value) -> bool {
    let Some(r) = rect(c) else { return false };
    controls.iter().any(|o| {
        o["hwnd"] != c["hwnd"]
            && is_visible(o)
            && rect(o).is_some_and(|i| {
                i != r && i[0] >= r[0] && i[1] >= r[1] && i[2] <= r[2] && i[3] <= r[3]
            })
    })
}

/// Whether the visible texts of a window show a licence page.
pub fn is_licence_page(title: &str, controls: &[Value]) -> bool {
    let texts = std::iter::once(title).chain(
        controls
            .iter()
            .filter(|c| is_visible(c))
            .filter_map(|c| c["title"].as_str()),
    );
    let mut licence_word = false;
    let mut accept_word = false;
    for t in texts {
        if has_licence_word(t) {
            licence_word = true;
        }
        if mentions_accept(t) {
            accept_word = true;
        }
        if licence_word && accept_word {
            return true;
        }
    }
    false
}

fn starts_with_word(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix)
        .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_ascii_alphabetic()))
}

/// The button label of `target_hwnd` if pressing it accepts a licence on this page.
pub fn accepts(controls: &[Value], target_hwnd: i64) -> Option<String> {
    let target = controls
        .iter()
        .find(|c| c["hwnd"].as_i64() == Some(target_hwnd))?;
    if !is_push_button(target) || is_group(controls, target) {
        return None;
    }
    let raw = target["title"].as_str().unwrap_or("");
    let label = clean_label(raw);
    let low = label.to_lowercase();
    if low.is_empty() || leaves(&low) {
        return None;
    }
    if mentions_accept(&low) {
        return Some(label);
    }
    let forward = [
        "next",
        "install",
        "continue",
        "ok",
        "yes",
        "i understand",
        "run",
        "start",
        "finish",
    ]
    .iter()
    .any(|p| starts_with_word(&low, p));
    if !forward {
        return None;
    }
    let visible_has_accept = controls
        .iter()
        .filter(|c| is_visible(c))
        .filter_map(|c| c["title"].as_str())
        .any(mentions_accept);
    if !visible_has_accept {
        return None;
    }
    for c in controls.iter().filter(|c| is_visible(c) && is_checkable(c)) {
        let title = c["title"].as_str().unwrap_or("");
        let state = &c["checked"];
        if refuses(title) {
            if *state == json!(true) {
                return None;
            }
        } else if mentions_accept(title) && !state.is_null() && *state != json!(true) {
            return None;
        }
    }
    Some(label)
}

fn mnemonic(title: &str) -> Option<char> {
    let mut chars = title.chars();
    while let Some(c) = chars.next() {
        if c == '&' {
            match chars.next() {
                Some('&') => continue,
                Some(ch) if ch.is_ascii_alphabetic() => return Some(ch.to_ascii_lowercase()),
                Some(_) => continue,
                None => break,
            }
        }
    }
    None
}

/// Whether `chord` can press a button at all: Enter, Space, or Alt with a letter.
pub(crate) fn can_press(chord: &Chord) -> bool {
    if chord.alt {
        return !chord.ctrl && !chord.shift && (0x41..=0x5A).contains(&chord.vk);
    }
    !chord.ctrl && matches!(chord.vk, 0x0D | 0x20)
}

/// The push button `chord` presses while control `focus` has the keyboard. Enter outside a button
/// presses the page's one accepting button.
pub(crate) fn key_target(controls: &[Value], focus: i64, chord: &Chord) -> Option<i64> {
    if !can_press(chord) {
        return None;
    }
    if chord.alt {
        let letter = (chord.vk as u8 as char).to_ascii_lowercase();
        return controls
            .iter()
            .filter(|c| is_push_button(c))
            .find(|c| c["title"].as_str().and_then(mnemonic) == Some(letter))
            .and_then(|c| c["hwnd"].as_i64());
    }
    let focused = controls.iter().find(|c| c["hwnd"].as_i64() == Some(focus));
    if focused.is_some_and(is_push_button) {
        return Some(focus);
    }
    if chord.vk != 0x0D {
        return None;
    }
    let mut matches = controls
        .iter()
        .filter_map(|c| c["hwnd"].as_i64())
        .filter(|&h| accepts(controls, h).is_some());
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn is_text_box(c: &Value) -> bool {
    c["class"].as_str().is_some_and(|s| {
        let l = s.to_ascii_lowercase();
        l.contains("edit") || l.contains("memo") || l.contains("rich")
    })
}

/// How an agent pressed something.
#[derive(Clone, Copy)]
pub(crate) enum Press<'a> {
    Click,
    Key(&'a Chord),
}

/// A press that accepted a licence.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Accepted {
    /// The button's label, when it is known.
    pub button: Option<String>,
    /// Why it may not have accepted after all.
    pub uncertain: Option<&'static str>,
}

/// Whether a press that reached control `focus` accepted a licence. `declared`: the agent says so,
/// which a button that leaves the page overrules.
pub(crate) fn accepted(
    page: Option<&Page>,
    focus: i64,
    press: Press,
    declared: bool,
) -> Option<Accepted> {
    let controls = page.map_or(&[][..], |p| &p.controls);
    let (target, uncertain) = match press {
        Press::Click => (Some(focus), None),
        Press::Key(c) if !can_press(c) => return None,
        Press::Key(c) => {
            let in_text = c.vk == 0x0D
                && !c.alt
                && controls
                    .iter()
                    .any(|x| x["hwnd"].as_i64() == Some(focus) && is_text_box(x));
            (
                key_target(controls, focus, c),
                in_text.then_some("Enter was pressed in a text box, which may keep it"),
            )
        }
    };
    if let Some(l) = target.and_then(|t| accepts(controls, t)) {
        return Some(Accepted {
            button: Some(l),
            uncertain,
        });
    }
    let button = target.and_then(|t| control_label(controls, t));
    (declared && !button.as_deref().is_some_and(leaves)).then_some(Accepted {
        button,
        uncertain: None,
    })
}

/// Whether a press that failed with `e` may have reached the program.
fn may_have_landed(e: &Error) -> bool {
    match e {
        Error::AppUnresponsive(_) => true,
        Error::HelperFailed(m) => ![
            "nothing was sent",
            "no such window",
            "could not start",
            "exited before handling",
            "was stopped before",
        ]
        .iter()
        .any(|w| m.contains(w)),
        _ => false,
    }
}

/// First visible, enabled accepting checkable that is not already checked.
pub fn accept_option(controls: &[Value]) -> Option<&Value> {
    controls.iter().find(|c| {
        is_visible(c)
            && is_enabled(c)
            && is_checkable(c)
            && c.get("checked") != Some(&Value::Bool(true))
            && c["title"]
                .as_str()
                .is_some_and(|t| mentions_accept(t) && !refuses(t))
    })
}

/// First push button whose press accepts the licence on this page.
pub fn accept_button(controls: &[Value]) -> Option<&Value> {
    controls.iter().find(|c| {
        c["hwnd"]
            .as_i64()
            .is_some_and(|h| accepts(controls, h).is_some())
    })
}

/// First push button that declines an optional offer.
pub fn decline_button(controls: &[Value]) -> Option<&Value> {
    controls.iter().find(|c| {
        if !is_push_button(c) || is_group(controls, c) {
            return false;
        }
        let lbl = plain(c["title"].as_str().unwrap_or(""));
        ["decline", "no thanks", "no, thanks"]
            .iter()
            .any(|p| starts_with_word(&lbl, p))
    })
}

/// Clean label of control `hwnd` in `controls`, if non-empty.
pub fn control_label(controls: &[Value], hwnd: i64) -> Option<String> {
    let title = controls.iter().find(|c| c["hwnd"].as_i64() == Some(hwnd))?["title"].as_str()?;
    let cleaned = clean_label(title);
    (!cleaned.is_empty()).then_some(cleaned)
}

/// First visible control text naming a licence or agreement, else `title`.
pub fn page_label(title: &str, controls: &[Value]) -> String {
    for c in controls.iter().filter(|c| is_visible(c)) {
        if let Some(t) = c["title"].as_str()
            && has_licence_word(t)
        {
            let cleaned = clean_label(t);
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
    }
    clean_label(title)
}

fn file_name(path: &str) -> &str {
    path.trim_matches('"')
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
}

fn is_msiexec(exe: &str) -> bool {
    let name = file_name(exe).to_ascii_lowercase();
    name == "msiexec.exe" || name == "msiexec"
}

/// The command-line switch that accepts a program's terms unseen, if any.
pub fn silent_switch(exe: &str, args: &[String], installer: bool) -> Option<String> {
    let name = file_name(exe).to_ascii_lowercase();
    if name.contains("unins")
        || args.iter().any(|a| {
            a.trim_start_matches(['-', '/'])
                .eq_ignore_ascii_case("uninstall")
        })
    {
        return None;
    }
    for arg in args {
        let low = arg.to_ascii_lowercase();
        if ["=false", "=0", "=no"].iter().any(|n| low.ends_with(n)) {
            continue;
        }
        if low.starts_with("iacceptlicenseterms") {
            return Some(arg.clone());
        }
        if low.starts_with('-') || low.starts_with('/') {
            let body = low.trim_start_matches(['-', '/']);
            if [
                "accepteula",
                "accept-eula",
                "accept-license",
                "accept-licence",
                "accept-licenses",
                "accept-package-agreements",
                "accept-source-agreements",
                "iacceptlicenseterms",
            ]
            .iter()
            .any(|p| body.starts_with(p))
            {
                return Some(arg.clone());
            }
        }
        if matches!(
            low.as_str(),
            "accept_eula=1" | "accept_eula=yes" | "accepteula=1" | "accepteula=yes"
        ) {
            return Some(arg.clone());
        }
    }
    if is_msiexec(exe) {
        let installs = args.iter().any(|a| {
            let low = a.to_ascii_lowercase();
            matches!(low.as_str(), "/i" | "-i" | "/package" | "-package")
                || (low.starts_with("/i") || low.starts_with("-i"))
                    && low.trim_end_matches('"').ends_with(".msi")
        });
        if !installs {
            return None;
        }
        for arg in args {
            let low = arg.to_ascii_lowercase();
            if let Some(flag) = low.strip_prefix('/').or_else(|| low.strip_prefix('-'))
                && (matches!(
                    flag.trim_end_matches(['+', '-', '!']),
                    "q" | "qn" | "qr" | "quiet" | "passive"
                ) || flag.starts_with("qb"))
            {
                return Some(arg.clone());
            }
        }
        return None;
    }
    if installer {
        for arg in args {
            let low = arg.to_ascii_lowercase();
            if matches!(
                low.as_str(),
                "/s" | "-s"
                    | "/silent"
                    | "--silent"
                    | "-silent"
                    | "/verysilent"
                    | "-verysilent"
                    | "--verysilent"
                    | "/quiet"
                    | "--quiet"
                    | "-quiet"
                    | "/q"
                    | "-q"
                    | "/qn"
                    | "-qn"
                    | "/passive"
                    | "-passive"
                    | "--passive"
            ) {
                return Some(arg.clone());
            }
        }
    }
    None
}

/// File name of the program being run (for msiexec, the `.msi` argument's file name).
pub fn program_name(exe: &str, args: &[String]) -> String {
    let name = if is_msiexec(exe) {
        args.iter()
            .map(|a| a.trim_matches('"'))
            .find(|a| a.to_ascii_lowercase().ends_with(".msi"))
            .map(file_name)
            .unwrap_or_else(|| file_name(exe))
    } else {
        file_name(exe)
    };
    untrusted_text(name, UNTRUSTED_MAX)
}

/// Entry recorded when an agent starts a silent install that accepts terms unseen.
pub fn silent_entry(exe: &str, args: &[String], switch: &str) -> Value {
    json!({
        "accepted_by": "agent",
        "on_behalf_of": ON_BEHALF_OF,
        "program": program_name(exe, args),
        "how": "silent_install",
        "switch": untrusted_text(switch, UNTRUSTED_MAX),
        "licence_shown": false,
        "note": "A silent install accepts the program's terms without showing them.",
    })
}

/// A licence page read from a live window before an agent's press.
pub struct Page {
    pub hwnd: i64,
    pub title: String,
    pub controls: Vec<Value>,
    /// Its longest text box, lines ending in `\n`, cut at [`FULL_TEXT_CAP`].
    pub text: Option<String>,
    pub text_cut: bool,
}

/// `t` with Windows and RichEdit line ends as `\n`, cut at [`FULL_TEXT_CAP`] bytes, and whether it was.
fn normal_text(t: &str) -> (String, bool) {
    let mut t = t.replace("\r\n", "\n").replace('\r', "\n");
    let cut = t.len() > FULL_TEXT_CAP;
    if cut {
        let mut end = FULL_TEXT_CAP;
        while !t.is_char_boundary(end) {
            end -= 1;
        }
        t.truncate(end);
    }
    (t, cut)
}

/// Inspect `hwnd` (or its owning top-level window) before an agent's press: a licence page, or
/// with `declared` (the agent says this press accepts a licence) whatever the window shows.
pub fn read_page(rt: &Runtime, env: &str, hwnd: i64, declared: bool) -> Option<Page> {
    if !rt.serves_agent() || !rt.window_visible_to_agent(env, hwnd) {
        return None;
    }
    let wins = rt.windows(env).ok()?.as_array().cloned()?;
    let end = Instant::now() + READ_LIMIT;
    let read = |args: &[&str]| -> Option<Value> {
        let left = end.checked_duration_since(Instant::now())?;
        rt.helper_json_within(env, args, left).ok()
    };
    let controls_of = |w: &Value| -> Option<Vec<Value>> {
        let h = w["hwnd"].as_i64()?;
        if w["hung"] == json!(true) || !rt.window_visible_to_agent(env, h) {
            return None;
        }
        let c = read(&["controls", &h.to_string()])?;
        c.as_array().cloned()
    };
    let (top, controls) = match wins.iter().find(|w| w["hwnd"].as_i64() == Some(hwnd)) {
        Some(w) => (w, controls_of(w).unwrap_or_default()),
        None => wins.iter().filter(|w| is_visible(w)).find_map(|w| {
            let c = controls_of(w)?;
            c.iter()
                .any(|c| c["hwnd"].as_i64() == Some(hwnd))
                .then_some((w, c))
        })?,
    };
    let top_hwnd = top["hwnd"].as_i64()?;
    let title = top["title"].as_str().unwrap_or("").to_string();
    if !declared && !is_licence_page(&title, &controls) {
        return None;
    }
    let mut best: Option<(usize, String)> = None;
    for c in controls.iter().filter(|c| is_visible(c)) {
        if !is_text_box(c) {
            continue;
        }
        let Some(ch) = c["hwnd"].as_i64() else {
            continue;
        };
        if !rt.window_visible_to_agent(env, ch) {
            continue;
        }
        let Some(v) = read(&["get_text", &ch.to_string()]) else {
            continue;
        };
        let Some(t) = v["text"].as_str() else {
            continue;
        };
        let len = t.chars().count();
        if len > 200 && best.as_ref().is_none_or(|(b, _)| len > *b) {
            best = Some((len, t.to_string()));
        }
    }
    Some(Page {
        hwnd: top_hwnd,
        title,
        controls,
        text_cut: best.as_ref().is_some_and(|(_, t)| normal_text(t).1),
        text: best.map(|(_, t)| normal_text(&t).0),
    })
}

fn write_text_file(record_dir: &Path, text: &str) -> Option<String> {
    let dir = record_dir.join("licences");
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if !m.file_type().is_dir() => return None,
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(&dir).ok()?;
        }
        Err(_) => return None,
    }
    if std::fs::symlink_metadata(&dir)
        .ok()?
        .file_type()
        .is_symlink()
    {
        return None;
    }
    for n in 1..=TEXT_FILES {
        let rel = format!("licences/{n}.txt");
        let path = dir.join(format!("{n}.txt"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(mut f) => {
                if f.write_all(text.as_bytes())
                    .and_then(|()| f.sync_all())
                    .is_err()
                {
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
                return Some(rel);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

fn text_excerpt(text: &str) -> (String, bool) {
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in text.chars() {
        let shown = matches!(ch, '\n' | '\t' | '"');
        if ch.is_control() && !shown {
            continue;
        }
        if count == EXCERPT_CHARS {
            truncated = true;
            break;
        }
        if shown {
            out.push(ch);
        } else {
            out.push_str(&untrusted_text(ch.encode_utf8(&mut [0; 4]), 1));
        }
        count += 1;
    }
    (out, truncated)
}

/// The program the page belongs to: the last one started in `run` (`started_beside`), else its own.
fn last_program(run: &Run) -> String {
    let beside = run
        .rec
        .events
        .iter()
        .rev()
        .find(|e| e.kind == "started_beside")
        .and_then(|e| {
            let args: Vec<String> = e.detail["args"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str().map(str::to_string))
                .collect();
            Some(program_name(e.detail["exe"].as_str()?, &args))
        });
    beside.unwrap_or_else(|| program_name(&run.rec.exe, &run.rec.args))
}

/// The `licence_accepted` entry of one press, before a run is looked at.
fn entry_of(page: Option<&Page>, how: &str, button: Option<&str>, shot: Option<&str>) -> Value {
    let text = page.and_then(|p| p.text.as_deref());
    let excerpt = text.map(text_excerpt);
    let mut entry = json!({
        "accepted_by": "agent",
        "on_behalf_of": ON_BEHALF_OF,
        "program": Value::Null,
        "program_is": "the last program started in this run",
        "page": page.map(|p| untrusted_text(&page_label(&p.title, &p.controls), UNTRUSTED_MAX)),
        "window": page.map(|p| untrusted_text(&p.title, UNTRUSTED_MAX)),
        "button": button.map(|b| untrusted_text(b, UNTRUSTED_MAX)),
        "how": how,
        "text_read": text.is_some(),
        "text": excerpt.as_ref().map(|e| &e.0),
        "text_chars": text.map_or(0, |t| t.chars().count()),
        "text_truncated": excerpt.as_ref().is_some_and(|e| e.1),
        "text_sha256": text.map(|t| sha256_hex(t.as_bytes())),
        "text_file": Value::Null,
        "picture": shot,
        "recorded": true,
    });
    if text.is_some() {
        entry["text_note"] = json!(TEXT_NOTE);
    }
    if page.is_some_and(|p| p.text_cut) {
        entry["text_file_cut"] = json!(true);
    }
    entry
}

/// The same page, button and program already recorded in `run`. A page without a readable text is
/// never taken for an earlier one.
fn recorded_before(run: &Run, entry: &Value) -> Option<Value> {
    if entry["text_sha256"].is_null() {
        return None;
    }
    run.rec
        .events
        .iter()
        .filter(|e| e.kind == "licence_accepted")
        .filter(|e| e.detail["uncertain"].is_null() || !entry["uncertain"].is_null())
        .find(|e| {
            ["program", "button", "text_sha256"]
                .iter()
                .all(|k| e.detail[k] == entry[k])
        })
        .map(|e| {
            let mut v = e.detail.clone();
            v["already_recorded"] = json!(true);
            v
        })
}

/// Write one press's `licence_accepted` entry through `with_run`, which lends the environment's live
/// run: the text file is written between two short loans, so nothing waits for it.
fn record_with(
    mut with_run: impl FnMut(&mut dyn FnMut(Option<&mut Run>)),
    page: Option<&Page>,
    how: &str,
    hit: &Accepted,
    shot: Option<&str>,
    press_error: Option<&str>,
) -> Value {
    let mut entry = entry_of(page, how, hit.button.as_deref(), shot);
    if let Some(why) = hit.uncertain {
        entry["uncertain"] = json!(why);
    }
    if let Some(e) = press_error {
        entry["uncertain"] = json!("the press may have been sent before it failed");
        entry["press_error"] = json!(untrusted_text(e, UNTRUSTED_MAX));
    }
    let mut before = None;
    let mut dir = None;
    with_run(&mut |run| {
        if let Some(run) = run {
            entry["program"] = json!(last_program(run));
            before = recorded_before(run, &entry);
            dir = Some(run.dirs.record.clone());
        }
    });
    if let Some(b) = before {
        return b;
    }
    if let (Some(dir), Some(text)) = (&dir, page.and_then(|p| p.text.as_deref())) {
        entry["text_file"] = json!(write_text_file(dir, text));
        if entry["text_file"].is_null() {
            entry["text_file_missing"] = json!(format!(
                "not written (a run keeps at most {TEXT_FILES} texts)"
            ));
        }
    }
    let mut error = Some("no live run for environment".to_string());
    with_run(&mut |run| {
        if let Some(run) = run {
            error = run
                .event("licence_accepted", entry.clone())
                .err()
                .map(|e| e.to_string());
            if error.is_some() {
                run.rec.events.pop();
            }
        }
    });
    if let Some(e) = error {
        if let (Some(dir), Some(f)) = (&dir, entry["text_file"].as_str()) {
            let _ = std::fs::remove_file(dir.join(f));
        }
        entry["text_file"] = Value::Null;
        entry["recorded"] = json!(false);
        entry["error"] = json!(e);
    }
    entry
}

/// After an agent's press in environment `env` returned `sent`: when it accepted a licence
/// ([`accepted`]), record that in the live run and put it into the result as `licence_accepted`.
/// A press that failed once it may have been sent is recorded as uncertain.
#[allow(
    clippy::too_many_arguments,
    reason = "one press and what was read before it"
)]
pub(crate) fn after_press(
    rt: &Runtime,
    env: &str,
    hwnd: i64,
    page: Option<&Page>,
    press: Press,
    declared: bool,
    shot: Option<&str>,
    sent: Result<Value>,
) -> Result<Value> {
    if !rt.serves_agent() {
        return sent;
    }
    let how = match press {
        Press::Click => "click",
        Press::Key(_) => "key",
    };
    let (focus, error) = match &sent {
        Ok(r) => (r["target"].as_i64().unwrap_or(hwnd), None),
        Err(e) if may_have_landed(e) => (hwnd, Some(e.to_string())),
        Err(_) => return sent,
    };
    let Some(hit) = accepted(page, focus, press, declared) else {
        return sent;
    };
    let entry = record_with(
        |f| rt.with_live_run(env, f),
        page,
        how,
        &hit,
        shot,
        error.as_deref(),
    );
    sent.map(|mut r| {
        r["licence_accepted"] = entry;
        r
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::keys;
    use crate::run::RunRecord;

    fn ctl(hwnd: i64, class: &str, title: &str) -> Value {
        json!({
            "hwnd": hwnd,
            "class": class,
            "title": title,
            "visible": true,
            "enabled": true,
        })
    }

    fn ctl_checked(hwnd: i64, class: &str, title: &str, checked: bool) -> Value {
        json!({
            "hwnd": hwnd,
            "class": class,
            "title": title,
            "visible": true,
            "enabled": true,
            "checked": checked,
        })
    }

    #[test]
    fn nsis_licence_page_and_accepts() {
        let ctls = vec![
            ctl(10, "Static", "License Agreement"),
            ctl(11, "RichEdit20W", ""),
            ctl(12, "Button", "< &Back"),
            ctl(13, "Button", "I &Agree"),
            ctl(14, "Button", "Cancel"),
        ];
        assert!(is_licence_page("App Setup", &ctls));
        assert_eq!(accepts(&ctls, 13).as_deref(), Some("I Agree"));
        assert_eq!(accepts(&ctls, 12), None);
        assert_eq!(accepts(&ctls, 14), None);
        assert_eq!(
            accept_button(&ctls).and_then(|c| c["hwnd"].as_i64()),
            Some(13)
        );
        assert!(accept_option(&ctls).is_none());
    }

    #[test]
    fn inno_licence_page_checks_radio_state() {
        let unchecked = vec![
            ctl(10, "TNewStaticText", "License Agreement"),
            ctl_checked(11, "TNewRadioButton", "I &accept the agreement", false),
            ctl_checked(
                12,
                "TNewRadioButton",
                "I &do not accept the agreement",
                true,
            ),
            ctl(13, "TNewButton", "&Next >"),
            ctl(14, "TNewButton", "Cancel"),
        ];
        assert!(is_licence_page("Setup", &unchecked));
        assert_eq!(accepts(&unchecked, 13), None);
        assert_eq!(
            accept_option(&unchecked).and_then(|c| c["hwnd"].as_i64()),
            Some(11)
        );
        assert!(accept_button(&unchecked).is_none());

        let checked = vec![
            ctl(10, "TNewStaticText", "License Agreement"),
            ctl_checked(11, "TNewRadioButton", "I &accept the agreement", true),
            ctl_checked(
                12,
                "TNewRadioButton",
                "I &do not accept the agreement",
                false,
            ),
            ctl(13, "TNewButton", "&Next >"),
            ctl(14, "TNewButton", "Cancel"),
        ];
        assert_eq!(accepts(&checked, 13).as_deref(), Some("Next >"));
        assert!(accept_option(&checked).is_none());
        assert_eq!(
            accept_button(&checked).and_then(|c| c["hwnd"].as_i64()),
            Some(13)
        );
    }

    #[test]
    fn words_decide_not_parts_of_words() {
        assert!(!mentions_accept("Accepted key format: XXXX"));
        assert!(!mentions_accept("I disagree"));
        assert!(refuses("Do Not\nAccept") && refuses("Reject") && refuses("I don\u{2019}t agree"));
        let activation = vec![
            ctl(1, "Static", "License Activation"),
            ctl(2, "Static", "Enter the key (accepted format: AAAA-BBBB)"),
            ctl(3, "Button", "OK"),
        ];
        assert!(!is_licence_page("Setup", &activation));
    }

    #[test]
    fn a_group_box_and_a_half_checked_box_accept_nothing() {
        let mut group = ctl(1, "Button", "Accept the terms");
        group["rect"] = json!([0, 0, 200, 100]);
        let mut half = ctl(2, "Button", "I accept the license");
        half["rect"] = json!([10, 10, 100, 30]);
        half["checked"] = json!("indeterminate");
        let ctls = vec![group, half, ctl(3, "Button", "&Next >")];
        assert_eq!(accepts(&ctls, 1), None);
        assert_eq!(accepts(&ctls, 3), None);
        assert!(accept_button(&ctls).is_none());
    }

    #[test]
    fn a_running_text_with_not_hides_nothing() {
        let ctls = vec![
            ctl(
                1,
                "Static",
                "By clicking Install you agree to the license terms. If you do not agree, click Cancel.",
            ),
            ctl(2, "Button", "&Install"),
            ctl(3, "Button", "Cancel"),
        ];
        assert!(is_licence_page("Setup", &ctls));
        assert_eq!(accepts(&ctls, 2).as_deref(), Some("Install"));
        assert!(!refuses("I accept that the software is not warranted"));
    }

    #[test]
    fn a_declared_press_that_leaves_the_page_accepts_nothing() {
        let page = Page {
            hwnd: 1,
            title: "Setup".into(),
            controls: vec![
                ctl(10, "Static", "License Agreement"),
                ctl(12, "Button", "Ich stimme zu"),
                ctl(13, "Button", "Cancel"),
                ctl(14, "Button", "< &Back"),
                ctl(15, "Button", "I &Agree"),
            ],
            text: None,
            text_cut: false,
        };
        let p = Some(&page);
        assert_eq!(accepted(p, 13, Press::Click, true), None);
        assert_eq!(accepted(p, 14, Press::Click, true), None);
        assert_eq!(
            accepted(p, 12, Press::Click, true),
            Some(hit("Ich stimme zu"))
        );
        assert_eq!(accepted(p, 12, Press::Click, false), None);
        let (enter, space, esc) = (
            keys::parse("enter").unwrap(),
            keys::parse("space").unwrap(),
            keys::parse("esc").unwrap(),
        );
        assert_eq!(accepted(p, 13, Press::Key(&enter), true), None);
        assert_eq!(accepted(p, 15, Press::Key(&esc), true), None);
        assert_eq!(
            accepted(p, 15, Press::Key(&space), false),
            Some(hit("I Agree"))
        );
        let unknown = accepted(None, 1, Press::Click, true).unwrap();
        assert_eq!((unknown.button, unknown.uncertain), (None, None));
        assert_eq!(accepted(None, 1, Press::Click, false), None);
    }

    fn hit(button: &str) -> Accepted {
        Accepted {
            button: Some(button.into()),
            uncertain: None,
        }
    }

    #[test]
    fn only_a_press_that_may_have_landed_is_kept() {
        for e in [
            Error::AppUnresponsive("the in-environment helper did not answer `click`".into()),
            Error::HelperFailed("helper exited during \"click\": broken pipe".into()),
        ] {
            assert!(may_have_landed(&e), "{e:?}");
        }
        for e in [
            Error::HelperFailed("no such window: 7".into()),
            Error::HelperFailed("replacement helper exited before handling \"click\"".into()),
            Error::HelperFailed("could not start replacement helper".into()),
            Error::PolicyViolation("refused".into()),
            Error::NotRunning("x".into()),
        ] {
            assert!(!may_have_landed(&e), "{e:?}");
        }
    }

    #[test]
    fn enter_follows_the_focused_control() {
        let ctls = vec![
            ctl(10, "Static", "License Agreement"),
            ctl(11, "RichEdit20W", ""),
            ctl(12, "Button", "I &Agree"),
            ctl(13, "Button", "Cancel"),
        ];
        let enter = keys::parse("enter").unwrap();
        assert_eq!(key_target(&ctls, 11, &enter), Some(12));
        let page = Page {
            hwnd: 1,
            title: "Setup".into(),
            controls: ctls.clone(),
            text: None,
            text_cut: false,
        };
        let in_text = accepted(Some(&page), 11, Press::Key(&enter), false).unwrap();
        assert_eq!(in_text.button.as_deref(), Some("I Agree"));
        assert!(in_text.uncertain.is_some());
        let outside = accepted(Some(&page), 1, Press::Key(&enter), false).unwrap();
        assert!(outside.uncertain.is_none());
        assert!(can_press(&keys::parse("shift+enter").unwrap()));
        assert_eq!(key_target(&ctls, 13, &enter), Some(13));
        assert_eq!(accepts(&ctls, 13), None);
        assert_eq!(key_target(&ctls, 12, &enter), Some(12));
        assert!(!can_press(&keys::parse("w").unwrap()));
        assert!(!can_press(&keys::parse("ctrl+s").unwrap()));
    }

    #[test]
    fn line_ends_are_kept_and_a_long_text_is_cut() {
        assert_eq!(normal_text("a\rb\r\nc"), ("a\nb\nc".to_string(), false));
        let (t, cut) = normal_text(&"\u{e9}".repeat(FULL_TEXT_CAP));
        assert!(cut && t.len() <= FULL_TEXT_CAP);
    }

    #[test]
    fn without_a_run_the_entry_says_it_is_not_recorded() {
        let v = record_with(
            |f| f(None),
            None,
            "click",
            &hit("OK"),
            Some("/p.png"),
            Some("helper died"),
        );
        assert_eq!(v["recorded"], false);
        assert_eq!(v["accepted_by"], "agent");
        assert_eq!(v["picture"], "/p.png");
        assert_eq!(v["press_error"], "helper died");
        assert!(v["uncertain"].is_string());
    }

    #[test]
    fn an_unknown_check_state_does_not_hide_an_acceptance() {
        let ctls = vec![
            ctl(10, "TNewStaticText", "License Agreement"),
            ctl(11, "TNewRadioButton", "I &accept the agreement"),
            ctl(13, "TNewButton", "&Next >"),
        ];
        assert_eq!(accepts(&ctls, 13).as_deref(), Some("Next >"));
    }

    #[test]
    fn msi_checkbox_gates_next_button() {
        let unchecked = vec![
            ctl_checked(
                20,
                "Button",
                "I &accept the terms in the License Agreement",
                false,
            ),
            ctl(21, "Button", "&Next >"),
            ctl(22, "Button", "Cancel"),
        ];
        assert!(is_licence_page("Foo Installer", &unchecked));
        assert_eq!(accepts(&unchecked, 21), None);
        assert_eq!(
            accept_option(&unchecked).and_then(|c| c["hwnd"].as_i64()),
            Some(20)
        );

        let checked = vec![
            ctl_checked(
                20,
                "Button",
                "I &accept the terms in the License Agreement",
                true,
            ),
            ctl(21, "Button", "&Next >"),
            ctl(22, "Button", "Cancel"),
        ];
        assert_eq!(accepts(&checked, 21).as_deref(), Some("Next >"));
        assert!(accept_option(&checked).is_none());
    }

    #[test]
    fn plain_dialog_and_refusing_buttons_never_accept() {
        let plain_dlg = vec![
            ctl(1, "Static", "Welcome to Setup"),
            ctl(2, "Button", "&Next >"),
            ctl(3, "Button", "Cancel"),
        ];
        assert!(!is_licence_page("Setup", &plain_dlg));
        assert_eq!(accepts(&plain_dlg, 2), None);

        let refusing = vec![
            ctl(1, "Static", "License Agreement"),
            ctl(2, "Button", "Cancel"),
            ctl(3, "Button", "&Decline"),
            ctl(4, "Button", "I do not agree"),
            ctl(5, "Button", "&Print"),
        ];
        for h in [2, 3, 4, 5] {
            assert_eq!(accepts(&refusing, h), None, "hwnd {h}");
        }
        assert_eq!(
            decline_button(&refusing).and_then(|c| c["hwnd"].as_i64()),
            Some(3)
        );
    }

    #[test]
    fn key_target_handles_mnemonics_enter_space_and_esc() {
        let ctls = vec![
            ctl(10, "Static", "License Agreement"),
            ctl(11, "Button", "Terms && &Info"),
            ctl(12, "Button", "I &Agree"),
            ctl(13, "Button", "Cancel"),
        ];
        assert_eq!(
            key_target(&ctls, 1, &keys::parse("alt+a").unwrap()),
            Some(12)
        );
        assert_eq!(key_target(&ctls, 1, &keys::parse("alt+t").unwrap()), None);
        assert_eq!(
            key_target(&ctls, 1, &keys::parse("alt+i").unwrap()),
            Some(11)
        );
        assert_eq!(
            key_target(&ctls, 1, &keys::parse("enter").unwrap()),
            Some(12)
        );
        assert_eq!(
            key_target(&ctls, 12, &keys::parse("space").unwrap()),
            Some(12)
        );
        assert_eq!(key_target(&ctls, 1, &keys::parse("space").unwrap()), None);
        assert_eq!(key_target(&ctls, 1, &keys::parse("esc").unwrap()), None);
    }

    #[test]
    fn silent_switch_distinguishes_installers_msiexec_and_programs() {
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| (*x).to_string()).collect() };
        assert_eq!(silent_switch("C:\\bin\\jq.exe", &s(&["-s"]), false), None);
        assert_eq!(
            silent_switch(
                "C:\\windows\\system32\\msiexec.exe",
                &s(&["/i", "x.msi", "/qn"]),
                false
            )
            .as_deref(),
            Some("/qn")
        );
        assert_eq!(
            silent_switch(
                "C:\\windows\\system32\\msiexec.exe",
                &s(&["/x", "x.msi", "/qn"]),
                false
            ),
            None
        );
        assert_eq!(
            silent_switch(
                "C:\\windows\\system32\\msiexec.exe",
                &s(&["/x", "x.msi", "/qn"]),
                true
            ),
            None
        );
        assert_eq!(
            silent_switch("C:\\vmmate\\install\\setup.exe", &s(&["/S"]), true).as_deref(),
            Some("/S")
        );
        for (exe, args) in [
            ("C:\\app\\unins000.exe", "/VERYSILENT"),
            ("C:\\app\\uninstall.exe", "/S"),
            ("C:\\app\\MyApp_Uninstall.exe", "/S"),
            ("C:\\app\\setup.exe", "--accept-eula=false"),
        ] {
            assert_eq!(silent_switch(exe, &s(&[args]), true), None, "{exe}");
        }
        assert_eq!(
            silent_switch("msiexec.exe", &s(&["/iC:\\x.msi", "/qn+"]), false).as_deref(),
            Some("/qn+")
        );
        assert_eq!(
            silent_switch("C:\\bin\\tool.exe", &s(&["-accepteula"]), false).as_deref(),
            Some("-accepteula")
        );
        assert_eq!(
            silent_switch("C:\\bin\\tool.exe", &s(&["ACCEPT_EULA=1"]), false).as_deref(),
            Some("ACCEPT_EULA=1")
        );
    }

    #[test]
    fn record_writes_event_text_file_dedups_and_escapes_title() {
        let root = std::env::temp_dir().join(format!(
            "vmm-licence-{}-{}",
            std::process::id(),
            crate::env::new_id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mut run = Run::create(
            &root,
            "e1",
            "openwine",
            "C:\\windows\\system32\\msiexec.exe",
            &["/i".into(), "C:\\install\\FooApp.msi".into()],
        )
        .unwrap();

        let body = format!("Terms\tline\x07\n{}", "A".repeat(2500));
        let page = Page {
            hwnd: 1,
            title: "Setup \"Foo\"\u{202E}Title".into(),
            controls: vec![
                ctl(10, "Static", "License Agreement\u{200B}"),
                ctl(11, "Button", "I &Agree"),
            ],
            text: Some(body.clone()),
            text_cut: false,
        };

        let first = record_with(
            |f| f(Some(&mut run)),
            Some(&page),
            "click",
            &hit("I Agree"),
            None,
            None,
        );
        assert_eq!(first["accepted_by"], "agent");
        assert_eq!(first["on_behalf_of"], ON_BEHALF_OF);
        assert_eq!(first["program"], "FooApp.msi");
        assert_eq!(first["recorded"], true);
        assert_eq!(first["text_read"], true);
        assert_eq!(first["text_truncated"], true);
        assert_eq!(first["text_chars"], body.chars().count());
        let excerpt = first["text"].as_str().unwrap();
        assert_eq!(excerpt.chars().count(), EXCERPT_CHARS);
        assert!(excerpt.starts_with("Terms\tline\n"));
        assert!(!excerpt.contains('\x07'));
        assert_eq!(first["text_sha256"], sha256_hex(body.as_bytes()));
        assert_eq!(first["text_file"], "licences/1.txt");
        assert_eq!(first["text_note"], TEXT_NOTE);
        assert!(first.get("already_recorded").is_none());
        let win = first["window"].as_str().unwrap();
        assert!(!win.contains('\u{202E}'), "bidi must be escaped: {win}");
        assert!(win.contains("\\u{202e}"), "bidi escape missing: {win}");
        assert!(win.contains("\\u{0022}"), "quote escape missing: {win}");
        let pg = first["page"].as_str().unwrap();
        assert!(!pg.contains('\u{200B}'), "zwsp must be escaped: {pg}");

        let saved_text = std::fs::read_to_string(run.dirs.record.join("licences/1.txt")).unwrap();
        assert_eq!(saved_text, body);

        let on_disk: RunRecord =
            serde_json::from_slice(&std::fs::read(run.dirs.record_file()).unwrap()).unwrap();
        assert_eq!(on_disk.events.len(), 1);
        assert_eq!(on_disk.events[0].kind, "licence_accepted");
        let serialized = serde_json::to_string(&on_disk.events[0].detail).unwrap();
        assert!(serialized.contains("\"accepted_by\":\"agent\""));
        assert!(!serialized.contains("accepted_by\":\"person\""));

        let second = record_with(
            |f| f(Some(&mut run)),
            Some(&page),
            "click",
            &hit("I Agree"),
            None,
            None,
        );
        assert_eq!(second["already_recorded"], true);
        assert_eq!(second["text_file"], "licences/1.txt");
        let on_disk2: RunRecord =
            serde_json::from_slice(&std::fs::read(run.dirs.record_file()).unwrap()).unwrap();
        assert_eq!(on_disk2.events.len(), 1);
        assert!(!run.dirs.record.join("licences/2.txt").exists());

        let page2 = Page {
            text: Some("Other terms".into()),
            ..page
        };
        let doubtful = Accepted {
            uncertain: Some("maybe"),
            ..hit("I Agree")
        };
        let mut press =
            |h: &Accepted| record_with(|f| f(Some(&mut run)), Some(&page2), "key", h, None, None);
        assert!(press(&doubtful).get("already_recorded").is_none());
        let sure = press(&hit("I Agree"));
        assert!(sure.get("already_recorded").is_none() && sure["uncertain"].is_null());
        assert_eq!(press(&hit("I Agree"))["already_recorded"], true);
        let page = page2;

        run.event(
            "started_beside",
            json!({"exe": "C:\\install\\Other.exe", "args": []}),
        )
        .unwrap();
        let other = record_with(
            |f| f(Some(&mut run)),
            Some(&page),
            "click",
            &hit("Accept"),
            None,
            None,
        );
        assert_eq!(other["program"], "Other.exe");
        assert_eq!(text_excerpt("a\u{202e}\"b").0, "a\\u{202e}\"b");

        let _ = std::fs::remove_dir_all(&root);
    }
}
