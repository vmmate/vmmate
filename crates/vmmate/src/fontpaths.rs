//! The engine's own fonts in a cloned prefix's registry.
//!
//! win32u registers the fonts it finds in the engine's data directory (`marlett.ttf`,
//! `symbol.ttf`, ...) as external fonts, under the engine's path:
//! `"Marlett (TrueType)"="\??\unix\Users\...\engines\<engine>\Wine.app\...\share\wine\fonts\marlett.ttf"`
//! in `HKLM\Software\Microsoft\Windows[ NT]\CurrentVersion\Fonts` and
//! `HKCU\Software\Wine\Fonts\External Fonts`. A base built by another engine (or an engine
//! copy at another path) carries that engine's path, so the first session of every
//! environment rewrote the values, and wineserver rewrote the whole 3.5 MB system.reg on
//! exit. `env_create` points these values at the running engine's copy of the same file
//! before the first boot, offline, only where the file exists there.
//!
//! A changed key also gets a new last write time (`#time=`), as wineserver gives a key on
//! every change: win32u's registry font snapshot (patch 0020) identifies these keys'
//! content by that time and their counts, so an offline edit must move it too.

use std::path::Path;

use serde_json::{Value, json};

use crate::error::Result;
use crate::services::{key_body, write_reg};

const SYSTEM_KEYS: &[&str] = &[
    "Software\\Microsoft\\Windows\\CurrentVersion\\Fonts",
    "Software\\Microsoft\\Windows NT\\CurrentVersion\\Fonts",
];
const USER_KEYS: &[&str] = &["Software\\Wine\\Fonts\\External Fonts"];
/// What follows the engine's root in a data font's path, as .reg text.
const DATA_FONTS: &str = "\\\\share\\\\wine\\\\fonts\\\\";
const UNIX: &str = "\"\\\\??\\\\unix\\\\";

/// The engine root as the .reg text of the Wine NT path its data fonts start with
/// (`/Users/x/e/wine` -> `\\??\\unix\\Users\\x\\e\\wine`). None for a path .reg would
/// escape (non-ASCII, quotes, backslashes).
fn engine_root_text(wine_root: &Path) -> Option<String> {
    let s = wine_root.to_str()?;
    if !s.is_ascii() || s.contains(['"', '\\']) || !s.starts_with('/') {
        return None;
    }
    Some(format!(
        "\\\\??\\\\unix{}",
        s.trim_end_matches('/').replace('/', "\\\\")
    ))
}

/// Now as a Windows FILETIME (100 ns units since 1601), the unit of wineserver's key times.
fn filetime_now() -> u64 {
    let since_1970 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    116_444_736_000_000_000 + (since_1970.as_nanos() / 100) as u64
}

/// Rewrite, in the value lines of `keys`, data-font paths under another engine root to
/// `root` (the .reg text from `engine_root_text`) when `exists(file name)`; a key that
/// changed gets the last write time `now`, or its old time + 1 if that is later. Returns
/// the new text and how many values changed.
fn rewrite(
    mut text: String,
    keys: &[&str],
    root: &str,
    exists: &dyn Fn(&str) -> bool,
    now: u64,
) -> (String, usize) {
    let mut changed = 0;
    for key in keys {
        let Some((body, end)) = key_body(&text, key) else {
            continue;
        };
        let mut out = String::with_capacity(end - body + 32);
        let mut old_time = None;
        let mut values = 0;
        for line in text[body..end].split_inclusive('\n') {
            if let Some(t) = line.strip_prefix("#time=") {
                old_time = u64::from_str_radix(t.trim_end(), 16).ok();
                continue;
            }
            match rewrite_line(line, root, exists) {
                Some(new) => {
                    values += 1;
                    out.push_str(&new);
                }
                None => out.push_str(line),
            }
        }
        if values > 0 {
            changed += values;
            let time = now.max(old_time.map_or(0, |t| t.saturating_add(1)));
            out.insert_str(0, &format!("#time={time:x}\n"));
            text.replace_range(body..end, &out);
        }
    }
    (text, changed)
}

/// `"name"="\\??\\unix\\<other root>\\share\\wine\\fonts\\<file>"` -> the same under `root`.
fn rewrite_line(line: &str, root: &str, exists: &dyn Fn(&str) -> bool) -> Option<String> {
    let eq = line.find("\"=")? + 2;
    let data = line[eq..].trim_end();
    if !data.starts_with(UNIX) || !data.ends_with('"') {
        return None;
    }
    let inner = &data[1..data.len() - 1];
    let at = inner.rfind(DATA_FONTS)?;
    let (old_root, rest) = (&inner[..at], &inner[at + DATA_FONTS.len()..]);
    if old_root == root || rest.is_empty() || rest.contains(['\\', '/', '"']) {
        return None;
    }
    if !exists(rest) {
        return None;
    }
    let nl = &line[eq + data.len()..];
    Some(format!("{}\"{root}{DATA_FONTS}{rest}\"{nl}", &line[..eq]))
}

