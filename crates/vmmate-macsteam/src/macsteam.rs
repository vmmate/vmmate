//! "Add to Mac Steam": vmmate's store games as non-Steam games in the person's Mac Steam library,
//! one guarded transaction per change (vmmate may write the person's
//! shortcuts.vdf, with a backup, only while Mac Steam is closed).
//!
//! - Mac Steam's data is `~/Library/Application Support/Steam`; the file is
//!   `userdata/<account id>/config/shortcuts.vdf` of the account that signed in last
//!   (`config/loginusers.vdf` `MostRecent`), else of every account there.
//! - Nothing is written unless Mac Steam is known to be closed ([`Probe`]), checked before the
//!   read and again just before the file is replaced. Steam.app is never touched.
//! - A damaged or unexpected file is never written ([`crate::shortcuts::Shortcuts::parse`]).
//! - Before each change the current file is copied to `<state>/backups/<account>/` with a UTC
//!   timestamp (0600 in a 0700 folder); the copy before vmmate's first change is kept as the
//!   "pristine" one. The new file replaces the old with one rename.
//! - A ledger (`<state>/ledger.json`) names what vmmate added (by launcher path and app id) and
//!   the hash of what it last wrote. An entry the person removed in Steam is not added back by a
//!   sync (only by an explicit Add). [`undo`] restores the pristine copy when the file is still
//!   exactly what vmmate wrote, else removes only vmmate's entries.
//! - Grid art (portrait, header, hero) goes to `config/grid/<shortcut id>p.png` and friends,
//!   only where the person has none, re-encoded ([`crate::art`]); removed with the entry only
//!   when the file is still the one vmmate wrote (its hash).

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use sha2::Digest as _;

use crate::shortcuts::{Shortcut, Shortcuts};
use crate::steam::{self, Art};

/// Whether Mac Steam is running: Some(true/false), None when it cannot be told (then nothing is
/// written).
pub trait Probe {
    fn steam_running(&self) -> Option<bool>;
}

/// The system's process list (macOS: proc_listallpids and proc_pidpath of each, which need no task
/// port and raise no prompt; a process named `steam_osx`, the client Steam.app starts from
/// `Steam.AppBundle`). Elsewhere: unknown.
pub struct SystemProbe;

impl Probe for SystemProbe {
    fn steam_running(&self) -> Option<bool> {
        crate::running::steam_osx_running()
    }
}

/// Mac Steam's data folder.
pub fn steam_root(user_home: &Path) -> PathBuf {
    user_home.join("Library/Application Support/Steam")
}

/// One game to have in Mac Steam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// vmmate's app id (`<env>-steam-<appid>`).
    pub app_id: String,
    pub name: String,
    /// Its launcher bundle in ~/Applications/vmmate.
    pub launcher: PathBuf,
    /// Host paths of the client's cached artwork (read through [`crate::art`]).
    pub art: Art,
}

pub struct Ctx<'a> {
    /// Mac Steam's data folder ([`steam_root`]).
    pub steam_root: PathBuf,
    /// vmmate's folder for the ledger and backups (`<VMMATE_HOME>/macsteam`).
    pub state_dir: PathBuf,
    pub probe: &'a dyn Probe,
    /// Unix seconds (backup names).
    pub now: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No Mac Steam data folder, or no signed-in account in it.
    NoMacSteam,
    /// Mac Steam is open: quit it and try again.
    SteamRunning,
    /// Whether Mac Steam is open cannot be told: nothing written.
    SteamUnknown,
    /// An account's shortcuts.vdf is damaged or unexpected: left as it is.
    Damaged {
        account: String,
        why: String,
    },
    Io(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NoMacSteam => write!(
                f,
                "Mac Steam is not installed or no account has signed in to it"
            ),
            Error::SteamRunning => write!(f, "Mac Steam is open: quit Steam and try again"),
            Error::SteamUnknown => write!(
                f,
                "VMMate could not tell whether Mac Steam is open, so it changed nothing"
            ),
            Error::Damaged { account, why } => {
                write!(f, "{why} (account {account}); VMMate left it as it is")
            }
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl Error {
    /// The machine-readable kind (the CLI's `{"error": {"kind"}}`).
    pub fn kind(&self) -> &'static str {
        match self {
            Error::NoMacSteam => "no_mac_steam",
            Error::SteamRunning => "steam_running",
            Error::SteamUnknown => "steam_unknown",
            Error::Damaged { .. } => "damaged",
            Error::Io(_) => "io",
        }
    }
}

