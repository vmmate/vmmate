//! The scan of a Wine prefix's registry text files (`user.reg`, `system.reg`) for values a guest
//! could have set to put a tracer or foreign code into the processes the Steam designation types
//! into (`steam_login`'s preflight in the controller).
//!
//! Implementation of docs/specs/registry-text-scan.md (rule numbers REG-n below). The
//! scan reads each line the way the probe record of that specification says wineserver loads it,
//! and fails closed: a line it cannot be sure Wine reads the same way is a finding.
//!
//! The crate reads no file: the caller reads the bytes (without following links, capped at
//! [`MAX_FILE`]) and passes the predicates that belong to the controller's policy ([`Policy`]).
//! No input may make it panic (both build profiles abort on a panic): the lints below are the
//! same set as vmmate-fontidx's.

#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic
    )
)]

/// The largest registry file scanned (REG-21); a larger one is a finding.
pub const MAX_FILE: u64 = 64 << 20;
/// Decoded UTF-16 units one line may hold (REG-21); a longer line stops the file's scan.
pub const MAX_LINE: usize = 1 << 20;

/// Findings kept per scan; any finding refuses, so the rest only says that there are more.
pub const MAX_FINDINGS: usize = 64;
/// Characters of a value name a finding quotes; a longer name is cut and marked.
pub const MAX_NAME_SHOWN: usize = 256;
/// The finding added after [`MAX_FINDINGS`].
pub const MORE: &str = "(more findings not listed)";

/// Programs that are never a game besides Steam's own (REG-32): Steam's service, overlay,
/// launchers and helpers, vmmate's helpers, and the Wine programs vmmate's profiles name.
pub const NOT_GAMES: &[&str] = &[
    "steamservice.exe",
    "gameoverlayui.exe",
    "gameoverlayui64.exe",
    "x86launcher.exe",
    "x64launcher.exe",
    "steamsysinfo.exe",
    "streaming_client.exe",
    "helper.exe",
    "vmmate-helper.exe",
    "services.exe",
    "wineboot.exe",
    "explorer.exe",
];

/// Names that make a value a finding whatever its data when a non-ASCII name could be one of them
/// (REG-31 item 1), lower case.
const SPECIAL: &[&str] = &[
    "winedebug",
    "winedlloverrides",
    "__cx_unix_winedlloverrides",
    "winedllpath",
    "wineserver",
    "appinit_dlls",
];
/// Prefixes with the same rule (REG-31 item 1).
const SPECIAL_PREFIXES: &[&str] = &["vmmate_nt_trace", "__cx_unix_", "dyld_"];
/// vmmate's own programs whose native entries an override key may carry (REG-31 item 7).
const OWN_PROGRAMS: &[&str] = &["services.exe", "wineboot.exe", "explorer.exe"];

/// `(exe, dll, data)`: whether vmmate wrote that `AppDefaults` choice for a game ([`Policy`]).
pub type GameChoice<'a> = &'a dyn Fn(&str, &str, &str) -> bool;

/// The controller's predicates the scan applies.
pub struct Policy<'a> {
    /// Whether a variable traces or loads code (the controller's `tracing_var`), called with the
    /// name in ASCII upper case and the value's data (REG-31 item 4).
    pub tracing_var: &'a dyn Fn(&str, &str) -> bool,
    /// Whether a load order loads a native DLL (the controller's `native_order`).
    pub native_order: &'a dyn Fn(&str) -> bool,
    /// Whether vmmate's program of this name (lower case) is the controller's build in the prefix.
    pub own_ok: &'a dyn Fn(&str) -> bool,
    /// With profiles on: whether `AppDefaults\<exe>\DllOverrides` = `data` for DLL `name` is a
    /// choice vmmate wrote for a game (`exe` and `name` lower case; the callee checks REG-32's
    /// game rule and the controller's record). `None`: profiles are off, nothing is exempt.
    pub game_choice: Option<GameChoice<'a>>,
}

/// The findings of a scan, without duplicates, in the order found, at most [`MAX_FINDINGS`] and
/// then [`MORE`].
#[derive(Debug, Default)]
pub struct Findings {
    list: Vec<String>,
}

