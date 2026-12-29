//! What the broker decides from the guest's words and the person's pick (docs/designs/file-dialogs.md,
//! "Rules"): the panel's text, the names copies get on the Windows side, the extra rules for a file
//! the guest may write, and the cancel limiter. Pure functions, so every rule has a crate test.

use std::path::{Component, Path};
use std::time::{Duration, Instant};

use vmmate_filewire::{Kind, PanelSpec, Request};

use crate::grants::{Checked, untrusted_text};

/// Longest title the panel shows.
const TITLE_MAX: usize = 120;
/// Longest app name the panel's message shows.
const APP_MAX: usize = 60;
/// Longest name the Save panel starts with, in characters.
const NAME_MAX: usize = 200;
/// Longest name a copy gets, in UTF-8 bytes: the Mac volume allows 255 (Windows 255 UTF-16 units,
/// never fewer than these bytes), and `unique_name`'s " (257)" and the byte copy's `.vmmate-tmp`
/// must still fit.
pub const NAME_BYTES: usize = 236;
/// Longest extension kept whole when a long name is cut.
const EXT_KEEP: usize = 16;
/// Most extensions the panel filters on.
const EXTS_MAX: usize = 64;

/// The panel the broker shows for `req`; `start_dir` is a host folder of the broker's own table.
pub fn panel_spec(req: &Request, start_dir: Option<String>) -> PanelSpec {
    let verb = match req.kind {
        Kind::Open => "open",
        Kind::Save => "save",
    };
    let app = untrusted_text(req.app.trim(), APP_MAX);
    let app = if app.is_empty() {
        "A Windows app".to_string()
    } else {
        format!("\u{201c}{app}\u{201d} (a Windows app)")
    };
    let title = untrusted_text(req.title.trim(), TITLE_MAX);
    let message = match req.kind {
        Kind::Open => {
            format!("{app} asks to {verb} a file. It gets a copy of only what you choose here.")
        }
        Kind::Save => {
            format!("{app} asks to {verb} a file. Only the file you name here is written.")
        }
    };
    PanelSpec {
        kind: req.kind,
        multi: req.multi && req.kind == Kind::Open,
        folders: false,
        title: if title.is_empty() {
            if req.kind == Kind::Open {
                "Open"
            } else {
                "Save"
            }
            .to_string()
        } else {
            title
        },
        message,
        exts: panel_exts(req),
        start_dir,
        default_name: if req.kind == Kind::Save {
            default_name(&req.default_name, &req.def_ext)
        } else {
            String::new()
        },
    }
}

/// The extensions of every filter, or none (every file) when any filter takes every file or a
/// pattern is no plain `*.ext`.
fn panel_exts(req: &Request) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in req.filters.iter().flat_map(|f| f.patterns.iter()) {
        for one in p.split(';') {
            let one = one.trim();
            let Some(ext) = one.strip_prefix("*.") else {
                return Vec::new();
            };
            let plain = !ext.is_empty()
                && ext.len() <= 16
                && ext
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            if !plain {
                return Vec::new();
            }
            let ext = ext.to_ascii_lowercase();
            if !out.contains(&ext) && out.len() < EXTS_MAX {
                out.push(ext);
            }
        }
    }
    out
}

/// The 1-based filter a picked `name` matches, for `nFilterIndex` / `GetFileTypeIndex`: the
/// app's own choice when it matches, else the first filter naming its extension, else the first
/// that takes every file; 0 when none matches (the app keeps its index).
pub fn filter_index(req: &Request, name: &str) -> u32 {
    let ext = name.rsplit_once('.').map(|(_, e)| e);
    let specific = |f: &vmmate_filewire::Filter| {
        f.patterns.iter().flat_map(|p| p.split(';')).any(|p| {
            p.trim()
                .strip_prefix("*.")
                .is_some_and(|x| x != "*" && ext.is_some_and(|e| x.eq_ignore_ascii_case(e)))
        })
    };
    let all = |f: &vmmate_filewire::Filter| {
        f.patterns
            .iter()
            .flat_map(|p| p.split(';'))
            .any(|p| matches!(p.trim(), "*" | "*.*"))
    };
    let n = req.filters.len();
    let chosen = req.filter_index as usize;
    if (1..=n).contains(&chosen)
        && (specific(&req.filters[chosen - 1]) || all(&req.filters[chosen - 1]))
    {
        return chosen as u32;
    }
    let pos = req
        .filters
        .iter()
        .position(specific)
        .or_else(|| req.filters.iter().position(all));
    pos.map_or(0, |i| i as u32 + 1)
}

