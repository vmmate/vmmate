//! The person's Windows apps on disk, from the app's side:
//! the app list (`<home>/apps/apps.json`), the picked file's staging copy, the Dock-launchable
//! launcher apps in `~/Applications/vmmate`, the controller settings file launchers use, and the
//! `~/.zprofile` line "Add vmmate to PATH" writes. The text and byte formats are pure functions
//! (tested); the file work is small.
//!
//! Everything an installed program names (its shortcuts, registry entries, icons, names) came
//! from the guest and is treated as hostile (security review of ui-v1, 2026-10-28): names are
//! filtered before they reach a bundle, a plist or a script, icons are only ever vmmate's own
//! re-encoded PNGs, and no value of the person's environment is written into a launcher.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::backend::AppRecord;

/// The app list file.
pub fn list_path(home: &Path) -> PathBuf {
    home.join("apps").join("apps.json")
}

#[derive(serde::Serialize, Default)]
struct ListFile<'a> {
    apps: &'a [AppRecord],
}

/// The app list in `text`, record by record: a record that does not parse is dropped and the
/// others kept. (records, records dropped, whether the whole file was unreadable).
pub fn parse_list_lenient(text: &str) -> (Vec<AppRecord>, usize, bool) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return (vec![], 0, true);
    };
    let Some(list) = v.get("apps").and_then(|a| a.as_array()) else {
        return (vec![], 0, !v.is_object());
    };
    let mut out: Vec<AppRecord> = Vec::new();
    let mut dropped = 0;
    for r in list {
        match serde_json::from_value::<AppRecord>(r.clone()) {
            Ok(a) if !a.id.is_empty() && !a.env.is_empty() && !out.iter().any(|o| o.id == a.id) => {
                out.push(a)
            }
            _ => dropped += 1,
        }
    }
    (out, dropped, false)
}

/// Parse the app list (an unreadable or missing file is an empty list).
pub fn parse_list(text: &str) -> Vec<AppRecord> {
    parse_list_lenient(text).0
}

pub fn list_text(apps: &[AppRecord]) -> String {
    serde_json::to_string_pretty(&ListFile { apps }).unwrap_or_default()
}

/// A file of vmmate's own folder: not through a link, a regular file, at most `cap` bytes.
fn read_own(p: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    let m = f.metadata()?;
    if !m.is_file() || m.len() > cap {
        return Err(std::io::Error::other(
            "not a regular file of the expected size",
        ));
    }
    let mut v = Vec::new();
    f.take(cap).read_to_end(&mut v)?;
    Ok(v)
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read the app list. A file that does not parse, or has records that don't, is moved aside
/// (`apps.json.corrupt-<time>`, never overwritten) and the good records are written back;
/// apps whose environment still exists but that the list lost are rebuilt from the
/// controller's install records (`<home>/apps/records/<env>.json`).
pub fn load(home: &Path) -> Vec<AppRecord> {
    let p = list_path(home);
    let mut changed = false;
    let mut apps = match read_own(&p, 4 << 20) {
        Ok(bytes) => {
            let (apps, dropped, bad) = parse_list_lenient(&String::from_utf8_lossy(&bytes));
            if (bad || dropped > 0)
                && let Some(aside) = move_aside(&p)
            {
                eprintln!(
                    "vmmate-statusbar: the app list had {} unreadable record(s); kept at {}",
                    if bad {
                        "only".to_string()
                    } else {
                        dropped.to_string()
                    },
                    aside.display()
                );
                changed = true;
            }
            apps
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => {
            // a link or a folder where the list should be: leave it alone, start empty
            eprintln!("vmmate-statusbar: the app list {}: {e}", p.display());
            return vec![];
        }
    };
    changed |= rebuild_from_records(home, &mut apps) > 0;
    if changed && let Err(e) = save(home, &apps) {
        eprintln!("vmmate-statusbar: saving the app list: {e}");
    }
    apps
}

/// Move the list aside to `apps.json.corrupt-<time>[-n]`, never over an existing file (an
/// exclusive rename: a second corrupt list in the same second, or a name planted there, is not
/// overwritten). None when it could not be moved.
fn move_aside(p: &Path) -> Option<PathBuf> {
    let t = unix_secs();
    for n in 0..16 {
        let name = match n {
            0 => format!("apps.json.corrupt-{t}"),
            n => format!("apps.json.corrupt-{t}-{n}"),
        };
        let aside = p.with_file_name(name);
        match rename_excl(p, &aside) {
            Ok(true) => return Some(aside),
            Ok(false) => continue,
            Err(_) => return None,
        }
    }
    None
}

/// The controller's record of one install (`vmmate apps install` writes it).
pub fn record_path(home: &Path, env: &str) -> PathBuf {
    home.join("apps")
        .join("records")
        .join(format!("{env}.json"))
}

/// The program of `app` as the controller's install record has it (`<env>-<i>`: the record's
/// i-th app, of the same name): None without a record, or when the list's app is not in it.
pub fn record_exe(home: &Path, app: &AppRecord) -> Option<String> {
    let env = app.env.as_str();
    if env.is_empty() || !env.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let i: usize = app.id.strip_prefix(env)?.strip_prefix('-')?.parse().ok()?;
    let bytes = read_own(&record_path(home, env), 1 << 20).ok()?;
    let rec: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if rec["env"].as_str() != Some(env) {
        return None;
    }
    let a = rec["apps"].as_array()?.get(i)?;
    (a["name"].as_str()? == app.name).then(|| a["exe"].as_str().map(str::to_string))?
}

/// Remove an app's install record (with the app).
pub fn forget_record(home: &Path, env: &str) {
    if !env.is_empty() && env.chars().all(|c| c.is_ascii_alphanumeric()) {
        let _ = std::fs::remove_file(record_path(home, env));
    }
}

/// Add the apps of install records whose environment exists (the controller's
/// `<home>/envs/<env>.json`) and which `apps` lacks. Returns how many were added.
pub fn rebuild_from_records(home: &Path, apps: &mut Vec<AppRecord>) -> usize {
    let Ok(rd) = std::fs::read_dir(home.join("apps").join("records")) else {
        return 0;
    };
    let mut added = 0;
    for e in rd.flatten().take(1000) {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(env) = name.strip_suffix(".json") else {
            continue;
        };
        if env.is_empty()
            || !env.chars().all(|c| c.is_ascii_alphanumeric())
            || apps.iter().any(|a| a.env == env)
            || !std::fs::symlink_metadata(home.join("envs").join(&name)).is_ok_and(|m| m.is_file())
        {
            continue;
        }
        let Ok(bytes) = read_own(&e.path(), 1 << 20) else {
            continue;
        };
        let Ok(rec) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if rec["env"].as_str() != Some(env) {
            continue;
        }
        if let Ok(i) = crate::cli::parse_install(&serde_json::json!({ "result": rec })) {
            for mut a in i.apps {
                a.icon = a.icon.filter(|p| our_icon(home, p));
                apps.push(a);
                added += 1;
            }
        }
    }
    added
}

/// The newest save asked for, and the newest written (saves run off the main thread; an older
/// one that comes late is skipped).
static SAVE_ASKED: AtomicU64 = AtomicU64::new(0);
static SAVE_WRITTEN: Mutex<u64> = Mutex::new(0);

// ---- Files opened from the Finder ----

/// A file handed to VMMate by the Finder ("Open With", a double-click, a drop on the app), as it
/// was when it was looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedFile {
    /// Links resolved.
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    /// Nanoseconds since 1970.
    pub modified: i64,
    /// macOS marked it as downloaded.
    pub downloaded: bool,
}

/// Look at `p` without reading it: None unless it is a regular .exe or .msi file.
pub fn opened_file(p: &Path) -> Option<OpenedFile> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    let path = std::fs::canonicalize(p).ok()?;
    let m = std::fs::symlink_metadata(&path).ok()?;
    if !m.is_file() || !installable(&path) {
        return None;
    }
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: both strings are NUL-terminated; a null buffer of size 0 asks for the length only.
    let mark = unsafe {
        libc::getxattr(
            c.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            std::ptr::null_mut(),
            0,
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    Some(OpenedFile {
        dev: m.dev(),
        ino: m.ino(),
        size: m.size(),
        modified: m
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(m.mtime_nsec()),
        downloaded: mark >= 0,
        path,
    })
}

fn file_identity(m: &std::fs::Metadata) -> (u64, u64, u64, i64) {
    use std::os::unix::fs::MetadataExt as _;
    let modified = m
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(m.mtime_nsec());
    (m.dev(), m.ino(), m.size(), modified)
}

impl OpenedFile {
    /// `m`, of a file held open, is this file, unchanged.
    fn same(&self, m: &std::fs::Metadata) -> bool {
        (self.dev, self.ino, self.size, self.modified) == file_identity(m)
    }

    fn same_file(&self, other: &OpenedFile) -> bool {
        (self.dev, self.ino, self.size, self.modified)
            == (other.dev, other.ino, other.size, other.modified)
    }
}

/// Whether VMMate asks to copy a program's folder when it has other files beside it.
/// Off only when `VMMATE_FOLDER_INSTALL` is `"0"` or `"off"` (trimmed, any case).
pub fn folder_switch() -> bool {
    folder_switch_value(
        vmmate_brand::var_os("VMMATE_FOLDER_INSTALL")
            .and_then(|v| v.into_string().ok())
            .as_deref(),
    )
}

/// Pure parser for `VMMATE_FOLDER_INSTALL`.
pub fn folder_switch_value(v: Option<&str>) -> bool {
    !matches!(
        v.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("0" | "off")
    )
}

/// A folder beside a picked `.exe` that can be copied as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderPick {
    pub dir: PathBuf,
    pub name: String,
    pub look: vmmate_fscopy::folder::Look,
}

/// What [`beside`] found next to a picked file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Beside {
    /// Copy only the file (not an `.exe`, a wide/hidden folder, unknown user, or nothing needed).
    Alone,
    Folder(FolderPick),
    Refused {
        name: String,
        why: vmmate_fscopy::folder::Refusal,
    },
}

/// Look at the folder beside `file` when `file` is a `.exe`. Returns `None` when stopped.
pub fn beside(
    home: &Path,
    user: Option<&Path>,
    file: &Path,
    stop: &dyn Fn() -> bool,
) -> Option<Beside> {
    if stop() {
        return None;
    }
    let is_exe = file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Some(Beside::Alone);
    }
    let Some(user) = user else {
        return Some(Beside::Alone);
    };
    let Ok(canon_file) = std::fs::canonicalize(file) else {
        return Some(Beside::Alone);
    };
    let Some(dir) = canon_file.parent() else {
        return Some(Beside::Alone);
    };
    let Some(program) = canon_file.file_name() else {
        return Some(Beside::Alone);
    };
    let user_canon = std::fs::canonicalize(user).unwrap_or_else(|_| user.to_path_buf());
    let mut vmmate = vec![
        std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf()),
        std::fs::canonicalize(user_canon.join(vmmate_brand::HOME_DIR))
            .unwrap_or_else(|_| user_canon.join(vmmate_brand::HOME_DIR)),
    ];
    if let Some(v) = vmmate_brand::home_override() {
        vmmate.push(std::fs::canonicalize(&v).unwrap_or(v));
    }
    if vmmate_fscopy::folder::too_wide(dir, &user_canon, &vmmate) {
        return Some(Beside::Alone);
    }
    let Some(folder_os) = dir.file_name() else {
        return Some(Beside::Alone);
    };
    let folder_name = folder_os.to_string_lossy().into_owned();
    if folder_name.starts_with('.') {
        return Some(Beside::Alone);
    }
    match vmmate_fscopy::folder::look(dir, program, &vmmate_fscopy::folder::LIMITS, stop) {
        Ok(None) => None,
        Ok(Some(look)) if !look.needs => Some(Beside::Alone),
        Ok(Some(look)) => Some(Beside::Folder(FolderPick {
            dir: dir.to_path_buf(),
            name: folder_name,
            look,
        })),
        Err(why) => Some(Beside::Refused {
            name: folder_name,
            why,
        }),
    }
}

/// Why [`stage_agreed`] staged nothing.
#[derive(Debug, PartialEq, Eq)]
pub enum NotStaged {
    /// Not the file the person said Open for; what is there now, if anything.
    Changed(Option<OpenedFile>),
    Failed(String),
}

/// [`stage`] for a file that may have been opened from the Finder: `agreed` is what the person said
/// Open for (None: picked in VMMate), and only that is staged, judged by the file that was copied.
/// Also returns the file the copy was made from, when it is still there.
pub fn stage_agreed(
    home: &Path,
    src: &Path,
    agreed: Option<&OpenedFile>,
) -> Result<(PathBuf, Option<OpenedFile>), NotStaged> {
    let (staged, copied) = stage_with(home, src).map_err(NotStaged::Failed)?;
    let now = opened_file(src);
    if agreed.is_some_and(|a| !a.same(&copied)) || (agreed.is_some() && now.is_none()) {
        unstage(&staged);
        return Err(NotStaged::Changed(now));
    }
    Ok((staged, now.filter(|f| f.same(&copied))))
}

/// Like [`stage_agreed`], but copies `pick.dir` into `<home>/tmp/picked-<n>/<pick.name>/`.
/// Returns `Ok(None)` when stopped. Refuses if the program inside changed compared to `agreed`
/// (before or after the copy) or if the folder changed during copy.
pub fn stage_agreed_folder(
    home: &Path,
    src: &Path,
    agreed: Option<&OpenedFile>,
    pick: &FolderPick,
    stop: &dyn Fn() -> bool,
) -> Result<Option<(PathBuf, Option<OpenedFile>)>, NotStaged> {
    if stop() {
        return Ok(None);
    }
    let canon_src = match std::fs::canonicalize(src) {
        Ok(p) => p,
        Err(e) => {
            if agreed.is_some() {
                return Err(NotStaged::Changed(opened_file(src)));
            }
            return Err(NotStaged::Failed(format!(
                "couldn't read {}: {e}",
                src.display()
            )));
        }
    };
    let Some(prog_name) = canon_src.file_name() else {
        return Err(NotStaged::Failed(format!(
            "{} has no file name",
            src.display()
        )));
    };
    if canon_src.parent() != Some(pick.dir.as_path()) {
        if agreed.is_some() {
            return Err(NotStaged::Changed(opened_file(src)));
        }
        return Err(NotStaged::Failed(crate::copy::folder_copy_error(
            &vmmate_fscopy::folder::Refusal::Changed,
        )));
    }
    let before = match std::fs::symlink_metadata(&canon_src) {
        Ok(m) if m.is_file() => m,
        _ => {
            if agreed.is_some() {
                return Err(NotStaged::Changed(opened_file(src)));
            }
            return Err(NotStaged::Failed(format!(
                "{} isn't a file VMMate can install.",
                src.display()
            )));
        }
    };
    if agreed.is_some_and(|a| !a.same(&before)) {
        return Err(NotStaged::Changed(opened_file(src)));
    }

    let tmp = home.join("tmp");
    std::fs::create_dir_all(&tmp)
        .map_err(|e| NotStaged::Failed(format!("{}: {e}", tmp.display())))?;
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let picked = tmp.join(format!("picked-{n}"));
    std::fs::create_dir(&picked)
        .map_err(|e| NotStaged::Failed(format!("{}: {e}", picked.display())))?;
    let dst_dir = picked.join(&pick.name);

    match vmmate_fscopy::folder::copy_folder(
        &pick.dir,
        &dst_dir,
        &pick.look,
        &vmmate_fscopy::folder::LIMITS,
        STAGE_MARGIN,
        stop,
    ) {
        Ok(false) => {
            let _ = std::fs::remove_dir_all(&picked);
            return Ok(None);
        }
        Err(why) => {
            let _ = std::fs::remove_dir_all(&picked);
            if why == vmmate_fscopy::folder::Refusal::Changed
                && let Some(a) = agreed
            {
                let now = opened_file(src);
                if now.as_ref().is_none_or(|f| !a.same_file(f)) {
                    return Err(NotStaged::Changed(now));
                }
            }
            return Err(NotStaged::Failed(crate::copy::folder_copy_error(&why)));
        }
        Ok(true) => {}
    }

    let after = std::fs::symlink_metadata(&canon_src);
    let now = opened_file(src);
    let staged = dst_dir.join(prog_name);
    let after_ok = after.is_ok_and(|m| m.is_file() && file_identity(&m) == file_identity(&before));
    let agreed_now_ok = match agreed {
        Some(a) => now.as_ref().is_some_and(|f| a.same_file(f)),
        None => true,
    };
    if !after_ok || !agreed_now_ok {
        let _ = std::fs::remove_dir_all(&picked);
        if agreed.is_some() {
            return Err(NotStaged::Changed(now));
        }
        return Err(NotStaged::Failed(crate::copy::folder_copy_error(
            &vmmate_fscopy::folder::Refusal::Changed,
        )));
    }
    if !std::fs::symlink_metadata(&staged).is_ok_and(|m| m.is_file()) {
        let _ = std::fs::remove_dir_all(&picked);
        return Err(NotStaged::Failed(crate::copy::folder_copy_error(
            &vmmate_fscopy::folder::Refusal::Changed,
        )));
    }
    Ok(Some((staged, now.filter(|f| f.same(&before)))))
}

/// The program file an app was added from: opening that file again opens the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub app: String,
    pub path: PathBuf,
    pub size: u64,
    pub modified: i64,
}

impl Source {
    /// `f` is still that file (a disk's device number changes when it is connected again, so it
    /// does not count).
    pub fn is(&self, f: &OpenedFile) -> bool {
        self.path == f.path && self.size == f.size && self.modified == f.modified
    }
}

fn sources_path(home: &Path) -> PathBuf {
    home.join("apps").join("sources.json")
}

/// The saved [`Source`]s; none when the file is missing or damaged (the next open then asks again).
pub fn load_sources(home: &Path) -> Vec<Source> {
    let Ok(bytes) = read_own(&sources_path(home), 4 << 20) else {
        return vec![];
    };
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    v["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            Some(Source {
                app: s["app"].as_str()?.into(),
                path: s["path"].as_str()?.into(),
                size: s["size"].as_u64()?,
                modified: s["modified"].as_i64()?,
            })
        })
        .collect()
}

