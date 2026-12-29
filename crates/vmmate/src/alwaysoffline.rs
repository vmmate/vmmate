//! Private, optional list of programs that always stay offline (`<home>/always-offline.json`).
//!
//! For a program whose publisher must never be contacted, or that must never update itself, a
//! person may keep a private list of identifying words in `<home>/always-offline.json`:
//! `{"words": ["some program", "other"]}`.
//!
//! When the list is present:
//! - a base whose name matches a word is treated as a recipe base (`recipebase::UNKNOWN`), so its
//!   environments start offline by default and inherit that mark across snapshots and refreshes;
//! - nobody (neither an agent nor the person) can give a network (neither `network: "internet"`
//!   nor a vendor or Steam `egress`, nor `network_set` on an environment or an app, nor an
//!   internet/vendor share request or grant) to a matching base or an environment marked from one;
//!   `policy_for` and broker selection at start enforce offline even if a record, grant or setting
//!   says otherwise. Only editing `always-offline.json` changes this. An environment already online
//!   when a word is added goes offline at its next start or network change: stop it to apply the
//!   list at once;
//! - `apps import` and install `within` copies refuse any bottle or path that matches a word, as
//!   well as any bottle whose `cxbottle.conf` matches or cannot be safely read.
//!
//! Only the person edits this file, by hand. No tool or agent call reads it out, writes it, or
//! removes it. A list that exists but cannot be read or validated fails closed: new environments
//! get no network by default, every network request, `network_set`, `policy_for` and broker start
//! treats the environment as offline without durably marking unmarked bases or environments,
//! snapshots and refreshes of unmarked bases are refused, and imports and `within` paths are
//! refused until the file is fixed or removed.

use std::io::Read;
use std::path::Path;

use serde::Deserialize;

/// File name inside the VMMate home directory.
pub const FILE: &str = "always-offline.json";

const MAX_BYTES: u64 = 64 << 10;
const MAX_WORDS: usize = 64;
const MIN_WORD: usize = 3;
const MAX_WORD: usize = 64;

/// State of `<home>/always-offline.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum List {
    /// File does not exist: the feature is inactive.
    Absent,
    /// Validated, trimmed, lowercased words.
    Words(Vec<String>),
    /// File exists (or could not be checked as absent) and failed open, metadata, size, or format
    /// validation; callers fail closed.
    Damaged,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    words: Vec<String>,
}

/// Load `<home>/always-offline.json` without following symlinks.
pub fn load(home: &Path) -> List {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let path = home.join(FILE);
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return List::Absent,
        Err(_) => return List::Damaged,
    };

    let Ok(meta) = f.metadata() else {
        return List::Damaged;
    };
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if !meta.file_type().is_file() || meta.uid() != euid || (meta.mode() & 0o022) != 0 {
        return List::Damaged;
    }

    let mut buf = Vec::new();
    if f.take(MAX_BYTES + 1).read_to_end(&mut buf).is_err() || buf.len() > MAX_BYTES as usize {
        return List::Damaged;
    }

    let Ok(raw) = serde_json::from_slice::<Raw>(&buf) else {
        return List::Damaged;
    };
    if raw.words.is_empty() || raw.words.len() > MAX_WORDS {
        return List::Damaged;
    }

    let mut words = Vec::with_capacity(raw.words.len());
    for word in raw.words {
        let trimmed = word.trim();
        if !(MIN_WORD..=MAX_WORD).contains(&trimmed.len())
            || !trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b))
        {
            return List::Damaged;
        }
        words.push(trimmed.to_ascii_lowercase());
    }
    List::Words(words)
}

impl List {
    /// Whether a list file is present (valid or damaged).
    pub fn present(&self) -> bool {
        !matches!(self, List::Absent)
    }

    /// Whether the list file exists in a damaged or unreadable state.
    pub fn damaged(&self) -> bool {
        matches!(self, List::Damaged)
    }

