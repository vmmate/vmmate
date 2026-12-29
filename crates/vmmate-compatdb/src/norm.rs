//! Title matching: a title, a file name or a version-resource name -> a token set; entries are
//! matched by Jaccard similarity over their keys (every key token must be in the query) (name, id, program and installer file names).

use crate::db::Entry;

/// Longest title looked at, and most tokens kept.
const MAX_TITLE: usize = 256;
const MAX_TOKENS: usize = 16;

/// Words that say nothing about which app it is.
const NOISE: &[&str] = &[
    "setup",
    "installer",
    "install",
    "x64",
    "x86",
    "win64",
    "win32",
    "win",
    "64bit",
    "32bit",
    "bit",
    "portable",
    "amd64",
    "arm64",
    "x86_64",
    "windows",
    "release",
    "full",
    "offline",
    "web",
    "the",
    "for",
    // vendors: "Mozilla Firefox" is Firefox, and "Microsoft Edge WebView2 Runtime" is not Edge
    "microsoft",
    "mozilla",
    "google",
];

/// Lower-case alphanumeric tokens (`+` kept: Notepad++ is not Notepad); version numbers (digit tokens after the first, `v1`) and noise
/// words dropped. `7-Zip 26.04` -> [7, zip]; `npp.8.9.8.1.portable.x64` -> [npp].
pub fn tokens(s: &str) -> Vec<String> {
    let s: String = s.chars().take(MAX_TITLE).collect();
    let mut out: Vec<String> = Vec::new();
    for raw in s
        .to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '+'))
    {
        let raw = raw.trim_start_matches('+');
        if raw.is_empty() {
            continue;
        }
        let digits = raw.chars().all(|c| c.is_ascii_digit());
        let version =
            raw.len() > 1 && raw.starts_with('v') && raw[1..].chars().all(|c| c.is_ascii_digit());
        if (digits && !out.is_empty()) || version || NOISE.contains(&raw) {
            continue;
        }
        if !out.iter().any(|t| t == raw) {
            out.push(raw.to_string());
        }
        if out.len() >= MAX_TOKENS {
            break;
        }
    }
    out
}

/// A file name's stem (no folder, no extension) as tokens.
pub fn file_tokens(name: &str) -> Vec<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = match base.rsplit_once('.') {
        Some((s, ext)) if !s.is_empty() && ext.len() <= 4 => s,
        _ => base,
    };
    tokens(stem)
}

/// The name without parenthesized remarks: `Notepad++ 7.9.5 (2021, 32-bit)` -> `Notepad++ 7.9.5`.
fn strip_parens(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0u32;
    for c in s.chars().take(MAX_TITLE) {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// The name up to its version: `Sublime Text 4 build 4215` -> [sublime, text],
/// `OpenTTD 15.3 + OpenGFX 8.0` -> [openttd], `7-Zip 26.04` -> [7, zip].
fn base_tokens(name: &str) -> Vec<String> {
    let s = strip_parens(name);
    let mut kept: Vec<&str> = Vec::new();
    for w in s.split_whitespace() {
        let core = w.trim_matches(|c: char| !c.is_alphanumeric());
        let numeric = !core.is_empty() && core.chars().all(|c| c.is_ascii_digit() || c == '.');
        if numeric && kept.iter().any(|k| k.chars().any(char::is_alphanumeric)) {
            break;
        }
        kept.push(w);
    }
    tokens(&kept.join(" "))
}

/// A name's token set for exact matching (sorted; parenthesized remarks dropped).
/// Numbers are kept here ("Battlefield 1" is not "Battlefield 6", "Helldivers" not "Helldivers 2").
pub fn exact_key(name: &str) -> Vec<String> {
    let s: String = strip_parens(name).chars().take(MAX_TITLE).collect();
    let mut t: Vec<String> = s
        .to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '+'))
        .filter(|w| !w.is_empty() && !NOISE.contains(w))
        .map(str::to_string)
        .take(MAX_TOKENS)
        .collect();
    t.sort();
    t.dedup();
    t
}

pub fn entry_keys(e: &Entry) -> Vec<Vec<String>> {
    let mut keys = vec![
        base_tokens(&e.name),
        tokens(&strip_parens(&e.name)),
        tokens(&e.id),
    ];
    keys.extend(e.exe.iter().map(|x| file_tokens(x)));
    keys.extend(e.files.iter().map(|x| file_tokens(x)));
    keys.retain(|k| !k.is_empty());
    keys.dedup();
    keys
}

/// Jaccard similarity of two token sets, 0 unless every token of the entry key `k` is in the
/// query (`Visual Studio` is not `Visual Studio Code`, `Paint` is not `Paint.NET`).
pub fn score(q: &[String], k: &[String]) -> f32 {
    if q.is_empty() || k.is_empty() || !k.iter().all(|t| q.contains(t)) {
        return 0.0;
    }
    let both = q.iter().filter(|t| k.contains(t)).count();
    let any = q.len() + k.len() - both;
    both as f32 / any as f32
}