fn save_sources(home: &Path, sources: &[Source]) -> Result<(), String> {
    let list: Vec<serde_json::Value> = sources
        .iter()
        .filter_map(|s| {
            Some(serde_json::json!({
                "app": s.app, "path": s.path.to_str()?, "size": s.size, "modified": s.modified,
            }))
        })
        .collect();
    let text = serde_json::json!({ "sources": list }).to_string();
    write_atomic(&sources_path(home), text.as_bytes(), 0o600)
}

/// [`save_in_order`] with the files the apps were added from, under the same number.
pub fn save_with_sources(
    home: &Path,
    apps: &[AppRecord],
    sources: &[Source],
    n: u64,
) -> Result<(), String> {
    let mut last = SAVE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    if n <= *last {
        return Ok(());
    }
    let r = save(home, apps).and_then(|()| {
        if sources.is_empty() && !sources_path(home).exists() {
            return Ok(());
        }
        save_sources(home, sources)
    });
    *last = n;
    r
}

/// A number for the next [`save_in_order`].
pub fn next_save() -> u64 {
    SAVE_ASKED.fetch_add(1, Ordering::SeqCst) + 1
}

/// [`save`] from a worker: saves run one at a time, and one older than the last written is
/// skipped.
pub fn save_in_order(home: &Path, apps: &[AppRecord], n: u64) -> Result<(), String> {
    let mut last = SAVE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    if n <= *last {
        return Ok(());
    }
    let r = save(home, apps);
    *last = n;
    r
}

/// Write the list atomically: a temporary file, fsync'd, renamed over it, the folder fsync'd.
pub fn save(home: &Path, apps: &[AppRecord]) -> Result<(), String> {
    let p = list_path(home);
    write_atomic(&p, list_text(apps).as_bytes(), 0o600)
}

/// Write `bytes` to `p` atomically (a temporary in the same folder created exclusively,
/// fsync'd, renamed over `p`, the folder fsync'd).
fn write_atomic(p: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    write_atomic_keeping(p, bytes, mode, None)
}

/// [`write_atomic`]; `meta_from`: the file being replaced, whose ACL, extended attributes and
/// file flags the new one keeps (a ~/.zprofile with an ACL or a hidden flag stays as it was).
fn write_atomic_keeping(
    p: &Path,
    bytes: &[u8],
    mode: u32,
    meta_from: Option<&Path>,
) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = p.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}-{}-{}",
        p.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default(),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let r = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(bytes)?;
        if let Some(src) = meta_from {
            copy_metadata(src, &f);
        }
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, p)?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r.map_err(|e| format!("{}: {e}", p.display()))
}

// ---- The controller settings launchers use ----

/// The settings file `vmmate apps open` reads (crates/vmmate `apps::LAUNCH_ENV_FILE`).
pub fn launch_env_path(home: &Path) -> PathBuf {
    home.join("apps").join("controller-env.json")
}

/// Write [`controller_env`]'s set for launchers: a 0600 file in vmmate's data folder, written
/// by this app at start (so it is current; nothing of it is in a launcher).
pub fn write_launch_env(home: &Path, env: &[(String, String)]) -> Result<(), String> {
    let vars: serde_json::Map<String, serde_json::Value> = env
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    let text = serde_json::json!({ "vars": vars }).to_string();
    write_atomic(&launch_env_path(home), text.as_bytes(), 0o600)
}

/// Whether the picked file may be handed to "Install Windows App…" (the open panel and a drop
/// on the menu-bar icon): a Windows program or installer package.
pub fn installable(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe") || e.eq_ignore_ascii_case("msi"))
}

// ---- Staging the picked file ----

/// The largest file staged (the controller's own install cap).
pub const STAGE_CAP: u64 = 16 << 30;
/// Free space kept after staging a file that has to be copied (not cloned).
const STAGE_MARGIN: u64 = 1 << 30;

/// Free bytes for this user on the volume of `p`.
fn free_space(p: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed statvfs is a valid out-buffer; c is NUL-terminated.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

/// Copy the person's pick into vmmate's data folder (`<home>/tmp/picked-<n>/<name>`), by this
/// app, the one the person picked it in: the controller then reads only vmmate's own folder
/// (no file of the person's is opened by another program, so no privacy prompt). Only a
/// regular file (a FIFO or device is refused before anything is read), at most [`STAGE_CAP`],
/// and only when the volume has room. An APFS clone where the volume allows (no second copy
/// of the bytes: the controller's `install` clones the staged file in turn); a failed copy
/// leaves nothing behind.
pub fn stage(home: &Path, src: &Path) -> Result<PathBuf, String> {
    stage_with(home, src).map(|(staged, _)| staged)
}

/// [`stage`], with what the copied file was when the copy was done.
fn stage_with(home: &Path, src: &Path) -> Result<(PathBuf, std::fs::Metadata), String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let name = src
        .file_name()
        .ok_or_else(|| format!("{} has no file name", src.display()))?;
    // O_NONBLOCK: opening a FIFO must not wait for a writer.
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(src)
        .map_err(|e| format!("couldn't read {}: {e}", src.display()))?;
    let m = f
        .metadata()
        .map_err(|e| format!("couldn't read {}: {e}", src.display()))?;
    if !m.is_file() {
        return Err(format!(
            "{} isn't a file VMMate can install.",
            src.display()
        ));
    }
    let size = m.len();
    if size > STAGE_CAP {
        return Err(format!(
            "{} is too large ({} GB; VMMate installs files up to {} GB).",
            src.display(),
            size / 1_000_000_000,
            STAGE_CAP / 1_000_000_000
        ));
    }
    let tmp = home.join("tmp");
    std::fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = tmp.join(format!("picked-{n}"));
    std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let dst = dir.join(name);
    let r = (|| -> Result<std::fs::Metadata, String> {
        let c = std::ffi::CString::new(dst.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        // SAFETY: f is open; c is NUL-terminated; fclonefileat creates a new file only.
        let cloned =
            unsafe { libc::fclonefileat(f.as_raw_fd(), libc::AT_FDCWD, c.as_ptr(), 0) } == 0;
        if !cloned {
            // Another volume: the bytes are copied, so the room is checked first.
            let free = free_space(&dir).unwrap_or(u64::MAX);
            if free < size.saturating_add(STAGE_MARGIN) {
                return Err(format!(
                    "There isn't enough free space to install {} ({} MB needed).",
                    name.to_string_lossy(),
                    size.saturating_add(STAGE_MARGIN) / 1_000_000
                ));
            }
            let mut out = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&dst)
                .map_err(|e| format!("{}: {e}", dst.display()))?;
            let mut from = std::io::Read::take(&f, size);
            std::io::copy(&mut from, &mut out)
                .map_err(|e| format!("couldn't read {}: {e}", src.display()))?;
        }
        let got = std::fs::symlink_metadata(&dst)
            .map(|m| m.len())
            .unwrap_or(0);
        if got != size {
            return Err(format!("couldn't read all of {}", src.display()));
        }
        f.metadata()
            .map_err(|e| format!("couldn't read {}: {e}", src.display()))
    })();
    match r {
        Ok(copied) => Ok((dst, copied)),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(e)
        }
    }
}

/// Remove a staged copy and its `tmp/picked-<n>` folder (for a single staged file or one
/// inside a staged folder). Never removes anything outside a `tmp/picked-*` directory.
pub fn unstage(staged: &Path) {
    let is_picked = |d: &Path| {
        d.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("picked-"))
            && d.parent()
                .and_then(|p| p.file_name())
                .is_some_and(|n| n == "tmp")
    };
    let dir = staged.parent().filter(|d| is_picked(d)).or_else(|| {
        staged
            .parent()
            .and_then(Path::parent)
            .filter(|d| is_picked(d))
    });
    if let Some(d) = dir
        && std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir())
    {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Remove every staged copy an interrupted install left behind.
pub fn sweep_staged(home: &Path) -> usize {
    sweep_staged_before(home, u128::MAX)
}

/// At start: remove the staged copies made before `nanos` (since 1970; a `picked-<n>` folder is
/// named by when it was made), so an install this app starts meanwhile keeps its own.
pub fn sweep_staged_before(home: &Path, nanos: u128) -> usize {
    let Ok(rd) = std::fs::read_dir(home.join("tmp")) else {
        return 0;
    };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(when) = name
            .strip_prefix("picked-")
            .and_then(|t| t.parse::<u128>().ok())
        else {
            continue;
        };
        if when < nanos
            && e.file_type().is_ok_and(|t| t.is_dir())
            && std::fs::remove_dir_all(e.path()).is_ok()
        {
            n += 1;
        }
    }
    n
}

// ---- "Add vmmate to PATH": the ~/.zprofile line ----

/// The marker every line vmmate adds ends with (and the only lines it removes).
pub const MARK: &str = "# added by vmmate";
/// The line "Add vmmate to PATH" appends.
pub const PATH_LINE: &str = "export PATH=\"$HOME/.local/bin:$PATH\" # added by vmmate";

/// Whether a ~/.zprofile already puts ~/.local/bin on PATH (an uncommented line naming both).
pub fn zprofile_has_local_bin(text: &str) -> bool {
    text.lines().any(|l| {
        let l = l.trim();
        !l.starts_with('#')
            && l.contains("PATH")
            && (l.contains("$HOME/.local/bin")
                || l.contains("${HOME}/.local/bin")
                || l.contains("~/.local/bin"))
    })
}

/// The new ~/.zprofile text with vmmate's line appended (in the file's own line endings), or
/// None when nothing is needed.
pub fn zprofile_with_line(text: &str) -> Option<String> {
    if zprofile_has_local_bin(text) {
        return None;
    }
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = text.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(eol);
    }
    out.push_str(PATH_LINE);
    out.push_str(eol);
    Some(out)
}

/// The ~/.zprofile text without vmmate's lines (every other line exactly as it was, CRLF
/// included), or None when it has none.
pub fn zprofile_without_line(text: &str) -> Option<String> {
    let ours = |l: &str| l.trim_end().ends_with(MARK);
    if !text.split_inclusive('\n').any(ours) {
        return None;
    }
    Some(text.split_inclusive('\n').filter(|l| !ours(l)).collect())
}

/// Give `dst` the ACL, extended attributes and user-settable flags of `src` (best effort: the
/// mode is set at creation; the times and owner stay the new file's). Of the file flags only
/// hidden and nodump are copied (never immutable, append-only and the like).
fn copy_metadata(src: &Path, dst: &std::fs::File) {
    use std::os::darwin::fs::MetadataExt as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(meta) = std::fs::metadata(src) else {
        return;
    };
    let Ok(c) = std::ffi::CString::new(src.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: c is NUL-terminated; dst is an open file of ours.
    let from = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW) };
    if from >= 0 {
        // SAFETY: two open descriptors; no state object.
        unsafe {
            libc::fcopyfile(
                from,
                dst.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
            );
            libc::close(from);
        }
    }
    // only the harmless user flags (never immutable, append-only, compressed, …)
    let keep = meta.st_flags() & (libc::UF_HIDDEN | libc::UF_NODUMP);
    if keep != 0 {
        // SAFETY: an open descriptor of ours.
        unsafe { libc::fchflags(dst.as_raw_fd(), keep) };
    }
}

/// Replace the file at `p` atomically, following a link to it (a ~/.zprofile kept in a dotfiles
/// folder stays a link): the target is resolved, a temporary is written in the target's folder
/// with the target's mode, then renamed over the target.
fn replace_following_link(p: &Path, text: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let target = match std::fs::canonicalize(p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(p).is_ok() {
                return Err(format!("{} is a link to a missing file", p.display()));
            }
            p.to_path_buf()
        }
        Err(e) => return Err(format!("{}: {e}", p.display())),
    };
    let old = std::fs::metadata(&target).ok();
    let mode = old
        .as_ref()
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    write_atomic_keeping(
        &target,
        text.as_bytes(),
        mode,
        old.is_some().then_some(target.as_path()),
    )
}

/// Apply [`zprofile_with_line`] to `<user home>/.zprofile`. Ok(true): the line was added.
pub fn add_path_line(user_home: &Path) -> Result<bool, String> {
    let p = user_home.join(".zprofile");
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", p.display())),
    };
    match zprofile_with_line(&text) {
        Some(t) => replace_following_link(&p, &t).map(|()| true),
        None => Ok(false),
    }
}

/// Apply [`zprofile_without_line`] to `<user home>/.zprofile` ("Remove vmmate data…").
pub fn remove_path_line(user_home: &Path) -> Result<(), String> {
    let p = user_home.join(".zprofile");
    let Ok(text) = std::fs::read_to_string(&p) else {
        return Ok(());
    };
    match zprofile_without_line(&text) {
        Some(t) => replace_following_link(&p, &t),
        None => Ok(()),
    }
}

// ---- Launcher apps ----

/// Where launchers go: `~/Applications/vmmate` (no privacy prompt; Spotlight and Launchpad
/// list them, and the person can drag one to the Dock).
pub fn launcher_dir(user_home: &Path) -> PathBuf {
    vmmate_brand::launchers_dir(user_home)
}

/// Unicode format characters (Cf: bidi overrides and isolates, zero-width and invisible
/// characters, tags) that could make a name read differently from what it is.
pub fn is_format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD
        | 0x0600..=0x0605
        | 0x061C
        | 0x06DD
        | 0x070F
        | 0x0890..=0x0891
        | 0x08E2
        | 0x115F..=0x1160
        | 0x17B4..=0x17B5
        | 0x180B..=0x180F
        | 0x200B..=0x200F
        | 0x202A..=0x202E
        | 0x2060..=0x206F
        | 0x3164
        | 0xFE00..=0xFE0F
        | 0xFEFF
        | 0xFFA0
        | 0xFFF0..=0xFFFB
        | 0x110BD
        | 0x110CD
        | 0x13430..=0x1343F
        | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A
        | 0xE0000..=0xE0FFF)
}

/// An app's name as it may be shown: one line without control or format characters, at most 64
/// characters, or the program's file name when nothing is left.
pub fn plain_name(name: &str, exe: &str) -> String {
    let plain = |s: &str| {
        let s: String = s
            .chars()
            .map(|c| if c.is_whitespace() { ' ' } else { c })
            .filter(|c| !c.is_control() && !is_format_char(*c))
            .take(64)
            .collect();
        s.trim().to_string()
    };
    [name, exe.rsplit(['\\', '/']).next().unwrap_or(exe)]
        .into_iter()
        .map(plain)
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "Windows App".into())
}

/// `name` as a question shows it: one line without control or format characters. A long one is
/// shortened in the middle, so its ending stays visible.
pub fn shown_file(name: &str) -> String {
    let s: Vec<char> = name
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !is_format_char(*c))
        .collect();
    if s.len() <= 60 {
        return s.into_iter().collect();
    }
    let end = &s[s.len() - 20..];
    s[..39].iter().chain(&['…']).chain(end).collect()
}

/// A file name for the app's name: no `/` or `:`, no control or format (bidi, invisible)
/// characters, no leading dot, at most 60 characters.
pub fn bundle_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| {
            if matches!(c, '/' | ':' | '\0') {
                '-'
            } else {
                c
            }
        })
        .filter(|c| !c.is_control() && !is_format_char(*c))
        .take(60)
        .collect();
    s = s.trim().trim_start_matches('.').trim().to_string();
    if s.is_empty() {
        "Windows App".into()
    } else {
        s
    }
}

/// Mac apps a Windows program's launcher must not pass for (compared after [`fold`]); the
/// apps in /Applications and /System/Applications are added at the time (crates/vmmate
/// present.rs keeps the same list for the presenter's Dock name).
const MAC_APPS: &[&str] = &[
    "finder",
    "safari",
    "systemsettings",
    "systempreferences",
    "keychainaccess",
    "passwords",
    "terminal",
    "mail",
    "messages",
    "appstore",
    "activitymonitor",
    "dock",
    "facetime",
    "photos",
    "notes",
    "calendar",
    "contacts",
    "music",
    "preview",
    "textedit",
    "siri",
    "spotlight",
    "screentime",
    "softwareupdate",
    "installer",
    "vmmate",
    "googlechrome",
    "firefox",
    "microsoftedge",
    "1password",
    "zoom",
    "slack",
    "microsoftword",
    "microsoftexcel",
    "microsoftoutlook",
    "microsoftteams",
];

/// A name reduced for comparison: lower case, letters and digits only, the Cyrillic and Greek
/// letters that look like Latin ones (and 0/1 for o/l) folded to them (as present.rs `fold`).
pub fn fold(name: &str) -> String {
    name.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .map(|c| match c {
            'а' | 'α' => 'a',
            'с' | 'ϲ' => 'c',
            'е' | 'ε' => 'e',
            'һ' => 'h',
            'і' | 'ι' | 'ı' | '1' | 'ӏ' => 'l',
            'ј' => 'j',
            'к' | 'κ' => 'k',
            'м' => 'm',
            'о' | 'ο' | '0' => 'o',
            'р' | 'ρ' => 'p',
            'ѕ' => 's',
            'т' | 'τ' => 't',
            'у' | 'γ' => 'y',
            'х' | 'χ' => 'x',
            'ԁ' => 'd',
            'ν' => 'v',
            'ԝ' | 'ω' => 'w',
            'п' => 'n',
            c => c,
        })
        .collect()
}

/// The folded names of this Mac's own apps: the well-known ones and those in /Applications,
/// /System/Applications and its Utilities (folder listings only: no privacy prompt).
pub fn mac_app_names() -> std::collections::BTreeSet<String> {
    let mut out: std::collections::BTreeSet<String> =
        MAC_APPS.iter().map(|s| s.to_string()).collect();
    for d in [
        "/Applications",
        "/Applications/Utilities",
        "/System/Applications",
        "/System/Applications/Utilities",
    ] {
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.flatten().take(2000) {
                let n = e.file_name().to_string_lossy().into_owned();
                if let Some(stem) = n.strip_suffix(".app") {
                    let f = fold(stem);
                    if !f.is_empty() {
                        out.insert(f);
                    }
                }
            }
        }
    }
    out
}