/// Apply to a stopped prefix: `wine_root` is the engine's `.../Wine.app/Contents/Resources/wine`.
pub fn apply(prefix: &Path, wine_root: &Path) -> Result<Value> {
    let root_path = std::fs::canonicalize(wine_root).unwrap_or_else(|_| wine_root.to_path_buf());
    let Some(root) = engine_root_text(&root_path) else {
        return Ok(json!({"changed": 0, "skipped": "engine path not representable"}));
    };
    let fonts = root_path.join("share/wine/fonts");
    let exists = |f: &str| fonts.join(f).is_file();
    let mut total = 0;
    let now = filetime_now();
    for (file, keys) in [("system.reg", SYSTEM_KEYS), ("user.reg", USER_KEYS)] {
        let path = prefix.join(file);
        let Some(text) = crate::services::read_reg(&path)? else {
            continue;
        };
        let (text, n) = rewrite(text, keys, &root, &exists, now);
        if n > 0 {
            write_reg(&path, &text)?;
            total += n;
        }
    }
    Ok(json!({"changed": total}))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "\\\\??\\\\unix\\\\Users\\\\o\\\\.vmmate\\\\engines\\\\wine-cx26.3-vmm3\\\\Wine.app\\\\Contents\\\\Resources\\\\wine";

    fn reg(root: &str) -> String {
        format!(
            "WINE REGISTRY Version 2\n\n[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts] 1791879856\n#time=1dd5aec3c4ba5f2\n\"Arial (TrueType)\"=\"arial.ttf\"\n\"Marlett (TrueType)\"=\"{root}\\\\share\\\\wine\\\\fonts\\\\marlett.ttf\"\n\"Host (TrueType)\"=\"\\\\??\\\\unix\\\\System\\\\Library\\\\Fonts\\\\Host.ttf\"\n\"Gone (TrueType)\"=\"{root}\\\\share\\\\wine\\\\fonts\\\\gone.ttf\"\n\n[Software\\\\Other] 1\n\"Marlett (TrueType)\"=\"{root}\\\\share\\\\wine\\\\fonts\\\\marlett.ttf\"\n"
        )
    }

    #[test]
    fn data_fonts_follow_the_engine() {
        let new = engine_root_text(Path::new(
            "/Users/o/.vmmate/engines/wine-cx26.3-vmm5/Wine.app/Contents/Resources/wine",
        ))
        .unwrap();
        assert_eq!(
            new,
            "\\\\??\\\\unix\\\\Users\\\\o\\\\.vmmate\\\\engines\\\\wine-cx26.3-vmm5\\\\Wine.app\\\\Contents\\\\Resources\\\\wine"
        );
        let exists = |f: &str| f == "marlett.ttf";
        // `now` older than the key's time: the time still moves forward, by one tick.
        let (out, n) = rewrite(reg(OLD), SYSTEM_KEYS, &new, &exists, 0x1dd5aec3c4ba000);
        assert_eq!(n, 1);
        assert!(out.contains("Fonts] 1791879856\n#time=1dd5aec3c4ba5f3\n\"Arial"));
        assert_eq!(out.matches("#time=").count(), 1);
        // Marlett moves, the host font and a file the engine lacks stay, other keys stay.
        let marlett =
            format!("\"Marlett (TrueType)\"=\"{new}\\\\share\\\\wine\\\\fonts\\\\marlett.ttf\"\n");
        assert_eq!(out.matches(&marlett).count(), 1);
        assert!(out.contains("Host.ttf"));
        assert!(out.contains(&format!("{OLD}\\\\share\\\\wine\\\\fonts\\\\gone.ttf")));
        assert!(out.contains(&format!(
            "[Software\\\\Other] 1\n\"Marlett (TrueType)\"=\"{OLD}"
        )));
        // Already current: nothing to do.
        let (again, n) = rewrite(out.clone(), SYSTEM_KEYS, &new, &exists, u64::MAX);
        assert_eq!((n, again), (0, out));
    }

    #[test]
    fn a_changed_key_gets_a_time() {
        let exists = |_: &str| true;
        let new = "\\\\??\\\\unix\\\\new";
        // No #time line yet: one is added, with `now`.
        let text = format!(
            "[Software\\\\Wine\\\\Fonts\\\\External Fonts] 1\n\"M\"=\"{OLD}\\\\share\\\\wine\\\\fonts\\\\m.ttf\"\n\n"
        );
        let (out, n) = rewrite(text, USER_KEYS, new, &exists, 0x1dd5aec3c4ba5f2);
        assert_eq!(n, 1);
        assert!(
            out.starts_with("[Software\\\\Wine\\\\Fonts\\\\External Fonts] 1\n#time=1dd5aec3c4ba5f2\n\"M\"=\"\\\\??\\\\unix\\\\new\\\\share"),
            "{out}"
        );
        // A real clock reads later than that 2026 time.
        assert!(filetime_now() > 0x1dd5aec3c4ba5f2);
    }

    #[test]
    fn odd_paths_are_left_alone() {
        assert!(engine_root_text(Path::new("/Users/ö/wine")).is_none());
        assert!(engine_root_text(Path::new("relative/wine")).is_none());
        assert!(engine_root_text(Path::new("/a\"b/wine")).is_none());
        let exists = |_: &str| true;
        for line in [
            "\"A\"=\"\\\\??\\\\unix\\\\x\\\\share\\\\wine\\\\fonts\\\\\"\n",
            "\"A\"=\"\\\\??\\\\unix\\\\x\\\\share\\\\wine\\\\fonts\\\\a\\\\b.ttf\"\n",
            "\"A\"=\"C:\\\\x\\\\share\\\\wine\\\\fonts\\\\a.ttf\"\n",
            "\"A\"=dword:00000001\n",
            "#time=1\n",
        ] {
            assert_eq!(
                rewrite_line(line, "\\\\??\\\\unix\\\\new", &exists),
                None,
                "{line}"
            );
        }
    }
}