fn io(p: &Path, e: impl std::fmt::Display) -> Error {
    Error::Io(format!("{}: {e}", p.display()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Report {
    pub accounts: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Removed by the person in Steam earlier: not added back by a sync.
    pub declined: Vec<String>,
    pub art: usize,
    pub backups: Vec<PathBuf>,
    /// Undo only: the pristine copy was restored (else only vmmate's entries were removed).
    pub restored: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Added {
    app_id: String,
    exe: String,
    appid: u32,
    /// Grid files vmmate wrote, with their sha256.
    #[serde(default)]
    art: Vec<(PathBuf, String)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Account {
    #[serde(default)]
    entries: Vec<Added>,
    #[serde(default)]
    declined: Vec<String>,
    /// The copy of the file before vmmate's first change (None: there was no file).
    #[serde(default)]
    pristine: Option<PathBuf>,
    /// sha256 of the pristine copy (checked before it is restored).
    #[serde(default)]
    pristine_sha: Option<String>,
    /// vmmate's first change found a file.
    #[serde(default)]
    had_file: bool,
    /// sha256 of the bytes vmmate last wrote.
    #[serde(default)]
    wrote: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Ledger {
    #[serde(default)]
    accounts: BTreeMap<String, Account>,
}

fn sha(b: &[u8]) -> String {
    sha2::Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

/// `YYYYMMDDTHHMMSSZ` of Unix seconds `t` (UTC).
pub fn stamp(t: u64) -> String {
    let (days, rem) = ((t / 86_400) as i64, t % 86_400);
    // civil from days (H. Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// A Steam account folder's name: a 32-bit account id, not `0`.
fn account_name(n: &str) -> bool {
    n != "0" && !n.is_empty() && n.len() <= 10 && n.chars().all(|c| c.is_ascii_digit())
}

/// The account ids to change: the one that signed in last (when its folder is there), else
/// every numbered account folder but `0`.
pub fn accounts(root: &Path) -> Vec<String> {
    let userdata = root.join("userdata");
    let has_config = |a: &str| steam::real_dir(&userdata.join(a).join("config"));
    if let Some(b) = steam::read_regular(&root.join("config/loginusers.vdf"), 1 << 20)
        && let Some(v) = crate::kv::parse(&String::from_utf8_lossy(&b))
        && let Some(users) = v.get("users")
    {
        let recent = users.entries().iter().find_map(|(id, u)| {
            (u.str("MostRecent") == Some("1"))
                .then(|| id.parse::<u64>().ok())
                .flatten()
        });
        if let Some(id64) = recent {
            let acc = (id64 & 0xffff_ffff).to_string();
            if acc != "0" && has_config(&acc) {
                return vec![acc];
            }
        }
    }
    if !steam::real_dir(&userdata) {
        return vec![];
    }
    let Ok(rd) = std::fs::read_dir(&userdata) else {
        return vec![];
    };
    let mut out: Vec<String> = rd
        .take(256)
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| account_name(n))
        .filter(|n| has_config(n))
        .collect();
    out.sort();
    out
}

fn ledger_path(ctx: &Ctx) -> PathBuf {
    ctx.state_dir.join("ledger.json")
}

/// The ledger; none yet is an empty one, a damaged one an error (never overwritten: it names
/// the pristine copies).
fn load_ledger(ctx: &Ctx) -> Result<Ledger, Error> {
    let p = ledger_path(ctx);
    if std::fs::symlink_metadata(&p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(Ledger::default());
    }
    steam::read_regular(&p, 4 << 20)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| {
            io(
                &p,
                "VMMate's record of what it added to Mac Steam is damaged",
            )
        })
}

/// One change at a time, across processes: exclusive locks on Mac Steam's folder itself (so two
/// vmmate data folders never interleave changes to the same Steam files) and then on
/// `<state>/lock` (this data folder's ledger), released when the files close.
struct Lock {
    _files: Vec<std::fs::File>,
}

fn flock(f: &std::fs::File, p: &Path) -> Result<(), Error> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: a valid descriptor the caller owns.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io(p, std::io::Error::last_os_error()));
    }
    Ok(())
}

fn lock(ctx: &Ctx) -> Result<Lock, Error> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut files = Vec::new();
    // the folder itself (a link to it is the folder it names): nothing written into it
    match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(&ctx.steam_root)
    {
        Ok(f) => {
            flock(&f, &ctx.steam_root)?;
            files.push(f);
        }
        // no Mac Steam: nothing of it to change
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io(&ctx.steam_root, e)),
    }
    private_dir(&ctx.state_dir)?;
    let p = ctx.state_dir.join("lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&p)
        .map_err(|e| io(&p, e))?;
    flock(&f, &p)?;
    files.push(f);
    Ok(Lock { _files: files })
}

fn private_dir(p: &Path) -> Result<(), Error> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .map_err(|e| io(p, e))?;
    if !steam::real_dir(p) {
        return Err(io(p, "not a folder"));
    }
    Ok(())
}

/// Write `bytes` to `p` by a new file beside it and one rename (mode `mode`); `before_rename`
/// may refuse at the last moment.
fn replace(
    p: &Path,
    bytes: &[u8],
    mode: u32,
    before_rename: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = p.parent().ok_or_else(|| io(p, "no folder"))?;
    let tmp = dir.join(format!(
        ".{}.vmmate-{}",
        p.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    let r = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)
            .map_err(|e| io(&tmp, e))?;
        f.write_all(bytes).map_err(|e| io(&tmp, e))?;
        f.sync_all().map_err(|e| io(&tmp, e))?;
        before_rename()?;
        std::fs::rename(&tmp, p).map_err(|e| io(p, e))
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

fn save_ledger(ctx: &Ctx, l: &Ledger) -> Result<(), Error> {
    private_dir(&ctx.state_dir)?;
    let b = serde_json::to_vec_pretty(l).map_err(|e| Error::Io(e.to_string()))?;
    replace(&ledger_path(ctx), &b, 0o600, || Ok(()))
}

fn closed(ctx: &Ctx) -> Result<(), Error> {
    match ctx.probe.steam_running() {
        Some(false) => Ok(()),
        Some(true) => Err(Error::SteamRunning),
        None => Err(Error::SteamUnknown),
    }
}

struct File {
    path: PathBuf,
    /// The bytes now (None: no file).
    bytes: Option<Vec<u8>>,
    list: Shortcuts,
    mode: u32,
}

fn read_file(root: &Path, acc: &str) -> Result<File, Error> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = root.join("userdata").join(acc).join("config/shortcuts.vdf");
    let (bytes, mode) = match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, 0o644),
        Err(e) => return Err(io(&path, e)),
        Ok(m) if !m.is_file() => {
            return Err(Error::Damaged {
                account: acc.into(),
                why: "shortcuts.vdf is not a plain file".into(),
            });
        }
        Ok(m) => (
            Some(
                steam::read_regular(&path, crate::vdf::MAX_BYTES as u64).ok_or_else(|| {
                    Error::Damaged {
                        account: acc.into(),
                        why: "shortcuts.vdf cannot be read".into(),
                    }
                })?,
            ),
            m.permissions().mode() & 0o777,
        ),
    };
    let list =
        Shortcuts::parse(bytes.as_deref().unwrap_or_default()).map_err(|e| Error::Damaged {
            account: acc.into(),
            why: e.to_string(),
        })?;
    Ok(File {
        path,
        bytes,
        list,
        mode,
    })
}

