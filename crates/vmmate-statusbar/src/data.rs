//! VMMate's data on disk, from the app's side (7B): its size, "Remove vmmate data…",
//! run-folder pruning (30 days, keep the last 10), and "Add vmmate to PATH".

use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const PRUNE_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
pub const PRUNE_KEEP: usize = 10;

/// Total bytes under `p` (files counted once; symlinks not followed).
pub fn dir_size(p: &Path) -> u64 {
    let Ok(md) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if !md.is_dir() {
        return md.len();
    }
    let mut total = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else {
                total += md.len();
            }
        }
    }
    total
}

const MAX_JOURNAL_BYTES: u64 = 64 * 1024;

struct UpdateLocks(Vec<std::fs::File>);

impl Drop for UpdateLocks {
    fn drop(&mut self) {
        // Release in reverse acquisition order (finisher.lock before journal.lock).
        for f in self.0.iter().rev() {
            // SAFETY: each entry holds a valid open file descriptor.
            unsafe {
                libc::flock(f.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub type HomeLeaseHandle = std::sync::Arc<vmmate_update::install::HomeLease>;
#[cfg(not(target_os = "macos"))]
pub type HomeLeaseHandle = std::sync::Arc<()>;

/// Exclusive home/update removal guard held across all "Remove vmmate data…" side effects
/// (login item, app stops, PATH/launcher cleanup, and home deletion). Fields drop in
/// declaration order so inner update locks release before the outer home sidecar lease.
pub struct RemoveHomeGuard {
    home: PathBuf,
    _update_locks: UpdateLocks,
    home_lease: HomeLeaseHandle,
}

impl RemoveHomeGuard {
    /// Clone the outer exclusive home sidecar lease so callers (such as the main thread clearing
    /// prefs and terminating after `finish_remove_home`) keep exclusion held through shutdown.
    pub fn home_lease(&self) -> HomeLeaseHandle {
        std::sync::Arc::clone(&self.home_lease)
    }
}

/// Non-blocking exclusive lock on an update lock file (never follows symlinks). When `create` is
/// false, a missing file is fine (`Ok(None)`); held (`WouldBlock`) or unreadable refuses removal.
fn lock_update_file(path: &Path, create: bool) -> Result<Option<std::fs::File>, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK);
    if create {
        opts.create(true).mode(0o600);
    }
    let f = match opts.open(path) {
        Ok(f) => f,
        Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "update lock {} could not be checked: {e}",
                path.display()
            ));
        }
    };
    let meta = f
        .metadata()
        .map_err(|e| format!("update lock {} could not be checked: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("update lock {} is not a file", path.display()));
    }
    loop {
        // SAFETY: f holds a valid open file descriptor.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(f));
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Err(
                "VMMate is installing an update. Remove its data when it has finished.".into(),
            );
        }
        return Err(format!(
            "update lock {} could not be checked: {err}",
            path.display()
        ));
    }
}

