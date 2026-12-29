//! Which bases are recipe bases (fix-r14 follow-up, review 2026-10-28): a controller record per
//! base, `<bases root>/.recipe/<base>.json` = `{"recipe": "<app id>"}`, outside every
//! environment and every base (no guest can write it). Environments of a recipe base (and their
//! forks, snapshots and refreshes) are offline unless their creator says `network: "internet"`,
//! because an app set up by a recipe must not update itself.
//!
//! The record is set by `setup` (its environments are marked, and `base_snapshot` passes the
//! mark on), inherited by every environment and base made from a marked one, and by a one-time
//! migration of the bases that existed before it. Nothing removes a mark automatically: a guest
//! that deletes or renames the app's exe in a base never makes it a plain (online) one.
//! Records written by an earlier build stay valid even when this build does not know the id.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

const DIR: &str = ".recipe";
/// Controller-side base creator records (`<bases root>/.owner/<base>.json`), outside every base
/// so no guest or base file can alter whether an AI agent made or contributed to a base.
const OWNER_DIR: &str = ".owner";
/// Written once the bases that existed before the records were looked at.
const MIGRATED: &str = ".migrated-v1";
/// Fail-closed id returned for a damaged or unreadable record (well-formed, never depends on `APPS`).
pub(crate) const UNKNOWN: &str = "unknown";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    recipe: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerRecord {
    agent_created: bool,
}

fn owner_path(bases_root: &Path, name: &str) -> PathBuf {
    bases_root.join(OWNER_DIR).join(format!("{name}.json"))
}

/// Every base name VMMate itself uses by default across setup, recipes, stores, layers, and the
/// status-bar app: an agent cannot make a base under any of these names (case-insensitive).
pub fn is_reserved_default_base(name: &str) -> bool {
    let default_win = crate::setup::DEFAULT_WINDOWS_BASE;
    if name.eq_ignore_ascii_case(default_win) {
        return true;
    }
    // Every stacked runtime-layer base built on top of the default Windows base (vcrun,
    // dotnet48, vcrun-dotnet48, ...).
    let order = &crate::layers::ORDER;
    let combos = 1usize << order.len();
    for mask in 1..combos {
        let mut ids: Vec<&str> = Vec::new();
        for (i, l) in order.iter().enumerate() {
            if (mask & (1 << i)) != 0 {
                ids.push(l.id);
            }
        }
        if name.eq_ignore_ascii_case(&crate::layers::layered_name(default_win, &ids)) {
            return true;
        }
    }
    // Every known recipe app's default base (setup::APPS, plus SAMPLE in tests).
    if crate::setup::apps().any(|a| name.eq_ignore_ascii_case(a.base)) {
        return true;
    }
    false
}

/// Whether base `name` was made by an AI agent (or inherited from an agent's environment or
/// base), per `<bases_root>/.owner/<name>.json`.
///
/// A base with no owner record at all (made before base creator records existed) is accepted and
/// returns `false` so existing person-created installations keep working. A record that exists
/// but cannot be opened as a regular file without following symlinks or cannot be parsed fails
/// closed and returns `true`.
pub fn is_agent_base(bases_root: &Path, name: &str) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return false;
    }
    let p = owner_path(bases_root, name);
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&p)
    {
        Ok(f) => f,
        // No record at all (base made before this): accepted as non-agent so upgrades keep working.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let mut text = String::new();
    let ok =
        f.metadata().is_ok_and(|m| m.is_file()) && f.take(4096).read_to_string(&mut text).is_ok();
    match serde_json::from_str::<OwnerRecord>(&text) {
        Ok(r) if ok => r.agent_created,
        _ => true,
    }
}