const KEEP_BACKUPS: usize = 20;

/// Copy the account's current file to the backups (None when there is no file).
fn backup(ctx: &Ctx, acc: &str, f: &File) -> Result<Option<PathBuf>, Error> {
    let Some(b) = &f.bytes else { return Ok(None) };
    let dir = ctx.state_dir.join("backups").join(acc);
    private_dir(&dir)?;
    // `-NNN` within one second: the names sort in the order they were taken
    let p = (0..1000)
        .map(|n| dir.join(format!("shortcuts-{}-{n:03}.vdf", stamp(ctx.now))))
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .ok_or_else(|| io(&dir, "too many backups this second"))?;
    replace(&p, b, 0o600, || Ok(()))?;
    Ok(Some(p))
}

/// Keep the newest [`KEEP_BACKUPS`] backups of an account and its pristine copy.
fn prune_backups(ctx: &Ctx, acc: &str, keep: Option<&Path>) {
    let dir = ctx.state_dir.join("backups").join(acc);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut all: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "vdf") && Some(p.as_path()) != keep)
        .collect();
    all.sort();
    let n = all.len().saturating_sub(KEEP_BACKUPS);
    for p in &all[..n] {
        let _ = std::fs::remove_file(p);
    }
}

const GRID_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp"];

/// Write the item's grid art for shortcut id `id` where the person has none: (path, sha256) of
/// each file written.
fn write_art(grid: &Path, id: u32, art: &Art) -> Vec<(PathBuf, String)> {
    use std::os::unix::fs::OpenOptionsExt as _;
    if std::fs::symlink_metadata(grid).is_err() {
        let _ = std::fs::create_dir(grid);
    }
    if !steam::real_dir(grid) {
        return vec![];
    }
    let mut out = Vec::new();
    for (src, stem) in [
        (&art.portrait, format!("{id}p")),
        (&art.header, format!("{id}")),
        (&art.hero, format!("{id}_hero")),
    ] {
        let Some(src) = src else { continue };
        if GRID_EXTS
            .iter()
            .any(|x| std::fs::symlink_metadata(grid.join(format!("{stem}.{x}"))).is_ok())
        {
            continue;
        }
        let Some(png) = art
            .root
            .as_deref()
            .and_then(|root| steam::read_beneath(root, src, crate::art::MAX_FILE))
            .and_then(|b| crate::art::jpeg_to_png(&b))
        else {
            continue;
        };
        let p = grid.join(format!("{stem}.png"));
        let ok = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&p)
            .and_then(|mut f| f.write_all(&png));
        match ok {
            Ok(()) => out.push((p, sha(&png))),
            Err(_) => {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    out
}

/// Remove grid files vmmate wrote that are still exactly what it wrote.
fn remove_art(art: &[(PathBuf, String)]) {
    for (p, h) in art {
        if steam::read_regular(p, 64 << 20).is_some_and(|b| sha(&b) == *h) {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn launcher_of(exe: &str) -> PathBuf {
    PathBuf::from(exe.trim_matches('"'))
}

/// Make vmmate's entries in Mac Steam exactly `wanted`: add the missing ones (with their art),
/// remove the ones no longer wanted or whose launcher is gone. `explicit` (the person chose
/// "Add to Mac Steam"): also add back entries the person removed in Steam earlier.
pub fn sync(ctx: &Ctx, wanted: &[Item], explicit: bool) -> Result<Report, Error> {
    if explicit && accounts(&ctx.steam_root).is_empty() {
        return Err(Error::NoMacSteam);
    }
    closed(ctx)?;
    let _lock = lock(ctx)?;
    let mut ledger = load_ledger(ctx)?;
    // an Add goes to the account that signed in last; a sync of its own (after an install or
    // uninstall) only to the accounts the person added vmmate's games to, never to one they
    // switched to since
    let accs: Vec<String> = if explicit {
        accounts(&ctx.steam_root)
    } else {
        let userdata = ctx.steam_root.join("userdata");
        ledger
            .accounts
            .keys()
            .filter(|a| account_name(a) && steam::real_dir(&userdata.join(a).join("config")))
            .cloned()
            .collect()
    };
    if accs.is_empty() {
        return if explicit {
            Err(Error::NoMacSteam)
        } else {
            Ok(Report::default())
        };
    }
    let mut rep = Report {
        accounts: accs.clone(),
        ..Report::default()
    };
    // read and check every account first: one damaged file changes nothing anywhere
    let files: Vec<File> = accs
        .iter()
        .map(|a| read_file(&ctx.steam_root, a))
        .collect::<Result<_, _>>()?;
    for (acc, mut f) in accs.iter().zip(files) {
        // the account's ledger changes only with its file: committed after the write
        let mut led = ledger.accounts.get(acc).cloned().unwrap_or_default();
        let had_ours = !led.entries.is_empty();
        let now_sha = f.bytes.as_deref().map(sha);
        // the person (or Steam) changed the file since vmmate wrote it
        let foreign = led.wrote.is_some() && now_sha != led.wrote;
        // entries the person removed in Steam (the file changed since vmmate wrote it)
        if now_sha != led.wrote {
            let gone: Vec<String> = led
                .entries
                .iter()
                .filter(|e| !f.list.has(&e.exe, e.appid))
                .map(|e| e.app_id.clone())
                .collect();
            led.entries.retain(|e| !gone.contains(&e.app_id));
            for g in gone {
                if !led.declined.contains(&g) {
                    led.declined.push(g);
                }
            }
        }
        if explicit {
            led.declined
                .retain(|d| !wanted.iter().any(|w| &w.app_id == d));
        }
        // no longer wanted, or the launcher is gone
        let drop: Vec<Added> = led
            .entries
            .iter()
            .filter(|e| {
                !wanted.iter().any(|w| w.app_id == e.app_id)
                    || std::fs::symlink_metadata(launcher_of(&e.exe)).is_err()
            })
            .cloned()
            .collect();
        f.list.remove(
            &drop
                .iter()
                .map(|e| (e.exe.clone(), e.appid))
                .collect::<Vec<_>>(),
        );
        led.entries.retain(|e| !drop.contains(e));
        let mut new_art = Vec::new();
        let grid = f.path.with_file_name("grid");
        for w in wanted {
            if led.declined.contains(&w.app_id) {
                if !rep.declined.contains(&w.app_id) {
                    rep.declined.push(w.app_id.clone());
                }
                continue;
            }
            if led.entries.iter().any(|e| e.app_id == w.app_id)
                || std::fs::symlink_metadata(&w.launcher).is_err()
            {
                continue;
            }
            let s = Shortcut::for_launcher(&w.name, &w.launcher);
            if !f.list.add(&s) {
                continue;
            }
            let art = write_art(&grid, s.appid(), &w.art);
            rep.art += art.len();
            new_art.extend(art.iter().cloned());
            led.entries.push(Added {
                app_id: w.app_id.clone(),
                exe: s.exe.clone(),
                appid: s.appid(),
                art,
            });
            if !rep.added.contains(&w.app_id) {
                rep.added.push(w.app_id.clone());
            }
        }
        let bytes = f.list.bytes();
        if f.bytes.as_deref() == Some(bytes.as_slice()) || (f.bytes.is_none() && f.list.is_empty())
        {
            ledger.accounts.insert(acc.clone(), led);
            continue;
        }
        let b = match backup(ctx, acc, &f) {
            Ok(b) => b,
            Err(e) => {
                // this account unchanged; the accounts written before it are in the ledger
                remove_art(&new_art);
                return Err(e);
            }
        };
        if !had_ours {
            // none of vmmate's entries in it: this copy is what undo goes back to
            led.pristine.clone_from(&b);
            led.pristine_sha.clone_from(&now_sha);
            led.had_file = f.bytes.is_some();
        } else if foreign {
            // the older copy lacks the person's later changes: undo removes only vmmate's entries
            led.pristine = None;
            led.pristine_sha = None;
            led.had_file = true;
        }
        led.wrote = Some(sha(&bytes));
        // the ledger names the new entries before the file has them: whatever the file holds
        // after a failure, undo reaches it (an entry recorded but not written reads as one the
        // person removed: never added back unasked, never left behind)
        let mut next = ledger.clone();
        next.accounts.insert(acc.clone(), led);
        let written =
            save_ledger(ctx, &next).and_then(|()| replace(&f.path, &bytes, f.mode, || closed(ctx)));
        if let Err(e) = written {
            remove_art(&new_art);
            // the file is unchanged: so is its ledger (best effort; see above)
            let _ = save_ledger(ctx, &ledger);
            return Err(e);
        }
        ledger = next;
        for d in &drop {
            remove_art(&d.art);
            if !rep.removed.contains(&d.app_id) {
                rep.removed.push(d.app_id.clone());
            }
        }
        prune_backups(ctx, acc, ledger.accounts[acc].pristine.as_deref());
        rep.backups.extend(b);
    }
    ledger
        .accounts
        .retain(|_, a| !a.entries.is_empty() || !a.declined.is_empty() || a.pristine.is_some());
    save_ledger(ctx, &ledger)?;
    Ok(rep)
}

/// Undo "Add to Mac Steam": per account, the pristine copy back when the file is still exactly
/// what vmmate last wrote (no file again when there was none), else only vmmate's entries
/// removed; vmmate's grid art removed; the ledger forgotten.
pub fn undo(ctx: &Ctx) -> Result<Report, Error> {
    let _lock = lock(ctx)?;
    let mut ledger = load_ledger(ctx)?;
    let mut rep = Report::default();
    if ledger.accounts.is_empty() {
        return Ok(rep);
    }
    closed(ctx)?;
    let accs: Vec<String> = ledger.accounts.keys().cloned().collect();
    let files: Vec<File> = accs
        .iter()
        .map(|a| read_file(&ctx.steam_root, a))
        .collect::<Result<_, _>>()?;
    for (acc, mut f) in accs.iter().zip(files) {
        let Some(led) = ledger.accounts.get(acc).cloned() else {
            continue;
        };
        rep.accounts.push(acc.clone());
        let ours: Vec<(String, u32)> = led
            .entries
            .iter()
            .map(|e| (e.exe.clone(), e.appid))
            .collect();
        let exact = f.bytes.as_deref().map(sha) == led.wrote && led.wrote.is_some();
        let pristine = led
            .pristine
            .as_deref()
            .and_then(|p| steam::read_regular(p, crate::vdf::MAX_BYTES as u64))
            .filter(|b| {
                led.pristine_sha.as_deref() == Some(sha(b).as_str()) && Shortcuts::parse(b).is_ok()
            });
        let target: Option<Vec<u8>> = if f.bytes.is_none() {
            // no file (or no account folder) any more: nothing of vmmate's in it
            None
        } else if exact && (pristine.is_some() || !led.had_file) {
            rep.restored = true;
            pristine
        } else {
            f.list.remove(&ours);
            Some(f.list.bytes())
        };
        if target != f.bytes {
            let b = backup(ctx, acc, &f)?;
            rep.backups.extend(b);
            match &target {
                Some(t) => replace(&f.path, t, f.mode, || closed(ctx))?,
                None => {
                    closed(ctx)?;
                    std::fs::remove_file(&f.path).map_err(|e| io(&f.path, e))?;
                }
            }
        }
        for e in &led.entries {
            remove_art(&e.art);
            rep.removed.push(e.app_id.clone());
        }
        ledger.accounts.remove(acc);
        save_ledger(ctx, &ledger)?;
    }
    Ok(rep)
}

/// What vmmate has in Mac Steam.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Status {
    pub mac_steam: bool,
    pub running: Option<bool>,
    pub accounts: Vec<String>,
    /// vmmate app ids in Mac Steam.
    pub added: Vec<String>,
    pub declined: Vec<String>,
    pub can_undo: bool,
}

pub fn status(ctx: &Ctx) -> Status {
    let ledger = load_ledger(ctx).unwrap_or_default();
    let accounts = accounts(&ctx.steam_root);
    let mut added: Vec<String> = ledger
        .accounts
        .values()
        .flat_map(|a| a.entries.iter().map(|e| e.app_id.clone()))
        .collect();
    added.sort();
    added.dedup();
    let mut declined: Vec<String> = ledger
        .accounts
        .values()
        .flat_map(|a| a.declined.iter().cloned())
        .collect();
    declined.sort();
    declined.dedup();
    Status {
        mac_steam: !accounts.is_empty(),
        running: ctx.probe.steam_running(),
        accounts,
        added,
        declined,
        can_undo: !ledger.accounts.is_empty(),
    }
}