/// Defense-in-depth check on `<home>/update`: refuse removal when an update journal is
/// unresolved (`swapped`), malformed/unreadable, or when an update finisher/journal lock is held.
/// Preserves unresolved journal and lock files untouched; normal no-journal homes pass.
fn acquire_update_remove_guard(home: &Path) -> Result<UpdateLocks, String> {
    let upd = home.join("update");
    match std::fs::symlink_metadata(&upd) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(UpdateLocks(Vec::new())),
        Err(e) => return Err(format!("could not check {}: {e}", upd.display())),
        Ok(m) if !m.file_type().is_dir() => {
            return Err(format!("{} is not a directory", upd.display()));
        }
        Ok(_) => {}
    }
    // Unlocked on a refusal too, not only closed: a child forked meanwhile would keep them held.
    let mut locks = UpdateLocks(Vec::new());
    // Always create and hold journal.lock first before touching existing finisher.lock or reading
    // journal.json (never probe finisher.lock without holding journal.lock).
    if let Some(f) = lock_update_file(&upd.join("journal.lock"), true)? {
        locks.0.push(f);
    }
    if let Some(f) = lock_update_file(&upd.join("finisher.lock"), false)? {
        locks.0.push(f);
    }
    let jp = upd.join("journal.json");
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&jp)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(locks),
        Err(e) => {
            return Err(format!(
                "update journal {} could not be read: {e}",
                jp.display()
            ));
        }
    };
    let meta = f
        .metadata()
        .map_err(|e| format!("update journal {} could not be read: {e}", jp.display()))?;
    if !meta.is_file() {
        return Err(format!("update journal {} is not a file", jp.display()));
    }
    let mut b = Vec::new();
    f.take(MAX_JOURNAL_BYTES + 1)
        .read_to_end(&mut b)
        .map_err(|e| format!("update journal {} could not be read: {e}", jp.display()))?;
    if b.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(format!("update journal {} is too large", jp.display()));
    }
    let v: serde_json::Value = serde_json::from_slice(&b)
        .map_err(|e| format!("update journal {} is unreadable: {e}", jp.display()))?;
    match v.get("state").and_then(serde_json::Value::as_str) {
        Some("confirmed" | "rolled_back") => Ok(locks),
        Some("swapped") => {
            Err("VMMate is installing an update. Remove its data when it has finished.".into())
        }
        _ => Err(format!(
            "update journal {} could not be verified",
            jp.display()
        )),
    }
}

fn removable_home_checked(
    home: &Path,
    user_home: Option<&Path>,
) -> Result<RemoveHomeGuard, String> {
    if !home.is_absolute() || home.parent().is_none() {
        return Err(format!("refusing to remove {}", home.display()));
    }
    let real = |p: &Path| vmmate_brand::real_path(p.to_path_buf());
    if user_home.is_some_and(|u| real(u) == real(home)) {
        return Err(format!(
            "refusing to remove your home folder {}",
            home.display()
        ));
    }
    if vmmate_brand::is_development_home(home) {
        return Err(format!(
            "{} holds development data (work/ or the reference engine); not removing it",
            home.display()
        ));
    }
    let named = home
        .file_name()
        .is_some_and(|n| n == vmmate_brand::HOME_DIR);
    let layout = ["bases", "envs", "engines", "runs", "cache"]
        .iter()
        .any(|d| home.join(d).is_dir());
    let entries_ok = std::fs::read_dir(home).map(|rd| {
        rd.flatten().all(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            [
                "bases",
                "envs",
                "engines",
                "runs",
                "cache",
                "downloads",
                "tmp",
                "prefixes",
                "setup",
                "compat",
                "libexec",
                "apps",
                "update",
                "diagnostics",
                "snapshots",
                "logs",
                "run",
            ]
            .contains(&n.as_ref())
                || n == vmmate_key::KEY_FILE
                || n == vmmate_key::TRIAL_FILE
                || n == vmmate_key::NOTICE_FILE
                || n.ends_with(".log")
                || n.ends_with(".json")
                || n.starts_with('.')
        })
    });
    if !(named || (layout && entries_ok.unwrap_or(false))) {
        return Err(format!(
            "{} doesn't look like VMMate's data folder; not removing it",
            home.display()
        ));
    }
    #[cfg(target_os = "macos")]
    let home_lease = match vmmate_update::install::acquire_home_lease(home, true) {
        Ok(l) => l,
        Err(vmmate_update::install::HomeLeaseError::Busy) => {
            return Err(
                "VMMate is installing an update. Remove its data when it has finished.".into(),
            );
        }
        Err(vmmate_update::install::HomeLeaseError::Io(e)) => {
            return Err(format!("could not lock {}: {e}", home.display()));
        }
    };
    #[cfg(not(target_os = "macos"))]
    let home_lease = ();
    let update_locks = acquire_update_remove_guard(home)?;
    Ok(RemoveHomeGuard {
        home: home.to_path_buf(),
        _update_locks: update_locks,
        home_lease: std::sync::Arc::new(home_lease),
    })
}