/// Record whether base `name` was made by (or inherited from) an AI agent.
pub fn write_owner(bases_root: &Path, name: &str, agent_created: bool) -> Result<()> {
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return Err(Error::InvalidArgument(format!(
            "invalid base name {name:?}"
        )));
    }
    let dir = bases_root.join(OWNER_DIR);
    if let Err(e) = std::fs::create_dir(&dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(Error::io_path("create", &dir, e));
    }
    let m = std::fs::symlink_metadata(&dir).map_err(|e| Error::io_path("stat", &dir, e))?;
    if !m.is_dir() {
        return Err(Error::InvalidArgument(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let bytes = serde_json::to_vec_pretty(&OwnerRecord { agent_created })
        .map_err(|e| Error::io("serialize base owner", e.into()))?;
    crate::policy::write_durable(&owner_path(bases_root, name), &bytes)
}

/// Remove a base's owner record when base creation failed before the base directory appeared.
pub fn remove_owner_unless_made(bases_root: &Path, name: &str) {
    if !bases_root.join(name).exists() {
        let _ = std::fs::remove_file(owner_path(bases_root, name));
    }
}

/// Refuse an agent-made base when VMMate picks a base for the person by default (`setup`,
/// `apps install`, `apps import`, `store add`, `layers`, default `env_create`, `recipe_run`).
pub fn check_person_default_base(bases_root: &Path, base: &str) -> Result<()> {
    if is_agent_base(bases_root, base) {
        return Err(Error::PolicyViolation(format!(
            "base {base:?} was made by an AI agent, so VMMate will not use it by default for \
             your apps. Remove {} and run `vmmate setup windows` to build a clean base.",
            bases_root.join(base).display()
        )));
    }
    Ok(())
}

/// A well-formed recipe id as a record holds it: 1..=64 chars of `[a-z0-9-]`, starting with a
/// lowercase ASCII letter. Accepts ids written by earlier builds even when unknown to this one.
pub fn valid_recipe(r: &str) -> bool {
    (1..=64).contains(&r.len())
        && r.as_bytes()[0].is_ascii_lowercase()
        && r.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `r` is a recipe app this build knows how to set up (`setup::APPS`).
pub fn known_recipe(r: &str) -> bool {
    crate::setup::app(r).is_some()
}

fn path(bases_root: &Path, name: &str) -> PathBuf {
    bases_root.join(DIR).join(format!("{name}.json"))
}

/// The recipe a base's name says it is: setup's names (`<app id>`, `<app id>-…`), which the
/// controller chooses (a base restored from a backup or added after the migration).
fn by_name(name: &str) -> Option<&'static str> {
    crate::setup::apps()
        .find(|a| name == a.id || name.starts_with(&format!("{}-", a.id)))
        .map(|a| a.id)
}

/// Base `name`'s recipe, if it is a recipe base: its record, else its name (`by_name`). A
/// record that is not a plain file of the expected shape fails closed and returns `"unknown"`
/// (offline, independent of `setup::APPS`).
pub fn read(bases_root: &Path, name: &str) -> Option<String> {
    use std::os::unix::fs::OpenOptionsExt;
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return None;
    }
    let p = path(bases_root, name);
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&p)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return by_name(name).map(str::to_string);
        }
        Err(_) => return Some(UNKNOWN.to_string()),
    };
    let mut text = String::new();
    let ok =
        f.metadata().is_ok_and(|m| m.is_file()) && f.take(4096).read_to_string(&mut text).is_ok();
    match serde_json::from_str::<Record>(&text) {
        Ok(r) if ok && valid_recipe(&r.recipe) => Some(r.recipe),
        _ => Some(UNKNOWN.to_string()),
    }
}

