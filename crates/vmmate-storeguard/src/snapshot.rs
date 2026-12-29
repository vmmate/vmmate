//! The guard's own rollback point: an APFS clone of the client's own files only (the spec's
//! `client` entries of its folders), without anything of the person's (games, saves, sign-in,
//! skins, caches). A whole-environment snapshot of a store environment clones every game's files
//! too (about 134 us per file on the M2, so seconds for a large library); the client alone is a
//! few dozen entries and costs no space until it changes.
//!
//! Layout: `<dest>/drive_c/<client folder>/<entries>` and `<dest>/complete`, written last: a
//! rollback point without it was cut short and is never used.

use crate::fingerprint::{resolve, split};
use crate::restore::Fs;
use crate::store::{Spec, is_client};
use std::path::Path;

pub const COMPLETE: &str = "complete";
/// Entries of one client folder looked at, at most: a folder with more is refused, never cloned
/// in part.
pub const ENTRIES_MAX: usize = 4096;

/// Whether the rollback point at `dest` is whole.
pub fn complete(dest: &Path) -> bool {
    std::fs::symlink_metadata(dest.join(COMPLETE)).is_ok_and(|m| m.is_file())
}

/// Clones the client's own entries of its folders (root and extras) into `dest`, which must not
/// exist yet. Returns how many entries were cloned. Refused unless the root holds the client's
/// own install layout (store::check_root), and when a folder has more than [ENTRIES_MAX] entries.
pub fn take(
    fs: &dyn Fs,
    drive_c: &Path,
    spec: &Spec,
    root: &[String],
    dest: &Path,
) -> Result<usize, String> {
    crate::store::check_root(drive_c, spec, root)?;
    std::fs::create_dir(dest).map_err(|e| format!("create {}: {e}", dest.display()))?;
    let mut folders: Vec<(Vec<String>, &[&str], &[&str])> =
        vec![(root.to_vec(), spec.client, spec.keep)];
    for x in spec.extra {
        folders.push((
            split(x.rel).into_iter().map(str::to_string).collect(),
            x.client,
            x.keep,
        ));
    }
    let mut n = 0;
    for (rel, client, keep) in folders {
        let comps: Vec<&str> = rel.iter().map(String::as_str).collect();
        let Some(src) = resolve(drive_c, &comps).filter(|p| p.is_dir()) else {
            continue;
        };
        let to = dest.join("drive_c").join(rel.join("/"));
        std::fs::create_dir_all(&to).map_err(|e| format!("create {}: {e}", to.display()))?;
        let entries: Vec<std::fs::DirEntry> = std::fs::read_dir(&src)
            .map_err(|e| format!("read {}: {e}", src.display()))?
            .take(ENTRIES_MAX + 1)
            .collect::<Result<_, _>>()
            .map_err(|e| format!("read {}: {e}", src.display()))?;
        if entries.len() > ENTRIES_MAX {
            return Err(format!(
                "{} holds more than {ENTRIES_MAX} entries: no rollback point",
                src.display()
            ));
        }
        for e in entries {
            let name = e.file_name();
            if !is_client(client, keep, &name.to_string_lossy()) {
                continue;
            }
            fs.clone_tree(&e.path(), &to.join(&name))
                .map_err(|err| format!("clone {}: {err}", e.path().display()))?;
            n += 1;
        }
    }
    std::fs::write(dest.join(COMPLETE), n.to_string())
        .map_err(|e| format!("write {}: {e}", dest.display()))?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::tests::{put, tmp};
    use crate::restore::tests::TestFs;
    use crate::store::{Store, spec};

    #[test]
    fn only_the_client_is_cloned() {
        let c = tmp("snap-c");
        let home = tmp("snap-home");
        crate::store::tests::steam_layout(&c, "Program Files (x86)/Steam");
        put(&c, "Program Files (x86)/Steam/package/p", b"v1");
        put(
            &c,
            "Program Files (x86)/Steam/steamapps/common/G/g.exe",
            b"game",
        );
        put(&c, "Program Files (x86)/Steam/userdata/1/s", b"save");
        put(&c, "Program Files (x86)/Steam/skins/mine/s.res", b"skin");
        put(&c, "Program Files (x86)/Steam/notes.txt", b"mine");
        let dest = home.join("t1");
        let root = vec!["Program Files (x86)".to_string(), "Steam".to_string()];
        let n = take(&TestFs::default(), &c, spec(Store::Steam), &root, &dest).unwrap();
        assert_eq!(n, 4);
        assert!(complete(&dest));
        let s = dest.join("drive_c/Program Files (x86)/Steam");
        assert!(s.join("steam.exe").is_file() && s.join("package/p").is_file());
        assert!(!s.join("steamapps").exists() && !s.join("userdata").exists());
        // the person's own entries beside the client are never cloned
        assert!(!s.join("notes.txt").exists() && !s.join("skins").exists());
        // never over an existing one
        assert!(take(&TestFs::default(), &c, spec(Store::Steam), &root, &dest).is_err());
        assert!(!complete(&home.join("missing")));
        // never of a folder without the client's layout (the reviewer's Desktop probe)
        put(&c, "users/me/Desktop/steam.exe", b"MZ");
        let desk = vec!["users".to_string(), "me".into(), "Desktop".into()];
        let d2 = home.join("t2");
        assert!(take(&TestFs::default(), &c, spec(Store::Steam), &desk, &d2).is_err());
        assert!(!d2.exists());
        // a folder past the entry cap is refused, not cloned in part
        let bn = vec!["Program Files (x86)".to_string(), "Battle.net".into()];
        put(
            &c,
            "Program Files (x86)/Battle.net/Battle.net Launcher.exe",
            b"MZ",
        );
        std::fs::create_dir_all(c.join("Program Files (x86)/Battle.net/Battle.net.1")).unwrap();
        for i in 0..=ENTRIES_MAX {
            put(&c, &format!("ProgramData/Battle.net/Agent/f{i}"), b"");
        }
        let d3 = home.join("t3");
        let e = take(&TestFs::default(), &c, spec(Store::Battlenet), &bn, &d3).unwrap_err();
        assert!(e.contains("more than"), "{e}");
        assert!(!complete(&d3));
        let _ = std::fs::remove_dir_all(&c);
        let _ = std::fs::remove_dir_all(&home);
    }
}
