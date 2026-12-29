//! The client-scoped rollback: the client's own files come back from the rollback point, and
//! everything else in its folders stays as it is now: games, saves, sign-in, skins, caches and
//! anything the person put there (a keep list alone discarded what it did not name). A
//! whole-environment restore (`env_restore`) would also take back every game installed and every save
//! written since the snapshot.
//!
//! Per folder, resumable after a crash or power loss at any step (the journal names the folders,
//! a marker file says which side of the swap holds the rollback point's copy):
//!   1. clone the point's folder beside the live one (`.<name>.storeguard-<tag>`), drop every
//!      entry that is not the client's own, write the marker into it;
//!   2. swap the two folders atomically (the live path now holds the old client);
//!   3. move every entry that is not the client's own from the set-aside folder back into the
//!      live one, remove the marker;
//!   4. discard the set-aside folder (the broken client's own files).
//!
//! The journal is saved before anything changes and after every folder; a failed save stops the
//! rollback. A step cut short after its swap finishes without the rollback point, so a point
//! rotated away never strands the person's entries in the set-aside folder.
//!
//! Runs only while the environment is stopped (no guest process can swap a folder for a link
//! meanwhile); every path is still resolved without following links.

use crate::fingerprint::{resolve, split};
use crate::store::{Spec, is_client};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MARKER: &str = ".vmmate-storeguard-restore";

/// One folder of a rollback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    /// drive_c-relative components.
    pub rel: Vec<String>,
    /// The client's own entries (patterns); nothing else is taken from the rollback point. An
    /// empty list (an older journal) takes nothing back and keeps everything.
    #[serde(default)]
    pub client: Vec<String>,
    pub keep: Vec<String>,
    #[serde(default)]
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

/// A rollback in progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub snapshot: String,
    pub tag: String,
    pub steps: Vec<Step>,
}