impl Findings {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a finding (once); false when the list is full and scanning can stop.
    pub fn push(&mut self, f: String) -> bool {
        if self.full() {
            return false;
        }
        if !self.list.contains(&f) {
            if self.list.len() == MAX_FINDINGS {
                self.list.push(MORE.to_string());
                return false;
            }
            self.list.push(f);
        }
        true
    }

    /// Whether no more findings are kept.
    pub fn full(&self) -> bool {
        self.list.len() > MAX_FINDINGS
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn into_vec(self) -> Vec<String> {
        self.list
    }
}

/// White space before a line's first significant character and around `=`: the C locale's
/// (REG-2). Other Unicode spaces are not.
fn c_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r')
}

/// A line whose decoded text is longer than [`MAX_LINE`] (REG-21).
#[derive(Debug)]
struct TooLong;

/// Decode an escaped run (REG-7 to REG-11) up to the first unescaped `end`: the UTF-16 units and
/// the text after `end`; `None` when the text has no unescaped `end`. `left` is what the line
/// may still decode.
fn decode_until<'a>(
    s: &'a str,
    end: char,
    left: &mut usize,
) -> Result<Option<(Vec<u16>, &'a str)>, TooLong> {
    let mut out: Vec<u16> = Vec::new();
    let mut push = |out: &mut Vec<u16>, units: &[u16]| -> Result<(), TooLong> {
        *left = left.checked_sub(units.len()).ok_or(TooLong)?;
        out.extend_from_slice(units);
        Ok(())
    };
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if c == end {
            return Ok(s.get(i + c.len_utf8()..).map(|rest| (out, rest)));
        }
        if c != '\\' {
            let mut b = [0u16; 2];
            push(&mut out, c.encode_utf16(&mut b))?;
            continue;
        }
        let Some((_, e)) = it.next() else {
            return Ok(None);
        };
        let unit = match e {
            'a' => 0x07,
            'b' => 0x08,
            'e' => 0x1b,
            'f' => 0x0c,
            'n' => 0x0a,
            'r' => 0x0d,
            't' => 0x09,
            'v' => 0x0b,
            'x' => {
                let mut v: u32 = 0;
                let mut n = 0;
                while n < 4 {
                    let Some(d) = it.peek().and_then(|&(_, d)| d.to_digit(16)) else {
                        break;
                    };
                    v = v * 16 + d;
                    n += 1;
                    it.next();
                }
                if n == 0 { u32::from('x') } else { v }
            }
            '0'..='7' => {
                let mut v = e.to_digit(8).unwrap_or(0);
                let mut n = 1;
                while n < 3 {
                    let Some(d) = it.peek().and_then(|&(_, d)| d.to_digit(8)) else {
                        break;
                    };
                    v = v * 8 + d;
                    n += 1;
                    it.next();
                }
                v
            }
            other => {
                let mut b = [0u16; 2];
                push(&mut out, other.encode_utf16(&mut b))?;
                continue;
            }
        };
        // at most four hex digits (0xFFFF) or three octal digits (0o777): one UTF-16 unit
        push(&mut out, &[unit as u16])?;
    }
    Ok(None)
}

/// Whether a name could be `target` (lower-case ASCII) when each non-ASCII character may stand
/// for any character and ASCII letters match ignoring case (REG-23); `prefix`: could start with it.
fn could_match(name: &str, target: &str, prefix: bool) -> bool {
    let mut chars = name.chars();
    for t in target.chars() {
        match chars.next() {
            Some(c) if !c.is_ascii() || c.eq_ignore_ascii_case(&t) => {}
            _ => return false,
        }
    }
    prefix || chars.next().is_none()
}

/// The current key (REG-29): whether it is an override key, and the program when it is exactly
/// `Software\Wine\AppDefaults\<exe>\DllOverrides` (lower case).
#[derive(Default)]
struct Key {
    overrides: bool,
    app_exe: Option<String>,
}

