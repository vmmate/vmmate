//! The broker's log: one JSON line per request, in a file of the controller's (never one a guest
//! can write), capped: past [`CAP`] bytes the file moves to `<name>.1` (one old file kept).

use std::io::Write;
use std::path::Path;

pub const CAP: u64 = 1 << 20;

/// Append `line` (a newline is added) to `path`, rotating first when it would pass `cap`.
pub fn append_capped(path: &Path, line: &str, cap: u64) {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if len > 0 && len + line.len() as u64 + 1 > cap {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::rename(path, old);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

/// A JSON string literal of `s` (quotes, backslashes and control characters escaped).
pub fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_at_the_cap() {
        let d = std::env::temp_dir().join(format!("urlbroker-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("broker.jsonl");
        for _ in 0..10 {
            append_capped(&p, "0123456789", 50);
        }
        let now = std::fs::read_to_string(&p).unwrap();
        let old = std::fs::read_to_string(d.join("broker.jsonl.1")).unwrap();
        assert!(
            now.len() <= 50 && old.len() <= 50,
            "{} {}",
            now.len(),
            old.len()
        );
        assert!(now.lines().count() + old.lines().count() <= 10);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn escapes() {
        assert_eq!(json_str("a\"b\\c\n\u{1}"), "\"a\\\"b\\\\c\\u000a\\u0001\"");
    }
}