/// Mark base `name` as a recipe base of `recipe` (never unmarks). Accepts any well-formed id
/// so marks inherit across forks and snapshots even when this build does not know the id.
pub fn write(bases_root: &Path, name: &str, recipe: &str) -> Result<()> {
    if !valid_recipe(recipe) {
        return Err(Error::InvalidArgument(format!(
            "invalid recipe id {recipe:?}"
        )));
    }
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return Err(Error::InvalidArgument(format!(
            "invalid base name {name:?}"
        )));
    }
    let dir = bases_root.join(DIR);
    if let Err(e) = std::fs::create_dir(&dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(Error::io_path("create", &dir, e));
    }
    let m = std::fs::symlink_metadata(&dir).map_err(|e| Error::io_path("stat", &dir, e))?;
    if !m.is_dir() {
        return Err(Error::InvalidArgument(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let bytes = serde_json::to_vec_pretty(&Record {
        recipe: recipe.to_string(),
    })
    .map_err(|e| Error::io("serialize base recipe", e.into()))?;
    crate::policy::write_durable(&path(bases_root, name), &bytes)
}

/// Whether `rel` (relative, `/`-separated) exists under `root` without following any link on
/// the way (a link anywhere in the path is not the app).
fn exists_no_follow(root: &Path, rel: &str) -> bool {
    let mut p = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').filter(|c| !c.is_empty()).collect();
    for (i, c) in parts.iter().enumerate() {
        if *c == ".." {
            return false;
        }
        p.push(c);
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            return false;
        };
        let last = i + 1 == parts.len();
        if m.file_type().is_symlink() || (!last && !m.is_dir()) || (last && !m.is_file()) {
            return false;
        }
    }
    !parts.is_empty()
}

/// Where the known recipe apps live in a prefix (`setup::APPS` install paths).
fn app_paths() -> Vec<(&'static str, &'static str)> {
    crate::setup::apps()
        .filter_map(|a| a.installed.first().map(|p| (a.id, *p)))
        .collect()
}

/// The recipe a base that predates the records is: its name is setup's (`<app id>-…`), or a
/// known app is installed in it (read without following links).
fn detect(bases_root: &Path, name: &str) -> Option<&'static str> {
    if let Some(id) = by_name(name) {
        return Some(id);
    }
    let dir = bases_root.join(name);
    app_paths()
        .into_iter()
        .find(|(_, p)| exists_no_follow(&dir, p))
        .map(|(id, _)| id)
}