/// Only a directory that looks like VMMate's home is ever removed: an absolute path, not
/// `/` or the user's home folder, named `.vmmate` or holding VMMate's layout, and with no
/// unresolved or unreadable update journal.
pub fn removable_home(home: &Path, user_home: Option<&Path>) -> Result<(), String> {
    removable_home_checked(home, user_home).map(|_| ())
}

/// Acquire the exclusive home/update removal guard before any "Remove vmmate data…" side effect
/// (login item, app stops, PATH/launcher cleanup, and home deletion). Pass the returned guard
/// to [`finish_remove_home`] so removal holds the lease continuously without self-reacquiring.
pub fn begin_remove_home(home: &Path, user_home: Option<&Path>) -> Result<RemoveHomeGuard, String> {
    removable_home_checked(home, user_home)
}

/// Complete home deletion under an already-held [`RemoveHomeGuard`], releasing the lease when
/// done.
pub fn finish_remove_home(guard: RemoveHomeGuard) -> Result<(), String> {
    let home = &guard.home;
    match std::fs::remove_dir_all(home) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("couldn't remove {}: {e}", home.display())),
    }
}

pub fn remove_home(home: &Path, user_home: Option<&Path>) -> Result<(), String> {
    let guard = begin_remove_home(home, user_home)?;
    finish_remove_home(guard)
}

/// Which run folders to delete: recipe runs (folders holding `run.json`) older than 30 days,
/// always keeping the newest 10. Other folders under `runs/` belong to agent runs and are
/// left to the controller.
pub fn prune_plan(runs: &[(PathBuf, SystemTime)], now: SystemTime) -> Vec<PathBuf> {
    let mut v: Vec<&(PathBuf, SystemTime)> = runs.iter().collect();
    v.sort_by_key(|r| std::cmp::Reverse(r.1));
    v.into_iter()
        .skip(PRUNE_KEEP)
        .filter(|(_, t)| now.duration_since(*t).is_ok_and(|age| age > PRUNE_AGE))
        .map(|(p, _)| p.clone())
        .collect()
}

/// Apply `prune_plan` to `<home>/runs`. Returns the folders removed.
pub fn prune_runs(home: &Path, now: SystemTime) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(home.join("runs")) else {
        return vec![];
    };
    let runs: Vec<(PathBuf, SystemTime)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let md = std::fs::symlink_metadata(p.join("run.json")).ok()?;
            md.is_file().then_some(())?;
            Some((p, md.modified().ok()?))
        })
        .collect();
    let plan = prune_plan(&runs, now);
    plan.into_iter()
        .filter(|p| std::fs::remove_dir_all(p).is_ok())
        .collect()
}

/// Put `vmmate` on PATH for agent users: a symlink in the first writable directory of
/// `dirs` (e.g. /usr/local/bin, then ~/.local/bin). An existing link to the same binary is
/// fine; anything else already there is left alone.
pub fn link_on_path(bin: &Path, dirs: &[PathBuf]) -> Result<PathBuf, String> {
    let mut last = String::from("no candidate directory");
    for d in dirs {
        let link = d.join(vmmate_brand::PRODUCT);
        match std::fs::read_link(&link) {
            Ok(t) if t == bin => return Ok(link),
            Ok(_) => {
                last = format!("{} already points elsewhere", link.display());
                continue;
            }
            Err(_) if link.exists() => {
                last = format!("{} already exists", link.display());
                continue;
            }
            Err(_) => {}
        }
        if !d.is_dir() && std::fs::create_dir_all(d).is_err() {
            continue;
        }
        match std::os::unix::fs::symlink(bin, &link) {
            Ok(()) => return Ok(link),
            Err(e) => last = format!("{}: {e}", link.display()),
        }
    }
    Err(last)
}

/// Whether the link target `t` is inside a vmmate.app bundle.
fn into_our_app(t: &Path) -> bool {
    t.components().any(|c| {
        c.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case("vmmate.app")
    })
}

