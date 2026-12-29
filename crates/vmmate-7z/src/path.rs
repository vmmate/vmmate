//! Archive entry name -> safe relative path.
//!
//! Untrusted names must never escape the destination: absolute paths, `..`, drive letters,
//! alternate data streams (`:`), NUL/control characters and Windows-reserved characters are
//! rejected; `\` and `/` are both separators; empty and `.` components are dropped.

use std::path::PathBuf;

use crate::{Error, Result};

const MAX_COMPONENT_BYTES: usize = 255;
const MAX_DEPTH: usize = 64;

/// Validated relative path components (UTF-8, no separators).
pub fn sanitize(name: &str, max_len: usize) -> Result<Vec<String>> {
    let unsafe_path = |why: &str| Error::UnsafePath(format!("{name:?}: {why}"));
    if name.len() > max_len.saturating_mul(4) {
        return Err(unsafe_path("name too long"));
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(unsafe_path("absolute path"));
    }
    let mut out = Vec::new();
    for comp in name.split(['/', '\\']) {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            return Err(unsafe_path("parent directory component"));
        }
        if comp.len() > MAX_COMPONENT_BYTES {
            return Err(unsafe_path("component too long"));
        }
        if let Some(c) = comp.chars().find(|&c| {
            (c as u32) < 0x20 || matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*' | '\u{7f}')
        }) {
            return Err(unsafe_path(&format!("forbidden character {c:?}")));
        }
        out.push(comp.to_string());
    }
    if out.is_empty() {
        return Err(unsafe_path("empty path"));
    }
    if out.len() > MAX_DEPTH {
        return Err(unsafe_path("too deep"));
    }
    Ok(out)
}

pub(crate) fn join(comps: &[String]) -> PathBuf {
    comps.iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_names_and_normalizes_separators() {
        assert_eq!(
            sanitize("cmd\\git.exe", 100).unwrap(),
            vec!["cmd", "git.exe"]
        );
        assert_eq!(
            sanitize("usr/bin//./bash.exe", 100).unwrap(),
            vec!["usr", "bin", "bash.exe"]
        );
        assert_eq!(sanitize("a b/c.d e", 100).unwrap(), vec!["a b", "c.d e"]);
        assert_eq!(
            sanitize("..foo/bar..", 100).unwrap(),
            vec!["..foo", "bar.."]
        );
    }

    #[test]
    fn rejects_escapes() {
        for bad in [
            "/etc/passwd",
            "\\windows\\system32",
            "..",
            "a/../../b",
            "a\\..\\b",
            "C:\\x",
            "C:x",
            "file.txt:stream",
            "a\0b",
            "a\nb",
            "a/<b>",
            "",
            "./.",
            "//",
        ] {
            assert!(
                matches!(sanitize(bad, 100), Err(Error::UnsafePath(_))),
                "{bad:?}"
            );
        }
        let deep = vec!["d"; MAX_DEPTH + 1].join("/");
        assert!(sanitize(&deep, 10_000).is_err());
        assert!(sanitize(&"x".repeat(300), 10_000).is_err());
        assert!(sanitize(&"x/".repeat(30), 10).is_err());
    }
}