impl Key {
    fn from_path(path: &str) -> Key {
        let el: Vec<&str> = path.split('\\').filter(|e| !e.is_empty()).collect();
        let overrides = el
            .last()
            .is_some_and(|l| could_match(l, "dlloverrides", false));
        let app_exe = match el.as_slice() {
            [s, w, a, exe, d]
                if s.eq_ignore_ascii_case("Software")
                    && w.eq_ignore_ascii_case("Wine")
                    && a.eq_ignore_ascii_case("AppDefaults")
                    && d.eq_ignore_ascii_case("DllOverrides") =>
            {
                Some(exe.to_ascii_lowercase())
            }
            _ => None,
        };
        Key { overrides, app_exe }
    }
}

/// A value's data as the policy sees it (REG-30).
struct Data {
    /// The decoded string for string data, else empty.
    text: String,
    /// REG_SZ without a control character.
    plain: bool,
    /// Hex data (`hex:` or `hex(`, in any ASCII letter case) with a backslash in it: the next line may continue it
    /// (REG-19, REG-27). A backslash after string or `dword:` data continues nothing (REG-17).
    continues: bool,
}

/// Parse the data after `=` (white space skipped); `None`: string data without its closing quote.
fn parse_data(d: &str, left: &mut usize) -> Result<Option<Data>, TooLong> {
    let strings: [(&str, bool); 4] = [
        ("\"", true),
        ("str:\"", true),
        ("str(2):\"", false),
        ("str(7):\"", false),
    ];
    for (lead, sz) in strings {
        if let Some(rest) = d.strip_prefix(lead) {
            let Some((units, _)) = decode_until(rest, '"', left)? else {
                return Ok(None);
            };
            let text = String::from_utf16_lossy(&units);
            let plain = sz && !text.chars().any(char::is_control);
            return Ok(Some(Data {
                text,
                plain,
                continues: false,
            }));
        }
    }
    Ok(Some(Data {
        text: String::new(),
        plain: false,
        continues: d
            .get(..4)
            .is_some_and(|m| m.eq_ignore_ascii_case("hex:") || m.eq_ignore_ascii_case("hex("))
            && d.contains('\\'),
    }))
}

/// How a finding names a value: `"<name>"`, or `@` for the default value.
fn shown(name: &str, default: bool) -> String {
    if default {
        return "@".to_string();
    }
    if name.chars().count() <= MAX_NAME_SHOWN {
        return format!("\"{name}\"");
    }
    let cut: String = name.chars().take(MAX_NAME_SHOWN).collect();
    format!("\"{cut}...\"")
}

/// Whether a value must be reported (REG-31).
fn value_counts(name: &str, data: &Data, key: &Key, user: bool, policy: &Policy) -> bool {
    if !name.is_ascii()
        && (SPECIAL.iter().any(|s| could_match(name, s, false))
            || SPECIAL_PREFIXES.iter().any(|p| could_match(name, p, true)))
    {
        return true;
    }
    if name.chars().any(char::is_control) || name.eq_ignore_ascii_case("WINEDEBUG") {
        return true;
    }
    if (policy.tracing_var)(&name.to_ascii_uppercase(), &data.text) {
        return true;
    }
    if (name.eq_ignore_ascii_case("WINEDLLOVERRIDES")
        || name.eq_ignore_ascii_case("__CX_UNIX_WINEDLLOVERRIDES"))
        && !data.plain
    {
        return true;
    }
    if name.eq_ignore_ascii_case("AppInit_DLLs") && !(data.plain && data.text.is_empty()) {
        return true;
    }
    if !key.overrides || (data.plain && !(policy.native_order)(&data.text)) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    let own = data.plain && OWN_PROGRAMS.contains(&lower.as_str()) && (policy.own_ok)(&lower);
    let game = || {
        user && data.plain
            && !name.is_empty()
            && match (policy.game_choice, key.app_exe.as_deref()) {
                (Some(f), Some(exe)) => f(exe, &lower, &data.text),
                _ => false,
            }
    };
    !(own || game())
}