/// Once per bases root: mark every existing base that is a recipe base (by name or by a known
/// app in it) and has no record yet. Returns the bases marked.
pub fn migrate(bases_root: &Path) -> Vec<String> {
    let marker = bases_root.join(DIR).join(MIGRATED);
    if std::fs::symlink_metadata(&marker).is_ok() {
        return vec![];
    }
    let mut marked = Vec::new();
    let mut failed = false;
    let Ok(rd) = std::fs::read_dir(bases_root) else {
        return marked;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if std::fs::symlink_metadata(path(bases_root, &name)).is_ok() {
            continue;
        }
        if let Some(r) = detect(bases_root, &name) {
            match write(bases_root, &name, r) {
                Ok(()) => marked.push(name),
                Err(e) => {
                    failed = true;
                    eprintln!("vmmate: recipe base {name}: record not written: {e}");
                }
            }
        }
    }
    // a failed record leaves the migration to the next start
    if !failed && std::fs::create_dir_all(bases_root.join(DIR)).is_ok() {
        let _ = crate::policy::write_durable(&marker, b"1\n");
    }
    marked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_migration_and_no_unmarking() {
        let root = std::env::temp_dir().join(format!("vmm-recipebase-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mk = |name: &str, exe: Option<&str>| {
            let d = root.join(name);
            std::fs::create_dir_all(d.join("drive_c")).unwrap();
            if let Some(rel) = exe {
                let p = d.join(rel);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, b"MZ").unwrap();
            }
        };
        mk("win64-ref1", None);
        mk("sample-settings-base", None); // by setup's name
        mk("plain-with-app", Some(crate::setup::SAMPLE.installed[0]));
        // a link in the path is not the app
        mk("linked", None);
        std::os::unix::fs::symlink(
            root.join("plain-with-app/drive_c/Program Files"),
            root.join("linked/drive_c/Program Files"),
        )
        .unwrap();
        assert_eq!(read(&root, "win64-ref1"), None);
        let mut m = migrate(&root);
        m.sort();
        assert_eq!(m, ["plain-with-app", "sample-settings-base"]);
        assert_eq!(
            read(&root, "plain-with-app").as_deref(),
            Some("sample-settings")
        );
        assert_eq!(read(&root, "win64-ref1"), None);
        assert_eq!(read(&root, "linked"), None);
        // the guest removes the exe: still a recipe base; a migration runs once
        std::fs::remove_file(
            root.join("plain-with-app")
                .join(crate::setup::SAMPLE.installed[0]),
        )
        .unwrap();
        mk("later", Some(crate::setup::SAMPLE.installed[0]));
        assert!(migrate(&root).is_empty());
        assert_eq!(
            read(&root, "plain-with-app").as_deref(),
            Some("sample-settings")
        );
        // a damaged record fails closed to "unknown"; malformed ids are refused; names never escape
        std::fs::write(path(&root, "win64-ref1"), b"{").unwrap();
        assert_eq!(read(&root, "win64-ref1").as_deref(), Some("unknown"));
        assert!(write(&root, "x", "BAD!").is_err());
        assert!(write(&root, "x", "").is_err());
        assert!(write(&root, "../x", "sample-settings").is_err());
        assert!(write(&root, "x", "1leading-digit").is_err());
        assert_eq!(read(&root, "../x"), None);
        // no record (restored from a backup, or added after the migration): setup's name says
        assert_eq!(
            read(&root, "sample-settings-restored").as_deref(),
            Some("sample-settings")
        );
        assert_eq!(
            read(&root, "sample-settings").as_deref(),
            Some("sample-settings")
        );
        assert_eq!(read(&root, "sample-settingsx"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A record with a well-formed id unknown to this build stays a recipe base, can be
    /// inherited by `write`, and reads back unchanged; a damaged record fails closed to
    /// `"unknown"`, which is itself well-formed and inheritable without consulting `APPS`.
    #[test]
    fn unknown_recipe_id_is_kept_and_inherited() {
        let root =
            std::env::temp_dir().join(format!("vmm-recipebase-unknown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(DIR)).unwrap();

        let id = "legacy-app-1";
        assert!(valid_recipe(id) && !known_recipe(id));
        assert!(valid_recipe(UNKNOWN) && !known_recipe(UNKNOWN));
        assert!(valid_recipe(&"a".repeat(64)));
        assert!(!valid_recipe(&"a".repeat(65)));
        assert!(!valid_recipe("-leading"));
        assert!(!valid_recipe("has_underscore"));
        assert!(!valid_recipe("Upper"));

        // Existing record written by an earlier build is read back intact.
        std::fs::write(path(&root, "old-base"), format!(r#"{{"recipe":"{id}"}}"#)).unwrap();
        assert_eq!(read(&root, "old-base").as_deref(), Some(id));

        // Inherited onto a fork/snapshot base via `write`, then read back.
        write(&root, "fork-base", id).unwrap();
        assert_eq!(read(&root, "fork-base").as_deref(), Some(id));

        // Unreadable or malformed record fails closed to "unknown", which can also be inherited.
        std::fs::write(path(&root, "bad-id"), r#"{"recipe":"NOT_VALID"}"#).unwrap();
        let fallback = read(&root, "bad-id").unwrap();
        assert_eq!(fallback, "unknown");
        write(&root, "fork-of-bad", &fallback).unwrap();
        assert_eq!(read(&root, "fork-of-bad").as_deref(), Some("unknown"));

        // A symlink in place of a record file is unreadable (O_NOFOLLOW) and fails closed.
        std::os::unix::fs::symlink(path(&root, "old-base"), path(&root, "link-rec")).unwrap();
        assert_eq!(read(&root, "link-rec").as_deref(), Some("unknown"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A record that cannot be written leaves the migration to the next start (no marker).
    #[test]
    fn a_failed_record_leaves_the_migration_pending() {
        let root = std::env::temp_dir().join(format!("vmm-recipebase-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sample-settings-a/drive_c")).unwrap();
        std::fs::write(root.join(DIR), b"not a directory").unwrap();
        assert!(migrate(&root).is_empty());
        std::fs::remove_file(root.join(DIR)).unwrap();
        assert!(!root.join(DIR).join(MIGRATED).exists());
        assert_eq!(migrate(&root), ["sample-settings-a"]);
        assert!(root.join(DIR).join(MIGRATED).exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