/// How folders are cloned and swapped: clonefile(2) and renamex_np(RENAME_SWAP) on the Mac.
pub trait Fs {
    fn clone_tree(&self, src: &Path, dst: &Path) -> std::io::Result<()>;
    fn swap(&self, a: &Path, b: &Path) -> std::io::Result<()>;
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// The rollback of a client: its root and its extra folders. Refused unless the live root
/// holds the client's own install layout (store::check_root): a rollback swaps the folder.
pub fn plan(
    spec: &Spec,
    drive_c: &Path,
    root: &[String],
    snapshot: &str,
    tag: &str,
) -> Result<Journal, String> {
    crate::store::check_root(drive_c, spec, root)?;
    let mut steps = vec![Step {
        rel: root.to_vec(),
        client: strings(spec.client),
        keep: strings(spec.keep),
        done: false,
        skipped: None,
    }];
    for x in spec.extra {
        steps.push(Step {
            rel: split(x.rel).into_iter().map(str::to_string).collect(),
            client: strings(x.client),
            keep: strings(x.keep),
            done: false,
            skipped: None,
        });
    }
    Ok(Journal {
        snapshot: snapshot.to_string(),
        tag: tag
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(32)
            .collect(),
        steps,
    })
}

fn remove_any(p: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

fn real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// What a rollback did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub restored: Vec<String>,
    pub kept: Vec<String>,
    pub skipped: Vec<String>,
}

fn io(what: &str, p: &Path, e: std::io::Error) -> String {
    format!("{what} {}: {e}", p.display())
}

impl Step {
    fn is_client(&self, name: &std::ffi::OsStr) -> bool {
        let client: Vec<&str> = self.client.iter().map(String::as_str).collect();
        let keep: Vec<&str> = self.keep.iter().map(String::as_str).collect();
        name != MARKER && is_client(&client, &keep, &name.to_string_lossy())
    }
}

/// The names of a folder's entries.
fn names(dir: &Path) -> Result<Vec<std::ffi::OsString>, String> {
    std::fs::read_dir(dir)
        .map_err(|e| io("read", dir, e))?
        .map(|e| e.map(|e| e.file_name()).map_err(|e| io("read", dir, e)))
        .collect()
}

fn step(
    fs: &dyn Fs,
    snap_c: Option<&Path>,
    drive_c: &Path,
    tag: &str,
    s: &mut Step,
    rep: &mut Report,
) -> Result<(), String> {
    let rel: Vec<&str> = s.rel.iter().map(String::as_str).collect();
    let shown = s.rel.join("/");
    let Some(cur) = resolve(drive_c, &rel).filter(|p| real_dir(p)) else {
        s.skipped = Some("not in the environment".into());
        rep.skipped.push(shown);
        return Ok(());
    };
    let (Some(parent), Some(name)) = (cur.parent(), cur.file_name()) else {
        s.skipped = Some("no parent".into());
        rep.skipped.push(shown);
        return Ok(());
    };
    let aside: PathBuf = parent.join(format!(".{}.storeguard-{tag}", name.to_string_lossy()));
    // a step cut short before its swap, or after its moves: the set-aside folder holds nothing
    // of the person's then (no marker on either side), so it goes
    if exists(&aside) && !exists(&aside.join(MARKER)) && !exists(&cur.join(MARKER)) {
        remove_any(&aside).map_err(|e| io("remove", &aside, e))?;
    }
    if !exists(&cur.join(MARKER)) {
        if !exists(&aside) {
            let Some(src) = snap_c
                .and_then(|c| resolve(c, &rel))
                .filter(|p| real_dir(p))
            else {
                s.skipped = Some(
                    if snap_c.is_some() {
                        "not in the rollback point"
                    } else {
                        "the rollback point is gone"
                    }
                    .into(),
                );
                rep.skipped.push(shown);
                return Ok(());
            };
            fs.clone_tree(&src, &aside)
                .map_err(|e| io("clone", &src, e))?;
            for n in names(&aside)? {
                if !s.is_client(&n) {
                    let p = aside.join(&n);
                    remove_any(&p).map_err(|e| io("remove", &p, e))?;
                }
            }
            std::fs::write(aside.join(MARKER), tag).map_err(|e| io("write", &aside, e))?;
        }
        fs.swap(&aside, &cur).map_err(|e| io("swap", &cur, e))?;
    }
    // the live path holds the client's own files from the rollback point now; everything else
    // comes back into it from the set-aside folder
    for n in names(&aside)? {
        if n == MARKER || s.is_client(&n) {
            continue;
        }
        let (from, to) = (aside.join(&n), cur.join(&n));
        remove_any(&to).map_err(|e| io("remove", &to, e))?;
        std::fs::rename(&from, &to).map_err(|e| io("move back", &from, e))?;
        rep.kept.push(format!("{shown}/{}", n.to_string_lossy()));
    }
    remove_any(&cur.join(MARKER)).map_err(|e| io("remove", &cur, e))?;
    remove_any(&aside).map_err(|e| io("discard", &aside, e))?;
    rep.restored.push(shown);
    Ok(())
}

/// Runs (or resumes) a rollback: `snap_c` is the rollback point's drive_c (None when it is
/// gone: steps already swapped still finish, steps not begun are skipped), `drive_c` the live one.
/// `save` records the journal before anything changes and after each folder; a failed save
/// stops the rollback there, so the recorded journal always covers what was done.
pub fn run(
    fs: &dyn Fs,
    snap_c: Option<&Path>,
    drive_c: &Path,
    j: &mut Journal,
    save: &mut dyn FnMut(&Journal) -> Result<(), String>,
) -> Result<Report, String> {
    let mut rep = Report::default();
    save(j).map_err(|e| format!("the rollback was not started: {e}"))?;
    let tag = j.tag.clone();
    for i in 0..j.steps.len() {
        if j.steps[i].done {
            continue;
        }
        step(fs, snap_c, drive_c, &tag, &mut j.steps[i], &mut rep)?;
        j.steps[i].done = true;
        save(j)?;
    }
    Ok(rep)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::fingerprint::tests::{put, tmp};
    use crate::store::{Store, spec};
    use std::cell::Cell;

    /// Linux stand-ins: a recursive copy and a three-rename swap.
    #[derive(Default)]
    pub(crate) struct TestFs {
        pub(crate) fail_swap: Cell<bool>,
    }

    fn copy(src: &Path, dst: &Path) -> std::io::Result<()> {
        if std::fs::symlink_metadata(src)?.is_file() {
            return std::fs::copy(src, dst).map(|_| ());
        }
        std::fs::create_dir(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            let t = e.file_type()?;
            let d = dst.join(e.file_name());
            if t.is_dir() {
                copy(&e.path(), &d)?;
            } else if t.is_file() {
                std::fs::copy(e.path(), d)?;
            }
        }
        Ok(())
    }

    impl Fs for TestFs {
        fn clone_tree(&self, src: &Path, dst: &Path) -> std::io::Result<()> {
            copy(src, dst)
        }
        fn swap(&self, a: &Path, b: &Path) -> std::io::Result<()> {
            if self.fail_swap.get() {
                return Err(std::io::Error::other("swap refused"));
            }
            let t = a.with_extension("swaptmp");
            std::fs::rename(a, &t)?;
            std::fs::rename(b, a)?;
            std::fs::rename(&t, b)
        }
    }

    fn read(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap_or_else(|_| "<none>".into())
    }

    fn steam_env(c: &Path, client: &str, game: &str) {
        crate::store::tests::steam_layout(c, "Program Files (x86)/Steam");
        put(c, "Program Files (x86)/Steam/steam.exe", client.as_bytes());
        put(
            c,
            "Program Files (x86)/Steam/package/old.pkg",
            client.as_bytes(),
        );
        put(
            c,
            "Program Files (x86)/Steam/steamapps/common/Spacewar/sw.exe",
            game.as_bytes(),
        );
        put(
            c,
            "Program Files (x86)/Steam/userdata/1/save.dat",
            game.as_bytes(),
        );
        put(
            c,
            "Program Files (x86)/Steam/config/loginusers.vdf",
            game.as_bytes(),
        );
    }

    fn root() -> Vec<String> {
        vec!["Program Files (x86)".into(), "Steam".into()]
    }

    #[test]
    fn the_client_goes_back_and_the_games_saves_and_sign_in_stay() {
        let snap = tmp("rs-snap");
        let live = tmp("rs-live");
        steam_env(&snap, "client v1", "old game");
        steam_env(&live, "client v2", "new game");
        // the update added a file and the person installed a game after the snapshot
        put(&live, "Program Files (x86)/Steam/new_in_v2.dll", b"x");
        put(
            &live,
            "Program Files (x86)/Steam/steamapps/common/Later/l.exe",
            b"later",
        );
        let mut j = plan(spec(Store::Steam), &live, &root(), "aa11", "t1").unwrap();
        let mut saved = vec![];
        let fs = TestFs {
            fail_swap: Cell::new(false),
        };
        let rep = run(&fs, Some(&snap), &live, &mut j, &mut |j| {
            saved.push(j.clone());
            Ok(())
        })
        .unwrap();
        let s = live.join("Program Files (x86)/Steam");
        assert_eq!(read(&s.join("steam.exe")), "client v1");
        assert!(!s.join("new_in_v2.dll").exists());
        assert_eq!(
            read(&s.join("steamapps/common/Spacewar/sw.exe")),
            "new game"
        );
        assert_eq!(read(&s.join("steamapps/common/Later/l.exe")), "later");
        assert_eq!(read(&s.join("userdata/1/save.dat")), "new game");
        assert_eq!(read(&s.join("config/loginusers.vdf")), "new game");
        assert!(!s.join(MARKER).exists());
        let left: Vec<_> = std::fs::read_dir(live.join("Program Files (x86)"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(rep.restored, vec!["Program Files (x86)/Steam".to_string()]);
        assert!(
            rep.kept
                .contains(&"Program Files (x86)/Steam/steamapps".to_string())
        );
        assert!(j.steps.iter().all(|s| s.done));
        assert!(saved.len() >= 2);
        // the snapshot is untouched
        assert_eq!(
            read(&snap.join("Program Files (x86)/Steam/steam.exe")),
            "client v1"
        );
        let _ = std::fs::remove_dir_all(&snap);
        let _ = std::fs::remove_dir_all(&live);
    }

    #[test]
    fn a_rollback_cut_short_finishes_on_the_next_run() {
        let snap = tmp("rs2-snap");
        let live = tmp("rs2-live");
        steam_env(&snap, "client v1", "old");
        steam_env(&live, "client v2", "new");
        let fs = TestFs {
            fail_swap: Cell::new(true),
        };
        let mut j = plan(spec(Store::Steam), &live, &root(), "aa11", "t2").unwrap();
        assert!(run(&fs, Some(&snap), &live, &mut j, &mut |_| Ok(())).is_err());
        // nothing changed for the person: the swap never happened
        let s = live.join("Program Files (x86)/Steam");
        assert_eq!(read(&s.join("steam.exe")), "client v2");
        fs.fail_swap.set(false);
        run(&fs, Some(&snap), &live, &mut j, &mut |_| Ok(())).unwrap();
        assert_eq!(read(&s.join("steam.exe")), "client v1");
        assert_eq!(read(&s.join("userdata/1/save.dat")), "new");

        // cut short after the swap, before the moves: the next run moves the person's entries
        steam_env(&live, "client v3", "newer");
        let mut j = plan(spec(Store::Steam), &live, &root(), "aa11", "t3").unwrap();
        let aside = live.join("Program Files (x86)/.Steam.storeguard-t3");
        copy(&snap.join("Program Files (x86)/Steam"), &aside).unwrap();
        for k in ["steamapps", "userdata", "config"] {
            std::fs::remove_dir_all(aside.join(k)).unwrap();
        }
        std::fs::write(aside.join(MARKER), "t3").unwrap();
        fs.swap(&aside, &s).unwrap();
        assert!(!s.join("userdata").exists());
        run(&fs, Some(&snap), &live, &mut j, &mut |_| Ok(())).unwrap();
        assert_eq!(read(&s.join("steam.exe")), "client v1");
        assert_eq!(read(&s.join("userdata/1/save.dat")), "newer");
        assert!(!aside.exists() && !s.join(MARKER).exists());
        let _ = std::fs::remove_dir_all(&snap);
        let _ = std::fs::remove_dir_all(&live);
    }

    #[test]
    fn a_folder_without_the_clients_layout_is_never_rolled_back() {
        // the reviewer's probe: Desktop\steam.exe made the Desktop "the client", and
        // a rollback swapped it back, deleting a file made there after the snapshot
        let live = tmp("rs-desk");
        put(&live, "users/me/Desktop/steam.exe", b"MZ");
        put(&live, "users/me/Desktop/later.txt", b"mine");
        let desk = vec!["users".to_string(), "me".into(), "Desktop".into()];
        assert!(plan(spec(Store::Steam), &live, &desk, "aa11", "t").is_err());
        // C:\Games with a stray steam.exe and other games: no Steam layout, no rollback
        put(&live, "Games/steam.exe", b"MZ");
        put(&live, "Games/Other/o.exe", b"game");
        assert!(plan(spec(Store::Steam), &live, &["Games".into()], "aa11", "t").is_err());
        assert_eq!(read(&live.join("users/me/Desktop/later.txt")), "mine");
        let _ = std::fs::remove_dir_all(&live);
    }

    #[test]
    fn links_and_missing_folders_are_skipped_never_followed() {
        let snap = tmp("rs3-snap");
        let live = tmp("rs3-live");
        let outside = tmp("rs3-outside");
        steam_env(&snap, "client v1", "old");
        put(&outside, "precious.txt", b"host data");
        std::fs::create_dir_all(live.join("Program Files (x86)")).unwrap();
        std::os::unix::fs::symlink(&outside, live.join("Program Files (x86)/Steam")).unwrap();
        let fs = TestFs {
            fail_swap: Cell::new(false),
        };
        // planned while the folder was Steam's; a link put there since is never followed
        let mut j = plan(spec(Store::Steam), &snap, &root(), "aa11", "t4").unwrap();
        assert!(plan(spec(Store::Steam), &live, &root(), "aa11", "t4").is_err());
        let rep = run(&fs, Some(&snap), &live, &mut j, &mut |_| Ok(())).unwrap();
        assert_eq!(rep.skipped, vec!["Program Files (x86)/Steam".to_string()]);
        assert_eq!(read(&outside.join("precious.txt")), "host data");
        // Battle.net's extra Agent folder is its own step; absent here, skipped
        let bn = vec!["Battle.net".to_string()];
        assert!(plan(spec(Store::Battlenet), &live, &bn, "s", "t").is_err());
        put(&live, "Battle.net/Battle.net Launcher.exe", b"MZ");
        std::fs::create_dir_all(live.join("Battle.net/Battle.net.15301")).unwrap();
        let j = plan(spec(Store::Battlenet), &live, &bn, "s", "t/../x").unwrap();
        assert_eq!(j.steps.len(), 2);
        assert_eq!(j.tag, "tx");
        let _ = std::fs::remove_dir_all(&snap);
        let _ = std::fs::remove_dir_all(&live);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn everything_but_the_clients_own_files_stays() {
        // Skins, depot cache, a game folder outside steamapps and a person's
        // file are on no keep list, and stay; the update's new client files go
        let snap = tmp("rs5-snap");
        let live = tmp("rs5-live");
        steam_env(&snap, "client v1", "old");
        put(
            &snap,
            "Program Files (x86)/Steam/skins/old/s.res",
            b"old skin",
        );
        steam_env(&live, "client v2", "new");
        for (f, b) in [
            ("skins/mine/s.res", "my skin"),
            ("depotcache/1.manifest", "depot"),
            ("MyGames/g.exe", "a game the person put here"),
            ("notes.txt", "mine"),
            ("package/new.pkg", "client v2"),
            ("new_in_v2.dll", "client v2"),
        ] {
            put(
                &live,
                &format!("Program Files (x86)/Steam/{f}"),
                b.as_bytes(),
            );
        }
        let mut j = plan(spec(Store::Steam), &live, &root(), "aa11", "t5").unwrap();
        let fs = TestFs::default();
        let rep = run(&fs, Some(&snap), &live, &mut j, &mut |_| Ok(())).unwrap();
        let s = live.join("Program Files (x86)/Steam");
        assert_eq!(read(&s.join("steam.exe")), "client v1");
        assert_eq!(read(&s.join("package/old.pkg")), "client v1");
        assert!(!s.join("package/new.pkg").exists() && !s.join("new_in_v2.dll").exists());
        assert_eq!(read(&s.join("skins/mine/s.res")), "my skin");
        assert!(!s.join("skins/old").exists());
        assert_eq!(read(&s.join("depotcache/1.manifest")), "depot");
        assert_eq!(read(&s.join("MyGames/g.exe")), "a game the person put here");
        assert_eq!(read(&s.join("notes.txt")), "mine");
        assert_eq!(read(&s.join("userdata/1/save.dat")), "new");
        assert!(
            rep.kept.iter().any(|k| k.ends_with("/notes.txt")),
            "{rep:?}"
        );
        // Epic's VaultCache matches no client pattern and is on its keep list
        let ep = spec(Store::Epic);
        let st = &plan_steps(ep)[0];
        assert!(!st.is_client(std::ffi::OsStr::new("VaultCache")));
        assert!(st.is_client(std::ffi::OsStr::new("Portal")));
        let _ = std::fs::remove_dir_all(&snap);
        let _ = std::fs::remove_dir_all(&live);
    }

    fn plan_steps(sp: &Spec) -> Vec<Step> {
        vec![Step {
            rel: vec![],
            client: strings(sp.client),
            keep: strings(sp.keep),
            done: false,
            skipped: None,
        }]
    }

    #[test]
    fn a_journal_that_cannot_be_saved_stops_the_rollback() {
        // The first save fails, nothing changes
        let snap = tmp("rs6-snap");
        let live = tmp("rs6-live");
        steam_env(&snap, "client v1", "old");
        steam_env(&live, "client v2", "new");
        let fs = TestFs::default();
        let mut j = plan(spec(Store::Steam), &live, &root(), "aa11", "t6").unwrap();
        let e = run(&fs, Some(&snap), &live, &mut j, &mut |_| {
            Err("disk full".into())
        })
        .unwrap_err();
        assert!(e.contains("not started"), "{e}");
        let s = live.join("Program Files (x86)/Steam");
        assert_eq!(read(&s.join("steam.exe")), "client v2");
        // a save that fails after the first folder: stopped there, the step reruns cleanly
        let mut n = 0;
        assert!(
            run(&fs, Some(&snap), &live, &mut j, &mut |_| {
                n += 1;
                if n > 1 {
                    Err("disk full".into())
                } else {
                    Ok(())
                }
            })
            .is_err()
        );
        assert_eq!(n, 2, "stopped at the save after the folder");
        let mut j2 = plan(spec(Store::Steam), &live, &root(), "aa11", "t6").unwrap();
        run(&fs, Some(&snap), &live, &mut j2, &mut |_| Ok(())).unwrap();
        assert_eq!(read(&s.join("steam.exe")), "client v1");
        assert_eq!(read(&s.join("userdata/1/save.dat")), "new");
        let left: Vec<_> = std::fs::read_dir(live.join("Program Files (x86)"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
        let _ = std::fs::remove_dir_all(&snap);
        let _ = std::fs::remove_dir_all(&live);
    }

    #[test]
    fn a_swapped_step_finishes_after_the_rollback_point_is_gone() {
        // Cut short after the swap, then the point is rotated away: the
        // person's entries still come back from the set-aside folder
        let snap = tmp("rs7-snap");
        let live = tmp("rs7-live");
        steam_env(&snap, "client v1", "old");
        steam_env(&live, "client v2", "newer");
        put(
            &live,
            "Program Files (x86)/Steam/skins/mine/s.res",
            b"my skin",
        );
        let mut j = plan(spec(Store::Steam), &live, &root(), "aa11", "t7").unwrap();
        let s = live.join("Program Files (x86)/Steam");
        let aside = live.join("Program Files (x86)/.Steam.storeguard-t7");
        copy(&snap.join("Program Files (x86)/Steam"), &aside).unwrap();
        for k in ["steamapps", "userdata", "config"] {
            std::fs::remove_dir_all(aside.join(k)).unwrap();
        }
        std::fs::write(aside.join(MARKER), "t7").unwrap();
        let fs = TestFs::default();
        fs.swap(&aside, &s).unwrap();
        std::fs::remove_dir_all(&snap).unwrap();
        run(&fs, None, &live, &mut j, &mut |_| Ok(())).unwrap();
        assert_eq!(read(&s.join("steam.exe")), "client v1");
        assert_eq!(read(&s.join("userdata/1/save.dat")), "newer");
        assert_eq!(read(&s.join("skins/mine/s.res")), "my skin");
        assert!(!aside.exists() && !s.join(MARKER).exists());
        // not begun and no point: skipped, nothing touched
        let mut j = plan(spec(Store::Steam), &live, &root(), "aa11", "t8").unwrap();
        let rep = run(&fs, None, &live, &mut j, &mut |_| Ok(())).unwrap();
        assert_eq!(rep.skipped.len(), 1);
        assert_eq!(read(&s.join("steam.exe")), "client v1");
        let _ = std::fs::remove_dir_all(&live);
    }

    #[test]
    fn a_journal_without_client_patterns_takes_nothing_back() {
        let snap = tmp("rs9-snap");
        let live = tmp("rs9-live");
        steam_env(&snap, "client v1", "old");
        steam_env(&live, "client v2", "new");
        let mut j = plan(spec(Store::Steam), &live, &root(), "aa11", "t9").unwrap();
        j.steps[0].client.clear();
        let j2: Journal = serde_json::from_str(
            &serde_json::to_string(&j)
                .unwrap()
                .replace("\"client\":[],", ""),
        )
        .unwrap();
        assert_eq!(j2, j);
        let mut j = j2;
        run(&TestFs::default(), Some(&snap), &live, &mut j, &mut |_| {
            Ok(())
        })
        .unwrap();
        let s = live.join("Program Files (x86)/Steam");
        assert_eq!(read(&s.join("steam.exe")), "client v2");
        assert_eq!(read(&s.join("userdata/1/save.dat")), "new");
        let _ = std::fs::remove_dir_all(&snap);
        let _ = std::fs::remove_dir_all(&live);
    }
}