/// Scan one registry text file's bytes; `file` names it in findings (`user.reg`), `user` says
/// whether it is `user.reg` (REG-28, REG-31 item 7).
pub fn scan(file: &str, user: bool, bytes: &[u8], policy: &Policy, out: &mut Findings) {
    if bytes.len() as u64 > MAX_FILE {
        out.push(format!("{file} (unscannable: larger than 64 MiB)"));
        return;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        out.push(format!("{file} (not UTF-8)"));
        return;
    };
    if bytes.contains(&0) {
        out.push(format!("{file} (NUL byte)"));
        return;
    }
    let mut key = Key::default();
    let mut continued = false;
    for (i, raw) in text.split('\n').enumerate() {
        if out.full() {
            return;
        }
        let n = i + 1;
        let line = raw.trim_end_matches('\r');
        if n == 1 && line == "WINE REGISTRY Version 2" {
            continue;
        }
        let t = line.trim_start_matches(c_space);
        let at = |what: &str| format!("{file} line {n} ({what})");
        let mut left = MAX_LINE;
        if continued {
            // a possible continuation: never interpreted (REG-19, REG-27)
            if t.starts_with(['[', '"', '@', '#']) {
                out.push(at("after a continued value"));
            }
            continued = line.contains('\\');
            continue;
        }
        let Some(first) = t.chars().next() else {
            continue;
        };
        // the text after the first character, which is ASCII in every arm that reads it
        let after_first = t.get(1..).unwrap_or("");
        let long = || at("unscannable: line longer than 1 MiB");
        match first {
            ';' => {}
            '#' => {
                let link = t.get(..5).is_some_and(|h| h.eq_ignore_ascii_case("#link"));
                if link && (user || key.overrides) {
                    out.push(at("registry link"));
                }
            }
            '[' => match decode_until(after_first, ']', &mut left) {
                Err(TooLong) => {
                    out.push(long());
                    return;
                }
                Ok(None) => {
                    out.push(at("malformed key"));
                    key = Key::default();
                }
                Ok(Some((units, _))) => {
                    let path = String::from_utf16_lossy(&units);
                    if path.chars().any(char::is_control) {
                        out.push(at("control character in a key name"));
                    }
                    key = Key::from_path(&path);
                }
            },
            '"' | '@' => {
                let (name, rest, default) = if first == '@' {
                    (String::new(), after_first, true)
                } else {
                    match decode_until(after_first, '"', &mut left) {
                        Err(TooLong) => {
                            out.push(long());
                            return;
                        }
                        Ok(Some((units, rest))) => (String::from_utf16_lossy(&units), rest, false),
                        Ok(None) => {
                            out.push(at("malformed value"));
                            continue;
                        }
                    }
                };
                let Some(d) = rest.trim_start_matches(c_space).strip_prefix('=') else {
                    out.push(at("malformed value"));
                    continue;
                };
                let data = match parse_data(d.trim_start_matches(c_space), &mut left) {
                    Err(TooLong) => {
                        out.push(long());
                        return;
                    }
                    Ok(None) => {
                        out.push(at("malformed value"));
                        continue;
                    }
                    Ok(Some(data)) => data,
                };
                continued = data.continues;
                if value_counts(&name, &data, &key, user, policy) {
                    out.push(shown(&name, default));
                }
            }
            _ => {
                out.push(at("unrecognised line"));
            }
        }
    }
}

/// Whether `exe` (lower case) has the shape of a program vmmate may write `AppDefaults` for as a
/// game (REG-32): 5 to 64 characters, ending in `.exe`, of ASCII lower-case letters, digits, `.`,
/// `_`, `-` and space. The caller adds Steam's programs, [`NOT_GAMES`] and the system programs.
pub fn game_shape(exe: &str) -> bool {
    (5..=64).contains(&exe.len())
        && exe.ends_with(".exe")
        && exe.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-' | b' ')
        })
}

/// Whether `exe` (lower case) is a game for REG-32: [`game_shape`], none of `steam` (Steam's own
/// programs) or [`NOT_GAMES`], and not a name in the prefix's system folders (`system`: `None`
/// when they could not be listed, then every name counts as a system program).
pub fn is_game(
    exe: &str,
    steam: &[&str],
    system: Option<&std::collections::HashSet<String>>,
) -> bool {
    game_shape(exe)
        && !steam.contains(&exe)
        && !NOT_GAMES.contains(&exe)
        && system.is_some_and(|s| !s.contains(exe))
}

#[cfg(test)]
mod tests;