/// The name the Save panel starts with: the last part of the guest's suggestion, without
/// separators or control characters, with `def_ext` added when it has no extension.
pub fn default_name(suggested: &str, def_ext: &str) -> String {
    let last = suggested
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .trim_start_matches(':');
    let mut name: String = last
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200b}'..='\u{200f}'))
        .take(NAME_MAX)
        .collect();
    name = name.trim().trim_start_matches('.').to_string();
    let ext: String = def_ext
        .trim_start_matches('.')
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .collect();
    if !name.is_empty() && !ext.is_empty() && !name.contains('.') {
        name.push('.');
        name.push_str(&ext);
    }
    name
}

/// The longest start of `s` of at most `max` bytes that ends on a character.
fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A Mac file name as a Windows one: no `<>:"/\|?*` or control characters, no trailing dots
/// or spaces, no reserved device name, ASCII only for an ANSI caller, at most [`NAME_BYTES`]
/// bytes (a long name keeps its extension).
pub fn windows_name(mac: &str, ascii: bool) -> String {
    let mut s: String = mac
        .chars()
        .map(|c| {
            let bad = c.is_control()
                || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                || (ascii && !c.is_ascii());
            if bad { '_' } else { c }
        })
        .collect();
    if s.len() > NAME_BYTES {
        s = match s.rfind('.') {
            Some(i) if i > 0 && s.len() - i <= EXT_KEEP => {
                format!("{}{}", cut(&s[..i], NAME_BYTES - (s.len() - i)), &s[i..])
            }
            _ => cut(&s, NAME_BYTES).to_string(),
        };
    }
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    if s.is_empty() {
        return "file".to_string();
    }
    let stem = s
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.len() == 4
        && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        s.insert(0, '_');
    }
    s
}