/// "Remove vmmate data…": the `vmmate` links "Add vmmate to PATH" made in `dirs`. Only a symlink
/// pointing into a vmmate.app is removed (the link itself); a file or a link to anything else is
/// someone else's and stays. Returns the links removed.
pub fn remove_path_links(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in dirs {
        let link = d.join(vmmate_brand::PRODUCT);
        let is_link = std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink());
        if is_link
            && std::fs::read_link(&link).is_ok_and(|t| into_our_app(&t))
            && std::fs::remove_file(&link).is_ok()
        {
            out.push(link);
        }
    }
    out
}

/// Whether the running app bundle must be moved to Applications before starting: true when it is
/// under macOS AppTranslocation or outside the startup disk's internal volume group (and not on
/// the user's home volume). Same rule as `crates/vmmate/src/xvol.rs` `internal_mount`, so it stops
/// only where setup would be refused.
pub fn must_move(exe: &Path, user_home: &Path, mount: impl Fn(&Path) -> Option<String>) -> bool {
    let Some(app) = exe
        .ancestors()
        .nth(3)
        .filter(|p| p.extension().is_some_and(|e| e == "app"))
    else {
        return false;
    };
    if app.to_string_lossy().contains("/AppTranslocation/") {
        return true;
    }
    let Some(m) = mount(app) else {
        return false;
    };
    let internal = m == "/"
        || m.starts_with("/System/Volumes/")
        || mount(user_home).as_deref() == Some(m.as_str());
    !internal
}

