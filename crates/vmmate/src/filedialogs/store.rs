//! File grants (`fgr-`): one record per file a person picked in a Windows app's dialog, in
//! `<home>/file-grants.json` beside the other grant stores and under the same lock. The running
//! broker of the environment holds each file's descriptor; a record gone from here (`share_revoke`)
//! makes it drop the descriptor and remove the copy within a second. Session-scoped: a broker that
//! starts removes its environment's old records (after telling the person about an interrupted
//! write-back), and one that stops removes its own.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::grants::Store;

/// One picked file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileGrant {
    pub id: String,
    pub env: String,
    /// The Mac file, as its descriptor named it at the pick.
    pub path: PathBuf,
    /// `open` (read-only unless the person agrees to a write-back) or `save`.
    pub mode: String,
    /// The copy, as the Windows app sees it.
    pub windows_path: String,
    pub added_ms: u64,
    /// A write-back to the Mac file was under way (set before, cleared after): a broker that
    /// finds it set tells the person the Mac file may be incomplete.
    #[serde(default)]
    pub pushing: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct GrantFile {
    grants: Vec<FileGrant>,
}

fn path(st: &Store) -> PathBuf {
    st.home.join("file-grants.json")
}

fn load(st: &Store) -> Result<GrantFile> {
    let p = path(st);
    match std::fs::read(&p) {
        Ok(b) => serde_json::from_slice(&b)
            .map_err(|e| Error::InvalidArgument(format!("{}: {e}", p.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(GrantFile::default()),
        Err(e) => Err(Error::io_path("read", &p, e)),
    }
}

fn save(st: &Store, f: &GrantFile) -> Result<()> {
    let p = path(st);
    let tmp = p.with_extension("json.tmp");
    let b = serde_json::to_vec_pretty(f).map_err(|e| Error::InvalidArgument(e.to_string()))?;
    std::fs::write(&tmp, b).map_err(|e| Error::io_path("write", &tmp, e))?;
    std::fs::rename(&tmp, &p).map_err(|e| Error::io_path("rename", &p, e))
}

fn edit<T>(st: &Store, f: impl FnOnce(&mut GrantFile) -> Result<T>) -> Result<T> {
    st.locked(|| {
        let mut g = load(st)?;
        let out = f(&mut g)?;
        save(st, &g)?;
        Ok(out)
    })
}

/// Every record (a store that cannot be read is an error: a revoke must not look done).
pub fn all(st: &Store) -> Result<Vec<FileGrant>> {
    Ok(load(st)?.grants)
}

/// The ids of `env`'s records.
pub fn ids_of(st: &Store, env: &str) -> Result<Vec<String>> {
    Ok(all(st)?
        .into_iter()
        .filter(|g| g.env == env)
        .map(|g| g.id)
        .collect())
}

pub fn add(st: &Store, g: FileGrant) -> Result<()> {
    edit(st, |f| {
        f.grants.push(g);
        Ok(())
    })
}

/// Mark or clear the write-back of `id`. Marking a record that is gone is `NotFound`: the grant
/// was revoked, and the write must not happen (clearing one that is gone is fine).
pub fn set_pushing(st: &Store, id: &str, on: bool) -> Result<()> {
    edit(st, |f| {
        match f.grants.iter_mut().find(|g| g.id == id) {
            Some(g) => g.pushing = on,
            None if on => return Err(Error::NotFound(format!("file grant {id}"))),
            None => {}
        }
        Ok(())
    })
}

/// Look up the environment owning file grant `id` without modifying the store.
pub(crate) fn grant_env(st: &Store, id: &str) -> Result<String> {
    all(st)?
        .into_iter()
        .find(|g| g.id == id)
        .map(|g| g.env)
        .ok_or_else(|| Error::NotFound(format!("file grant {id}")))
}

/// Remove `id` (anyone may: it only reduces access); returns its environment.
pub fn revoke(st: &Store, id: &str) -> Result<(Value, Option<String>)> {
    edit(st, |f| {
        let i = f
            .grants
            .iter()
            .position(|g| g.id == id)
            .ok_or_else(|| Error::NotFound(format!("file grant {id}")))?;
        let g = f.grants.remove(i);
        Ok((
            json!({"revoked": id, "env": g.env, "kind": "file"}),
            Some(g.env),
        ))
    })
}

/// Remove every record of `env`; returns the removed ones.
pub fn forget_env(st: &Store, env: &str) -> Result<Vec<FileGrant>> {
    if !path(st).exists() {
        return Ok(Vec::new());
    }
    edit(st, |f| {
        let (gone, keep) = std::mem::take(&mut f.grants)
            .into_iter()
            .partition(|g| g.env == env);
        f.grants = keep;
        Ok(gone)
    })
}

/// For `share_list`.
pub fn list(st: &Store) -> Value {
    match all(st) {
        Ok(g) => json!(
            g.iter()
                .map(
                    |g| json!({"id": g.id, "kind": "file", "env": g.env, "path": g.path,
                    "mode": g.mode, "windows_path": g.windows_path, "added_ms": g.added_ms,
                    "state": if g.pushing { "writing" } else { "active" }})
                )
                .collect::<Vec<_>>()
        ),
        Err(e) => json!({"error": e.to_string()}),
    }
}

/// The store file, for tests that look at it.
#[cfg(test)]
pub(crate) fn file_of(home: &std::path::Path) -> PathBuf {
    home.join("file-grants.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(id: &str, env: &str) -> FileGrant {
        FileGrant {
            id: id.into(),
            env: env.into(),
            path: "/Users/me/a.txt".into(),
            mode: "open".into(),
            windows_path: "C:\\users\\vmmate\\Mac Files\\1\\a.txt".into(),
            added_ms: 1,
            pushing: false,
        }
    }

    #[test]
    fn add_revoke_forget() {
        let home = std::env::temp_dir().join(format!("fgr-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let st = Store::new(&home);
        assert!(all(&st).unwrap().is_empty());
        assert!(forget_env(&st, "e1").unwrap().is_empty());
        add(&st, g("fgr-1", "e1")).unwrap();
        add(&st, g("fgr-2", "e1")).unwrap();
        add(&st, g("fgr-3", "e2")).unwrap();
        set_pushing(&st, "fgr-2", true).unwrap();
        assert!(
            set_pushing(&st, "fgr-none", true).is_err(),
            "a revoked grant is never marked"
        );
        set_pushing(&st, "fgr-none", false).unwrap();
        assert!(all(&st).unwrap()[1].pushing);
        assert_eq!(list(&st)[1]["state"], "writing");
        let (v, env) = revoke(&st, "fgr-1").unwrap();
        assert_eq!(v["revoked"], "fgr-1");
        assert_eq!(env.as_deref(), Some("e1"));
        assert!(revoke(&st, "fgr-1").is_err());
        assert_eq!(ids_of(&st, "e1").unwrap(), ["fgr-2"]);
        let gone = forget_env(&st, "e1").unwrap();
        assert_eq!(gone.len(), 1);
        assert_eq!(ids_of(&st, "e2").unwrap(), ["fgr-3"]);
        std::fs::write(file_of(&home), b"{not json").unwrap();
        assert!(all(&st).is_err());
        assert!(list(&st)["error"].is_string());
        let _ = std::fs::remove_dir_all(&home);
    }
}