    /// Whether `text` matches the list (case-insensitively). `Absent` never matches; `Damaged`
    /// always matches (fail closed).
    pub fn matches(&self, text: &str) -> bool {
        match self {
            List::Absent => false,
            List::Damaged => true,
            List::Words(words) => {
                let low = text.to_lowercase();
                words.iter().any(|w| low.contains(w.as_str()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn tmp_home(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vmm-alwaysoffline-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_list(home: &Path, bytes: &[u8], mode: u32) {
        let p = home.join(FILE);
        std::fs::write(&p, bytes).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn absent_list_is_inactive() {
        let home = tmp_home("absent");
        let list = load(&home);
        assert_eq!(list, List::Absent);
        assert!(!list.present());
        assert!(!list.damaged());
        assert!(!list.matches("anything"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn good_list_and_case_insensitive_match() {
        let home = tmp_home("good");
        write_list(
            &home,
            br#"{"words": ["  Some Program  ", "Other-Tool"]}"#,
            0o600,
        );
        let list = load(&home);
        assert_eq!(
            list,
            List::Words(vec!["some program".into(), "other-tool".into()])
        );
        assert!(list.present());
        assert!(!list.damaged());
        assert!(list.matches("My SOME PROGRAM Copy"));
        assert!(list.matches("prefix-other-tool-v2"));
        assert!(!list.matches("plain-base"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn symlink_and_dangling_symlink_are_damaged() {
        let home = tmp_home("symlink");
        let target = home.join("real.json");
        std::fs::write(&target, br#"{"words": ["offline tool"]}"#).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, home.join(FILE)).unwrap();
        let list = load(&home);
        assert_eq!(list, List::Damaged);
        assert!(list.present());
        assert!(list.damaged());
        assert!(list.matches("anything"));

        std::fs::remove_file(&target).unwrap();
        assert_eq!(load(&home), List::Damaged);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn directory_is_damaged() {
        let home = tmp_home("dir");
        std::fs::create_dir(home.join(FILE)).unwrap();
        assert_eq!(load(&home), List::Damaged);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn group_or_world_writable_is_damaged() {
        let home = tmp_home("perms");
        write_list(&home, br#"{"words": ["offline tool"]}"#, 0o620);
        assert_eq!(load(&home), List::Damaged);
        write_list(&home, br#"{"words": ["offline tool"]}"#, 0o602);
        assert_eq!(load(&home), List::Damaged);
        write_list(&home, br#"{"words": ["offline tool"]}"#, 0o644);
        assert_eq!(load(&home), List::Words(vec!["offline tool".into()]));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn oversized_list_is_damaged() {
        let home = tmp_home("large");
        let mut bytes = br#"{"words": ["offline tool"]}"#.to_vec();
        bytes.resize(MAX_BYTES as usize + 1, b' ');
        write_list(&home, &bytes, 0o600);
        assert_eq!(load(&home), List::Damaged);

        bytes.truncate(MAX_BYTES as usize);
        write_list(&home, &bytes, 0o600);
        assert_eq!(load(&home), List::Words(vec!["offline tool".into()]));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn malformed_json_and_schema_violations_are_damaged() {
        let home = tmp_home("badjson");
        let cases: &[&[u8]] = &[
            br#"{"words": ["offline"#,
            br#"{"words": ["offline"], "extra": true}"#,
            br#"{"words": []}"#,
            br#"{"words": ["ab"]}"#,
            br#"{"words": ["  ab  "]}"#,
            br#"{"words": ["caf\u00e9"]}"#,
            br#"{"words": ["bad\nword"]}"#,
            br#"{"words": ["bad\tword"]}"#,
        ];
        for body in cases {
            write_list(&home, body, 0o600);
            assert_eq!(
                load(&home),
                List::Damaged,
                "expected Damaged for {}",
                String::from_utf8_lossy(body)
            );
        }

        let too_long = format!(r#"{{"words": ["{}"]}}"#, "a".repeat(MAX_WORD + 1));
        write_list(&home, too_long.as_bytes(), 0o600);
        assert_eq!(load(&home), List::Damaged);

        let too_many: Vec<String> = (0..=MAX_WORDS).map(|i| format!(r#""word-{i}""#)).collect();
        let body = format!(r#"{{"words": [{}]}}"#, too_many.join(","));
        write_list(&home, body.as_bytes(), 0o600);
        assert_eq!(load(&home), List::Damaged);

        let _ = std::fs::remove_dir_all(&home);
    }
}