/// The mount point of `p`, or `None` when `statfs` fails.
#[cfg(target_os = "macos")]
pub fn mount_point(p: &Path) -> Option<String> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    let c = CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed plain-data out struct.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and out pointer.
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    // SAFETY: the kernel NUL-terminates f_mntonname inside the array.
    let m = unsafe { CStr::from_ptr(s.f_mntonname.as_ptr()) };
    Some(m.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "vmm-statusbar-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn prune_keeps_newest_ten_and_young_ones() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(400 * 24 * 3600);
        let day = Duration::from_secs(24 * 3600);
        let runs: Vec<(PathBuf, SystemTime)> = (0..15)
            .map(|i| (PathBuf::from(format!("/r/{i}")), now - day * (i * 5)))
            .collect();
        // ages 0,5,...,70 days; newest 10 = ages 0..45; of the rest (50..70) all > 30 days.
        let plan = prune_plan(&runs, now);
        assert_eq!(plan.len(), 5);
        assert!(plan.contains(&PathBuf::from("/r/14")));
        assert!(!plan.contains(&PathBuf::from("/r/9")));
        // Only 12 runs, two old ones beyond the newest 10 but younger than 30 days: none.
        let young: Vec<_> = (0..12)
            .map(|i| (PathBuf::from(format!("/r/{i}")), now - day * i))
            .collect();
        assert!(prune_plan(&young, now).is_empty());
    }

    #[test]
    fn prune_runs_touches_only_recipe_runs() {
        let home = tmp("prune");
        let runs = home.join("runs");
        for i in 0..12 {
            let d = runs.join(format!("r{i:02}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("run.json"), "{}").unwrap();
        }
        std::fs::create_dir_all(runs.join("agent-run/record")).unwrap();
        // All run.json files are fresh: nothing is old enough.
        assert!(prune_runs(&home, SystemTime::now()).is_empty());
        let later = SystemTime::now() + PRUNE_AGE + Duration::from_secs(3600);
        let removed = prune_runs(&home, later);
        assert_eq!(removed.len(), 2);
        assert!(runs.join("agent-run").is_dir());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn removal_refuses_anything_but_vmmate_home() {
        let user = tmp("user");
        assert!(removable_home(Path::new("/"), Some(&user)).is_err());
        assert!(removable_home(&user, Some(&user)).is_err());
        // The home folder is still the home folder when HOME names it through a link.
        let alias = user.with_extension("alias");
        let _ = std::fs::remove_file(&alias);
        std::os::unix::fs::symlink(&user, &alias).unwrap();
        let refused = removable_home(&user, Some(&alias)).unwrap_err();
        std::fs::remove_file(&alias).unwrap();
        assert!(refused.contains("your home folder"), "{refused}");
        assert!(removable_home(Path::new("relative/.vmmate"), None).is_err());
        let docs = user.join("Documents");
        std::fs::create_dir_all(docs.join("taxes")).unwrap();
        assert!(removable_home(&docs, Some(&user)).is_err());
        let custom = user.join("vmm-home");
        std::fs::create_dir_all(custom.join("bases")).unwrap();
        std::fs::create_dir_all(custom.join("runs")).unwrap();
        assert!(removable_home(&custom, Some(&user)).is_ok());
        // The licence files are VMMate's own.
        std::fs::write(custom.join(vmmate_key::KEY_FILE), "x").unwrap();
        std::fs::write(custom.join(vmmate_key::TRIAL_FILE), "x").unwrap();
        std::fs::write(custom.join(vmmate_key::NOTICE_FILE), "").unwrap();
        assert!(removable_home(&custom, Some(&user)).is_ok());
        std::fs::write(custom.join("thesis.docx"), "x").unwrap();
        assert!(removable_home(&custom, Some(&user)).is_err());
        let home = user.join(".vmmate");
        std::fs::create_dir_all(home.join("engines/e")).unwrap();
        std::fs::write(home.join("engines/e/f"), vec![0u8; 1000]).unwrap();
        assert_eq!(dir_size(&home), 1000);
        // A developer Mac's data folder: never removed.
        std::fs::create_dir_all(home.join("work")).unwrap();
        assert!(removable_home(&home, Some(&user)).is_err());
        std::fs::remove_dir(home.join("work")).unwrap();
        std::fs::create_dir_all(home.join("engines/wine-arm64x-wow-ref1")).unwrap();
        assert!(removable_home(&home, Some(&user)).is_err());
        std::fs::remove_dir(home.join("engines/wine-arm64x-wow-ref1")).unwrap();
        remove_home(&home, Some(&user)).unwrap();
        assert!(!home.exists());
        std::fs::remove_dir_all(&user).unwrap();
    }

    #[test]
    fn path_link_is_idempotent_and_never_clobbers() {
        let d = tmp("path");
        let bin = d.join("vmmate-real");
        std::fs::write(&bin, "").unwrap();
        let taken = d.join("taken");
        std::fs::create_dir_all(&taken).unwrap();
        std::fs::write(taken.join("vmmate"), "other").unwrap();
        let free = d.join("free");
        let l = link_on_path(&bin, &[taken.clone(), free.clone()]).unwrap();
        assert_eq!(l, free.join("vmmate"));
        assert_eq!(
            std::fs::read_to_string(taken.join("vmmate")).unwrap(),
            "other"
        );
        assert_eq!(link_on_path(&bin, std::slice::from_ref(&free)).unwrap(), l);
        assert!(link_on_path(&bin, &[taken]).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn path_links_are_removed_only_when_ours() {
        let d = tmp("pathlinks");
        let (a, b, c) = (d.join("a"), d.join("b"), d.join("c"));
        for x in [&a, &b, &c] {
            std::fs::create_dir_all(x).unwrap();
        }
        let p = vmmate_brand::PRODUCT;
        std::os::unix::fs::symlink("/Applications/vmmate.app/Contents/MacOS/vmmate", a.join(p))
            .unwrap();
        std::os::unix::fs::symlink("/opt/other/vmmate", b.join(p)).unwrap();
        std::fs::write(c.join(p), "a script of someone else").unwrap();
        let gone = remove_path_links(&[a.clone(), b.clone(), c.clone(), d.join("missing")]);
        assert_eq!(gone, vec![a.join(p)]);
        assert!(std::fs::symlink_metadata(a.join(p)).is_err());
        assert!(std::fs::symlink_metadata(b.join(p)).is_ok());
        assert!(c.join(p).is_file());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn remove_home_gates_on_unresolved_or_unreadable_update_journal_only() {
        let user = tmp("upd-remove");
        let home = user.join(".vmmate");
        let upd = home.join("update");
        std::fs::create_dir_all(&upd).unwrap();
        std::fs::write(upd.join("state.json"), r#"{"sequence":1}"#).unwrap();
        std::fs::write(upd.join("sequence"), "1\n").unwrap();
        // Normal home with update/ state but no journal.json: removal allowed (no false refusal).
        assert!(removable_home(&home, Some(&user)).is_ok());

        // Unresolved Swapped journal blocks both removable_home and remove_home and stays intact.
        let jp = upd.join("journal.json");
        let swapped = r#"{"state":"swapped","rollback":false}"#;
        std::fs::write(&jp, swapped).unwrap();
        let fin_lock = upd.join("finisher.lock");
        std::fs::write(&fin_lock, "").unwrap();
        assert!(removable_home(&home, Some(&user)).is_err());
        assert!(remove_home(&home, Some(&user)).is_err());
        assert_eq!(std::fs::read_to_string(&jp).unwrap(), swapped);
        assert!(fin_lock.exists());

        // Malformed / broken journal blocks removal and stays intact.
        std::fs::write(&jp, "{not json").unwrap();
        assert!(remove_home(&home, Some(&user)).is_err());
        assert!(jp.exists());

        // Symlinked journal blocks removal.
        std::fs::remove_file(&jp).unwrap();
        std::os::unix::fs::symlink(upd.join("state.json"), &jp).unwrap();
        assert!(remove_home(&home, Some(&user)).is_err());
        std::fs::remove_file(&jp).unwrap();

        // Active finisher.lock blocks removal even when journal.json is absent or confirmed.
        std::fs::write(&jp, r#"{"state":"confirmed"}"#).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fin_lock)
            .unwrap();
        assert_eq!(
            // SAFETY: held owns the open descriptor for the duration of flock.
            unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert!(remove_home(&home, Some(&user)).is_err());
        assert!(jp.exists() && fin_lock.exists());
        // SAFETY: release lock.
        unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_UN) };
        drop(held);

        // Terminal Confirmed journal with idle locks: removal succeeds.
        assert!(remove_home(&home, Some(&user)).is_ok());
        assert!(!home.exists());
        let _ = std::fs::remove_dir_all(&user);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn home_lease_coordinates_remove_first_and_install_first_without_initial_locks_or_journal() {
        use vmmate_update::install::{HomeLeaseError, acquire_home_lease, home_lock_path};

        let user = tmp("home-lease-order");
        let home = user.join(".vmmate");
        std::fs::create_dir_all(&home).unwrap();
        // No `update/` dir, no journal, no journal.lock, no finisher.lock.
        assert!(!home.join("update").exists());

        // 1. Remove first: exclusive Remove Data guard blocks shared installer lease AND a
        //    duplicate remove before home deletion starts, AND stays effective even across
        //    recursive deletion of `home` itself.
        let alias = user.join(".vmmate-link");
        std::os::unix::fs::symlink(".vmmate", &alias).unwrap();
        let lock_before = home_lock_path(&home).unwrap();
        assert_eq!(home_lock_path(&alias).unwrap(), lock_before);
        let guard = begin_remove_home(&home, Some(&user)).unwrap();
        assert!(matches!(
            acquire_home_lease(&home, false),
            Err(HomeLeaseError::Busy)
        ));
        assert!(matches!(
            acquire_home_lease(&alias, false),
            Err(HomeLeaseError::Busy)
        ));
        assert!(begin_remove_home(&home, Some(&user)).is_err());

        // Simulate recursive deletion of `home` while `guard` is still held: lock identity
        // (sibling sidecar outside `home`) remains identical and still blocks installers.
        std::fs::remove_dir_all(&home).unwrap();
        assert!(!home.exists());
        assert_eq!(home_lock_path(&home).unwrap(), lock_before);
        assert_eq!(home_lock_path(&alias).unwrap(), lock_before);
        assert!(matches!(
            acquire_home_lease(&home, false),
            Err(HomeLeaseError::Busy)
        ));
        assert!(matches!(
            acquire_home_lease(&alias, false),
            Err(HomeLeaseError::Busy)
        ));
        assert!(finish_remove_home(guard).is_ok());
        let _ = std::fs::remove_file(&alias);

        // Once removal finishes and drops the guard, installer lease succeeds (even while
        // `home` does not exist yet) and nested shared leases are allowed.
        let shared1 = acquire_home_lease(&home, false).unwrap();
        let shared2 = acquire_home_lease(&home, false).unwrap();

        // 2. Install first: shared installer lease blocks Remove Data even with no `update/` dir.
        std::fs::create_dir_all(&home).unwrap();
        assert!(!home.join("update").exists());
        assert!(removable_home(&home, Some(&user)).is_err());
        assert!(begin_remove_home(&home, Some(&user)).is_err());
        assert!(remove_home(&home, Some(&user)).is_err());
        assert!(home.exists());
        drop(shared1);
        // Second nested shared lease still blocks removal.
        assert!(begin_remove_home(&home, Some(&user)).is_err());
        drop(shared2);
        // All shared leases dropped: removal succeeds.
        assert!(remove_home(&home, Some(&user)).is_ok());
        assert!(!home.exists());

        // 3. Two distinct sibling homes in the same parent have distinct sidecars (no global lock)
        //    and invalid / missing-parent paths are refused without creating ancestors.
        let other_home = user.join(".vmmate-other");
        assert_ne!(
            home_lock_path(&home).unwrap(),
            home_lock_path(&other_home).unwrap()
        );
        let hold_a = acquire_home_lease(&home, true).unwrap();
        let hold_b = acquire_home_lease(&other_home, true).unwrap();
        drop((hold_a, hold_b));
        assert!(home_lock_path(Path::new("/")).is_err());
        assert!(home_lock_path(Path::new("/Users")).is_err());
        assert!(home_lock_path(Path::new("/tmp")).is_err());
        assert!(home_lock_path(Path::new("relative/.vmmate")).is_err());
        let missing_parent = user.join("missing/deep/.vmmate");
        assert!(home_lock_path(&missing_parent).is_err());
        assert!(!user.join("missing").exists());

        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn update_remove_guard_creates_journal_lock_before_probing_finisher_and_lease_survives_finish()
    {
        let user = tmp("upd-lock-order");
        let home = user.join(".vmmate");
        let upd = home.join("update");
        std::fs::create_dir_all(&upd).unwrap();
        let jlock_path = upd.join("journal.lock");
        let fin_path = upd.join("finisher.lock");
        std::fs::write(&fin_path, "").unwrap();
        assert!(!jlock_path.exists());

        // 1. update/ exists with finisher.lock but no journal.lock: begin_remove_home creates
        //    and holds journal.lock first before locking existing finisher.lock.
        let guard = begin_remove_home(&home, Some(&user)).unwrap();
        assert!(jlock_path.is_file());
        assert!(lock_update_file(&jlock_path, false).is_err());
        assert!(lock_update_file(&fin_path, false).is_err());

        // Cloned home_lease handle keeps exclusion alive past finish_remove_home (through
        // main-thread ClearPrefs and termination).
        let held_lease = guard.home_lease();
        assert!(finish_remove_home(guard).is_ok());
        assert!(!home.exists());
        #[cfg(target_os = "macos")]
        {
            assert!(matches!(
                vmmate_update::install::acquire_home_lease(&home, false),
                Err(vmmate_update::install::HomeLeaseError::Busy)
            ));
            assert!(begin_remove_home(&home, Some(&user)).is_err());
        }
        drop(held_lease);

        // 2. When update/ exists without journal.lock and finisher.lock is already held,
        //    begin_remove_home creates/acquires journal.lock first, refuses on finisher.lock,
        //    and releases journal.lock cleanly.
        std::fs::create_dir_all(&upd).unwrap();
        std::fs::write(&fin_path, "").unwrap();
        assert!(!jlock_path.exists());
        let held_fin = lock_update_file(&fin_path, false).unwrap().unwrap();
        assert!(begin_remove_home(&home, Some(&user)).is_err());
        assert!(jlock_path.is_file());
        // journal.lock was released on refusal.
        let _jlock_free = lock_update_file(&jlock_path, false).unwrap().unwrap();
        drop(UpdateLocks(vec![_jlock_free]));
        drop(UpdateLocks(vec![held_fin]));

        // 3. When journal.lock is held by a blocked/in-flight finisher, begin_remove_home fails
        //    on journal.lock BEFORE touching finisher.lock (even if finisher.lock is invalid).
        let held_jlock = lock_update_file(&jlock_path, false).unwrap().unwrap();
        std::fs::remove_file(&fin_path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &fin_path).unwrap();
        let err = begin_remove_home(&home, Some(&user)).err().unwrap();
        assert!(err.contains("installing an update"), "{err}");
        drop(UpdateLocks(vec![held_jlock]));
        // Once journal.lock is released, the invalid symlinked finisher.lock is rejected.
        let err = begin_remove_home(&home, Some(&user)).err().unwrap();
        assert!(err.contains("could not be checked"), "{err}");

        // 4. Exception: when update/ does not exist, begin_remove_home creates neither update/
        //    nor journal.lock (relying on the stable sibling sidecar).
        std::fs::remove_dir_all(&upd).unwrap();
        let guard2 = begin_remove_home(&home, Some(&user)).unwrap();
        assert!(!upd.exists());
        assert!(finish_remove_home(guard2).is_ok());

        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn only_an_app_outside_the_startup_disk_must_move() {
        let data = "/System/Volumes/Data";
        let check = |dir: &str, home: &str, home_mount: &str, app_mount: Option<&str>| {
            let exe = Path::new(dir).join("VMMate.app/Contents/MacOS/vmmate-statusbar");
            must_move(&exe, Path::new(home), |p| {
                if p == Path::new(home) {
                    Some(home_mount.to_string())
                } else {
                    app_mount.map(str::to_string)
                }
            })
        };
        // The startup disk, in either of its mounts, and a home on a volume of its own.
        for (dir, mount) in [
            ("/Applications", data),
            ("/Applications", "/"),
            ("/Users/p/Applications", data),
            ("/Users/p/Downloads", data),
        ] {
            assert!(!check(dir, "/Users/p", data, Some(mount)), "{dir} {mount}");
        }
        assert!(!check(
            "/Volumes/Home/p/Applications",
            "/Volumes/Home/p",
            "/Volumes/Home",
            Some("/Volumes/Home")
        ));
        // A disk image, wherever it is mounted, macOS's temporary place and an external disk.
        let translocated = "/private/var/folders/x/T/AppTranslocation/ID/d";
        for (dir, mount) in [
            ("/Volumes/VMMate", Some("/Volumes/VMMate")),
            ("/private/tmp/m", Some("/private/tmp/m")),
            (
                translocated,
                Some("/private/var/folders/x/T/AppTranslocation/ID"),
            ),
            (translocated, Some(data)),
            (translocated, None),
            ("/Volumes/Disk/Apps", Some("/Volumes/Disk")),
        ] {
            assert!(check(dir, "/Users/p", data, mount), "{dir} {mount:?}");
        }
        // An unknown volume lets the app start, and so does a program outside an app bundle.
        assert!(!check("/Volumes/Disk/Apps", "/Users/p", data, None));
        assert!(!must_move(
            Path::new("/Volumes/Disk/target/release/vmmate-statusbar"),
            Path::new("/Users/p"),
            |_| Some("/Volumes/Disk".to_string())
        ));
    }

    #[test]
    fn move_check_runs_after_finish_update_and_before_app_start() {
        let src = include_str!("main.rs");
        let finish = src
            .find(r#"== Some("--finish-update")"#)
            .expect("--finish-update branch");
        let check = src.find("must_move(").expect("must_move call");
        let run = src.rfind("run(dev)").expect("run(dev)");
        assert!(finish < check, "--finish-update must come before must_move");
        assert!(check < run, "must_move must come before run(dev)");
    }
}