/// The launcher's name: the app's name as a bundle name, with " (Windows)" when it reads as
/// one of the Mac's own apps (`mac` from [`mac_app_names`]): a Windows program must not pass
/// for Safari or System Settings in Finder, Spotlight or the Dock.
pub fn launcher_name(name: &str, mac: &std::collections::BTreeSet<String>) -> String {
    let base = bundle_name(name);
    if mac.contains(&fold(&base)) {
        bundle_name(&format!(
            "{} (Windows)",
            base.chars().take(48).collect::<String>()
        ))
    } else {
        base
    }
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The launcher's Info.plist. `LSUIElement`: the launcher only starts the app and exits, so
/// it never takes a Dock tile of its own. The name is filtered as a bundle name (no control,
/// bidi or invisible characters).
pub fn info_plist(name: &str, id: &str, icon: bool) -> String {
    let name = bundle_name(name);
    let bid: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let icon = if icon {
        "  <key>CFBundleIconFile</key><string>icon</string>\n"
    } else {
        ""
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>launch</string>
  <key>CFBundleIdentifier</key><string>app.vmmate.launcher.{bid}</string>
  <key>CFBundleName</key><string>{name}</string>
  <key>CFBundleDisplayName</key><string>{name}</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleShortVersionString</key><string>1.0</string>
  <key>LSUIElement</key><true/>
  <key>LSMinimumSystemVersion</key><string>{min}</string>
  <key>VmmateApp</key><string>{id}</string>
{icon}</dict>
</plist>
"#,
        name = xml(&name),
        id = xml(id),
        min = crate::cli::MACOS_FLOOR,
    )
}

/// Single-quote for sh.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The JSON of the launch call (the same call "Open" makes).
pub fn launch_args(app: &AppRecord) -> serde_json::Value {
    // a store game (block LS2): through its client, its window kept hidden (`apps open` does
    // the same for the launcher)
    if let Some(s) = &app.store {
        return serde_json::json!({"env": app.env, "exe": s.client,
            "args": ["-silent", "-applaunch", s.appid.to_string()],
            "display": "desktop", "ready_ms": 5000, "crash_dialog": true});
    }
    // a person's launch keeps the crash dialog (vmmate's wording; the report is saved anyway)
    serde_json::json!({"env": app.env, "exe": app.exe, "display": "desktop", "ready_ms": 5000, "crash_dialog": true})
}

/// The PATH every controller call gets (an app opened by LaunchServices has this one).
pub const CONTROLLER_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// vmmate's own settings (each as `VMMATE_<name>` and `VMMATE_<name>`) a controller call
/// carries; any other is the menu-bar app's or a developer's, and stays out.
const VMMATE_SETTINGS: &[&str] = &[
    "WINE_APP",
    // the user's own font metrics helper (engine/user-copy/README.txt); read by the controller
    // (crates/vmmate fontindex.rs)
    "FONT_METRICS_HELPER",
    "ENGINE",
    "RECIPES",
    "PRESENT",
    // (docs/designs/place-cache.md, default off): the controller forwards it
    // to the engine (runtime.rs D3D_DIGIT_SWITCHES)
    "PLACE_CACHE",
    // (docs/designs/d3d9-lock-nowait.md, default off), forwarded the same way
    "D3D9_LOCK_NOWAIT",
    // XVF1 (docs/designs/data-roots.md, default off): every environment's frames in
    // <home>/frames/<id>; read by the controller (runtime.rs frames_path)
    "FRAMES_HOME",
    "DESKTOP",
    "EARLY_DESKTOP",
    "EARLY_HELPER",
    "WARM_SESSION_S",
    "SHADER_CACHE",
    "SHADER_CACHE_SCOPE",
    "VIRTUAL_ADAPTER",
    // SC1 F2: executor whole-queue syncs wait on the shared event (docs/designs/stall-counters.md,
    // default off); the controller forwards it to the engine (runtime.rs D3D_DIGIT_SWITCHES)
    "EXEC_SYNC_EVENT",
    // the zero texture's bounded wait (docs/designs/gpu-sync-timeout.md, default off), forwarded
    // as EXEC_SYNC_EVENT is
    "GPU_SYNC_TIMEOUT",
    // GSS1 (docs/designs/gpu-so-serial.md, default off): GS/stream-output command buffers
    // serialised host-wide, and the wait budget; forwarded to the engine (runtime.rs
    // D3D_DIGIT_SWITCHES)
    "GPU_SO_SERIAL",
    "GPU_SO_SERIAL_WAIT_MS",
    "PAGE_4K",
    "RETINA",
    // A Retina screen at 96 DPI for Direct3D programs, so DPI-unaware
    // games get the pixel size they ask for (default on, =0 off, =all every launch; read by the
    // controller, runtime.rs retina_pixel_dpi)
    "RETINA_96DPI",
    "RUN_LOG_CAP_MB",
    "CONTROLLER_IDLE_S",
    "STORE_MACSTEAM",
    // "Add Steam" (block LS1): the switch the menu-bar app shows it by, which `vmmate store add`
    // and the resident controller's Steam pin need too (crates/vmmate-store)
    "STORE_STEAM1",
    // store guard (LS3, docs/designs/store-guard.md): read by the resident controller only
    "STORE_GUARD",
    // CN1 (docs/designs/crash-notice.md, default off): the controller decides the crash notice
    // and winedbg's dialog stays off for the launches of this app
    "CRASH_NOTICE",
    "STEAM_CHILD_D3D",
    "STEAM_CHILD_D3D12",
    // Chrome's and Edge's enterprise MSIs (docs/designs/ch3-browsers-default.md): default
    // on, so the menu-bar app must carry the =0 kill switches to the controller, which reads
    // OMAHA_HOST_X64 itself (runtime.rs apply_host_machine) and installs and passes on the COM
    // install fixes' modules (comcompat.rs, policy.rs child_env)
    "OMAHA_HOST_X64",
    "MARTA",
    "NDRTL",
    "COSEC",
    // Edge's page without its renderer AppContainer (default off): read by the
    // controller only (runtime.rs browser_args and the launch's Edge policy, edgeac.rs)
    "EDGE_NO_APPCONTAINER",
    "VCRT_REPAIR",
    // msi's RemoveFiles guard (MSI1, docs/designs/msi-refcount.md): read by the controller when it makes an
    // environment (installs vmmate_msiref.dll) and passed on to the processes the glue runs in
    "MSIREF",
    // CF1R's classes (docs/designs/winrt-classes.md; INPUTPANE default on, so the menu-bar app must carry its =0
    // kill switch; SPEECH default off): read by the controller when it makes or resets an environment
    // (crates/vmmate/src/winclasses.rs installs and registers vmmate_inputpane / vmmate_speech)
    "INPUTPANE",
    "SPEECH",
    // the keyboard layout file (docs/designs/keyboard-layout-file.md, default on): read by the controller
    // when it makes, resets or cold-starts an environment (crates/vmmate/src/kbdlayout.rs)
    "KBDLAYOUT",
    // TOK1 (docs/designs/tok1-token-open.md, default off): read by every engine process (vmmate-nt
    // obj/tokopen.rs); the controller forwards it (policy.rs passes_through)
    "TOKEN_FAST",
    // INST1 (the per-file install path, default off): read by every engine process (vmmate-nt
    // file/inst.rs); the controller forwards it (policy.rs passes_through)
    "INSTALL_FAST",
    // CON1 (docs/designs/con1-console-ring.md, default off): read by every engine process and the
    // wineserver (vmmate-nt file/conring.rs); the controller forwards it (policy.rs passes_through)
    "CON_RING",
    // RB1 early readback submissions (docs/designs/d3d11-readback2.md, default off): the
    // controller forwards it to the engine (runtime.rs D3D_DIGIT_SWITCHES)
    "D3D11_READBACK2",
    // never VMMATE_DATA_ROOTS or VMMATE_XVOL (DR1, XV1): the resident controller this app starts
    // is a TCC subject of its own, so its clones and base-moves on an external volume would ask
    // the person as "vmmate"; both stay CLI-only until the
    // controller's own volume file operations go through the vmmate-volumes helper
    // KA1 (docs/designs/gpu-kick-async.md, default off): a full GPU command ring waits for space,
    // not for the executor's whole drain; read by the app's d3d and the display driver
    "GPU_KICK_ASYNC",
    // F3 fence waits outside the device locks (docs/designs/d3d-unlocked-wait.md, default
    // off): the controller forwards it to the engine (runtime.rs D3D_DIGIT_SWITCHES)
    "D3D_UNLOCKED_WAIT",
    // BET-STALL D3D12 frame-latency wait on the app's thread (docs/designs/bet-stall.md,
    // default off): forwarded like F3
    "D3D12_APP_LATENCY",
    // F1 D3D12 ExecuteIndirect on the GPU (docs/designs/d3d12-gpu-indirect.md, default off):
    // the controller forwards it to the engine (runtime.rs D3D_DIGIT_SWITCHES)
    "D3D12_GPU_INDIRECT",
    // D12I: its per-record root arguments (phase 2), on with it; =0 is the kill switch
    "D3D12_GPU_INDIRECT_ROOTS",
    // FL1 (2026-11-10): default on, so the menu-bar app must carry the =0 kill switches to the
    // controller, which forwards them to the engine (runtime.rs D3D_DIGIT_SWITCHES)
    "GL_ZEROBLIT",
    // OpenGL depth-texture feedback barrier on Apple's tile-based GPU (default on, 0 off)
    "GL_FEEDBACK",
    "D3D12_PARALLEL",
    "D3D11_QUERIES",
    "D3D11_RETIRE2",
    // BC2 (docs/designs/crypto-bcrypt.md): the Rust bcrypt is on by default (AES, hashes), so the
    // menu-bar app carries the =0 kill switch (and =1, everything the module serves) to the
    // controller, which sends the bcrypt exports to Wine (policy.rs VMMATE_BCRYPT_WINE)
    "CRYPTO",
    // DF3: default on, so the =0 kill switches must reach the controller: the
    // executor upload ring and its zero-copy updates (runtime.rs D3D_DIGIT_SWITCHES), the
    // translated-shader cache, Metal 4 pipelines and the D3D12 pipeline library (policy.rs
    // passes_through)
    "EXEC_UPLOAD_RING",
    "EXEC_UPLOAD_ZC",
    "XLATE_CACHE",
    "XLATE_PUT_ASYNC",
    "XLATE_PACK",
    "MTL4_PIPELINES",
    "D3D12_PIPELINE_LIBRARY",
    // A8_UNORM stored as R8 (vmmate-d3d format.rs a8_as_r8): default on since lane
    // a8r8-default, so the =0 kill switch must reach the controller, which forwards it to the
    // engine (runtime.rs D3D_DIGIT_SWITCHES)
    "D3D_A8_R8",
    // SC1 DXBC classes (append/consume counters, isolines; docs/designs/dxbc-refusals.md):
    // default on, so the =0 kill switch must reach the controller,
    // which forwards it to the engine (runtime.rs D3D_DIGIT_SWITCHES)
    "DXBC_NEXT",
    // GI1 D3D11 indirect draws on the GPU (docs/designs/d3d11-indirect.md): default on since
    // GI2's flip, so the =0 kill switch must reach the controller, which forwards it to the
    // engine (runtime.rs D3D_DIGIT_SWITCHES)
    "D3D11_GPU_INDIRECT",
    // D3D11 released objects' shells (vmmate-d3d refs.rs bury): default on, so the =0
    // kill switch must reach the controller, which forwards it to the engine (runtime.rs
    // D3D_DIGIT_SWITCHES)
    "D3D_BURY",
    // FC1 restride arenas (docs/designs/exec-frame-cost.md): default on since the FC1 flip, so the
    // =0 kill switch must reach the controller, which forwards it to the engine (runtime.rs
    // D3D_DIGIT_SWITCHES)
    "RESTRIDE_ARENA",
    // dnsapi in Rust (crates/vmmate-dnsapi): default on, so the menu-bar app must
    // carry the =0 kill switch to the controller, which passes it to the engine (policy.rs)
    "DNSAPI",
    // write-copy per app (apps/compat/writecopy.json): default on, so the menu-bar
    // app must carry the =0 kill switch to the controller, which reads it itself (runtime.rs
    // forward_writecopy)
    "WRITECOPY_COMPAT",
    // .NET programs that need write-or-execute protection off (apps/compat/dotnet-wx.json): default
    // on, so the menu-bar app must carry the =0 kill switch to the controller, which reads it
    // itself (runtime.rs dotnet_wx_for)
    "DOTNET_WXOFF",
    // per-launch D3D log (`VMMATE_D3D_LOG`) and shader dump (`VMMATE_D3D_DUMP`) opt-in
    // (docs/designs/switch-registry.md): default off, so =1 must reach the controller (runtime.rs
    // d3d_diag)
    "D3D_DIAG",
    // ER1 and ER2 executor switches (docs/designs/gpu-resume.md, gpu-hazard-ranges.md): default
    // off, so =1 (ER1 also 2, 3 or log; ER2 also 2) must reach the controller, which forwards
    // them to the engine (runtime.rs D3D_DIGIT_SWITCHES)
    "GPU_RESUME",
    "GPU_HAZARD_RANGES",
    // BET-PDN view guard (vmmate-d3d com/viewguard.rs, default on): =0 must reach the
    // controller, which forwards it to the engine (runtime.rs forward_d3d_profile, d2d_route_into)
    "D3D_VIEW_GUARD",
    // the run tool's wait_children "install" rule (runtime.rs RUN_WAIT_INSTALL_ENV):
    // default on, so the menu-bar app must carry the =0 kill switch to the controller, which
    // reads it itself
    "RUN_WAIT_INSTALL",
    // the desktop profile's explorer.exe load order (services.rs EXPLORER_BUILTIN_ENV):
    // default "native,builtin", =0 keeps "native"; read by the controller at env creation
    "DESKTOP_EXPLORER_BUILTIN",
    // the all-on build (docs/release/all-on-switches.md): every switch it turned on, so the
    // =0 kill switch reaches the controller from the menu and the launchers too (the bisect map;
    // pinned by all_on_kill_switches_pass_the_allowlist)
    "D3D_DYNPOOL",
    // D3D11 command-stream worker: wake, park and spin, default on, =0 off
    "D3D_CS_WAKE1",
    "D3D_CS_PARK",
    "STARTER_EXIT",
    "D3D_CS_SPIN",
    "D3D11_CAPS",
    "D3D12_CAPS",
    "PRESENT_INPROC",
    "PRESENT_OPEN",
    "PRESENT_END",
    "RING_SPACE_WAIT",
    "XLATE_POOL",
    "COMPILE_LOOKAHEAD",
    "CREATE_AHEAD",
    // READY since PLA3's review delta 2
    "COLD_COMPILE",
    "PREWARM_CREATE",
    "STARTUP_COMPILE",
    "STARTUP_PIPELINES",
    "D3D12_NYI2",
    "D3D11_LIST_REFS",
    // D3D11 devices without a GPU executor are refused, default on, =0 off
    "D3D11_REQUIRE_EXECUTOR",
    "FRAME_COPY_QUEUE",
    "D3D11_DEFERRED_PAR",
    "PRESENT_CAP",
    "A8_BORDER",
    "MSL_OPT",
    "TBDR_SPEC",
    // KEEP, BLIND and SINK default on, =0 is the kill switch
    "TBDR_KEEP",
    "TBDR_BLIND",
    "CLEAR_SINK_UPD",
    "PLACED_HEAPS",
    "GPU_RECORDS",
    "D3D12_MESH",
    "D3D12_SO",
    "D3D12_TILED",
    // D3D12 on Metal 4; MTL4=0 and the READY rows' =0 are kill switches, HELLO=1 opts in
    "D3D12_MTL4",
    "D3D12_MTL4_HELLO",
    "D3D12_MTL4_CHECK",
    "D3D12_MTL4_COMPUTE",
    "D3D12_MTL4_CQUEUE",
    "D3D12_MTL4_MESH",
    "D3D12_MTL4_BARRIERS",
    "D3D12_MTL4_WORKERS",
    "D3D12_MTL4_COALESCE",
    "D3D12_MTL4_PRESENT",
    "D3D11ON12",
    "D3D12_RASTER",
    "GPU_OCCLUSION",
    "GAMMA",
    "D3D9_CAPS",
    "D3D9_COMPAT",
    "D3D_SHARED_FENCE",
    "D3D_NT_KEEPALIVE",
    "DXIL_NEXT",
    "D3D12_COALESCE_SUBMIT",
    "D3D_TALLY_BATCH",
    "I686_GLUE",
    "D3DCOMPILER",
    "MEDIA_VPROC2",
    "AUDIO_LOWLAT",
    "DSOUND_FX",
    "CABINET",
    "SRV_SHM",
    "CPU_TOPO",
    "CRASH_SIG",
    "D2D",
    "DESKTOP_APPBAR",
    "DESKTOP_TRAY",
    "SHELLWIN_DESKTOP",
    "VCRT",
    "CRT2",
    "WIC",
    // the whole windowscodecs module's narrower kill switches: the guard-only
    // level, the ImageIO JPEG path and the HEIF class (policy.rs forwards all three)
    "WIC_GUARD",
    "WIC_IMAGEIO",
    "WIC_HEIF",
    "X86_FLAGS_CALLS",
    "X86_CALL_NEXT",
    "X86_CF_INCDEC",
    "X86_NZCV_JCC",
    "X86_X87_ZONE_LINKS",
    "X86_NATIVE_FORMS",
    "X86_YCACHE_LOOP",
    // XPERF-DISPATCH, on since the XPERF flips: its kill switch
    "X86_DISPATCH2",
    "X86_X87_CARRY",
    "X86_X87_PE_STICKY",
    "X86_X87_VCACHE",
    "X86_X87_SCREEN_RUN",
    "X86_TIER2",
    "X86_IC",
    "X86_SMC_FOREIGN",
    // XPERF-JITAPP, on since the XPERF flips: its kill switch
    "X86_JITAPP",
    // On since the XPERF flips: its kill switch
    "X86_GIVENUP_CHECK",
    "X86_NATIVE_FPCR",
    "X86_EC_RET_SLOT",
    "X86_CALL_CONT",
    "X86_AHEAD",
    // XPERF-MMXLAZY, on by default: =0 is its kill switch
    "X86_MMXLAZY",
    // audits D4, F3 and B5, on by default (ALLON-X86): =0 is each one's kill switch
    "X86_FP_EXCEPTIONS",
    "X86_FAULT_FLAGS",
    "X86_SPLIT_LOCK_EXACT",
    // the XPERF flips and switches: their kill switches (X87_F64 with X87_RANGE)
    "X86_AVXQ",
    "X86_X87_F64",
    "X86_X87_RANGE",
    // X87-STATIC: on as =2, =0 is its kill switch
    "X86_X87_STATIC",
    // X87-PEROP short runs: on, =0 is its kill switch
    "X86_X87_SHORT",
    // X87-G1 integer instructions inside x87 runs: on, =0 is its kill switch
    "X86_X87_G1",
    // X87-NEON part A FNSTSW and side-exit Jccs inside x87 runs: on, =0 is its kill switch
    "X86_X87_NEON",
    // ... its side-exit Jccs (regions only): off, =1 turns them on
    "X86_X87_NEON_JCC",
    // X87-NEON part E certified x87 runs without the FPCR zone: on, =0 is its kill switch
    "X86_X87_NEON_ZONE",
    // X87-NEON part D1 FCOMI/FUCOMI(P) flags in NZCV and as run forms: on, =0 is its kill switch
    "X86_X87_NEON_FCOMI",
    // x87 moves outside runs without the FPCR zone: on, =0 is its kill switch
    "X86_X87_FPCRFREE",
    // One result-window test per x87 arithmetic fast path: on, =0 is its kill switch
    "X86_X87_WINDOW",
    // NAN-HW: no exact-NaN checks under hardware TSO (the compatibility mode's NaNs are x86's): on, =0 is its kill switch
    "X86_NAN_HW",
    "X86_TIER2_I386",
    // TIER3 WP-A state records, on by default: =0 on either is the kill switch (FUNC is the umbrella)
    "X86_STATEMAP",
    "X86_FUNC",
    // TIER3 WP-B pending flags and WP-C unstored YMM upper halves, on by default (=0 kills each)
    "X86_FLAGS2",
    "X86_YWB",
    // TIER3 WP-E function units, on by default (=0 kills it)
    "X86_UNIT",
    // other default flips: PeaZip's low-image auto mode (P2), Paint.NET's
    // composition (N1), and the flip arm every rustmods set follows (missing on main too)
    "LOW_IMAGE_AUTO",
    "DCOMP",
    "FLIPS",
    // default-on LQ1 frame latency and S1b two-drawable feed
    // layers: =0 is each one's kill switch
    "FRAME_LATENCY",
    "FEED_DRAWABLES",
    // trains 81-82: present-s1's present feedback, wineserver-qos and AQ1 async compute,
    // default on: =0 is each one's kill switch
    "PRESENT_FEEDBACK",
    // the last image drawn once more (crates/vmmate-gpu feed.rs) and the directly drawn client
    // marks (crates/vmmate-d3d com/composition.rs), default on: =0 is each one's kill switch
    "PRESENT_REPEAT",
    "COMP_AREA",
    // SC_MAXIMIZE on a hidden, already maximized window (engine patch 0290), default on: =0 is its
    // kill switch; the controller passes it to every engine process (policy.rs passes_through)
    "SYSMAX",
    "WINESERVER_QOS",
    "D3D12_ASYNC_COMPUTE",
    // COMPAT-FIX: the wineserver's shifted process ids (srvptid.rs), default on: =0 is its kill switch
    "PTID_SHIFT",
    // x86 regions in PE images and D3D12 render-pass DontCare,
    // default on: =0 is each one's kill switch
    "X86_REGION",
    "D3D12_PASS_ACCESS",
    // BET-SHADER C2 compute shaders built from AIR, default on: =0 is its kill switch
    "AIR",
    // invariant rasterised positions, default on: =0 is its kill
    // switch; full IEEE shader math, an option: =1 turns it on
    "MSL_INVARIANT",
    "MATH_SAFE",
    // desktop composition as Wine's dwmapi reports it, default on: =0 is its kill switch
    "DWM",
    // window placement relative to the work area (VLC's profile): =0 is its kill switch
    "PLACEMENT",
    // D2PLACE loop-head alignment, default on: =0 is its kill switch
    "X86_ALIGN",
    // SPIN-THREADS and TSC-PAUSE, each default off: =1 turns
    // it on; VMMATE_NT_UNFAIR_LOCK=1 alone takes only RENDER_QOS's unfair lock; RENDER_QOS is
    // default on since 2026-11-27 (=0 is its kill switch, which also drops the unfair lock)
    "X86_SPINWAIT",
    "X86_TSC_SCALE",
    "X86_PAUSE_ISB",
    "RENDER_QOS",
    "NT_UNFAIR_LOCK",
    // YIELD-PARK, default off: =1 or =swtch turns it on
    "NT_YIELD_PARK",
    // SPIN-PARK, default on: =0 is its kill switch, =yield or =spin
    // keeps one half
    "SPIN_PARK",
    // SPIN-PARK's pure-poller back-off (Windows yield semantics), default on: =0
    // is its kill switch
    "SPIN_PARK_POLL",
    // SPECLOAD branch-free bounds-checked reads, default on: =0
    // is its kill switch
    "MSL_OPT_SPECLOAD",
    // ST-2 constant buffers kept across shader changes and ST-3 record textures for
    // their own stage, default on: =0 is each one's kill switch
    "GPU_CB_KEEP",
    // Default on, =0 is the kill switch
    "RTLSYNC",
    "GPU_PROGRESS",
    "GPU_REMOVE_LATCH",
    "GPU_REMOVE_LIMIT",
    "GPU_FENCE_LIMIT_MS",
    // Lean views and native D3D9 formats; default on, =0 kill switch
    "GPU_LEAN_VIEWS",
    "D3D9_NATIVE_FMT",
    // Real vsync (=off), Game Mode and GPU timestamps (=0)
    "VSYNC",
    "GAMEMODE",
    "GPU_TIMESTAMPS",
    "GPU_RECORD_STAGE",
    // HWLD unguarded texture ld and native ftoi/ftou where the GPU's self-test passes,
    // default on: =0 is its kill switch
    "MSL_OPT_HWLD",
    // XPERF-FLAGINL, -CC128 and -ADDR32FOLD: CC128,
    // FLAGINL and ADDR32FOLD (the loader carries the guard)
    // default on, =0 is the kill switch
    "X86_FLAGINL",
    "X86_CC128",
    "X86_ADDR32FOLD",
    // ADDR32CARRY default on, =0 is the kill switch
    "X86_ADDR32CARRY",
    // MADDKEEP and REPCHUNK default on, =0 is the kill switch
    "X86_MADDKEEP",
    // OPT-X64 Item 3(a-d) & Item 5: wide maddubs_keep, AVX2 fast-path lowering/ldp/stp q (x64),
    // and register-only save_cf stub + inline SHR/4 materialization (x64; i386 off)
    "X86_MADDKEEP_WIDE",
    "X86_AVX2_FAST",
    "X86_SAVECF_STUB",
    "X86_REPCHUNK",
    // SHUF2, BLENDM and INTFAST default on, =0 is the kill switch
    "X86_SHUF2",
    "X86_BLENDM",
    "X86_INTFAST",
    // ZEROIDIOM: default on, =0 is the kill switch
    "X86_ZEROIDIOM",
    // LOCKFREE-HITS: blocks found without the JIT lock through a
    // second-level index, link exits deferred while the lock is busy; default on, =0 kill switch
    "X86_LOCKFREE_HITS",
    "X86_STAGE_MISS",
    // The return ring kept across runs when the host ran
    // the RET its top entry predicts (RING-KEEP), a system call's context load without the FPU
    // state it already holds (WOW-FPKEEP), locked operands without the granule test, split ones
    // through the alignment fault (LOCK-FAULTSPLIT); default on, =0 kill switch
    "X86_RING_KEEP",
    "X86_WOW_FPKEEP",
    "X86_LOCK_FAULTSPLIT",
    // default off (=1 turns it on): the unfair translation lock and units that stop at
    // tier-2 heads and call inlining; default
    // on, =0 is the kill switch: SIMD lowering, the executor's
    // per-draw cuts (also `all` or a cut list) and the D3D
    // front cuts
    "X86_UNFAIR",
    "X86_UNIT_T2STOP",
    "X86_CALLINL",
    // OPT-X64 CALLINL_BIG / CALLINL_TAIL: big image leaves with CALLINL (x64 default
    // 136, i386 0) and post-Inl::Ret tail continuation (x64 default on, =0 kill switches)
    "X86_CALLINL_BIG",
    "X86_CALLINL_TAIL",
    "X86_SIMDLOWER",
    // Lite fences and inline LOCK BT*/NEG/NOT with LSE2
    // in-granule operands and plain block-start RDTSC, default on (=0 kill switch); PREFETCH
    // as PRFUM and FEAT_AFP, default off (=1)
    "X86_FENCE_LITE",
    "X86_LOCK_INLINE",
    "X86_PREFETCH",
    "X86_RDTSC_PLAIN",
    "X86_AFP",
    "GPU_DRAWCOST",
    "D3D_HOLDS_LEAN",
    "D3D_LEAN_CALLS",
    "D3D_WOW64_NATIVE",
    // The native provider's one-lock UpdateSubresource; default
    // on, =0 kill switch; an inline constant buffer's update
    // copied once, default on, =0 kill switch
    "D3D_UPD_FAST",
    "D3D_UPD_DIRECT",
    // Short constant buffers grown once in the executor instead
    // of a padded copy per bind; default on, =0 kill switch
    "GPU_CB_GROW",
    // G13: the in-process executor decodes ring records and reads
    // upload-heap payloads in place instead of copying them out; default on, =0 kill switch
    "GPU_TRUST_INPROC",
    // G21: the D3D recorder's ring waits sleep on the read cursor; default on, =0
    // kill switch
    "D3D_WAIT_WORD",
    // An asynchronous kick signals the executor thread only when it
    // is parked; default on, =0 kill switch
    "GPU_KICK_LEAN",
    // immediate-context calls off the game thread; default on, =0
    // kill switch, =2 queue without the worker
    "D3D_OFFTHREAD",
    // Draws reading past a vertex buffer's end read zeros instead of
    // being refused; default on, =0 kill switch
    "ROBUST_VERTEX",
    // Indexed draws reuse per-block and per-range index bounds
    // cached per buffer version instead of scanning every draw; default on, =0 kill switch
    "IB_SUMMARY",
    // Unchanged D3D9 draws reuse the last draw's variants;
    // default on, =0 kill switch
    "D3D9_DRAW_MEMO",
    "D3D9_DRAW_REPLAY",
    // Shader loop budget and globallycoherent; default on, =0 kill
    // switch
    "SHADER_LOOP_BUDGET",
    "SHADER_COHERENT",
    // G24: DXGI's live memory budget and its change events; default on, =0
    "DXGI_BUDGET_LIVE",
    // X87-CTX x64 handler contexts with the x87 environment, default
    // on (=0 is its kill switch); FLUSH_FAST and X87-STATIC,
    // each default off (=1 turns it on)
    "X86_X87_CTX",
    "X86_FLUSH_FAST",
    "X86_X87_STATIC",
    // CACHE-UNITS (=2..6 live code caches) and CACHE-RECLAIM (=1),
    // each default off
    "X86_CACHE_UNITS",
    "X86_CACHE_RECLAIM",
    // PUSHIDX, default off (=1 turns it on)
    "X86_PUSHIDX",
    // XLATE_JCC and XLATE_POOL, default on (=0 kill switch);
    // SHUF1, T2POLL, T2RETFWD, CALLLIT and RINGFAULT,
    // each default off (=1 turns it on)
    "X86_XLATE_JCC",
    "X86_XLATE_POOL",
    "X86_SHUF1",
    "X86_T2POLL",
    "X86_T2RETFWD",
    "X86_CALLLIT",
    "X86_RINGFAULT",
    // FLAGX: default on (=0 kill switch)
    "X86_FLAGX",
    // CALLINL-U and CALLINL-X87: leaf callees inlined in function units,
    // x87 leaves too; default on (=0 kill switches)
    "X86_CALLINL_UNIT",
    "X86_CALLINL_X87",
    // NZCV-CARRIER: the flags in host NZCV at block edges, default
    // on where the host has FEAT_FlagM (=0 kill switch)
    "X86_NZCV_CARRIER",
    // OPT-XLATE-RMW: RMWPEND, NARROW, FLAGSNZCV and SHLDFAST default on (=0 kill
    // switch)
    "X86_RMW_PEND",
    "X86_NARROW",
    "X86_FLAGS_NZCV",
    "X86_SHLD_FAST",
    // I386-FSCOPE: FLAGS2 pending records across inlined CALL/RET and direct CALLs,
    // default on (=0 kill switch; inl or call: one lever)
    "X86_FSCOPE",
    // D9N W3a native Direct3D 9 arena and F8-1 FPU setup, default on (=0 is
    // each kill switch)
    "D3D9_NATIVE",
    "D3D9_FPU_SETUP",
    // OPT-X64 LOOPSTEADY and BLOCKSIMD, OPT-OCTANE-JIT STAGE_JIT, SMC_TRIM,
    // PARK_RANGE and FALLSB_BACK, default on (=0 is each kill switch); FALLSB
    // default off (=1 turns it on; FALLSB_BACK and FALLSB_F2 act only with it)
    "X86_LOOPSTEADY",
    "X86_BLOCKSIMD",
    "X86_STAGE_JIT",
    "X86_PRELOCK",
    "X86_SMC_TRIM",
    "X86_PARK_RANGE",
    "X86_FALLSB",
    "X86_FALLSB_BACK",
    // FALLSB_F2: default on (=0 is its kill switch)
    "X86_FALLSB_F2",
    // FALLSB_CHURN: default on (=0 is its kill switch; acts only with FALLSB)
    "X86_FALLSB_CHURN",
    // OPT-X64 units Slice 1: FLAGS2 in units and x64 unit heat gate
    "X86_UNIT_FLAGS2",
    "X86_UNIT_HEAT",
    // OPT-OCTANE-JIT 2.1 part 2: the shared indirect stub probes the hit index, default on
    // (=0 is its kill switch)
    "X86_IND_PROBE",
    // OPT-OCTANE-FLAGS S-1: JCC_SINK and V8_CODEGEN x64 default on
    // (=0 kill switch), i386 opt-in (=1)
    "X86_JCC_SINK",
    "X86_V8_CODEGEN",
    // OPT-REPSTR REPBULK: page-split bulk REP MOVS/STOS, default on (=0 is its kill switch)
    "X86_REPBULK",
    // OPT-REPSTR SPLIT-ASYM: no DMB on native returns, the stopper's barrier instead; default off (=1 turns it on)
    "X86_SPLIT_ASYM",
    // OPT-NANACC2: deferred NaN runs on two accumulators, default on (=0 is its
    // kill switch)
    "X86_NANACC2",
    // OPT-X64 MMX pool: MMXV, MMXWB, MMXWARM, MMXR and MMXLOOP, default on (=0
    // is the kill switch of each)
    "X86_MMXV",
    "X86_MMXWB",
    "X86_MMXWARM",
    "X86_MMXR",
    "X86_MMXLOOP",
    // OPT-X64 S1 VRA: 14-register vector RA, default off (=1 turns it on)
    "X86_VRA",
    // HOT-TIER stage B: function-seeded tier 2, default on (=0 kill
    // switches), its counter threshold and invocation count
    "X86_T2FUNC",
    "X86_T2FUNC_CALLOUT",
    "X86_T2FUNC_HOT",
    "X86_T2FUNC_ICALL",
    "X86_T2FUNC_K",
    "X86_T2FUNC_RET",
    // PRESENT-ROUTE: event-driven presenter waits default on
    // (=0 is its kill switch), scaled in-process Presents default on (=0 is its kill
    // switch)
    "PRESENT_EVENT_WAIT",
    "PRESENT_INPROC_SCALED",
    // Images past the frame's surface on a clipped hosted layer
    // (default on, =0 is its kill switch)
    "PRESENT_INPROC_CROP",
    // The Rust VM map (=0 off, =verify), its lock-free reads (patch
    // 0275) and combase's registration-event wait (0276), default on with =0 the kill switch;
    // getattrlistbulk directory reads (arm64ec 0070) and small-shader library batching, default
    // off (=1 turns each on); OPT-PLAT-RT J1: virtual_mutex holds defer signals instead of
    // masking them (default on, =0 the kill switch)
    "RUST_VM",
    "RUST_VM_NOLOCK",
    "RUST_VM_SIGDEFER",
    "COM_REGEVENT",
    "DIRBULK",
    "LIB_BATCH",
    // Bases and environments brought to a new engine after an update
    // (default on for the bundled engine, =0 is its kill switch; VMMate baserefresh.rs)
    "BASE_AUTOREFRESH",
    // the snapshot before a start that updates the environment's Windows files (=0: off)
    "AUTO_SNAPSHOT",
    // Code sections from signed carriers (vmmate-ntmem
    // carrier.rs), default on, =0 the kill switch
    "IMG_CARRIER",
    // Dynamic carrier stub and edge mrs/msr trim under
    // NZCV-CARRIER, default on, =0 the kill switches
    "X86_CARRIER_DYN_EXT",
    "X86_CARRIER_EDGE_TRIM",
    // Route every Vulkan launch through vmmate-vkdrv by default with MoltenVK
    // fixes (stencil-only view twinning, subgroup-elected fragment write rewrite), =0 off
    "VK_LAYER",
    "VK_STENCIL_VIEWS",
    "VK_ELECTED_WRITES",
    // End the process on a fatal host signal while holding the translation lock; default on, =0 off
    "X86_LOCK_FATAL",
    // Offline licence keys and 14-day trial (development builds: default off, =1 on; debug-only test public key),
    // so launchers and the controller see the same setting (crates/vmmate-key)
    "LICENCE",
    "LICENCE_TEST_KEY",
];

/// Switches a call carries only as `0`: what they turn off is on where it belongs, and
/// `VMMATE_URL_BROKER=1` would turn web links on where they are off (an agent's environment, one
/// without the internet).
const OFF_SWITCHES: &[&str] = &[
    "VMMATE_URL_BROKER",
    "VMMATE_SETUP_MONO",
    "VMMATE_ICU",
    "VMMATE_PRESENT_PASTE",
    "VMMATE_PRESENT_OPTION_SIGNS",
    "VMMATE_PRESENT_ACCENTS",
    "VMMATE_PRESENT_KEY_LAYOUT",
    "VMMATE_PRESENT_REAL_KEYS",
];

/// The person's variables a controller call carries: who they are, where temporary files go,
/// their language, locale and time zone (the apps show them), and the proxy fetch.rs uses.
const PERSON_VARS: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "LANG",
    "TZ",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
    // wins over the controller's list of .NET programs (runtime.rs dotnet_wx_for)
    "DOTNET_EnableWriteXorExecute",
];