/// `name`, or `stem (2).ext`, ... so that it differs from every name in `taken` (compared
/// ignoring case, as Windows does).
pub fn unique_name(name: &str, taken: &[String]) -> String {
    let clash = |n: &str| taken.iter().any(|t| t.eq_ignore_ascii_case(n));
    if !clash(name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (2..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|c| !clash(c))
        .unwrap_or_else(|| name.to_string())
}

/// The rules for a Mac file the guest may change (a Save pick, a write-back), beyond
/// `grants::check_rules`: never a planted-code name (an app bundle, a script, a package)
/// anywhere on the path, never a dot name (`.git`, `.envrc`, `.vscode`, ...), never an
/// executable, never a file with other hard links. `mode`/`nlink` are the file's (0 for a
/// file not made yet). Returns the reason a person reads.
pub fn write_refusal(path: &Path, mode: u32, nlink: u64) -> Option<String> {
    for c in path.components() {
        let Component::Normal(n) = c else {
            continue;
        };
        let n = n.to_string_lossy();
        if n.starts_with('.') {
            return Some(format!(
                "Windows apps cannot write into hidden files or folders such as \u{201c}{}\u{201d}.",
                untrusted_text(&n, 60)
            ));
        }
        if let Some((_, ext)) = n.rsplit_once('.') {
            let ext = ext.to_ascii_lowercase();
            if crate::policy::PLANTED_SUFFIXES.contains(&ext.as_str()) {
                return Some(format!(
                    "Windows apps cannot write Mac apps, scripts or installers (.{ext})."
                ));
            }
        }
    }
    if mode & 0o111 != 0 {
        return Some("Windows apps cannot write a file that can run as a program.".into());
    }
    if nlink > 1 {
        return Some(
            "This file has other names on the Mac (hard links), so it cannot be written.".into(),
        );
    }
    None
}

/// The person-facing reason a checked pick is refused: `check_rules`' message without the
/// path it starts with (the person just chose that path).
pub fn rule_text(err: &crate::error::Error, c: &Checked) -> String {
    let s = err.to_string();
    let why = s
        .split_once("cannot be shared: ")
        .map_or(s.as_str(), |(_, w)| w)
        .trim_end_matches('.');
    let name = c
        .path
        .file_name()
        .map(|n| untrusted_text(&n.to_string_lossy(), 80))
        .unwrap_or_default();
    format!("\u{201c}{name}\u{201d} cannot be given to a Windows app: {why}.")
}

/// Three cancels within 30 s refuse panels for 60 s (a dialog in a loop must not hold the
/// person's screen).
#[derive(Debug, Default)]
pub struct Limiter {
    cancels: Vec<Instant>,
    until: Option<Instant>,
}

const CANCEL_WINDOW: Duration = Duration::from_secs(30);
const CANCELS: usize = 3;
const REFUSE_FOR: Duration = Duration::from_secs(60);

impl Limiter {
    pub fn refusing(&self, now: Instant) -> bool {
        self.until.is_some_and(|u| now < u)
    }

    pub fn cancelled(&mut self, now: Instant) {
        self.cancels
            .retain(|t| now.duration_since(*t) < CANCEL_WINDOW);
        self.cancels.push(now);
        if self.cancels.len() >= CANCELS {
            self.until = Some(now + REFUSE_FOR);
            self.cancels.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_filewire::Filter;

    fn req(kind: Kind) -> Request {
        Request {
            kind,
            ..Default::default()
        }
    }

    #[test]
    fn spec_escapes_guest_text_and_never_takes_its_folder() {
        let mut r = req(Kind::Save);
        r.title = "Save\u{202e}txt.exe\n".into();
        r.app = "Evil\u{0007}".into();
        r.default_name = "..\\..\\.ssh/authorized_keys".into();
        r.initial_dir = "/Users/me/.ssh".into();
        let s = panel_spec(&r, None);
        assert!(
            !s.title.contains('\u{202e}') && !s.title.contains('\n'),
            "{}",
            s.title
        );
        assert!(!s.message.contains('\u{0007}'), "{}", s.message);
        assert_eq!(s.default_name, "authorized_keys");
        assert_eq!(s.start_dir, None);
        assert!(!s.multi);
        let mut o = req(Kind::Open);
        o.multi = true;
        let s = panel_spec(&o, Some("/Users/me/Documents".into()));
        assert!(s.multi);
        assert_eq!(s.title, "Open");
        assert_eq!(s.default_name, "");
        assert_eq!(s.start_dir.as_deref(), Some("/Users/me/Documents"));
    }

    #[test]
    fn filters_become_extensions_or_every_file() {
        let mut r = req(Kind::Open);
        r.filters = vec![
            Filter {
                name: "Text".into(),
                patterns: vec!["*.TXT;*.log".into()],
            },
            Filter {
                name: "Docs".into(),
                patterns: vec!["*.doc".into(), "*.txt".into()],
            },
        ];
        assert_eq!(panel_spec(&r, None).exts, ["txt", "log", "doc"]);
        for all in ["*.*", "*", "a*.txt", "*.t/x", "*."] {
            r.filters.push(Filter {
                name: "All".into(),
                patterns: vec![all.into()],
            });
            assert!(panel_spec(&r, None).exts.is_empty(), "{all}");
            r.filters.pop();
        }
    }

    #[test]
    fn the_pick_chooses_its_filter() {
        let mut r = req(Kind::Save);
        r.filters = vec![
            Filter {
                name: "Text".into(),
                patterns: vec!["*.txt".into()],
            },
            Filter {
                name: "CSV".into(),
                patterns: vec!["*.log;*.CSV".into()],
            },
            Filter {
                name: "All".into(),
                patterns: vec!["*.*".into()],
            },
        ];
        r.filter_index = 1;
        assert_eq!(filter_index(&r, "a.csv"), 2);
        assert_eq!(filter_index(&r, "a.txt"), 1);
        assert_eq!(filter_index(&r, "a.bin"), 3);
        assert_eq!(filter_index(&r, "noext"), 3);
        r.filter_index = 3;
        assert_eq!(
            filter_index(&r, "a.csv"),
            3,
            "the app's own choice when it matches"
        );
        r.filter_index = 9;
        assert_eq!(filter_index(&r, "a.txt"), 1);
        r.filters.pop();
        assert_eq!(filter_index(&r, "a.bin"), 0);
        r.filters.clear();
        assert_eq!(filter_index(&r, "a.txt"), 0);
    }

    #[test]
    fn default_names_get_the_extension_and_lose_paths() {
        assert_eq!(default_name("report", ".txt"), "report.txt");
        assert_eq!(default_name("report.csv", "txt"), "report.csv");
        assert_eq!(default_name("C:\\dir\\a", "t/x"), "a.tx");
        assert_eq!(default_name("..", "txt"), "");
        assert_eq!(default_name(".hidden", ""), "hidden");
        assert_eq!(default_name("a\u{200b}b", ""), "ab");
    }

    #[test]
    fn windows_names_are_safe() {
        assert_eq!(windows_name("a:b?.txt", false), "a_b_.txt");
        assert_eq!(windows_name("dots...", false), "dots");
        assert_eq!(windows_name("   ", false), "file");
        assert_eq!(windows_name("CON.txt", false), "_CON.txt");
        assert_eq!(windows_name("com1", false), "_com1");
        assert_eq!(windows_name("COM10", false), "COM10");
        assert_eq!(windows_name("caf\u{e9}.txt", true), "caf_.txt");
        assert_eq!(windows_name("caf\u{e9}.txt", false), "caf\u{e9}.txt");
        assert_eq!(windows_name(&"x".repeat(500), false).len(), NAME_BYTES);
    }

    #[test]
    fn long_names_are_cut_in_bytes_and_keep_their_extension() {
        for mac in [
            format!("{}.txt", "\u{e9}".repeat(125)),
            format!("{}.txt", "\u{1f600}".repeat(62)),
            "\u{4e2d}".repeat(85),
            format!("{}.{}", "a".repeat(200), "b".repeat(50)),
        ] {
            assert!(mac.len() <= 255, "a name the Mac allows");
            let w = windows_name(&mac, false);
            assert!(w.len() <= NAME_BYTES, "{} bytes", w.len());
            assert!(
                mac.starts_with(w.trim_end_matches(".txt")),
                "cut on a character"
            );
            if mac.ends_with(".txt") {
                assert!(w.ends_with(".txt"), "{w}");
            }
            // the most a dialog's picks add (MAX_PICKS names), and the byte copy's temporary
            assert!(w.len() + " (257)".len() + ".vmmate-tmp".len() <= 255);
        }
        assert_eq!(
            windows_name(&format!("{}.txt", "a ".repeat(200)), false).len(),
            NAME_BYTES
        );
    }

    #[test]
    fn unique_names_ignore_case() {
        let taken = vec!["A.txt".to_string(), "a (2).txt".to_string()];
        assert_eq!(unique_name("a.TXT", &taken), "a (3).TXT");
        assert_eq!(unique_name("b.txt", &taken), "b.txt");
        assert_eq!(unique_name("A", &["a".to_string()]), "A (2)");
    }

    #[test]
    fn write_rules() {
        let ok = Path::new("/Users/me/Documents/a.txt");
        assert_eq!(write_refusal(ok, 0o644, 1), None);
        assert_eq!(write_refusal(ok, 0, 0), None);
        for bad in [
            "/Users/me/src/.git/config",
            "/Users/me/p/.envrc",
            "/Users/me/p/.vscode/tasks.json",
            "/Users/me/Applications/X.app/Contents/Info.plist",
            "/Users/me/run.command",
            "/Users/me/a.PKG",
        ] {
            assert!(write_refusal(Path::new(bad), 0o644, 1).is_some(), "{bad}");
        }
        assert!(write_refusal(ok, 0o755, 1).is_some());
        assert!(write_refusal(ok, 0o644, 2).is_some());
    }

    #[test]
    fn three_cancels_refuse_for_a_minute() {
        let t = Instant::now();
        let mut l = Limiter::default();
        l.cancelled(t);
        l.cancelled(t + Duration::from_secs(40));
        l.cancelled(t + Duration::from_secs(45));
        assert!(
            !l.refusing(t + Duration::from_secs(46)),
            "the first is outside 30 s"
        );
        l.cancelled(t + Duration::from_secs(50));
        assert!(l.refusing(t + Duration::from_secs(51)));
        assert!(l.refusing(t + Duration::from_secs(109)));
        assert!(!l.refusing(t + Duration::from_secs(111)));
    }
}