/// The locale categories (`LC_*`) a call carries.
const LC_VARS: &[&str] = &[
    "LC_ALL",
    "LC_COLLATE",
    "LC_CTYPE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
];

/// Whether `k` is one of the variables [`controller_env`] keeps (an explicit allowlist).
pub fn controller_var(k: &str) -> bool {
    PERSON_VARS.contains(&k)
        || LC_VARS.contains(&k)
        || k.strip_prefix("VMMATE_")
            .is_some_and(|rest| VMMATE_SETTINGS.contains(&rest))
}

/// The environment of every controller call, from the menu-bar app and (through the 0600
/// settings file, [`write_launch_env`]) from launchers alike. The resident controller serves a
/// call only when the caller's environment matches its own (crates/vmmate ctl.rs identity), so
/// both use exactly this set: whatever started the menu-bar app (a login item, Finder, a
/// terminal, drive mode), a launcher then reaches the controller that runs the apps the menu
/// shows. An explicit allowlist ([`controller_var`]); PATH is the system's; VMMATE_HOME is the
/// data folder.
pub fn controller_env(
    vars: impl IntoIterator<Item = (String, String)>,
    home: &Path,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vars
        .into_iter()
        .filter(|(k, v)| {
            (controller_var(k) && !v.contains('\0'))
                || (OFF_SWITCHES.contains(&k.as_str()) && v == "0")
        })
        .collect();
    out.push(("PATH".into(), CONTROLLER_PATH.into()));
    out.push(("VMMATE_HOME".into(), home.to_string_lossy().into_owned()));
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

/// The launcher's executable: `vmmate apps open <id>`. No value of the person's environment is
/// in it (the controller reads the settings the menu-bar app saved, [`write_launch_env`]); the
/// data folder is named so a launcher finds that file. A plain alert when it fails.
pub fn launch_script(app: &AppRecord, cli: &Path, home: &Path) -> String {
    let alert = format!(
        "display alert \"{} couldn't open\" message \"Open VMMate from your Applications folder, then open this app from there.\"",
        bundle_name(&app.name).replace(['"', '\\'], "")
    );
    format!(
        "#!/bin/sh\n\
         # Opens a Windows app with VMMate. Made by VMMate; remove it from VMMate's app list.\n\
         {cli} apps open --home {home} {id} </dev/null >/dev/null 2>&1 || /usr/bin/osascript -e {alert} >/dev/null 2>&1\n",
        cli = sh_quote(&cli.to_string_lossy()),
        home = sh_quote(&home.to_string_lossy()),
        id = sh_quote(&app.id),
        alert = sh_quote(&alert),
    )
}

// ---- Icons: only vmmate's own PNGs ----

/// Side of the icons the controller writes (crates/vmmate `apps::icon::OUT`).
pub const ICON_SIDE: u32 = 256;

/// Whether `p` is one of vmmate's own icons: a `.png` directly in `<home>/apps/icons`.
pub fn our_icon(home: &Path, p: &Path) -> bool {
    p.parent() == Some(home.join("apps").join("icons").as_path())
        && p.extension().is_some_and(|e| e == "png")
}

/// The bytes of vmmate's own icon at `p`, checked before anything decodes them: one of ours
/// ([`our_icon`]), a regular file (not a link) of at most 1 MiB, a PNG whose header says
/// [`ICON_SIDE`] x [`ICON_SIDE`]. Anything else (an `.ico` of an older version, a guest's
/// file) is None: the generic icon is shown.
pub fn icon_png(home: &Path, p: &Path) -> Option<Vec<u8>> {
    if !our_icon(home, p) {
        return None;
    }
    let b = read_own(p, 1 << 20).ok()?;
    let ok = b.starts_with(b"\x89PNG\r\n\x1a\n")
        && b.get(12..16) == Some(b"IHDR")
        && b.get(16..20) == Some(&ICON_SIDE.to_be_bytes()[..])
        && b.get(20..24) == Some(&ICON_SIDE.to_be_bytes()[..]);
    ok.then_some(b)
}

/// The controller's launcher icon beside vmmate's PNG `p` (`<env>-<n>.icns`: the Dock icon on
/// Apple's squircle grid, crates/vmmate `apps::write_launcher_icns`), checked, never decoded: one
/// of ours ([`our_icon`] for `p`), a regular file (not a link) of at most 8 MiB whose header says
/// `icns` and its own length, and whose entries are only the PNG sizes the controller writes
/// ([`ICNS_TYPES`]), each a PNG signature and at least a header long, ending exactly at the end.
/// None: the launcher wraps the PNG ([`icns_from_png256`]).
pub fn icon_icns(home: &Path, p: &Path) -> Option<Vec<u8>> {
    if !our_icon(home, p) {
        return None;
    }
    let b = read_own(&p.with_extension("icns"), 8 << 20).ok()?;
    let be32 = |at: usize| -> Option<usize> {
        Some(u32::from_be_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?) as usize)
    };
    if !b.starts_with(b"icns") || be32(4)? != b.len() || b.len() == 8 {
        return None;
    }
    let mut at = 8usize;
    while at < b.len() {
        let kind = b.get(at..at + 4)?;
        let len = be32(at + 4)?;
        let end = at.checked_add(len)?;
        if !ICNS_TYPES.iter().any(|t| &t[..] == kind)
            || len < 8 + PNG_SIG.len()
            || end > b.len()
            || !b[at + 8..].starts_with(PNG_SIG)
        {
            return None;
        }
        at = end;
    }
    Some(b)
}

/// The entry types of the controller's `.icns` (crates/vmmate-dockicon `ICNS_SIZES`).
const ICNS_TYPES: [&[u8; 4]; 10] = [
    b"icp4", b"ic11", b"icp5", b"ic12", b"ic07", b"ic13", b"ic08", b"ic14", b"ic09", b"ic10",
];
const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// An `.icns` holding one 256x256 PNG (`ic08`).
pub fn icns_from_png256(png: &[u8]) -> Vec<u8> {
    let total = 8 + 8 + png.len();
    let mut v = Vec::with_capacity(total);
    v.extend_from_slice(b"icns");
    v.extend_from_slice(&(total as u32).to_be_bytes());
    v.extend_from_slice(b"ic08");
    v.extend_from_slice(&((8 + png.len()) as u32).to_be_bytes());
    v.extend_from_slice(png);
    v
}

/// Move `from` to `to` only when nothing is at `to` (`renamex_np` RENAME_EXCL): Ok(false) when
/// something is.
fn rename_excl(from: &Path, to: &Path) -> std::io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let a = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let b = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both NUL-terminated paths.
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EEXIST) {
        Ok(false)
    } else {
        Err(e)
    }
}

/// Swap two existing entries atomically (`renamex_np` RENAME_SWAP).
fn rename_swap(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let x = std::ffi::CString::new(a.as_os_str().as_bytes())?;
    let y = std::ffi::CString::new(b.as_os_str().as_bytes())?;
    // SAFETY: both NUL-terminated paths.
    if unsafe { libc::renamex_np(x.as_ptr(), y.as_ptr(), libc::RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Make the app's launcher: `~/Applications/vmmate/<name>.app` (an existing one of the same
/// app is replaced; another app's of the same name gets a number; a name that reads as a Mac
/// app gets " (Windows)"). Built next to its place, signed ad hoc, then moved in without a
/// check-then-act gap: an exclusive rename, or an atomic swap with our own older one. The
/// icon is vmmate's own PNG (no image decoding here).
pub fn make_launcher(
    app: &AppRecord,
    cli: &Path,
    home: &Path,
    user_home: &Path,
) -> Result<PathBuf, String> {
    let dir = launcher_dir(user_home);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let base = launcher_name(&app.name, &mac_app_names());
    let tmp = dir.join(format!(
        ".{}-{}.app",
        bundle_name(&app.id).replace(' ', "-"),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let built = (|| -> Result<(), String> {
        let contents = tmp.join("Contents");
        let macos = contents.join("MacOS");
        let res = contents.join("Resources");
        for d in [&macos, &res] {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        let icon = app
            .icon
            .as_deref()
            .and_then(|i| {
                let png = icon_png(home, i)?;
                Some(icon_icns(home, i).unwrap_or_else(|| icns_from_png256(&png)))
            })
            .is_some_and(|icns| std::fs::write(res.join("icon.icns"), icns).is_ok());
        std::fs::write(
            contents.join("Info.plist"),
            info_plist(&base, &app.id, icon),
        )
        .map_err(|e| e.to_string())?;
        let exe = macos.join("launch");
        std::fs::write(&exe, launch_script(app, cli, home)).map_err(|e| e.to_string())?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        let out = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&tmp)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("codesign: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "codesign: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(())
    })();
    let r = built.and_then(|()| {
        for n in 1..100 {
            let dst = if n == 1 {
                dir.join(format!("{base}.app"))
            } else {
                dir.join(format!("{base} {n}.app"))
            };
            if rename_excl(&tmp, &dst).map_err(|e| format!("{}: {e}", dst.display()))? {
                return Ok(dst);
            }
            if launcher_app_id(&dst).as_deref() == Some(app.id.as_str()) {
                // Our own older launcher of this app: swapped in one step, the old one removed.
                rename_swap(&tmp, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
                let _ = std::fs::remove_dir_all(&tmp);
                return Ok(dst);
            }
        }
        Err("too many launchers of that name".to_string())
    });
    if r.is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    r
}

/// A store game's app record (block LS2): its icon vmmate's own PNG of the game's program (the
/// controller wrote it), its client the program its launcher opens it with.
pub fn store_record(g: &vmmate_macsteam::store::Game) -> AppRecord {
    AppRecord {
        id: g.id(),
        name: plain_name(&g.name, g.exe.as_deref().unwrap_or(&g.client)),
        env: g.env.clone(),
        exe: g.exe.clone().unwrap_or_else(|| g.client.clone()),
        icon: g.icon.clone(),
        launcher: None,
        anticheat: g.anticheat.clone(),
        supported: g.anticheat.is_none(),
        store: Some(crate::backend::StoreRef {
            client: g.client.clone(),
            appid: g.appid,
        }),
    }
}

/// Remove a store game's launcher and vmmate's icons of it (its PNG and `.icns`, only in
/// `<home>/apps/icons`): the client uninstalled it.
pub fn forget_store_app(app: &AppRecord, home: &Path, user_home: Option<&Path>) {
    if let (Some(l), Some(h)) = (&app.launcher, user_home) {
        remove_launcher(l, h, Some(&app.id));
    }
    if let Some(i) = &app.icon
        && our_icon(home, i)
    {
        let _ = std::fs::remove_file(i);
        let _ = std::fs::remove_file(i.with_extension("icns"));
    }
}

/// The app id a launcher was made for (its Info.plist's `VmmateApp`), if it is one of ours.
pub fn launcher_app_id(bundle: &Path) -> Option<String> {
    let t =
        String::from_utf8(read_own(&bundle.join("Contents/Info.plist"), 64 << 10).ok()?).ok()?;
    let after = t.split("<key>VmmateApp</key><string>").nth(1)?;
    Some(
        after
            .split("</string>")
            .next()?
            .replace("&quot;", "\"")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

/// Remove a launcher vmmate made: only inside ~/Applications/vmmate (or VMMate), only a real folder this
/// user owns that carries vmmate's marker (`VmmateApp`), and with `app` only the launcher of that
/// app (another app may have taken the name since).
pub fn remove_launcher(bundle: &Path, user_home: &Path, app: Option<&str>) {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if bundle
        .parent()
        .is_some_and(|p| vmmate_brand::same_launchers_dir(p, &launcher_dir(user_home)))
        && std::fs::symlink_metadata(bundle).is_ok_and(|m| m.is_dir() && m.uid() == uid)
        && launcher_app_id(bundle).is_some_and(|id| app.is_none_or(|a| a == id))
    {
        let _ = std::fs::remove_dir_all(bundle);
    }
}

/// Remove every launcher vmmate made ("Remove vmmate data…"), and the folder when empty.
pub fn remove_all_launchers(user_home: &Path) {
    let dir = launcher_dir(user_home);
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            remove_launcher(&e.path(), user_home, None);
        }
    }
    let _ = std::fs::remove_dir(&dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(name: &str) -> AppRecord {
        AppRecord {
            id: "e1-0".into(),
            name: name.into(),
            env: "e1".into(),
            exe: "C:\\Program Files\\7-Zip\\7zFM.exe".into(),
            icon: None,
            launcher: None,
            anticheat: None,
            supported: true,
            store: None,
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "vmm-sb-apps-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// VMMate builds this switch's name with format!, so the literal scan of shared
    /// crates cannot see it; pinned here.
    #[test]
    fn the_vcrt_repair_switch_reaches_the_controller() {
        assert!(controller_var("VMMATE_VCRT_REPAIR"));
    }

    #[test]
    fn the_list_round_trips_and_tolerates_junk() {
        let d = tmp("list");
        assert!(load(&d).is_empty());
        let mut a = rec("7-Zip");
        a.icon = Some(PathBuf::from("/h/apps/icons/e1-0.ico"));
        let mut b = rec("PuTTY");
        b.id = "e2-0".into();
        save(&d, &[a.clone(), b]).unwrap();
        let back = load(&d);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0], a);
        assert!(parse_list("not json").is_empty());
        assert_eq!(
            parse_list(r#"{"apps":[{"id":"x","name":"n","env":"e","exe":"C:\\a.exe"}]}"#)[0].icon,
            None
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_damaged_list_keeps_its_good_records_and_is_kept_aside() {
        let d = tmp("damaged");
        std::fs::create_dir_all(d.join("apps")).unwrap();
        let text = r#"{"apps":[{"id":"e1-0","name":"A","env":"e1","exe":"C:\\a.exe"},
            {"id":"e2-0","name":7,"env":"e2"},{"id":"e3-0","name":"C","env":"e3","exe":"C:\\c.exe"}]}"#;
        assert_eq!(parse_list_lenient(text).1, 1);
        std::fs::write(list_path(&d), text).unwrap();
        let apps = load(&d);
        assert_eq!(
            apps.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["e1-0", "e3-0"]
        );
        let aside: Vec<_> = std::fs::read_dir(d.join("apps"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("apps.json.corrupt-"))
            .collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(
            std::fs::read_to_string(d.join("apps").join(&aside[0])).unwrap(),
            text
        );
        // the good ones were written back
        assert_eq!(load(&d).len(), 2);
        // a file that isn't JSON at all: aside too, nothing overwritten
        let _ = std::fs::remove_file(d.join("apps").join(&aside[0]));
        std::fs::write(list_path(&d), "{trunc").unwrap();
        assert!(load(&d).is_empty());
        assert!(
            std::fs::read_dir(d.join("apps"))
                .unwrap()
                .flatten()
                .any(|e| e
                    .file_name()
                    .to_string_lossy()
                    .starts_with("apps.json.corrupt-"))
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn lost_apps_come_back_from_install_records() {
        let d = tmp("rebuild");
        std::fs::create_dir_all(d.join("apps/records")).unwrap();
        std::fs::create_dir_all(d.join("envs")).unwrap();
        std::fs::write(d.join("envs/e5.json"), "{}").unwrap();
        let icon = d.join("apps/icons/e5-0.png");
        std::fs::write(
            record_path(&d, "e5"),
            serde_json::json!({"env": "e5", "apps": [{"name": "PuTTY", "exe": "C:\\p.exe", "icon": icon}]})
                .to_string(),
        )
        .unwrap();
        // a record without its environment, and one naming another environment: ignored
        std::fs::write(
            record_path(&d, "e6"),
            r#"{"env":"e6","apps":[{"name":"X","exe":"C:\\x.exe"}]}"#,
        )
        .unwrap();
        std::fs::write(d.join("envs/e7.json"), "{}").unwrap();
        std::fs::write(
            record_path(&d, "e7"),
            r#"{"env":"e1","apps":[{"name":"Y","exe":"C:\\y.exe"}]}"#,
        )
        .unwrap();
        let apps = load(&d);
        assert_eq!(apps.len(), 1, "{apps:?}");
        assert_eq!(
            (apps[0].id.as_str(), apps[0].name.as_str()),
            ("e5-0", "PuTTY")
        );
        assert_eq!(apps[0].icon.as_deref(), Some(icon.as_path()));
        // saved: the list has it from now on
        assert_eq!(
            parse_list(&std::fs::read_to_string(list_path(&d)).unwrap()).len(),
            1
        );
        forget_record(&d, "e5");
        assert!(!record_path(&d, "e5").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// What the controller leaves after an install: the environment and its record.
    fn installed(d: &Path, env: &str, names: &[&str]) {
        for p in ["envs", "apps/records"] {
            std::fs::create_dir_all(d.join(p)).unwrap();
        }
        std::fs::write(d.join("envs").join(format!("{env}.json")), "{}").unwrap();
        let apps: Vec<serde_json::Value> = names
            .iter()
            .map(|n| serde_json::json!({"name": n, "exe": format!("C:\\{n}.exe"), "icon": null}))
            .collect();
        std::fs::write(
            record_path(d, env),
            serde_json::json!({"env": env, "apps": apps}).to_string(),
        )
        .unwrap();
    }

    fn listed(d: &Path) -> Vec<String> {
        let mut ids: Vec<String> = load(d).into_iter().map(|a| a.id).collect();
        ids.sort();
        ids
    }

    #[test]
    fn apps_missing_from_a_good_list_come_back_once() {
        let d = tmp("missing");
        installed(&d, "e1", &["PuTTY"]);
        assert_eq!(listed(&d), ["e1-0"]);
        // a quit before the list was written: only its temporary file is there
        installed(&d, "e2", &["Firefox", "Firefox Private Browsing"]);
        installed(&d, "e3", &["7-Zip"]);
        std::fs::write(d.join("apps/.apps.json-1-1"), "[]").unwrap();
        for _ in 0..2 {
            assert_eq!(listed(&d), ["e1-0", "e2-0", "e2-1", "e3-0"]);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_half_written_list_is_rebuilt() {
        let d = tmp("half");
        installed(&d, "e1", &["PuTTY"]);
        installed(&d, "e2", &["Firefox"]);
        assert_eq!(listed(&d), ["e1-0", "e2-0"]);
        let text = std::fs::read(list_path(&d)).unwrap();
        std::fs::write(list_path(&d), &text[..text.len() / 2]).unwrap();
        assert_eq!(listed(&d), ["e1-0", "e2-0"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_removed_app_does_not_come_back() {
        let d = tmp("removed");
        installed(&d, "e1", &["PuTTY"]);
        installed(&d, "e2", &["Firefox"]);
        assert_eq!(listed(&d), ["e1-0", "e2-0"]);
        let rest: Vec<AppRecord> = load(&d).into_iter().filter(|a| a.env != "e2").collect();
        // the environment is gone, but not yet its record
        std::fs::remove_file(d.join("envs/e2.json")).unwrap();
        save(&d, &rest).unwrap();
        assert_eq!(listed(&d), ["e1-0"]);
        // the record is gone, but not yet the environment
        std::fs::write(d.join("envs/e2.json"), "{}").unwrap();
        forget_record(&d, "e2");
        assert_eq!(listed(&d), ["e1-0"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn steam_child_d3d_reaches_the_controller() {
        // SR-RT: the controller reads it at a launcher's launch (profile::launcher_children)
        assert!(controller_var("VMMATE_STEAM_CHILD_D3D"));
        assert!(!controller_var("VMMATE_STEAM_CHILD_D3D9"));
        let env = controller_env(
            [("VMMATE_STEAM_CHILD_D3D".to_string(), "1".to_string())],
            Path::new("/Users/o/.vmmate"),
        );
        assert!(env.contains(&("VMMATE_STEAM_CHILD_D3D".to_string(), "1".to_string())));
    }

    #[test]
    fn steam_child_d3d12_reaches_the_controller() {
        // SR-RT2: read at a launcher's launch (profile::steam_child_d3d12_enabled)
        assert!(controller_var("VMMATE_STEAM_CHILD_D3D12"));
        let env = controller_env(
            [("VMMATE_STEAM_CHILD_D3D12".to_string(), "1".to_string())],
            Path::new("/Users/o/.vmmate"),
        );
        assert!(env.contains(&("VMMATE_STEAM_CHILD_D3D12".to_string(), "1".to_string())));
    }

    #[test]
    fn saves_run_in_order_and_the_settings_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("order");
        let (n1, n2) = (next_save(), next_save());
        save_in_order(&d, &[rec("new")], n2).unwrap();
        // the older save, late: skipped
        save_in_order(&d, &[rec("old")], n1).unwrap();
        assert_eq!(load(&d)[0].name, "new");
        let mode = std::fs::metadata(list_path(&d))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        write_launch_env(
            &d,
            &[("HTTPS_PROXY".into(), "http://u:p@proxy:8080".into())],
        )
        .unwrap();
        let mode = std::fs::metadata(launch_env_path(&d))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(launch_env_path(&d)).unwrap()).unwrap();
        assert_eq!(v["vars"]["HTTPS_PROXY"], "http://u:p@proxy:8080");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn zprofile_line_is_added_once_and_removed() {
        assert_eq!(
            zprofile_with_line("").as_deref(),
            Some("export PATH=\"$HOME/.local/bin:$PATH\" # added by vmmate\n")
        );
        let t = "eval \"$(/opt/homebrew/bin/brew shellenv)\"";
        let added = zprofile_with_line(t).unwrap();
        assert!(added.starts_with(t) && added.ends_with(&format!("{PATH_LINE}\n")));
        assert_eq!(zprofile_with_line(&added), None);
        // already there by the person's own line: nothing added
        assert_eq!(zprofile_with_line("export PATH=~/.local/bin:$PATH\n"), None);
        // a commented line doesn't count
        assert!(zprofile_with_line("# export PATH=$HOME/.local/bin:$PATH\n").is_some());
        assert_eq!(
            zprofile_without_line(&added).as_deref(),
            Some(format!("{t}\n").as_str())
        );
        assert_eq!(zprofile_without_line(t), None);
        // the person's lines stay
        let mixed = format!("a\n{PATH_LINE}\nb\n");
        assert_eq!(zprofile_without_line(&mixed).as_deref(), Some("a\nb\n"));
        // CRLF files keep their line endings both ways
        let crlf = "a\r\nb\r\n";
        let added = zprofile_with_line(crlf).unwrap();
        assert_eq!(added, format!("a\r\nb\r\n{PATH_LINE}\r\n"));
        assert_eq!(zprofile_without_line(&added).as_deref(), Some(crlf));
        let mixed = format!("a\r\n{PATH_LINE}\r\nb");
        assert_eq!(zprofile_without_line(&mixed).as_deref(), Some("a\r\nb"));
    }

    #[test]
    fn zprofile_files() {
        let h = tmp("zp");
        assert!(add_path_line(&h).unwrap());
        assert!(!add_path_line(&h).unwrap());
        remove_path_line(&h).unwrap();
        assert_eq!(std::fs::read_to_string(h.join(".zprofile")).unwrap(), "");
        // a ~/.zprofile that is a link (a dotfiles folder): the target is replaced, the link
        // stays, the mode is kept
        use std::os::unix::fs::PermissionsExt;
        let dot = h.join("dotfiles");
        std::fs::create_dir_all(&dot).unwrap();
        std::fs::write(dot.join("zprofile"), "x=1\n").unwrap();
        std::fs::set_permissions(dot.join("zprofile"), std::fs::Permissions::from_mode(0o640))
            .unwrap();
        std::fs::remove_file(h.join(".zprofile")).unwrap();
        std::os::unix::fs::symlink(dot.join("zprofile"), h.join(".zprofile")).unwrap();
        assert!(add_path_line(&h).unwrap());
        assert!(
            std::fs::symlink_metadata(h.join(".zprofile"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let t = std::fs::read_to_string(dot.join("zprofile")).unwrap();
        assert_eq!(t, format!("x=1\n{PATH_LINE}\n"));
        let mode = std::fs::metadata(dot.join("zprofile"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o640);
        remove_path_line(&h).unwrap();
        assert_eq!(
            std::fs::read_to_string(dot.join("zprofile")).unwrap(),
            "x=1\n"
        );
        let _ = std::fs::remove_dir_all(&h);
    }

    /// Switches the host crates the menu-bar app shares with the controller read, which a
    /// controller call deliberately does not carry (by suffix), each with why.
    const NOT_CARRIED: &[(&str, &str)] = &[
        (
            "LICENCE_TEST_BUILD_KEY",
            "compile time (vmmate-key option_env!, test copies only), never read at run time",
        ),
        (
            "LICENSED_BUILD",
            "compile time (vmmate-brand option_env!, exported by scripts/package.sh), never read at run time",
        ),
        (
            "RELEASE_BUILD",
            "compile time (vmmate-brand option_env!, exported by scripts/package.sh), never read at run time",
        ),
        (
            "HOME",
            "the data folder: controller_env sets VMMATE_HOME from the menu-bar app's own",
        ),
        (
            "UPDATE_FEED",
            "the updater (vmmate-update) runs in the menu-bar app, never in the controller",
        ),
        ("UPDATE_FEED_URL", "the updater's, as UPDATE_FEED"),
        (
            "UPDATE_TEST_BUILD_KEY",
            "compile time (vmmate-update option_env!, test copies only), never read at run time",
        ),
        ("UPDATE_SEQUENCE_FLOOR", "the updater's, as UPDATE_FEED"),
        (
            "UPDATE_JOURNAL",
            "set by the updater for the relaunched menu-bar app only",
        ),
        (
            "UPDATE_TXN",
            "app-only update launch transaction identity, never forwarded to the controller",
        ),
        (
            "TEST_SPOOFED_HELPER",
            "a test hook of vmmate-update's code-signing check (cfg(test))",
        ),
        (
            "INSTALLER_INTEL",
            "a developer and A/B switch only the controller reads (vmmate-compatdb intel::enabled); the \
             menu-bar app shows nothing by it, and it is default off",
        ),
        (
            "STORE_STEAM_CEF",
            "the Add Steam CEF A/B knob (=gpu): a queue line sets it for a terminal `vmmate store add`; \
             a menu-bar add always gets the measured default",
        ),
    ];

    /// Each off switch reaches the controller as `0` and never as anything else, and is read
    /// under that name.
    #[test]
    fn off_switches_reach_the_controller_only_as_off() {
        let read = [
            include_str!("../../vmmate/src/urlbroker.rs"),
            include_str!("../../vmmate/src/monort.rs"),
            include_str!("../../vmmate/src/icu.rs"),
            include_str!("../../vmmate-present/src/app.rs"),
        ];
        for k in OFF_SWITCHES {
            assert!(
                read.iter().any(|s| s.contains(&format!("\"{k}\""))),
                "{k}: read nowhere"
            );
            let env = |v: &str| controller_env([(k.to_string(), v.to_string())], Path::new("/h"));
            assert!(env("0").contains(&(k.to_string(), "0".to_string())), "{k}");
            for v in ["1", "", "on", "00"] {
                assert!(!env(v).iter().any(|(n, _)| n == k), "{k}={v}");
            }
        }
    }

    /// The `"VMMATE_X"` literals of a source file (comments skipped).
    fn switch_literals(src: &str) -> Vec<(usize, String)> {
        let mut out = vec![];
        for (n, line) in src.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            for (i, _) in line.match_indices("\"VMMATE_") {
                let rest = &line[i + 1..];
                let end = rest
                    .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                    .unwrap_or(rest.len());
                if rest[end..].starts_with('"') && !rest[..end].ends_with('_') {
                    out.push((n + 1, rest[..end].to_string()));
                }
            }
        }
        out
    }

    fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                if name != "tests" {
                    rust_sources(&p, out);
                }
            } else if name.ends_with(".rs")
                && !name.starts_with("test")
                && !name.ends_with("_tests.rs")
            {
                out.push(p);
            }
        }
    }

    /// A switch read by a crate both the menu-bar app and the controller link
    /// (vmmate-store's VMMATE_STORE_STEAM1, which shows "Add Steam…" here and lets
    /// `vmmate store add` and the Steam pin work there) must reach the CLI and the resident
    /// controller through [`controller_env`], or be listed in NOT_CARRIED with its reason. The
    /// crates are this crate's own [dependencies] (any target), so a new shared crate is covered.
    #[test]
    fn every_switch_a_shared_crate_reads_reaches_the_controller() {
        let me = Path::new(env!("CARGO_MANIFEST_DIR"));
        let toml = std::fs::read_to_string(me.join("Cargo.toml")).unwrap();
        let mut crates = vec![];
        let mut deps = false;
        for l in toml.lines().map(str::trim) {
            if l.starts_with('[') {
                deps = l.ends_with("dependencies]") && !l.contains("dev-dependencies");
            } else if deps && let Some(i) = l.find("path = \"../") {
                crates.push(l[i + 11..].split('"').next().unwrap().to_string());
            }
        }
        assert!(crates.iter().any(|c| c == "vmmate-store"), "{crates:?}");
        let mut missing = vec![];
        let mut seen = std::collections::BTreeSet::new();
        for c in &crates {
            let mut files = vec![];
            rust_sources(&me.join("..").join(c).join("src"), &mut files);
            for f in files {
                let src = std::fs::read_to_string(&f).unwrap();
                for (line, name) in switch_literals(&src) {
                    let suffix = name.strip_prefix("VMMATE_").unwrap();
                    seen.insert(suffix.to_string());
                    if !controller_var(&format!("VMMATE_{suffix}"))
                        && !NOT_CARRIED.iter().any(|(n, _)| *n == suffix)
                    {
                        missing.push(format!("{}:{line}: {name}", f.display()));
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "switches a shared crate reads that never reach the controller (add them to \
             VMMATE_SETTINGS, or to NOT_CARRIED with the reason): {missing:#?}"
        );
        assert!(seen.contains("STORE_STEAM1") && seen.contains("STORE_STEAM_CEF"));
        // through the real filter; the A/B knob stays out
        let k = vmmate_store::SWITCH.to_string();
        let env = controller_env([(k.clone(), "1".to_string())], Path::new("/h"));
        assert!(env.contains(&(k.clone(), "1".to_string())), "{k}: {env:?}");
        let env = controller_env(
            [(vmmate_store::CEF_KNOB.to_string(), "gpu".to_string())],
            Path::new("/h"),
        );
        assert!(
            !env.iter().any(|(k, _)| k == vmmate_store::CEF_KNOB),
            "{env:?}"
        );
    }

    /// Every `VMMATE_*` variable documented in `engine/user-copy/README.txt` for
    /// user-replaced components must reach the controller through [`controller_env`].
    #[test]
    fn every_user_copy_readme_switch_reaches_the_controller() {
        let readme =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../engine/user-copy/README.txt");
        let text = std::fs::read_to_string(&readme)
            .unwrap_or_else(|e| panic!("read {}: {e}", readme.display()));
        let bytes = text.as_bytes();
        let mut names = std::collections::BTreeSet::new();
        let p = "VMMATE_";
        for (i, _) in text.match_indices(p) {
            if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
                continue;
            }
            let rest = &text[i..];
            let end = rest
                .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                .unwrap_or(rest.len());
            let name = &rest[..end];
            if name.len() > p.len() && !name.ends_with('_') {
                names.insert(name.to_string());
            }
        }
        let suffixes: std::collections::BTreeSet<&str> = names
            .iter()
            .filter_map(|n| n.strip_prefix("VMMATE_"))
            .collect();
        assert!(
            suffixes.contains("WINE_APP") && suffixes.contains("FONT_METRICS_HELPER"),
            "expected WINE_APP and FONT_METRICS_HELPER in {}: {names:?}",
            readme.display()
        );
        let mut missing = vec![];
        for name in &names {
            let val = format!("/tmp/user-copy/{name}");
            let env = controller_env([(name.clone(), val.clone())], Path::new("/h"));
            if !env.contains(&(name.clone(), val)) {
                missing.push(name.clone());
            }
        }
        assert!(
            missing.is_empty(),
            "switches in {} that controller_env does not carry: {missing:#?}",
            readme.display()
        );
    }

    #[test]
    fn update_txn_is_never_forwarded_to_controller() {
        assert!(NOT_CARRIED.iter().any(|(n, _)| *n == "UPDATE_TXN"));
        let k = "VMMATE_UPDATE_TXN";
        assert!(!controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "txn-123".to_string())], Path::new("/h"));
        assert!(!env.iter().any(|(ek, _)| ek == k), "{k}: {env:?}");
    }

    #[test]
    fn switch_literals_are_exact_names_outside_comments() {
        let src = "let a = \"VMMATE_STORE_STEAM1\";\n// \"VMMATE_IN_COMMENT\"\nx(\"VMMATE_A1\", \"VMMATE_\", \"VMMATE_X_\", \"VMMATE_lower\");\n";
        assert_eq!(
            switch_literals(src),
            vec![(1, "VMMATE_STORE_STEAM1".into()), (3, "VMMATE_A1".into())]
        );
    }

    /// Every switch of the all-on build's READY and NOT READY tables
    /// (docs/release/all-on-switches.md), and the other default flips, reach the controller:
    /// a READY switch's kill switch and a NOT READY switch's =1 work from the menu and the
    /// launchers (the bisect map).
    #[test]
    fn all_on_kill_switches_pass_the_allowlist() {
        let doc = include_str!("../../../docs/release/all-on-switches.md");
        let rows = &doc[doc.find("## READY").unwrap()..doc.find("## KNOWN-BAD").unwrap()];
        let names: Vec<&str> = rows
            .lines()
            .filter_map(|l| l.strip_prefix("| "))
            .filter_map(|l| l.split(' ').next())
            .filter(|n| n.starts_with("VMMATE_"))
            .collect();
        assert!(
            names.len() >= 80,
            "{} READY and NOT READY rows",
            names.len()
        );
        // and the other default flips
        for n in names
            .into_iter()
            .chain(["VMMATE_LOW_IMAGE_AUTO", "VMMATE_DCOMP", "VMMATE_FLIPS"])
            // the WIC row's narrower kill switches
            .chain(["VMMATE_WIC_GUARD", "VMMATE_WIC_IMAGEIO", "VMMATE_WIC_HEIF"])
        {
            assert!(controller_var(n), "{n}");
        }
    }

    /// The base refresh's kill switch reaches the controller.
    #[test]
    fn base_autorefresh_switch_passes_the_allowlist() {
        let k = "VMMATE_BASE_AUTOREFRESH";
        let env = controller_env([(k.to_string(), "0".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "0".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("VMMATE_BASE_AUTO"));
    }

    /// The stall lane's switches (F6 `VMMATE_PLACE_CACHE`, place-cache.md; F7
    /// `VMMATE_D3D9_LOCK_NOWAIT`, d3d9-lock-nowait.md) reach the controller
    /// from the menu-bar app; a near miss stays out.
    #[test]
    fn stall_lane_switches_pass_the_allowlist() {
        const NAMES: &[&str] = &["PLACE_CACHE", "D3D9_LOCK_NOWAIT"];
        for &name in NAMES {
            let k = format!("VMMATE_{name}");
            assert!(controller_var(&k), "{k}");
            let env = controller_env([(k.clone(), "1".to_string())], Path::new("/h"));
            assert!(env.contains(&(k.clone(), "1".to_string())), "{k}: {env:?}");
            assert!(!controller_var(name));
        }
        assert!(!controller_var("VMMATE_PLACE"));
        assert!(!controller_var("VMMATE_D3D9_LOCK"));
    }

    /// Every controller switch a person sets for the menu-bar app reaches the controller: the
    /// app clears the environment of each call (cli.rs) and keeps only this allowlist.
    #[test]
    fn controller_switches_pass_the_allowlist() {
        let k = vmmate_storeguard::SWITCH;
        assert!(controller_var(k), "{k}");
        // CN1: the crash notice's switch (crates/vmmate crashnotice.rs SWITCH)
        assert!(controller_var("VMMATE_CRASH_NOTICE"));
        let env = controller_env([(k.to_string(), "ask".to_string())], Path::new("/h"));
        assert!(env.contains(&(k.to_string(), "ask".to_string())), "{env:?}");
        // XV1 and DR1 never reach the resident controller (it
        // would be a second TCC subject on the external volume), nor the helper override
        for k in [
            "VMMATE_XVOL",
            "VMMATE_DATA_ROOTS",
            "VMMATE_XVOL_HELPER",
            "VMMATE_XVOLX",
            "VMMATE_DATA_ROOTS_FILE",
        ] {
            assert!(!controller_var(k), "{k}");
        }
        let env = controller_env(
            [
                ("VMMATE_XVOL".to_string(), "1".to_string()),
                (
                    "VMMATE_DATA_ROOTS".to_string(),
                    "/h/data-roots.json".to_string(),
                ),
                ("VMMATE_XVOL_HELPER".to_string(), "/tmp/x".to_string()),
            ],
            Path::new("/h"),
        );
        assert!(
            !env.iter()
                .any(|(k, _)| k.contains("XVOL") || k.contains("DATA_ROOTS")),
            "{env:?}"
        );
    }

    /// CF1R's install switches (FrameworkInputPane, default on; the SpeechSynthesizer class, default off) reach the
    /// controller from the menu-bar app, which reads them when it makes an environment.
    #[test]
    fn winclasses_switches_pass_the_allowlist() {
        for k in ["VMMATE_INPUTPANE", "VMMATE_SPEECH", "VMMATE_KBDLAYOUT"] {
            assert!(controller_var(k), "{k}");
            let env = controller_env([(k.to_string(), "1".to_string())], Path::new("/h"));
            assert!(env.contains(&(k.to_string(), "1".to_string())), "{env:?}");
        }
        assert!(!controller_var("VMMATE_SPEECH_X"));
        assert!(!controller_var("INPUTPANE"));
    }

    /// `VMMATE_SYSMAX=0` (engine patch 0290) reaches the controller from the menu-bar app; a near
    /// miss stays out.
    #[test]
    fn sysmax_switch_passes_the_allowlist() {
        let k = "VMMATE_SYSMAX";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "0".to_string())], Path::new("/h"));
        assert!(env.contains(&(k.to_string(), "0".to_string())), "{env:?}");
        assert!(!controller_var("SYSMAX"));
        assert!(!controller_var("VMMATE_SYSMAX_X"));
    }

    /// The picture switches (`VMMATE_PRESENT_REPEAT` and `VMMATE_COMP_AREA`, default on) reach the
    /// controller from the menu-bar app so their `=0` kill switches work; near misses stay out.
    #[test]
    fn picture_switches_pass_the_allowlist() {
        for k in ["VMMATE_PRESENT_REPEAT", "VMMATE_COMP_AREA"] {
            assert!(controller_var(k), "{k}");
            let env = controller_env([(k.to_string(), "0".to_string())], Path::new("/h"));
            assert!(env.contains(&(k.to_string(), "0".to_string())), "{env:?}");
        }
        assert!(!controller_var("VMMATE_PRESENT_REPEAT_X"));
        assert!(!controller_var("COMP_AREA"));
    }

    /// BC2's bcrypt switch (default on for AES and hashes) reaches the controller, so its
    /// =0 kill switch works from the menu-bar app; a near miss stays out.
    #[test]
    fn crypto_switch_passes_the_allowlist() {
        let k = "VMMATE_CRYPTO";
        for v in ["0", "1"] {
            assert!(controller_var(k), "{k}");
            let env = controller_env([(k.to_string(), v.to_string())], Path::new("/h"));
            assert!(
                env.contains(&(k.to_string(), v.to_string())),
                "{k}={v}: {env:?}"
            );
        }
        assert!(!controller_var("VMMATE_CRYPT"));
        assert!(!controller_var("CRYPTO"));
    }

    /// TOK1's switch (`VMMATE_TOKEN_FAST`, the kept process-token opens, default off) reaches the
    /// controller; near misses stay out.
    #[test]
    fn token_fast_switch_passes_the_allowlist() {
        let k = "VMMATE_TOKEN_FAST";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "1".to_string())], Path::new("/h"));
        assert!(env.contains(&(k.to_string(), "1".to_string())), "{env:?}");
        assert!(!controller_var("VMMATE_TOKEN_FAST_X"));
        assert!(!controller_var("TOKEN_FAST"));
    }

    /// INST1's switch (`VMMATE_INSTALL_FAST`, the per-file install path, default off) reaches the
    /// controller with a list of pieces as its value; near misses stay out.
    #[test]
    fn install_fast_switch_passes_the_allowlist() {
        let k = "VMMATE_INSTALL_FAST";
        assert!(controller_var(k), "{k}");
        for v in ["1", "0", "basic,chmod"] {
            let env = controller_env([(k.to_string(), v.to_string())], Path::new("/h"));
            assert!(env.contains(&(k.to_string(), v.to_string())), "{env:?}");
        }
        assert!(!controller_var("VMMATE_INSTALL_FAST_X"));
        assert!(!controller_var("VMMATE_INSTALL_FASTX"));
        assert!(!controller_var("INSTALL_FAST"));
    }

    /// CON1's switch (`VMMATE_CON_RING`, docs/designs/con1-console-ring.md) reaches the controller
    /// from the menu-bar app; a near miss stays out.
    #[test]
    fn con_ring_switch_passes_the_allowlist() {
        let k = "VMMATE_CON_RING";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "1".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "1".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("VMMATE_CON_RINGS"));
        assert!(!controller_var("CON_RING"));
    }

    /// The dnsapi kill switch (VMMATE_DNSAPI=0, crates/vmmate-dnsapi default on) reaches the
    /// controller from the menu-bar app; near misses stay out.
    #[test]
    fn dnsapi_kill_switch_passes_the_allowlist() {
        let k = "VMMATE_DNSAPI";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "0".to_string())], Path::new("/h"));
        assert!(env.contains(&(k.to_string(), "0".to_string())), "{env:?}");
        assert!(!controller_var("VMMATE_DNSAPI_WINE_SO"));
        assert!(!controller_var("DNSAPI"));
    }

    /// The browser-install kill switches (`=0` of OMAHA_HOST_X64, MARTA, NDRTL, COSEC, all default on)
    /// reach the controller from the menu-bar app; near misses stay out.
    #[test]
    fn browser_install_kill_switches_pass_the_allowlist() {
        for sw in ["OMAHA_HOST_X64", "MARTA", "NDRTL", "COSEC"] {
            let k = format!("VMMATE_{sw}");
            assert!(controller_var(&k), "{k}");
            let env = controller_env([(k.clone(), "0".to_string())], Path::new("/h"));
            assert!(env.contains(&(k.clone(), "0".to_string())), "{env:?}");
            assert!(!controller_var(sw), "{sw}");
        }
        assert!(!controller_var("VMMATE_COSECX"));
        assert!(!controller_var("VMMATE_OMAHA"));
        // part 2's opt-in (=1) Edge switch, read by the controller
        let k = "VMMATE_EDGE_NO_APPCONTAINER";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "1".to_string())], Path::new("/h"));
        assert!(env.contains(&(k.to_string(), "1".to_string())), "{env:?}");
        assert!(!controller_var("VMMATE_EDGE"));
    }

    /// RB1's switch (`VMMATE_D3D11_READBACK2`, docs/designs/d3d11-readback2.md) reaches the
    /// controller from the menu-bar app; a near miss stays out.
    #[test]
    fn readback2_switch_passes_the_allowlist() {
        let k = "VMMATE_D3D11_READBACK2";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "1".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "1".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("VMMATE_D3D11_READBACK"));
        assert!(!controller_var("D3D11_READBACK2"));
    }

    /// XVF1: the home-side frames switch a person sets for the menu-bar app reaches the controller;
    /// a near miss stays out.
    #[test]
    fn frames_home_switch_passes_the_allowlist() {
        let k = "VMMATE_FRAMES_HOME";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "1".to_string())], Path::new("/h"));
        assert!(env.contains(&(k.to_string(), "1".to_string())), "{env:?}");
        assert!(!controller_var("VMMATE_FRAMES_HOMEX"));
        assert!(!controller_var("FRAMES_HOME"));
    }

    /// KA1: the GPU kick switch a person sets for the menu-bar app reaches the controller (and so
    /// the app's d3d and display driver); a near miss stays out.
    #[test]
    fn gpu_kick_async_switch_passes_the_allowlist() {
        let k = "VMMATE_GPU_KICK_ASYNC";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "1".to_string())], Path::new("/h"));
        assert!(env.contains(&(k.to_string(), "1".to_string())), "{env:?}");
        assert!(!controller_var("VMMATE_GPU_KICK_ASYNC_X"));
        assert!(!controller_var("GPU_KICK_ASYNC"));
    }

    /// F3's switch (`VMMATE_D3D_UNLOCKED_WAIT`, docs/designs/d3d-unlocked-wait.md) reaches the
    /// controller from the menu-bar app; a near miss stays out.
    #[test]
    fn unlocked_wait_switch_passes_the_allowlist() {
        let k = "VMMATE_D3D_UNLOCKED_WAIT";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "1".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "1".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("VMMATE_D3D_UNLOCKED"));
        assert!(!controller_var("D3D_UNLOCKED_WAIT"));
    }

    /// BET-STALL's switch (`VMMATE_D3D12_APP_LATENCY`, docs/designs/bet-stall.md) passes too.
    #[test]
    fn app_latency_switch_passes_the_allowlist() {
        assert!(controller_var("VMMATE_D3D12_APP_LATENCY"));
        assert!(!controller_var("D3D12_APP_LATENCY"));
    }

    /// SC1's kill switch (`VMMATE_DXBC_NEXT=0`, default on, docs/designs/dxbc-refusals.md)
    /// reaches the controller from the menu-bar app; near misses stay out.
    #[test]
    fn dxbc_next_kill_switch_passes_the_allowlist() {
        let k = "VMMATE_DXBC_NEXT";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "0".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "0".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("VMMATE_DXBC_NEX"));
        assert!(!controller_var("DXBC_NEXT"));
    }

    /// FC1's kill switch (`VMMATE_RESTRIDE_ARENA=0`, default on, docs/designs/exec-frame-cost.md)
    /// reaches the controller from the menu-bar app; near misses stay out.
    #[test]
    fn restride_arena_kill_switch_passes_the_allowlist() {
        let k = "VMMATE_RESTRIDE_ARENA";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "0".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "0".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("VMMATE_RESTRIDE_AREN"));
        assert!(!controller_var("RESTRIDE_ARENA"));
    }

    /// The A8-as-R8 kill switch (`VMMATE_D3D_A8_R8=0`, default on, docs/designs/d3d11-a8.md)
    /// reaches the controller from the menu-bar app; near misses stay out.
    #[test]
    fn a8_r8_kill_switch_passes_the_allowlist() {
        let k = "VMMATE_D3D_A8_R8";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "0".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "0".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("VMMATE_D3D_A8"));
        assert!(!controller_var("D3D_A8_R8"));
    }

    /// ER1's and ER2's switches (`VMMATE_GPU_RESUME`, `VMMATE_GPU_HAZARD_RANGES`, default off)
    /// reach the controller from the menu-bar app; near misses stay out.
    #[test]
    fn gpu_resume_and_hazard_ranges_pass_the_allowlist() {
        for (k, v) in [
            ("VMMATE_GPU_RESUME", "log"),
            ("VMMATE_GPU_RESUME", "1"),
            ("VMMATE_GPU_HAZARD_RANGES", "2"),
            ("VMMATE_GPU_HAZARD_RANGES", "1"),
        ] {
            assert!(controller_var(k), "{k}");
            let env = controller_env([(k.to_string(), v.to_string())], Path::new("/h"));
            assert!(
                env.contains(&(k.to_string(), v.to_string())),
                "{k}: {env:?}"
            );
        }
        assert!(!controller_var("VMMATE_GPU_RESUM"));
        assert!(!controller_var("GPU_RESUME"));
        assert!(!controller_var("VMMATE_GPU_HAZARD_RANGE"));
        assert!(!controller_var("GPU_HAZARD_RANGES"));
    }

    /// GI1's kill switch (`VMMATE_D3D11_GPU_INDIRECT=0`, default on, docs/designs/d3d11-indirect.md)
    /// reaches the controller from the menu-bar app; near misses stay out.
    #[test]
    fn d3d11_gpu_indirect_kill_switch_passes_the_allowlist() {
        let k = "VMMATE_D3D11_GPU_INDIRECT";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "0".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "0".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("VMMATE_D3D11_GPU_INDIREC"));
        assert!(!controller_var("D3D11_GPU_INDIRECT"));
    }

    /// F1's switch (`VMMATE_D3D12_GPU_INDIRECT`, docs/designs/d3d12-gpu-indirect.md) reaches
    /// the controller from the menu-bar app; a near miss stays out.
    #[test]
    fn d3d12_gpu_indirect_switch_passes_the_allowlist() {
        for (k, v) in [
            ("VMMATE_D3D12_GPU_INDIRECT", "1"),
            // D12I's kill switch for the per-record root arguments
            ("VMMATE_D3D12_GPU_INDIRECT_ROOTS", "0"),
        ] {
            assert!(controller_var(k), "{k}");
            let env = controller_env([(k.to_string(), v.to_string())], Path::new("/h"));
            assert!(
                env.contains(&(k.to_string(), v.to_string())),
                "{k}: {env:?}"
            );
        }
        assert!(!controller_var("VMMATE_D3D12_GPU_INDIREC"));
        assert!(!controller_var("D3D12_GPU_INDIRECT"));
    }

    /// FL1's default-on switches (GL_ZEROBLIT, D3D12_PARALLEL, D3D11_QUERIES, D3D11_RETIRE2) carry their
    /// kill switch `=0` from the menu-bar app to the controller.
    #[test]
    fn fl1_kill_switches_pass_the_allowlist() {
        for s in [
            "GL_ZEROBLIT",
            "D3D12_PARALLEL",
            "D3D11_QUERIES",
            "D3D11_RETIRE2",
        ] {
            let k = format!("VMMATE_{s}");
            assert!(controller_var(&k), "{k}");
            let env = controller_env([(k.clone(), "0".to_string())], Path::new("/h"));
            assert!(env.contains(&(k.clone(), "0".to_string())), "{k}: {env:?}");
        }
        assert!(!controller_var("VMMATE_GL_ZEROBLIT_X"));
        assert!(!controller_var("D3D12_PARALLEL"));
    }

    /// DF3's default-on GPU switches carry their kill switch `=0` from the menu-bar app to the
    /// controller.
    #[test]
    fn df3_kill_switches_pass_the_allowlist() {
        for s in [
            "EXEC_UPLOAD_RING",
            "EXEC_UPLOAD_ZC",
            "XLATE_CACHE",
            "MTL4_PIPELINES",
            "D3D12_PIPELINE_LIBRARY",
        ] {
            let k = format!("VMMATE_{s}");
            assert!(controller_var(&k), "{k}");
            let env = controller_env([(k.clone(), "0".to_string())], Path::new("/h"));
            assert!(env.contains(&(k.clone(), "0".to_string())), "{k}: {env:?}");
        }
        assert!(!controller_var("VMMATE_XLATE_CACHE_DIR"));
        assert!(!controller_var("EXEC_UPLOAD_ZC"));
    }

    #[test]
    fn writecopy_kill_switch_passes_the_allowlist() {
        let k = "VMMATE_WRITECOPY_COMPAT";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "0".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "0".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("WRITECOPY_COMPAT"));
    }

    #[test]
    fn dotnet_wx_kill_switch_passes_the_allowlist() {
        let k = "VMMATE_DOTNET_WXOFF";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "0".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "0".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("DOTNET_WXOFF"));
        assert!(controller_var("DOTNET_EnableWriteXorExecute"));
    }

    #[test]
    fn d3d_diag_switch_passes_the_allowlist() {
        let k = "VMMATE_D3D_DIAG";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "1".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "1".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("D3D_DIAG"));
    }

    #[test]
    fn launcher_texts() {
        let mut a = rec("7-Zip <File> Manager");
        a.id = "e'1-0".into();
        let p = info_plist(&a.name, &a.id, true);
        assert!(p.contains("<string>7-Zip &lt;File&gt; Manager</string>"));
        assert!(p.contains("app.vmmate.launcher.e-1-0"));
        assert!(p.contains("<key>CFBundleIconFile</key>"));
        assert!(!info_plist("x", "y", false).contains("CFBundleIconFile"));
        a.name = "It's \"7z\"".into();
        let env = controller_env(
            [
                ("HOME".to_string(), "/Users/o".to_string()),
                ("PATH".into(), "/opt/homebrew/bin:/usr/bin".into()),
                ("LANG".into(), "de_CH.UTF-8".into()),
                ("LC_TIME".into(), "de_CH.UTF-8".into()),
                ("LC_EVIL".into(), "x".into()),
                ("TZ".into(), "Europe/Zurich".into()),
                ("VMMATE_STATUSBAR_DRIVE".into(), "wait:ready".into()),
                ("VMMATE_HOME".into(), "/elsewhere".into()),
                ("VMMATE_WINE_APP".into(), "/e/wine.app".into()),
                ("VMMATE_SOME_DEV_KNOB".into(), "1".into()),
                ("GITHUB_TOKEN".into(), "secret".into()),
                ("DYLD_INSERT_LIBRARIES".into(), "/x.dylib".into()),
            ],
            Path::new("/Users/o/.vmmate"),
        );
        assert_eq!(
            env,
            vec![
                ("HOME".to_string(), "/Users/o".to_string()),
                ("LANG".into(), "de_CH.UTF-8".into()),
                ("LC_TIME".into(), "de_CH.UTF-8".into()),
                ("PATH".into(), CONTROLLER_PATH.into()),
                ("TZ".into(), "Europe/Zurich".into()),
                ("VMMATE_HOME".into(), "/Users/o/.vmmate".into()),
                ("VMMATE_WINE_APP".into(), "/e/wine.app".into()),
            ]
        );
        // the launcher carries the app id and the data folder, no environment value
        let s = launch_script(
            &a,
            Path::new("/Applications/vm mate.app/Contents/MacOS/vmmate"),
            Path::new("/Users/o/.vmmate"),
        );
        assert!(s.starts_with("#!/bin/sh\n"));
        assert!(
            s.contains(
                "'/Applications/vm mate.app/Contents/MacOS/vmmate' apps open --home '/Users/o/.vmmate' 'e'\\''1-0' <"
            ),
            "{s}"
        );
        assert!(
            !s.contains("HOME=") && !s.contains("env -i") && !s.contains("PATH"),
            "{s}"
        );
        // the quote in the name is escaped for sh, the alert has no double quotes inside
        assert!(
            s.contains("display alert \"It'\\''s 7z couldn'\\''t open\""),
            "{s}"
        );
        assert_eq!(bundle_name("a/b:c"), "a-b-c");
        assert_eq!(bundle_name(" .hidden"), "hidden");
        assert_eq!(bundle_name(""), "Windows App");
        assert_eq!(bundle_name(&"x".repeat(80)).len(), 60);
    }

    #[test]
    fn launcher_id_and_removal_are_ours_only() {
        let h = tmp("launch");
        let dir = launcher_dir(&h);
        let ours = dir.join("A.app");
        std::fs::create_dir_all(ours.join("Contents")).unwrap();
        std::fs::write(
            ours.join("Contents/Info.plist"),
            info_plist("A", "e1-0", false),
        )
        .unwrap();
        let theirs = dir.join("B.app");
        std::fs::create_dir_all(theirs.join("Contents")).unwrap();
        assert_eq!(launcher_app_id(&ours).as_deref(), Some("e1-0"));
        assert_eq!(launcher_app_id(&theirs), None);
        remove_launcher(&theirs, &h, None);
        assert!(theirs.exists());
        // outside the folder: never
        remove_launcher(&h, &h, None);
        assert!(h.exists());
        // another app's launcher (it took the name since): never
        remove_launcher(&ours, &h, Some("e2-0"));
        assert!(ours.exists());
        remove_all_launchers(&h);
        assert!(!ours.exists() && theirs.exists());
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn only_our_own_png_icons_are_loaded() {
        let h = tmp("icons");
        let icons = h.join("apps/icons");
        std::fs::create_dir_all(&icons).unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&256u32.to_be_bytes());
        png.extend_from_slice(&256u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        let good = icons.join("e1-0.png");
        std::fs::write(&good, &png).unwrap();
        assert_eq!(icon_png(&h, &good).as_deref(), Some(&png[..]));
        // the wrong size, an .ico, a file elsewhere, a link: never handed to ImageIO
        let mut big = png.clone();
        big[16..20].copy_from_slice(&30000u32.to_be_bytes());
        std::fs::write(icons.join("big.png"), &big).unwrap();
        assert!(icon_png(&h, &icons.join("big.png")).is_none());
        std::fs::write(icons.join("e1-0.ico"), b"\0\0\x01\0").unwrap();
        assert!(icon_png(&h, &icons.join("e1-0.ico")).is_none());
        std::fs::write(h.join("e1-0.png"), &png).unwrap();
        assert!(icon_png(&h, &h.join("e1-0.png")).is_none());
        std::os::unix::fs::symlink(&good, icons.join("link.png")).unwrap();
        assert!(icon_png(&h, &icons.join("link.png")).is_none());
        let icns = icns_from_png256(&png);
        assert_eq!(&icns[..4], b"icns");
        assert_eq!(
            u32::from_be_bytes(icns[4..8].try_into().unwrap()) as usize,
            icns.len()
        );
        assert_eq!(&icns[8..12], b"ic08");
        // the controller's launcher icon beside it: taken only when whole, ours and no link
        assert!(icon_icns(&h, &good).is_none());
        std::fs::write(icons.join("e1-0.icns"), &icns).unwrap();
        assert_eq!(icon_icns(&h, &good).as_deref(), Some(&icns[..]));
        std::fs::write(icons.join("e1-0.icns"), &icns[..icns.len() - 1]).unwrap();
        assert!(icon_icns(&h, &good).is_none());
        std::fs::write(icons.join("e1-0.icns"), b"PNG?").unwrap();
        assert!(icon_icns(&h, &good).is_none());
        // the entry table: only our PNG entries, each whole, nothing after them
        let entry = |kind: &[u8; 4], payload: &[u8]| {
            let mut v = kind.to_vec();
            v.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            v.extend_from_slice(payload);
            v
        };
        let file = |entries: &[Vec<u8>]| {
            let body: Vec<u8> = entries.concat();
            let mut v = b"icns".to_vec();
            v.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
            v.extend_from_slice(&body);
            v
        };
        let two = file(&[entry(b"ic07", &png), entry(b"ic10", &png)]);
        std::fs::write(icons.join("e1-0.icns"), &two).unwrap();
        assert!(icon_icns(&h, &good).is_some());
        for bad in [
            file(&[entry(b"ic07", &png), entry(b"TOC ", &png)]),
            file(&[entry(b"ic07", b"\0\0\0\0\0\0\0\0jpeg")]),
            file(&[entry(b"ic07", &png), b"junk".to_vec()]),
            file(&[]),
            {
                let mut v = file(&[entry(b"ic07", &png)]);
                v[12..16].copy_from_slice(&u32::MAX.to_be_bytes());
                v
            },
        ] {
            std::fs::write(icons.join("e1-0.icns"), &bad).unwrap();
            assert!(icon_icns(&h, &good).is_none());
        }
        std::fs::remove_file(icons.join("e1-0.icns")).unwrap();
        std::fs::write(h.join("x.icns"), &icns).unwrap();
        std::os::unix::fs::symlink(h.join("x.icns"), icons.join("e1-0.icns")).unwrap();
        assert!(icon_icns(&h, &good).is_none());
        std::fs::write(h.join("e1-0.icns"), &icns).unwrap();
        assert!(icon_icns(&h, &h.join("e1-0.png")).is_none());
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn names_are_filtered_and_look_alikes_marked() {
        // bidi override and zero-width characters never reach a bundle name or a plist
        let evil = "Saf\u{200B}ari\u{202E}gpj.exe\u{2066}";
        let n = bundle_name(evil);
        assert!(!n.chars().any(is_format_char), "{n:?}");
        let p = info_plist(evil, "e1-0", false);
        assert!(
            !p.chars()
                .any(|c| is_format_char(c) || (c.is_control() && c != '\n')),
            "{p}"
        );
        let mac: std::collections::BTreeSet<String> = ["safari", "systemsettings", "textedit"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(launcher_name("Safari", &mac), "Safari (Windows)");
        // Cyrillic а/е and zero-width space: still Safari
        assert_eq!(
            launcher_name("S\u{0430}f\u{200B}ari", &mac),
            "S\u{0430}fari (Windows)"
        );
        assert_eq!(
            launcher_name("System Settings", &mac),
            "System Settings (Windows)"
        );
        assert_eq!(launcher_name("T3xtEdit", &mac), "T3xtEdit");
        assert_eq!(
            launcher_name("7-Zip File Manager", &mac),
            "7-Zip File Manager"
        );
        assert!(mac_app_names().contains("finder"));
    }

    #[test]
    fn launchers_replace_their_own_and_never_anothers() {
        let h = tmp("mk");
        let home = h.join("data");
        let mut a = rec("PuTTY");
        a.id = "e1-0".into();
        let first = make_launcher(&a, Path::new("/x/vmmate"), &home, &h).unwrap();
        assert_eq!(first, launcher_dir(&h).join("PuTTY.app"));
        // again: the same place, swapped in
        let again = make_launcher(&a, Path::new("/x/vmmate"), &home, &h).unwrap();
        assert_eq!(again, first);
        assert_eq!(launcher_app_id(&again).as_deref(), Some("e1-0"));
        // another app of the same name gets a number
        let mut b = a.clone();
        b.id = "e2-0".into();
        let other = make_launcher(&b, Path::new("/x/vmmate"), &home, &h).unwrap();
        assert_eq!(other, launcher_dir(&h).join("PuTTY 2.app"));
        assert_eq!(launcher_app_id(&first).as_deref(), Some("e1-0"));
        // nothing left over next to them
        let left: Vec<_> = std::fs::read_dir(launcher_dir(&h))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(&h);
    }

    /// The person renames ~/Applications/vmmate to VMMate in Finder: a launcher saved with the old
    /// case is still removed with its app, and a folder of another name stays out of reach.
    #[test]
    fn a_launcher_is_removed_after_its_folder_changed_case() {
        let h = tmp("case");
        let home = h.join("data");
        let apps = h.join("Applications");
        std::fs::create_dir_all(apps.join("vmmate")).unwrap();
        let a = rec("PuTTY");
        let saved = make_launcher(&a, Path::new("/x/vmmate"), &home, &h).unwrap();
        assert_eq!(saved, apps.join("vmmate/PuTTY.app"));
        std::fs::rename(apps.join("vmmate"), apps.join("VMMate")).unwrap();
        assert_eq!(launcher_dir(&h), apps.join("VMMate"));
        let moved = apps.join("VMMate/PuTTY.app");
        // a case-sensitive disk no longer has the saved path at all
        let bundle = if saved.exists() { &saved } else { &moved };
        remove_launcher(bundle, &h, Some("e9-0"));
        assert!(moved.exists(), "another app's launcher stays");
        remove_launcher(bundle, &h, Some(&a.id));
        assert!(!moved.exists());

        let kept = make_launcher(&a, Path::new("/x/vmmate"), &home, &h).unwrap();
        let other = apps.join("Other");
        std::fs::create_dir(&other).unwrap();
        std::fs::rename(&kept, other.join("PuTTY.app")).unwrap();
        remove_launcher(&other.join("PuTTY.app"), &h, Some(&a.id));
        assert!(other.join("PuTTY.app").exists());
        let _ = std::fs::remove_dir_all(&h);
    }

    /// SC1's switch (`VMMATE_EXEC_SYNC_EVENT`, docs/designs/stall-counters.md) reaches the
    /// controller from the menu-bar app; a near miss stays out.
    #[test]
    fn exec_sync_event_switch_passes_the_allowlist() {
        let k = "VMMATE_EXEC_SYNC_EVENT";
        assert!(controller_var(k), "{k}");
        let env = controller_env([(k.to_string(), "1".to_string())], Path::new("/h"));
        assert!(
            env.contains(&(k.to_string(), "1".to_string())),
            "{k}: {env:?}"
        );
        assert!(!controller_var("VMMATE_EXEC_SYNC"));
        assert!(!controller_var("EXEC_SYNC_EVENT"));
    }

    /// GSS1's switches (docs/designs/gpu-so-serial.md) reach the controller.
    #[test]
    fn gpu_so_serial_switches_pass_the_allowlist() {
        for k in ["VMMATE_GPU_SO_SERIAL", "VMMATE_GPU_SO_SERIAL_WAIT_MS"] {
            assert!(controller_var(k), "{k}");
        }
        assert!(!controller_var("VMMATE_GPU_SO"));
        assert!(!controller_var("GPU_SO_SERIAL"));
    }

    #[test]
    fn staging_copies_and_unstages() {
        let h = tmp("stage");
        let src = h.join("putty.exe");
        std::fs::write(&src, b"MZ").unwrap();
        let s = stage(&h, &src).unwrap();
        assert_eq!(std::fs::read(&s).unwrap(), b"MZ");
        assert!(s.starts_with(h.join("tmp")));
        unstage(&s);
        assert!(!s.exists() && !s.parent().unwrap().exists());
        // a FIFO is refused before anything waits on it, and nothing is left behind
        let fifo = h.join("pipe.exe");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(stage(&h, &fifo).unwrap_err().contains("isn't a file"));
        assert!(stage(&h, &h).is_err());
        let left = std::fs::read_dir(h.join("tmp")).unwrap().count();
        assert_eq!(left, 0);
        // a stale staged copy goes at start
        std::fs::create_dir_all(h.join("tmp/picked-1")).unwrap();
        std::fs::write(h.join("tmp/picked-1/x.exe"), b"MZ").unwrap();
        std::fs::create_dir_all(h.join("tmp/picked-900")).unwrap();
        assert_eq!(sweep_staged_before(&h, 500), 1);
        assert!(!h.join("tmp/picked-1").exists() && h.join("tmp/picked-900").exists());
        assert_eq!(sweep_staged(&h), 1);
        assert!(installable(Path::new("/x/Setup.EXE")));
        assert!(installable(Path::new("/x/a.msi")));
        assert!(!installable(Path::new("/x/a.dat")));
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn folder_switch_and_beside_rules() {
        assert!(folder_switch_value(None));
        assert!(folder_switch_value(Some("1")));
        assert!(folder_switch_value(Some("on")));
        assert!(!folder_switch_value(Some("0")));
        assert!(!folder_switch_value(Some(" 0 ")));
        assert!(!folder_switch_value(Some("off")));
        assert!(!folder_switch_value(Some(" OFF ")));

        let h = std::fs::canonicalize(tmp("beside")).unwrap();
        let home = h.join(".vmmate");
        let user = h.join("User");
        let app = user.join("MyApp");
        let hidden = user.join(".hidden");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&hidden).unwrap();
        let exe = app.join("app.exe");
        std::fs::write(&exe, b"MZ").unwrap();
        std::fs::write(app.join("data.dll"), b"dll").unwrap();
        let msi = app.join("setup.msi");
        std::fs::write(&msi, b"msi").unwrap();
        let hidden_exe = hidden.join("a.exe");
        std::fs::write(&hidden_exe, b"MZ").unwrap();
        std::fs::write(hidden.join("b.dll"), b"dll").unwrap();

        let never = || false;
        assert_eq!(
            beside(&home, Some(&user), &msi, &never),
            Some(Beside::Alone)
        );
        assert_eq!(beside(&home, None, &exe, &never), Some(Beside::Alone));
        assert_eq!(
            beside(&home, Some(&user), &hidden_exe, &never),
            Some(Beside::Alone)
        );
        match beside(&home, Some(&user), &exe, &never) {
            Some(Beside::Folder(fp)) => {
                assert_eq!(fp.name, "MyApp");
                assert!(fp.look.needs && fp.look.own);
            }
            other => panic!("expected Folder, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn stage_agreed_folder_stages_unstages_and_catches_replaced_agreed_file() {
        let h = std::fs::canonicalize(tmp("stage-folder")).unwrap();
        let home = h.join(".vmmate");
        let user = h.join("User");
        let app = user.join("Game");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(app.join("sub")).unwrap();
        let exe = app.join("game.exe");
        std::fs::write(&exe, b"MZ original").unwrap();
        std::fs::write(app.join("sub/data.pak"), b"pak").unwrap();

        let never = || false;
        let pick = match beside(&home, Some(&user), &exe, &never) {
            Some(Beside::Folder(fp)) => fp,
            other => panic!("expected Folder, got {other:?}"),
        };
        let agreed = opened_file(&exe).unwrap();

        // Successful staging + unstaging removes the whole picked-<n> directory.
        let (staged, from) = stage_agreed_folder(&home, &exe, Some(&agreed), &pick, &never)
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read(&staged).unwrap(), b"MZ original");
        assert!(staged.parent().unwrap().join("sub/data.pak").is_file());
        assert_eq!(from, Some(agreed.clone()));
        let picked_dir = staged.parent().unwrap().parent().unwrap().to_path_buf();
        assert!(picked_dir.is_dir());
        unstage(&staged);
        assert!(!picked_dir.exists());

        // unstage refuses paths outside tmp/picked-*.
        let outside = h.join("picked-99/game.exe");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, b"keep").unwrap();
        unstage(&outside);
        assert!(outside.is_file());

        // Replacing the agreed file (even with same size) during staging is caught as Changed.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let exe_swap = exe.clone();
        let tmp_f = h.join("swap.tmp");
        let swap_stop = || {
            if calls.fetch_add(1, Ordering::SeqCst) == 2 {
                std::fs::write(&tmp_f, b"MZ replaced").unwrap();
                std::fs::rename(&tmp_f, &exe_swap).unwrap();
            }
            false
        };
        let err = stage_agreed_folder(&home, &exe, Some(&agreed), &pick, &swap_stop).unwrap_err();
        assert!(matches!(err, NotStaged::Changed(Some(_))), "{err:?}");
        assert_eq!(std::fs::read_dir(home.join("tmp")).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&h);
    }
}

// ---- Bring-forward requests ----

/// Bring-forward requests per app (a launcher found its app open; a click on Show): one
/// controller call at a time per app, at most one start per [`FORWARD_EVERY`] per app, and
/// requests in between coalesce into the one being served (a launcher clicked ten times, or a
/// flood of notifications, makes one call).
#[derive(Default)]
pub struct ForwardGate {
    busy: std::collections::HashSet<String>,
    last: std::collections::HashMap<String, std::time::Instant>,
}

/// The shortest time between two bring-forward calls for one app.
pub const FORWARD_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// The most apps the gate remembers (older entries are forgotten).
const FORWARD_IDS_MAX: usize = 256;

impl ForwardGate {
    /// Whether to start a call for `id` now; if so it is in flight until [`Self::end`].
    pub fn begin(&mut self, id: &str, now: std::time::Instant) -> bool {
        if self.busy.contains(id)
            || self
                .last
                .get(id)
                .is_some_and(|t| now.saturating_duration_since(*t) < FORWARD_EVERY)
        {
            return false;
        }
        if self.last.len() >= FORWARD_IDS_MAX {
            self.last
                .retain(|_, t| now.saturating_duration_since(*t) < FORWARD_EVERY);
        }
        self.busy.insert(id.to_string());
        self.last.insert(id.to_string(), now);
        true
    }

    /// Whether an Open that waits may look for `id`'s window now. The wait sets the pace, so the
    /// next click on Open is not held back by a look that has ended.
    pub fn look(&mut self, id: &str) -> bool {
        self.busy.insert(id.to_string())
    }

    /// The call for `id` ended.
    pub fn end(&mut self, id: &str) {
        self.busy.remove(id);
    }
}

/// The app's process-wide gate.
pub fn forward_gate() -> &'static Mutex<ForwardGate> {
    static G: std::sync::OnceLock<Mutex<ForwardGate>> = std::sync::OnceLock::new();
    G.get_or_init(Mutex::default)
}
