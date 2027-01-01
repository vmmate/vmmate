//! The real backend: a thin adapter over the bundled `vmmate` binary. It links nothing
//! from the controller and needs nothing else on the Mac (no python3: a clean Mac has only
//! the Command Line Tools shim). Every JSON shape it reads is parsed by the small pure
//! functions at the bottom (tested; `tests/live.rs` drives them against the real binary).
//!
//! Contract:
//! - `vmmate setup windows --base B --json` (first launch) → JSON lines
//!   `{"step":"checking"|"preparing"|"selftest",..}`, then `{"result":{"passed",
//!   "selftest",..}}` or `{"error":{"kind","message"}}`.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::backend::*;

/// The oldest macOS vmmate can run on (release v1, measured 2026-10-19). The engine's Wine unix
/// side (ntdll.so, wineserver, win32u.so and 35 more) is built with the SDK's default deployment
/// target, so its LC_BUILD_VERSION minos is 27.0 and dyld refuses it on anything older; the
/// loader's strong imports (`posix_spawnattr_set_4k_page_size_np`, `thread_set_x86_64_compat`)
/// would allow 26.0 at best. Tested on macOS 27.2 only. scripts/package.sh writes it into both
/// Info.plists and its verify step fails on any Mach-O whose minos is newer.
pub const MACOS_FLOOR: &str = "27.0";
/// Free space a first setup needs: 2,506,440,704 bytes measured (30 December 2026, the reserve
/// the controller keeps included), and room for what else writes on the Mac meanwhile.
pub const DISK_FIRST_RUN: u64 = 2_600_000_000;
/// Free space once installed: what the controller asks for before it opens a program.
pub const DISK_RUN: u64 = vmmate_brand::DISK_RESERVE;
const ROSETTA: &str = "/Library/Apple/usr/libexec/oah/libRosettaRuntime";

pub struct Config {
    pub bin: PathBuf,
    pub home: PathBuf,
    /// Base the first launch creates and apps install into.
    pub windows_base: String,
}

impl Config {
    pub fn from_env() -> Config {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_path_buf));
        // `VMMATE_BIN`, else the `vmmate` controller next to this binary.
        let bin = vmmate_brand::var_os("VMMATE_BIN")
            .map(PathBuf::from)
            .or_else(|| Some(exe_dir.as_ref()?.join(vmmate_brand::PRODUCT)))
            .unwrap_or_else(|| PathBuf::from(vmmate_brand::PRODUCT));
        let home = vmmate_brand::resolve_home(
            vmmate_brand::home_override(),
            &user_home().unwrap_or_else(|| "/tmp".into()),
        );
        Config {
            bin,
            home,
            // `vmmate setup`'s default Windows base.
            windows_base: std::env::var("VMMATE_STATUSBAR_BASE")
                .unwrap_or_else(|_| WINDOWS_BASE.into()),
        }
    }
}

/// `vmmate setup`'s default Windows base (`setup::DEFAULT_WINDOWS_BASE`). The app and the CLI
/// must name the same base: with different names a CLI/MCP call after the app's setup
/// found no base and failed "no Windows base … (run `vmmate setup windows` first)" (release v1).
pub const WINDOWS_BASE: &str = "win64-ref1-full";

pub fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub struct CliBackend {
    cfg: Config,
    /// The environment of every controller call (`apps::controller_env`, fixed at start).
    env: Vec<(String, String)>,
    /// Apps whose Open had no runtime to install this session (`explain_open` skips
    /// `profile_explain` once both this and DLSS offer are settled).
    no_runtimes: Mutex<std::collections::HashSet<String>>,
    /// Apps whose `profile_explain` returned no DLSS offer this session.
    no_dlss_offer: Mutex<std::collections::HashSet<String>>,
    /// The last verified feed (what "Install & Relaunch" installs) and, once installed, the
    /// journal the finisher needs.
    #[cfg(target_os = "macos")]
    update: Mutex<UpdateState>,
    /// Protocol 2 startup state: `(journal_path, txn)` while pending or when a postponed
    /// rollback is owed (`Recover`).
    #[cfg(target_os = "macos")]
    update_txn: Mutex<Option<(PathBuf, String)>>,
    /// True while an update waits for everything of VMMate to end and replaces the app: a tool
    /// call would start the controller again.
    replacing: std::sync::RwLock<bool>,
}

/// Keeps [`CliBackend::replacing`] set until dropped.
#[cfg(target_os = "macos")]
struct Replacing<'a>(&'a std::sync::RwLock<bool>);

#[cfg(target_os = "macos")]
impl<'a> Replacing<'a> {
    fn new(l: &'a std::sync::RwLock<bool>) -> Self {
        *l.write().unwrap_or_else(|e| e.into_inner()) = true;
        Replacing(l)
    }
}

#[cfg(target_os = "macos")]
impl Drop for Replacing<'_> {
    fn drop(&mut self) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct UpdateState {
    feed: Option<vmmate_update::Feed>,
    journal: Option<vmmate_update::Journal>,
}

/// "Will it run?" data updates ride the same feed host and keys. On its own
/// thread, so its fetch (up to the fetch timeout) never delays the app update check; one at a
/// time (a refresh still running when the next check starts is not doubled). A failure keeps the
/// database in use.
#[cfg(target_os = "macos")]
fn refresh_compat_db(
    ucfg: &vmmate_update::Config,
    home_lease: std::sync::Arc<vmmate_update::install::HomeLease>,
) {
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let ucfg = ucfg.clone();
    spawn_one_at_a_time(&RUNNING, "compatdb-refresh", move || {
        let _home_lease = home_lease;
        match vmmate_update::compatdb::refresh(
            &ucfg,
            vmmate_compatdb::Db::bundled().version,
            vmmate_update::compatdb::app_build(),
            vmmate_update::install::now_s(),
            // a validity check only (answers come from use_compat_db_update's gated parse_update):
            // an ungated parse never fails the DB on a profile, it skips that profile
            &|db| vmmate_compatdb::Db::parse(db).is_ok(),
        ) {
            Ok(Some(_)) => use_compat_db_update(&ucfg),
            Ok(None) => {}
            Err(e) => eprintln!("vmmate-statusbar: compat database update: {e}"),
        }
    });
}

/// Run `f` on a new thread unless the last one started through `running` is still going; `false`
/// when it was not started. `running` is cleared when `f` returns (or the spawn fails).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn spawn_one_at_a_time(
    running: &'static std::sync::atomic::AtomicBool,
    name: &str,
    f: impl FnOnce() + Send + 'static,
) -> bool {
    use std::sync::atomic::Ordering;
    if running.swap(true, Ordering::AcqRel) {
        return false;
    }
    let spawned = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            f();
            running.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        running.store(false, Ordering::Release);
        return false;
    }
    true
}

/// Answer "Will it run?" from the stored signed DB update when it verifies and is newer than the
/// built-in DB; on any failure, from the built-in DB. A load that could not decide (a store, e.g.
/// the controller's refresh, held the lock) is tried again on its own thread, a few times one
/// second apart, so it never leaves the built-in DB for the session.
#[cfg(target_os = "macos")]
fn use_compat_db_update(ucfg: &vmmate_update::Config) {
    use vmmate_update::compatdb::Loaded;
    let app_build = vmmate_update::compatdb::app_build();
    let load = move |ucfg: &vmmate_update::Config| match vmmate_update::compatdb::try_load(
        ucfg,
        vmmate_compatdb::Db::bundled().version,
        app_build,
        vmmate_update::install::now_s(),
    ) {
        Loaded::Update(v) if vmmate_compatdb::Db::use_update(&v.db, app_build).is_ok() => false,
        Loaded::Busy => true,
        _ => {
            vmmate_compatdb::Db::use_built_in();
            false
        }
    };
    if !load(ucfg) {
        return;
    }
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let ucfg = ucfg.clone();
    spawn_one_at_a_time(&RUNNING, "compatdb-load", move || {
        for _ in 0..5 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if !load(&ucfg) {
                return;
            }
        }
    });
}

/// Why this copy never updates itself, if so: one built from the source (licensing is off there)
/// would be replaced by the official app. A local test feed (`VMMATE_UPDATE_FEED`, development builds only) still works.
#[cfg(target_os = "macos")]
fn updates_off_here(licensing: bool, local_test_feed: bool) -> Option<&'static str> {
    (!licensing && !local_test_feed).then_some("it was built from the source code")
}

/// What `feed` offers the app at `cur` on macOS `macos`: the newest version, with the older ones
/// that are updates too.
#[cfg(target_os = "macos")]
fn update_offer(
    feed: &vmmate_update::Feed,
    cur: &vmmate_update::AppVersion,
    macos: (u32, u32),
) -> Option<UpdateOffer> {
    let mut offers = feed.offers(cur, macos).map(|r| UpdateOffer {
        version: r.version.text.clone(),
        build: r.version.build,
        size: r.size,
        notes: r.notes.clone(),
        day: r.day(),
        security_fix: feed.security_fix(r, cur),
        earlier: vec![],
    });
    let mut newest = offers.next()?;
    newest.earlier = offers.collect();
    Some(newest)
}

impl CliBackend {
    pub fn new(cfg: Config) -> Self {
        let env = crate::apps::controller_env(
            std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
            &cfg.home,
        );
        // Launchers read the same set from vmmate's data folder (0600), never from themselves.
        if let Err(e) = crate::apps::write_launch_env(&cfg.home, &env) {
            eprintln!("vmmate-statusbar: the launchers' settings: {e}");
        }
        #[cfg(target_os = "macos")]
        use_compat_db_update(&vmmate_update::Config::release(&cfg.home));
        CliBackend {
            cfg,
            env,
            no_runtimes: Mutex::new(Default::default()),
            no_dlss_offer: Mutex::new(Default::default()),
            #[cfg(target_os = "macos")]
            update: Mutex::new(UpdateState::default()),
            #[cfg(target_os = "macos")]
            update_txn: Mutex::new(None),
            replacing: std::sync::RwLock::new(false),
        }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(&self.cfg.bin);
        // The same environment as the launchers' (apps::controller_env), so both reach one
        // resident controller.
        c.env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    /// `vmmate call <tool> <json>`: Ok(result) or Err(error object).
    fn call(&self, tool: &str, args: &Value) -> Result<Value, ToolError> {
        let child = {
            // held until the call is a process, which the update's stop then waits for
            let replacing = self.replacing.read().unwrap_or_else(|e| e.into_inner());
            if *replacing {
                return Err(ToolError {
                    kind: "updating".into(),
                    message: "VMMate is being updated. Try again when that has finished.".into(),
                });
            }
            self.cmd()
                .args(["call", tool, &args.to_string()])
                .stdout(Stdio::piped())
                .spawn()
        };
        let out = child
            .and_then(std::process::Child::wait_with_output)
            .map_err(|e| ToolError::spawn(&self.cfg.bin, e))?;
        parse_call_output(&out.stdout, out.status.success())
    }
}

/// `runtime_cancel` for this app's Open, not whichever install its environment is doing: another
/// app's Open can be installing there while this one waits its turn.
fn cancel_args(app: &AppRecord) -> Value {
    // the program Open starts: a store game's client (`crate::apps::launch_args`)
    let exe = app.store.as_ref().map_or(&app.exe, |s| &s.client);
    json!({"env": app.env, "exe": exe})
}

/// Whether `runtime_cancel` found a running install. A failed call (the controller was busy
/// starting, say) did not reach one either.
fn cancel_reached(r: &Result<Value, ToolError>) -> bool {
    r.as_ref().is_ok_and(|v| v["cancelled"] == true)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolError {
    pub kind: String,
    pub message: String,
}

impl ToolError {
    fn spawn(bin: &Path, e: std::io::Error) -> Self {
        ToolError {
            kind: "spawn".into(),
            message: format!("couldn't start {}: {e}", bin.display()),
        }
    }
    fn text(&self) -> String {
        format!("{}: {}", self.kind, self.message)
    }
}

/// `vmmate diagnostics --json preview`'s answer.
pub fn parse_diag_preview(v: &Value) -> Result<DiagPreview, String> {
    let listing = v["listing"]
        .as_str()
        .ok_or("vmmate diagnostics preview: no listing")?;
    Ok(DiagPreview {
        listing: listing.to_string(),
        text: v["text"].as_str().unwrap_or("").to_string(),
        items: v["items"].as_array().map_or(0, Vec::len),
        total: v["total"].as_u64().unwrap_or(0),
    })
}

/// `vmmate apps files`'s answer.
fn parse_app_files(v: &Value) -> Result<crate::backend::AppFiles, String> {
    let folder = v["ok"]["folder"]
        .as_str()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("apps files: no folder")?;
    Ok(crate::backend::AppFiles {
        folder,
        checked: v["ok"]["checked"] == true,
    })
}

/// `vmmate diagnostics --json save`'s zip: only a `.zip` inside `<home>/diagnostics` is taken
/// (the app reveals it in Finder).
pub fn parse_diag_saved(v: &Value, home: &Path) -> Result<PathBuf, String> {
    let zip = v["zip"]
        .as_str()
        .map(PathBuf::from)
        .ok_or("vmmate diagnostics save: no zip")?;
    let dir = home.join("diagnostics");
    let canon = |p: &Path| std::fs::canonicalize(p).ok();
    let inside = zip.extension().is_some_and(|e| e == "zip")
        && match (zip.parent().and_then(canon), canon(&dir)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
        && std::fs::symlink_metadata(&zip).is_ok_and(|m| m.is_file());
    if inside {
        Ok(zip)
    } else {
        Err(format!(
            "vmmate diagnostics save: unexpected path {}",
            zip.display()
        ))
    }
}

pub(crate) fn run_text(prog: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The free space VMMate needs now: all of it until setup has made its Windows base. (The app's
/// own engine is never in `<home>/engines`.)
fn disk_need(home: &Path, base: &str) -> u64 {
    if home.join("bases").join(base).is_dir() {
        DISK_RUN
    } else {
        DISK_FIRST_RUN
    }
}

/// Free bytes on the volume holding `p` (or its nearest existing ancestor).
fn free_bytes(p: &Path) -> Option<u64> {
    let mut q = p.to_path_buf();
    while !q.exists() {
        q = q.parent()?.to_path_buf();
    }
    let out = run_text("/bin/df", &["-Pk", &q.to_string_lossy()])?;
    parse_df(&out)
}

#[cfg(target_os = "macos")]
fn recover_update_with(
    journal_path: &Path,
    txn: &str,
    app: &Path,
    procs_busy: impl Fn(&Path, (u32, u64)) -> Result<Option<String>, String>,
    verify_backup: impl Fn(&Path, &vmmate_update::AppVersion) -> Result<(), String>,
    spawn: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    use vmmate_update::{
        AppVersion, Journal, State,
        install::{self, FinisherStatus},
    };
    if txn.is_empty() {
        return Err("no transaction id to recover".into());
    }
    let home = install::home_from_journal(journal_path).ok_or("no update home directory")?;
    let _home_lease = install::acquire_shared_home_lease(&home)?;
    let app_canon = std::fs::canonicalize(app).unwrap_or_else(|_| app.to_path_buf());
    let same_path = |a: &Path, b: &Path| {
        std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf())
            == std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf())
    };
    // 1. Verify matching Swapped rollback/failed journal under lock; if another finisher is
    // verifiably handling THIS transaction, return Ok(()) so app/mod.rs exits without UI/setup
    // or spawning another finisher. Never treat lock errors or mismatched holders as active.
    let (backup, from, j_app, j_dir) = {
        let _lock = install::lock_journal(journal_path)?;
        let j = match Journal::read_file(journal_path) {
            install::JournalFile::Valid(j) => j,
            install::JournalFile::Missing => {
                return Err("no usable update journal to recover".into());
            }
            install::JournalFile::Unreadable(e) => {
                return Err(format!("could not read update journal: {e}"));
            }
        };
        if j.protocol < 2
            || j.txn != txn
            || j.state != State::Swapped
            || (!j.rollback && j.failed.is_empty())
            || !same_path(&j.app, &app_canon)
        {
            return Err("update journal does not match pending rollback".into());
        }
        match install::finisher_status_for_txn(journal_path, txn)? {
            FinisherStatus::ActiveMatching => return Ok(()),
            FinisherStatus::ActiveOther => {
                return Err("another update finisher is already running".into());
            }
            FinisherStatus::Idle => {}
        }
        // Avoid a quit loop if another process still runs from the new bundle (or process
        // enumeration fails): leave the rollback owed instead of terminating.
        if let Some(why) = procs_busy(&j.app, (j.app_pid, j.app_start))? {
            return Err(why);
        }
        let from = AppVersion::parse(&j.from_version, &j.from_build.to_string())
            .ok_or("invalid rollback version in journal")?;
        (j.backup(), from, j.app, j.dir)
    };
    // 2. Verify the backup app under the release signature policy and expected `from`
    // version/build before executing its finisher binary.
    verify_backup(&backup, &from)
        .map_err(|e| format!("rollback backup failed verification: {e}"))?;
    // 3. Re-verify under the journal lock right before spawning so we never spawn a duplicate
    // finisher or act on a changed journal.
    let _lock = install::lock_journal(journal_path)?;
    let j = match Journal::read_file(journal_path) {
        install::JournalFile::Valid(j) => j,
        install::JournalFile::Missing => return Err("no usable update journal to recover".into()),
        install::JournalFile::Unreadable(e) => {
            return Err(format!("could not read update journal: {e}"));
        }
    };
    if j.protocol < 2
        || j.txn != txn
        || j.state != State::Swapped
        || (!j.rollback && j.failed.is_empty())
        || !same_path(&j.app, &j_app)
        || !same_path(&j.dir, &j_dir)
    {
        return Err("update journal changed before rollback recovery".into());
    }
    match install::finisher_status_for_txn(journal_path, txn)? {
        FinisherStatus::ActiveMatching => return Ok(()),
        FinisherStatus::ActiveOther => {
            return Err("another update finisher is already running".into());
        }
        FinisherStatus::Idle => {}
    }
    if let Some(why) = procs_busy(&j.app, (j.app_pid, j.app_start))? {
        return Err(why);
    }
    spawn(&backup)
}

#[cfg(target_os = "macos")]
fn spawn_finisher(
    backup: &Path,
    journal_path: &Path,
    log_dir: &Path,
    txn: Option<&str>,
    label: &str,
) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    let home = vmmate_update::install::home_from_journal(journal_path)
        .unwrap_or_else(|| vmmate_update::install::home_from_state_dir(log_dir));
    let _home_lease = vmmate_update::install::acquire_shared_home_lease(&home)?;
    let dir_meta =
        std::fs::symlink_metadata(log_dir).map_err(|e| format!("{}: {e}", log_dir.display()))?;
    if !dir_meta.file_type().is_dir() {
        return Err(format!("{} is not a directory", log_dir.display()));
    }
    let finisher = backup
        .join("Contents/MacOS")
        .join(vmmate_update::install::MAIN_EXE);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(log_dir.join("finish.log"))
        .map_err(|e| e.to_string())?;
    let mut c = Command::new(finisher);
    c.arg("--finish-update").arg(journal_path);
    if let Some(txn) = txn {
        c.arg(txn);
    }
    c.stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0);
    c.spawn()
        .map(|_| ())
        .map_err(|e| format!("could not start {label}: {e}"))
}

impl Backend for CliBackend {
    fn set_network_default(&self, on: bool) -> Result<(), String> {
        self.network_default(on)
    }
    fn set_nvidia_ident(&self, mode: crate::prefs::NvidiaIdent) -> Result<(), String> {
        self.call("nvidia_set", &json!({"mode": mode.word()}))
            .map(|_| ())
            .map_err(|e| e.message)
    }

    fn home(&self) -> PathBuf {
        self.cfg.home.clone()
    }
    fn cli_path(&self) -> PathBuf {
        self.cfg.bin.clone()
    }

    fn preflight(&self) -> Preflight {
        let mut issues = vec![];
        let arm = cfg!(target_arch = "aarch64")
            || run_text("/usr/sbin/sysctl", &["-n", "hw.optional.arm64"]).as_deref() == Some("1");
        if !arm {
            issues.push(Issue::NotAppleSilicon);
        }
        if let Some(v) = run_text("/usr/bin/sw_vers", &["-productVersion"])
            && version_lt(&v, MACOS_FLOOR)
        {
            issues.push(Issue::MacosTooOld {
                have: v,
                need: MACOS_FLOOR.into(),
            });
        }
        let need = disk_need(&self.cfg.home, &self.cfg.windows_base);
        if let Some(have) = free_bytes(&self.cfg.home)
            && have < need
        {
            issues.push(Issue::Disk { need, have });
        }
        Preflight {
            issues,
            // A native arm64 engine (the one vmmate.app bundles) never needs Rosetta.
            rosetta_missing: engine_needs_rosetta(&self.cfg.bin) && !Path::new(ROSETTA).exists(),
        }
    }

    fn install_rosetta(&self) -> Result<(), String> {
        // Only after the user agreed to Apple's licence in the app's confirmation.
        let st = Command::new("/usr/sbin/softwareupdate")
            .args(["--install-rosetta", "--agree-to-license"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| e.to_string())?;
        if st.success() && Path::new(ROSETTA).exists() {
            Ok(())
        } else {
            Err(format!("softwareupdate exited with {st}"))
        }
    }

    fn prepare(&self, sink: &dyn Fn(SetupEvent)) -> Result<SelfTest, Failure> {
        // First launch, all in `vmmate setup windows`: engine check (its download
        // is not published yet: an installed engine is checked, a missing one reported) →
        // base_create if missing → engine_warm → selftest.
        let mut child = self
            .cmd()
            .args([
                "setup",
                "windows",
                "--json",
                "--base",
                &self.cfg.windows_base,
            ])
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| setup_failure(ToolError::spawn(&self.cfg.bin, e)))?;
        let mut last = Value::Null;
        if let Some(out) = child.stdout.take() {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(ev) = setup_step(&v) {
                    sink(ev);
                } else if v.get("step").is_none() {
                    last = v;
                }
            }
        }
        let _ = child.wait();
        let res = parse_setup_windows(&last)?;
        if let Some(items) = last["result"]["consent_needed"].as_array() {
            for id in items.iter().filter_map(Value::as_str) {
                if let Some(c) = vmmate_store::consent::Component::from_id(id)
                    && c.offered()
                {
                    sink(SetupEvent::ConsentNeeded(c));
                }
            }
        }
        Ok(res)
    }

    fn build_vc_layer(&self) {
        let _ = self
            .cmd()
            .args(["setup", "vcrun", "--base", &self.cfg.windows_base, "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    #[cfg(target_os = "macos")]
    fn update_check(&self) -> UpdateCheck {
        let home_lease = match vmmate_update::install::acquire_shared_home_lease(&self.cfg.home) {
            Ok(l) => std::sync::Arc::new(l),
            Err(e) => return UpdateCheck::Failed(e),
        };
        let ucfg = vmmate_update::Config::release(&self.cfg.home);
        if let Some(why) = updates_off_here(vmmate_key::on(), ucfg.expect.allow_loopback_http) {
            return UpdateCheck::NotConfigured(why.into());
        }
        if let Err(e) = ucfg.configured() {
            return UpdateCheck::NotConfigured(e);
        }
        refresh_compat_db(&ucfg, std::sync::Arc::clone(&home_lease));
        let Some(app) = vmmate_update::install::running_app() else {
            return UpdateCheck::Failed("VMMate isn't running from its app".into());
        };
        let cur = match vmmate_update::AppVersion::of_bundle(&app) {
            Ok(v) => v,
            Err(e) => return UpdateCheck::Failed(e),
        };
        match vmmate_update::check(&ucfg, &cur, vmmate_update::install::now_s()) {
            Ok(vmmate_update::Check::Available { feed }) => {
                let macos = vmmate_update::sys::macos_version().unwrap_or((0, 0));
                let Some(offer) = update_offer(&feed, &cur, macos) else {
                    return UpdateCheck::UpToDate;
                };
                if let Ok(mut u) = self.update.lock() {
                    u.feed = Some(*feed);
                }
                UpdateCheck::Available(offer)
            }
            Ok(vmmate_update::Check::UpToDate { .. }) => UpdateCheck::UpToDate,
            Err(e) => UpdateCheck::Failed(e),
        }
    }

    #[cfg(target_os = "macos")]
    fn update_install(
        &self,
        force_stop: bool,
        sink: &dyn Fn(UpdateStep),
    ) -> Result<(), UpdateError> {
        use vmmate_update as up;
        let fail = UpdateError::Failed;
        let ucfg = up::Config::release(&self.cfg.home);
        let feed = self
            .update
            .lock()
            .ok()
            .and_then(|u| u.feed.clone())
            .ok_or_else(|| fail("check for updates again".into()))?;
        let app = up::install::running_app()
            .ok_or_else(|| fail("VMMate isn't running from its app".into()))?;
        up::install::can_replace(&app).map_err(fail)?;
        let cur = up::AppVersion::of_bundle(&app).map_err(fail)?;
        let macos = up::sys::macos_version().unwrap_or((0, 0));
        let offer = update_offer(&feed, &cur, macos)
            .ok_or_else(|| fail("this version is already installed".into()))?;
        // The key on disk decides, by the same rule as the offer the person saw.
        let licence = vmmate_key::current(vmmate_key::on(), &self.cfg.home)
            .map(|l| l.state(up::install::now_s()));
        let (choice, renewal) = offer.choose(licence);
        if renewal.is_some() {
            return Err(UpdateError::NeedsRenewal);
        }
        let release = feed
            .offers(&cur, macos)
            .find(|r| r.version.build == choice.build)
            .ok_or_else(|| fail("check for updates again".into()))?;
        // Hold the shared home lease across the entire install before any download, staging,
        // controller stop, or swap (nested shared lease in `up::install` is compatible).
        let _home_lease = up::install::acquire_shared_home_lease(&self.cfg.home).map_err(fail)?;
        // Live Windows apps or warm sessions: ask before anything is downloaded.
        if !force_stop
            && self
                .controller("status")
                .is_some_and(|v| v["running"] == true && v["idle"] == false)
        {
            return Err(UpdateError::AppsOpen);
        }
        sink(UpdateStep::Downloading {
            done: 0,
            total: release.size,
        });
        let dl = up::download(
            &ucfg,
            release,
            &|done, total| sink(UpdateStep::Downloading { done, total }),
            &|| false,
        )
        .map_err(fail)?;
        sink(UpdateStep::Verifying);
        let staged = up::prepare(&ucfg, &dl, release, &app);
        dl.discard();
        let staged = staged.map_err(fail)?;
        sink(UpdateStep::Stopping);
        let _replacing = Replacing::new(&self.replacing);
        if let Err(e) = self.stop_controller(force_stop, &app) {
            staged.discard();
            return Err(e);
        }
        sink(UpdateStep::Installing);
        let j = up::install(&ucfg, staged, &app, &cur, None).map_err(fail)?;
        if let Ok(mut u) = self.update.lock() {
            u.journal = Some(j);
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn update_relaunch(&self) -> Result<(), String> {
        let ucfg = vmmate_update::Config::release(&self.cfg.home);
        let j = self
            .update
            .lock()
            .ok()
            .and_then(|u| u.journal.clone())
            .ok_or("nothing was installed")?;
        if j.protocol >= 2 && j.txn.is_empty() {
            return Err("update journal has no transaction id".into());
        }
        // The finisher is the old app's own binary, now in the backup: it has run on this Mac.
        spawn_finisher(
            &j.backup(),
            &ucfg.journal_path(),
            &ucfg.state_dir,
            (j.protocol >= 2).then_some(j.txn.as_str()),
            "the relaunch",
        )
    }

    #[cfg(target_os = "macos")]
    fn update_startup(&self) -> UpdateStartup {
        use vmmate_update::install;
        let Some(app) = install::running_app() else {
            return UpdateStartup::Nothing;
        };
        let ucfg = vmmate_update::Config::release(&self.cfg.home);
        // The finisher names the journal (an app opened by LaunchServices does not inherit
        // VMMATE_HOME); only a journal.json in an `update` folder is ever read.
        let journal = std::env::var_os(install::JOURNAL_ENV)
            .map(PathBuf::from)
            .filter(|p| {
                p.is_absolute()
                    && p.file_name().is_some_and(|n| n == "journal.json")
                    && p.parent()
                        .and_then(Path::file_name)
                        .is_some_and(|n| n == "update")
            })
            .unwrap_or_else(|| ucfg.journal_path());
        let launched_txn = install::launched_txn_env();
        self.update_startup_for_app(journal, app, launched_txn.as_deref())
    }

    #[cfg(target_os = "macos")]
    fn update_beat(&self) {
        let Some((journal, txn)) = self.update_txn.lock().ok().and_then(|u| u.clone()) else {
            return;
        };
        if !txn.is_empty() {
            vmmate_update::install::beat(&journal, &txn);
        }
    }

    #[cfg(target_os = "macos")]
    fn update_commit(&self) -> bool {
        let Some((journal, txn)) = self.update_txn.lock().ok().and_then(|u| u.clone()) else {
            return false;
        };
        if txn.is_empty() {
            return false;
        }
        vmmate_update::install::commit(&journal, &txn)
    }

    #[cfg(target_os = "macos")]
    fn update_failed(&self, reason: &str) {
        let Some((journal, txn)) = self.update_txn.lock().ok().and_then(|u| u.clone()) else {
            return;
        };
        if !txn.is_empty() {
            vmmate_update::install::report_failure(&journal, &txn, reason);
        }
    }

    #[cfg(target_os = "macos")]
    fn update_recover(&self) -> Result<(), String> {
        use vmmate_update::{Config as UpConfig, install};
        let (journal_path, txn) = self
            .update_txn
            .lock()
            .ok()
            .and_then(|u| u.clone())
            .ok_or("no update journal to recover")?;
        let app = install::running_app().ok_or("VMMate isn't running from its app")?;
        let ucfg = UpConfig::release(&self.cfg.home);
        let log_dir = journal_path.parent().unwrap_or(self.cfg.home.as_path());
        let busy = std::cell::Cell::new(false);
        let recover = || {
            recover_update_with(
                &journal_path,
                &txn,
                &app,
                |app, owner| {
                    let why = install::bundle_or_owner_busy(app, owner);
                    busy.set(matches!(why, Ok(Some(_))));
                    why
                },
                |backup, from| install::check_app(backup, from, &ucfg.policy),
                |backup| {
                    spawn_finisher(
                        backup,
                        &journal_path,
                        log_dir,
                        Some(txn.as_str()),
                        "rollback finisher",
                    )
                },
            )
        };
        let r = recover();
        if r.is_err()
            && busy.get()
            && let Some(home) = install::home_from_journal(&journal_path)
        {
            // short: this holds up the start of the app
            install::end_idle_controller(&app, &home, std::time::Duration::from_secs(3));
            return recover();
        }
        r
    }

    fn install_app(
        &self,
        file: &Path,
        folder: bool,
        sink: &dyn Fn(InstallEvent),
        cancel: &Cancel,
    ) -> Result<Installed, InstallError> {
        sink(InstallEvent::Preparing);
        let mut cmd = self.cmd();
        cmd.args(["apps", "install"]).arg(file);
        if folder {
            cmd.arg("--folder");
        }
        let mut child = cmd
            .args(["--json", "--base", &self.cfg.windows_base])
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| {
                InstallError::Other(format!("couldn't start {}: {e}", self.cfg.bin.display()))
            })?;
        let pid = child.id();
        // SIGTERM: what the installer has already installed is kept, else the environment is
        // destroyed at once.
        cancel.on_cancel(move || signal(pid, "-TERM"));
        let mut last = Value::Null;
        if let Some(out) = child.stdout.take() {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(ev) = install_step(&v, false) {
                    sink(ev);
                } else if v.get("step").is_none() {
                    last = v;
                }
            }
        }
        reap(&mut child, cancel);
        install_end(&last, cancel.is_cancelled())
    }

    fn add_store(
        &self,
        store: &str,
        sink: &dyn Fn(InstallEvent),
        cancel: &Cancel,
    ) -> Result<Installed, InstallError> {
        sink(InstallEvent::Preparing);
        let mut child = self
            .cmd()
            .args([
                "store",
                "add",
                store,
                "--json",
                "--base",
                &self.cfg.windows_base,
            ])
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| {
                InstallError::Other(format!("couldn't start {}: {e}", self.cfg.bin.display()))
            })?;
        let pid = child.id();
        // SIGTERM: the controller destroys the new environment at once and keeps nothing.
        cancel.on_cancel(move || signal(pid, "-TERM"));
        let mut last = Value::Null;
        if let Some(out) = child.stdout.take() {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(ev) = install_step(&v, true) {
                    sink(ev);
                } else if v.get("step").is_none() {
                    last = v;
                }
            }
        }
        reap(&mut child, cancel);
        if cancel.is_cancelled() {
            return Err(InstallError::Cancelled);
        }
        parse_install(&last)
    }

    fn open_app(&self, app: &AppRecord) -> Result<Vec<String>, String> {
        let mut args = crate::apps::launch_args(app);
        // Unless this session knows it needs none: only a launch that asks takes the
        // environment's exclusive gate and installs what the import check finds missing.
        let none = self
            .no_runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&app.id);
        // a store game's client installs what its games need itself
        if !none && app.store.is_none() {
            args["runtimes"] = json!(true);
        }
        self.call("launch", &args)
            .map_err(|e| {
                if e.kind == "cancelled" && e.message.contains("update of its Windows files") {
                    crate::backend::OPEN_UPDATE_STOPPED.into()
                } else if e.kind == "cancelled" {
                    OPEN_CANCELLED.into()
                } else if e.kind == "needs_license" {
                    crate::backend::OPEN_NEEDS_LICENCE.into()
                } else if app.store.is_none() && already_running(&e) {
                    crate::backend::OPEN_ALREADY.into()
                } else {
                    e.message
                }
            })
            .and_then(|v| launch_result(&app.name, &v))
    }

    fn cancel_open(&self, app: &AppRecord) -> bool {
        cancel_reached(&self.call("runtime_cancel", &cancel_args(app)))
    }

    fn explain_open(&self, app: &AppRecord) -> OpenExplain {
        let no_rt = self
            .no_runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&app.id);
        let dlss_settled = app.store.is_some()
            || self
                .no_dlss_offer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&app.id)
            || vmmate_store::dlssask::get(&self.cfg.home, &app.env, &app.exe).is_some()
            || crate::prefs::nvidia_from_home(&self.cfg.home).is_some();
        if no_rt && dlss_settled {
            return OpenExplain::default();
        }
        let Ok(v) = self.call("profile_explain", &json!({"env": app.env, "exe": app.exe})) else {
            return OpenExplain::default();
        };
        let runtimes = parse_runtimes_pending(&v);
        // a search that ran out of time has not shown that it needs none: the next Open asks again
        if runtimes.is_empty() && v["runtimes_incomplete"].as_bool() != Some(true) {
            self.no_runtimes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(app.id.clone());
        }
        let dlss_offer = app.store.is_none() && parse_dlss_offer(&v);
        if !dlss_offer {
            self.no_dlss_offer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(app.id.clone());
        }
        OpenExplain {
            runtimes,
            dlss_offer,
        }
    }

    fn runtimes_pending(&self, app: &AppRecord) -> Vec<PendingRuntime> {
        self.explain_open(app).runtimes
    }

    fn app_window(&self, app: &AppRecord) -> Option<(i32, bool)> {
        // host windows only: no helper, no hold of the environment Open may want
        let v = self
            .call(
                "windows",
                &json!({"env": app.env, "host": true, "guest": false}),
            )
            .ok()?;
        window_pid(&v)
    }

    fn stop_app(&self, app: &AppRecord, force: bool) -> Result<Stopped, String> {
        let env = json!({"env": app.env});
        if !force {
            // Quit as a person would: close each top-level window (apps may save or ask).
            let w = match self.call("windows", &env) {
                Ok(w) => w,
                Err(e) if e.kind == "not_running" => return Ok(Stopped::Stopped),
                Err(e) => return Err(e.message),
            };
            let top = top_windows(&w);
            for hwnd in &top {
                let _ = self.call("close", &json!({"env": app.env, "hwnd": hwnd}));
            }
            // Hidden windows (an app that hides in the notification area when its window
            // closes, Pidgin) are asked as at log-off: only those of the app's own processes
            // (programs in its install folder), never Wine's explorer or services.
            // the folder from the controller's install record (never from the list, which
            // anything that can write the person's files could change)
            let ended = match crate::apps::record_exe(&self.cfg.home, app)
                .as_deref()
                .and_then(app_folder)
            {
                Some(folder) => {
                    self.call("end_session", &json!({"env": app.env, "folder": folder}))
                }
                None => Err(ToolError {
                    kind: "no_folder".into(),
                    message: "the app's folder is not its own".into(),
                }),
            };
            let t0 = std::time::Instant::now();
            let note = |how: &str| {
                eprintln!(
                    "vmmate-statusbar: quit {:?}: closed {} window(s), end_session {}, {how} after {} ms",
                    app.name,
                    top.len(),
                    match &ended {
                        Ok(v) => v.to_string(),
                        Err(e) => format!("unavailable ({})", e.kind),
                    },
                    t0.elapsed().as_millis()
                )
            };
            while t0.elapsed() < STOP_GRACE {
                // an unanswered status proves nothing
                let gone = self
                    .call("status", &env)
                    .is_ok_and(|st| !unstopped_envs(&st).iter().any(|e| e == &app.env));
                if gone {
                    note("quit by itself");
                    return Ok(Stopped::Stopped);
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            // Still open (a "Save changes?" question, or background processes left): Quit never
            // kills it by itself. The person answers it, or chooses Force Quit (confirmed).
            let outcome = match self.call("status", &env) {
                Ok(st) => stop_status(&st, &app.env),
                Err(_) => Stopped::Asking,
            };
            match &outcome {
                Stopped::Stopped => note("quit by itself"),
                Stopped::Background(_) => note("still running in background"),
                Stopped::Asking => note("still open"),
            }
            return Ok(outcome);
        }
        // Force Quit, confirmed by the person.
        self.call("stop", &env)
            .map(|_| Stopped::Stopped)
            .map_err(|e| e.message)
    }

    fn remove_app(&self, app: &AppRecord) -> Result<(), String> {
        let env = json!({"env": app.env});
        let _ = self.call("stop", &env);
        match self.call("env_destroy", &env) {
            Ok(_) => Ok(()),
            Err(e) if e.kind == "not_found" => Ok(()),
            Err(e) => Err(e.message),
        }
    }

    fn running_envs(&self) -> Option<Vec<String>> {
        self.call("status", &json!({})).ok().map(|v| live_envs(&v))
    }

    fn background_envs(&self) -> Option<Vec<String>> {
        self.call("status", &json!({}))
            .ok()
            .map(|v| background_envs(&v))
    }

    fn poll_envs(&self) -> (Option<Vec<String>>, Option<Vec<String>>) {
        match self.call("status", &json!({})) {
            Ok(v) => (Some(live_envs(&v)), Some(background_envs(&v))),
            Err(_) => (None, None),
        }
    }

    fn unstopped_envs(&self) -> Option<Vec<String>> {
        self.call("status", &json!({}))
            .ok()
            .map(|v| unstopped_envs(&v))
    }

    fn base_refresh(&self) -> Option<crate::backend::BaseRefresh> {
        // the controller's progress record (VMMate baserefresh::STATUS), a small file
        let p = self.cfg.home.join("state/base-autorefresh.json");
        let m = std::fs::symlink_metadata(&p).ok()?;
        if !m.is_file() || m.len() > 64 << 10 {
            return None;
        }
        parse_base_refresh(&std::fs::read(&p).ok()?, pid_alive)
    }

    fn crash_notice(&self, env: &str) -> Option<CrashNotice> {
        let v = self.call("status", &json!({"env": env})).ok()?;
        parse_crash_notice(&v, env)
    }

    fn app_files(&self, app: &AppRecord) -> Result<crate::backend::AppFiles, String> {
        let out = self
            .cmd()
            .args(["apps", "files", "--home"])
            .arg(&self.cfg.home)
            .arg(&app.id)
            .stdout(Stdio::piped())
            .output()
            .map_err(|e| e.to_string())?;
        let v = parse_call_output(&out.stdout, out.status.success()).map_err(|e| e.text())?;
        parse_app_files(&v)
    }

    fn diag_preview(&self) -> Result<DiagPreview, String> {
        let v = self.diagnostics_cli("preview")?;
        parse_diag_preview(&v)
    }

    fn diag_save(&self) -> Result<PathBuf, String> {
        let v = self.diagnostics_cli("save")?;
        parse_diag_saved(&v, &self.cfg.home)
    }

    fn store_games(&self) -> Result<crate::backend::StoreScan, String> {
        let v = self.macsteam_cli(&["games"]).map_err(|e| e.1)?;
        parse_store_games(&v)
    }

    fn mac_steam(&self, args: &[&str]) -> Result<Value, crate::backend::MacSteamError> {
        self.macsteam_cli(args)
    }

    fn agent_requests(&self) -> Result<Vec<crate::agentask::AgentRequest>, String> {
        let out = self
            .cmd()
            .args(["share", "requests", "--json"])
            .stdout(Stdio::piped())
            .output()
            .map_err(|e| ToolError::spawn(&self.cfg.bin, e).message)?;
        crate::agentask::parse_requests(&out.stdout, out.status.success())
    }

    fn answer_agent_request(
        &self,
        id: &str,
        allow: bool,
    ) -> Result<(), crate::agentask::AnswerError> {
        if !crate::agentask::valid_request_id(id) {
            return Err(crate::agentask::AnswerError::Failed(
                "invalid request id".into(),
            ));
        }
        let decision = if allow { "allow" } else { "deny" };
        let out = self
            .cmd()
            .args(["share", "answer", id, decision, "--json"])
            .stdout(Stdio::piped())
            .output()
            .map_err(|e| {
                crate::agentask::AnswerError::Failed(ToolError::spawn(&self.cfg.bin, e).message)
            })?;
        crate::agentask::parse_answer(&out.stdout, out.status.success())
    }

    fn agent_internet_status(&self) -> Result<bool, String> {
        let out = self
            .cmd()
            .args(["share", "agent-internet", "status", "--json"])
            .stdout(Stdio::piped())
            .output()
            .map_err(|e| ToolError::spawn(&self.cfg.bin, e).message)?;
        crate::agentask::parse_agent_internet(&out.stdout, out.status.success())
    }

    fn set_agent_internet(&self, on: bool) -> Result<bool, String> {
        let mode = if on { "on" } else { "off" };
        let out = self
            .cmd()
            .args(["share", "agent-internet", mode, "--json"])
            .stdout(Stdio::piped())
            .output()
            .map_err(|e| ToolError::spawn(&self.cfg.bin, e).message)?;
        crate::agentask::parse_agent_internet(&out.stdout, out.status.success())
    }

    #[cfg(not(target_os = "macos"))]
    fn update_check(&self) -> UpdateCheck {
        UpdateCheck::NotConfigured("updates need macOS".into())
    }
    #[cfg(not(target_os = "macos"))]
    fn update_install(&self, _: bool, _: &dyn Fn(UpdateStep)) -> Result<(), UpdateError> {
        Err(UpdateError::Failed("updates need macOS".into()))
    }
    #[cfg(not(target_os = "macos"))]
    fn update_relaunch(&self) -> Result<(), String> {
        Err("updates need macOS".into())
    }
    #[cfg(not(target_os = "macos"))]
    fn update_startup(&self) -> UpdateStartup {
        UpdateStartup::Nothing
    }
}

/// How long a quit request may take before vmmate looks again (a question, or stops).
const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(8);

impl CliBackend {
    /// Setup admission gate at the bundled startup boundary: once journal transaction handling
    /// yields `Nothing`, reject a positively mismatched executing image (`Ok(false)`) against the
    /// current regular installed executable at `app`, independent of journal presence or version.
    /// Unverifiable/uncertain reads (`Err`) preserve `Nothing`.
    #[cfg(target_os = "macos")]
    fn admit_bundled_startup(app: &Path, outcome: UpdateStartup) -> UpdateStartup {
        if outcome == UpdateStartup::Nothing
            && matches!(
                vmmate_update::install::running_image_matches_installed_bundle(app),
                Ok(false)
            )
        {
            UpdateStartup::Superseded
        } else {
            outcome
        }
    }

    #[cfg(target_os = "macos")]
    fn update_startup_for_app(
        &self,
        journal: PathBuf,
        app: PathBuf,
        launched_txn: Option<&str>,
    ) -> UpdateStartup {
        use vmmate_update::install;
        if journal.symlink_metadata().is_err() {
            let outcome = Self::admit_bundled_startup(&app, UpdateStartup::Nothing);
            if outcome != UpdateStartup::Superseded {
                let _ = std::thread::Builder::new()
                    .name("update-cleanup".into())
                    .spawn(move || install::cleanup_stale(&app, &journal));
            }
            return outcome;
        }
        let Ok(own) = vmmate_update::AppVersion::of_bundle(&app) else {
            return Self::admit_bundled_startup(&app, UpdateStartup::Nothing);
        };
        self.update_startup_for_bundle(journal, app, &own, launched_txn)
    }

    #[cfg(target_os = "macos")]
    fn update_startup_for_bundle(
        &self,
        journal: PathBuf,
        app: PathBuf,
        own: &vmmate_update::AppVersion,
        launched_txn: Option<&str>,
    ) -> UpdateStartup {
        use vmmate_update::install;
        let outcome = match install::begin(&journal, &app, own, launched_txn) {
            vmmate_update::Startup::Nothing => UpdateStartup::Nothing,
            vmmate_update::Startup::Updated { from, to } => UpdateStartup::Updated { from, to },
            vmmate_update::Startup::Pending {
                from,
                to,
                txn,
                registered,
            } => {
                if let Ok(mut u) = self.update_txn.lock() {
                    *u = Some((journal.clone(), txn.clone()));
                }
                if registered {
                    install::spawn_rollback_watcher(journal, app.clone(), txn);
                }
                UpdateStartup::Pending { from, to }
            }
            vmmate_update::Startup::Recover { txn } => {
                if let Ok(mut u) = self.update_txn.lock() {
                    *u = Some((journal, txn));
                }
                UpdateStartup::Recover
            }
            vmmate_update::Startup::RolledBack { version, reason } => {
                UpdateStartup::RolledBack { version, reason }
            }
            vmmate_update::Startup::Superseded => UpdateStartup::Superseded,
        };
        Self::admit_bundled_startup(&app, outcome)
    }

    /// `network_set` without an environment: the person's default for new environments.
    pub fn network_default(&self, on: bool) -> Result<(), String> {
        self.call("network_set", &serde_json::json!({"internet": on}))
            .map(|_| ())
            .map_err(|e| e.message)
    }

    /// `vmmate diagnostics --json <what>` of this data home, as JSON (never uploads anything).
    fn diagnostics_cli(&self, what: &str) -> Result<Value, String> {
        let out = self
            .cmd()
            .args(["diagnostics", "--json", what])
            .stdout(Stdio::piped())
            .output()
            .map_err(|e| ToolError::spawn(&self.cfg.bin, e).message)?;
        let v: Value = serde_json::from_slice(&out.stdout)
            .map_err(|_| format!("vmmate diagnostics {what} gave no answer"))?;
        match v.get("error").and_then(Value::as_str) {
            Some(e) => Err(e.to_string()),
            None if !out.status.success() => Err(format!("vmmate diagnostics {what} failed")),
            None => Ok(v),
        }
    }

    /// `vmmate macsteam <args> --home <home>` (block LS2): its `ok` value, or (kind, message).
    fn macsteam_cli(&self, args: &[&str]) -> Result<Value, crate::backend::MacSteamError> {
        let out = self
            .cmd()
            .arg("macsteam")
            .args(args)
            .arg("--home")
            .arg(&self.cfg.home)
            .stdout(Stdio::piped())
            .output()
            .map_err(|e| ("io".to_string(), ToolError::spawn(&self.cfg.bin, e).message))?;
        parse_macsteam_output(&out.stdout)
    }

    /// `vmmate controller status|stop` of this data home, as JSON.
    fn controller(&self, what: &str) -> Option<Value> {
        let out = self
            .cmd()
            .args(["controller", what])
            .stdout(Stdio::piped())
            .output()
            .ok()?;
        serde_json::from_slice(&out.stdout).ok()
    }

    /// Stop the resident controller (with `force` also its live apps and warm sessions), then
    /// wait until nothing else runs from the app (an agent's `vmmate mcp`, an engine process).
    #[cfg(target_os = "macos")]
    fn stop_controller(&self, force: bool, app: &Path) -> Result<(), UpdateError> {
        stop_and_wait(
            force,
            std::time::Duration::from_secs(30),
            |force| {
                let mut c = self.cmd();
                c.args(["controller", "stop"]);
                if force {
                    c.arg("--force");
                }
                c.stdout(Stdio::piped())
                    .output()
                    .ok()
                    .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
                    .is_some_and(|v| v.get("refused").is_some())
            },
            || self.controller("status"),
            || vmmate_update::install::bundle_processes_checked(app),
        )
    }
}

/// [`CliBackend::stop_controller`]: `stop` answers whether it was refused. A controller that
/// somebody starts meanwhile is asked too, without force, as soon as it is idle.
#[cfg(target_os = "macos")]
fn stop_and_wait(
    force: bool,
    limit: std::time::Duration,
    mut stop: impl FnMut(bool) -> bool,
    mut status: impl FnMut() -> Option<Value>,
    mut others: impl FnMut() -> Result<Vec<(i32, PathBuf)>, String>,
) -> Result<(), UpdateError> {
    use std::time::{Duration, Instant};
    if stop(force) {
        return Err(UpdateError::AppsOpen);
    }
    let t0 = Instant::now();
    let mut asked = t0;
    loop {
        let running = status().filter(|v| v["running"] == true);
        let left = others();
        if running.is_none() && matches!(&left, Ok(v) if v.is_empty()) {
            return Ok(());
        }
        if t0.elapsed() > limit {
            return Err(UpdateError::Failed(match left {
                Ok(v) => still_running(&v, is_agent),
                Err(e) => format!("could not check running VMMate processes ({e}); try again"),
            }));
        }
        if running.is_some_and(|v| v["idle"] == true) && asked.elapsed() >= Duration::from_secs(1) {
            stop(false);
            asked = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Why an update can't replace the app yet. The other `vmmate` processes are VMMate's own: the
/// controller and the helpers of a Windows program.
#[cfg(target_os = "macos")]
fn still_running(left: &[(i32, PathBuf)], is_agent: impl Fn(i32) -> bool) -> String {
    let mut agent = false;
    for (pid, p) in left {
        eprintln!(
            "vmmate-statusbar: the update waited for {pid} {}",
            p.display()
        );
        agent |= p
            .file_name()
            .is_some_and(|n| n == vmmate_update::install::CONTROLLER_EXE)
            && is_agent(*pid);
    }
    if agent {
        "An AI agent is still using VMMate. Close its session, then try again".into()
    } else {
        "VMMate hasn’t finished closing everything. Wait a moment, then try again".into()
    }
}

/// Whether `pid` is an agent's `vmmate mcp`.
#[cfg(target_os = "macos")]
fn is_agent(pid: i32) -> bool {
    Command::new("/bin/ps")
        .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .any(|w| w == "mcp")
        })
}

/// Wait for our child after its output ended. The cancel hook (it signals the child's pid) is
/// cleared first, so a pid reused once the child is reaped never gets a SIGTERM; a cancel that
/// comes while it still runs signals it here, before the reap (an unreaped child keeps its pid).
fn reap(child: &mut std::process::Child, cancel: &Cancel) -> Option<std::process::ExitStatus> {
    cancel.clear_hook();
    let pid = child.id();
    let mut signalled = false;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st),
            Err(_) => return None,
            Ok(None) => {}
        }
        if cancel.is_cancelled() && !signalled {
            signal(pid, "-TERM");
            signalled = true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// A signal to our own child (only ever a pid this process spawned).
fn signal(pid: u32, sig: &str) {
    let _ = Command::new("/bin/kill")
        .args([sig, &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Whether the engine the controller will use runs under Rosetta: `VMMATE_WINE_APP`, else the
/// engine bundled next to the controller (`../SharedSupport/engine`, the controller's own
/// default), judged by its manifest's `"arch"`. No engine found: the Rosetta engine download
/// (unpublished) is what setup would install, so yes.
fn engine_needs_rosetta(bin: &Path) -> bool {
    let engine = std::env::var_os("VMMATE_WINE_APP")
        .map(PathBuf::from)
        .or_else(|| {
            std::fs::canonicalize(bin)
                .ok()
                .and_then(|b| b.parent().map(|d| d.join("../SharedSupport/engine")))
        });
    let manifest = engine.and_then(|e| {
        std::fs::read_to_string(e.join("Contents/Resources/vmmate-engine.json")).ok()
    });
    manifest_needs_rosetta(manifest.as_deref())
}

// ---- pure parsing (the merge-time alignment surface) ----

/// An engine manifest's `"arch"`: `arm64` is native; anything else (x86_64, the default) or no
/// manifest needs Rosetta.
pub fn manifest_needs_rosetta(manifest: Option<&str>) -> bool {
    let arch = manifest
        .and_then(|m| serde_json::from_str::<Value>(m).ok())
        .and_then(|v| v.get("arch").and_then(Value::as_str).map(str::to_string));
    arch.as_deref() != Some("arm64")
}

pub fn parse_df(out: &str) -> Option<u64> {
    let line = out.lines().nth(1)?;
    let avail: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
    Some(avail * 1024)
}

/// "13.6.1" < "14.0"
pub fn version_lt(have: &str, need: &str) -> bool {
    let p = |s: &str| -> Vec<u64> { s.split('.').map(|x| x.parse().unwrap_or(0)).collect() };
    let (a, b) = (p(have), p(need));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return x < y;
        }
    }
    false
}

/// `vmmate apps install` progress → the install screen's steps. `store`: the lines of
/// `vmmate store add <store>` (block LS1), whose steps have the store's own labels; an
/// `apps install` never maps a step to them.
pub fn install_step(v: &Value, store: bool) -> Option<InstallEvent> {
    Some(match (v.get("step")?.as_str()?, store) {
        ("environment" | "copying", _) => InstallEvent::Preparing,
        ("installer_open", _) => InstallEvent::InstallerOpen,
        ("finding" | "icons", _) => InstallEvent::Finding,
        ("fetching" | "fetched", true) => InstallEvent::Downloading,
        ("installing" | "settings", true) => InstallEvent::SettingUp,
        ("first_run" | "updating" | "sign_in" | "signed_in", true) => InstallEvent::FirstStart,
        _ => return None,
    })
}

/// The notices of a launch's runtime plan (`runtimes.notices`: "vmmate installed DirectX 9 runtime
/// (Microsoft license)"; `runtimes.after_quit`: "VMMate installs …",
/// bounded to 300 characters) and a finished mended/repaired Windows update
/// (`windows_update.notice`): each bounded with no control characters; anything else is dropped.
pub fn launch_notices(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v["runtimes"]["notices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|n| n.starts_with("VMMate installed ") && n.chars().count() <= 160)
        .filter(|n| !n.chars().any(char::is_control))
        .take(4)
        .map(str::to_string)
        .collect();
    if let Some(n) = v["runtimes"]["after_quit"]
        .as_str()
        .filter(|n| n.starts_with("VMMate installs ") && n.chars().count() <= 300)
        .filter(|n| !n.chars().any(char::is_control))
    {
        out.push(n.to_string());
    }
    if let Some(n) = v["windows_update"]["notice"]
        .as_str()
        .filter(|n| n.starts_with("VMMate ") && n.chars().count() <= 160)
        .filter(|n| !n.chars().any(char::is_control))
    {
        out.push(n.to_string());
    }
    out
}

/// `profile_explain`'s `windows_update` (first when true), then `runtimes_pending`, then
/// `runtimes_unavailable` (at most 8 each; ids and names bounded: the controller's output, shown
/// in a menu row).
pub fn parse_runtimes_pending(v: &Value) -> Vec<PendingRuntime> {
    let short = |s: &str| s.chars().take(120).collect::<String>();
    let mut out = Vec::new();
    if v["windows_update"].as_bool() == Some(true) {
        out.push(PendingRuntime {
            id: crate::backend::WINDOWS_UPDATE_ID.into(),
            app: "Windows files".into(),
            bytes: None,
            unavailable: false,
            not_now: false,
        });
    }
    let list = |key: &'static str, unavailable: bool| {
        v[key]
            .as_array()
            .into_iter()
            .flatten()
            .take(8)
            .filter_map(move |r| {
                let not_offered = r["consent"].as_str() == Some("not-offered");
                Some(PendingRuntime {
                    id: short(r["runtime"].as_str()?),
                    app: short(r["app"].as_str().unwrap_or("")),
                    bytes: r["bytes"].as_u64(),
                    unavailable: unavailable || not_offered,
                    not_now: !unavailable && r["consent"].as_str() == Some("not-now"),
                })
            })
    };
    out.extend(list("runtimes_pending", false));
    out.extend(list("runtimes_unavailable", true));
    out
}

/// Whether `profile_explain` says this game qualifies for the first-launch DLSS question.
pub fn parse_dlss_offer(v: &Value) -> bool {
    v["dlss_offer"].as_bool() == Some(true)
}

/// `vmmate apps install`'s last line: the apps it added, or why not.
/// A `vmmate macsteam` command's output line: `{"ok": ...}` or `{"error": {"kind", "message"}}`.
pub fn parse_macsteam_output(stdout: &[u8]) -> Result<Value, crate::backend::MacSteamError> {
    let v: Value = serde_json::from_slice(stdout).map_err(|_| {
        (
            "io".to_string(),
            "vmmate macsteam gave no answer".to_string(),
        )
    })?;
    if let Some(ok) = v.get("ok") {
        return Ok(ok.clone());
    }
    let e = &v["error"];
    Err((
        e["kind"].as_str().unwrap_or("io").to_string(),
        e["message"]
            .as_str()
            .unwrap_or("vmmate macsteam failed")
            .to_string(),
    ))
}

/// `vmmate macsteam games`'s `ok` value: `{"scanned": [env], "games": [Game]}`.
pub fn parse_store_games(v: &Value) -> Result<crate::backend::StoreScan, String> {
    let scanned = serde_json::from_value(v["scanned"].clone()).map_err(|e| e.to_string())?;
    let games = serde_json::from_value(v["games"].clone()).map_err(|e| e.to_string())?;
    Ok((scanned, games))
}

pub fn parse_install(v: &Value) -> Result<Installed, InstallError> {
    if let Some(r) = v.get("result") {
        let env = r["env"].as_str().unwrap_or_default().to_string();
        let apps: Vec<AppRecord> = r["apps"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(i, a)| {
                Some(AppRecord {
                    id: format!("{env}-{i}"),
                    name: crate::apps::plain_name(a["name"].as_str()?, a["exe"].as_str()?),
                    env: env.clone(),
                    exe: a["exe"].as_str()?.to_string(),
                    icon: a["icon"].as_str().map(PathBuf::from),
                    launcher: None,
                    anticheat: a["anticheat"]
                        .as_str()
                        .map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect())
                        .filter(|s: &String| !s.trim().is_empty()),
                    supported: a["supported"].as_bool().unwrap_or(true),
                    store: None,
                })
            })
            .collect();
        if env.is_empty() || apps.is_empty() {
            return Err(InstallError::NothingInstalled);
        }
        return Ok(Installed {
            apps,
            program: r["kind"] == "program",
            signed_in: r["first_run"]["reached"] == "home",
        });
    }
    let e = &v["error"];
    let msg = e["message"].as_str().unwrap_or_default().to_string();
    Err(match e["kind"].as_str() {
        Some("not_supported") => InstallError::NotSupported(msg),
        Some("nothing_installed") => InstallError::NothingInstalled,
        Some("installer_failed") => InstallError::InstallerFailed(msg),
        Some("cancelled") => InstallError::Cancelled,
        Some("needs_license") => InstallError::NeedsLicence,
        Some(k) => InstallError::Other(format!("{k}: {msg}")),
        None => InstallError::Other("VMMate stopped without an answer".into()),
    })
}

/// The end of `vmmate apps install`: a cancel that came after the installer had installed
/// something keeps the app, so it is shown at once. After a cancel nothing is opened.
pub fn install_end(last: &Value, cancelled: bool) -> Result<Installed, InstallError> {
    if !cancelled {
        return parse_install(last);
    }
    if last.get("result").is_none() {
        return Err(InstallError::Cancelled);
    }
    parse_install(last).map(|i| Installed {
        program: false,
        ..i
    })
}

/// `status`'s `crash_notice` for environment `env` (the controller's decision; crates/vmmate
/// crashnotice.rs). Text is cut to what a notification shows; control characters go.
pub fn parse_crash_notice(v: &Value, env: &str) -> Option<CrashNotice> {
    let clean = |s: &str, max: usize| -> String {
        s.chars().filter(|c| !c.is_control()).take(max).collect()
    };
    let n = v["status"]
        .as_array()?
        .iter()
        .find(|s| s["env"].as_str() == Some(env))?
        .get("crash_notice")?;
    let run = clean(n["run"].as_str()?, 80);
    let details = clean(n["details"].as_str()?, 400);
    if run.is_empty() || details.is_empty() {
        return None;
    }
    Some(CrashNotice {
        run,
        program: clean(n["program"].as_str().unwrap_or(""), 80),
        details,
        at_ms: n["at_ms"].as_u64().unwrap_or(0),
    })
}

/// The environments `status` lists with a live app.
/// The controller's base refresh record: Some while it says "running" and its process lives
/// (a refresh that died leaves "running" behind).
pub fn parse_base_refresh(
    bytes: &[u8],
    alive: impl Fn(u32) -> bool,
) -> Option<crate::backend::BaseRefresh> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    if v["state"] != "running" {
        return None;
    }
    let pid = u32::try_from(v["pid"].as_u64()?).ok()?;
    if !alive(pid) {
        return None;
    }
    Some(crate::backend::BaseRefresh {
        base: v["base"].as_str().unwrap_or("").to_string(),
        done: v["done"].as_u64().unwrap_or(0),
        total: v["total"].as_u64().unwrap_or(0),
    })
}

fn pid_alive(pid: u32) -> bool {
    let Ok(p) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 sends nothing; it only asks whether the process exists.
    p > 0
        && (unsafe { libc::kill(p, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

fn envs_in_states(v: &Value, states: &[&str]) -> Vec<String> {
    v["status"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["state"].as_str().is_some_and(|st| states.contains(&st)))
        .filter_map(|s| s["env"].as_str().map(str::to_string))
        .collect()
}

pub fn live_envs(v: &Value) -> Vec<String> {
    envs_in_states(v, &["running", "spawning", "created"])
}

pub fn background_envs(v: &Value) -> Vec<String> {
    envs_in_states(v, &["background"])
}

pub fn unstopped_envs(v: &Value) -> Vec<String> {
    envs_in_states(v, &["running", "spawning", "created", "background"])
}

/// Interpret a `launch` answer for [`Backend::open_app`]: `"starter_ended"` is an error
/// carrying the starter's exit message (followed by any launch notices), while normal launches
/// return their notices.
pub fn launch_result(name: &str, v: &Value) -> Result<Vec<String>, String> {
    if v.get("state").and_then(Value::as_str) == Some("starter_ended") {
        let mut msg = if let Some(code) = v.pointer("/starter/exit_code").and_then(Value::as_i64) {
            crate::copy::app_starter_ended(name, code)
        } else {
            v.pointer("/starter/note")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("the starter ended without showing a window")
                .to_string()
        };
        for n in launch_notices(v) {
            msg.push('\n');
            msg.push_str(&n);
        }
        return Err(msg);
    }
    Ok(launch_notices(v))
}

/// Interpret a `status` answer for `env` after `STOP_GRACE` in graceful Quit:
/// `Stopped::Stopped` when `env` is in neither live nor background, `Stopped::Background(names)`
/// when its state is `"background"` (program file names from `starter.running` and
/// `starter.unclear`), else `Stopped::Asking`.
pub fn stop_status(v: &Value, env: &str) -> Stopped {
    if !unstopped_envs(v).iter().any(|e| e == env) {
        return Stopped::Stopped;
    }
    let Some(entry) = v["status"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["env"].as_str() == Some(env))
    else {
        return Stopped::Asking;
    };
    if entry["state"].as_str() != Some("background") {
        return Stopped::Asking;
    }
    let mut names = Vec::new();
    for key in ["running", "unclear"] {
        for item in entry["starter"][key].as_array().into_iter().flatten() {
            if let Some(p) = item["program"].as_str()
                && let Some(name) = program_file_name(p)
                && !names.iter().any(|n: &String| n.eq_ignore_ascii_case(name))
            {
                names.push(name.to_string());
            }
        }
    }
    Stopped::Background(names)
}

fn program_file_name(path: &str) -> Option<&str> {
    let name = path
        .trim()
        .trim_matches('"')
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .trim();
    (!name.is_empty()).then_some(name)
}

/// Top-level windows of a `windows` result (dialogs with an owner are closed with it).
pub fn top_windows(v: &Value) -> Vec<i64> {
    v["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| w.get("parent").is_none_or(|p| p.is_null() || p == 0))
        .filter_map(|w| w["hwnd"].as_i64())
        .collect()
}

/// `launch` was refused because a program of this environment runs already (the controller's
/// `busy_with_app`), not for any of the other reasons to be busy.
fn already_running(e: &ToolError) -> bool {
    e.kind == "busy" && e.message.contains(" already has a running app (")
}

/// The process showing one of an environment's Mac windows (`windows` with host: true), and whether
/// that window is on screen; else it is minimized, in another space or never shown.
pub fn window_pid(v: &Value) -> Option<(i32, bool)> {
    let ws = v.get("host_windows")?.as_array()?;
    ws.iter()
        .find(|w| w["onscreen"] == true)
        .or_else(|| ws.first())
        .and_then(|w| {
            let pid = i32::try_from(w["pid"].as_i64()?).ok()?;
            (pid > 0).then_some((pid, w["onscreen"] == true))
        })
}

/// The install folder of an app's program (`C:\\Program Files\\7-Zip\\7zFM.exe` ->
/// `C:\\Program Files\\7-Zip`), when it is two levels deep at least (the controller refuses
/// shared roots and Windows' own folders too).
pub fn app_folder(exe: &str) -> Option<String> {
    let (dir, _) = exe.trim().rsplit_once('\\')?;
    let parts = dir.split('\\').filter(|p| !p.is_empty()).count();
    let lower = dir.to_ascii_lowercase();
    (parts >= 3 && lower.starts_with("c:\\") && !lower.starts_with("c:\\windows"))
        .then(|| dir.to_string())
}

fn tool_error(e: &Value) -> ToolError {
    ToolError {
        kind: e
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .into(),
        message: e
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
    }
}

/// `vmmate call` prints the result JSON, or `{"error": {...}}` with exit status 1.
pub fn parse_call_output(stdout: &[u8], ok: bool) -> Result<Value, ToolError> {
    let v: Value = serde_json::from_slice(stdout).map_err(|_| ToolError {
        kind: "output".into(),
        message: String::from_utf8_lossy(stdout).chars().take(400).collect(),
    })?;
    match v.get("error") {
        Some(e) if !ok || v.as_object().is_some_and(|o| o.len() == 1) => Err(tool_error(e)),
        _ => Ok(v),
    }
}

/// An MCP `tools/call` response: `structuredContent`, or its `error` when `isError`.
pub fn parse_tool_result(v: &Value) -> Result<Value, ToolError> {
    if let Some(e) = v.get("error") {
        return Err(tool_error(e));
    }
    let r = &v["result"];
    let sc = r.get("structuredContent").cloned().unwrap_or(Value::Null);
    if r.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(tool_error(sc.get("error").unwrap_or(&sc)));
    }
    Ok(sc)
}

fn setup_failure(e: ToolError) -> Failure {
    let kind = match e.kind.as_str() {
        "engine_missing" | "download_failed" => FailureKind::DownloadFailed,
        "engine_blocked" => FailureKind::EngineBlocked,
        "sandbox_unavailable" => FailureKind::Sandbox,
        _ => FailureKind::Unexpected,
    };
    Failure::new(kind, e.text())
}

/// `vmmate setup windows` progress → 2A rows ("Checking download", "Preparing", "Self-test").
pub fn setup_step(v: &Value) -> Option<SetupEvent> {
    Some(match v.get("step")?.as_str()? {
        "checking" => SetupEvent::Checking,
        "preparing" => SetupEvent::Preparing,
        "selftest" => SetupEvent::SelfTest,
        _ => return None,
    })
}

/// `vmmate setup windows`' final line → the self-test verdict, or a setup failure.
pub fn parse_setup_windows(v: &Value) -> Result<SelfTest, Failure> {
    if let Some(e) = v.get("error") {
        return Err(setup_failure(tool_error(e)));
    }
    let r = v.get("result").ok_or_else(|| {
        Failure::new(
            FailureKind::Unexpected,
            "vmmate setup windows ended without a result",
        )
    })?;
    Ok(SelfTest {
        passed: r["passed"].as_bool().unwrap_or(false),
        diagnostics: r["selftest"].to_string(),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_background_job_runs_one_at_a_time() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static RUNNING: AtomicBool = AtomicBool::new(false);
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        assert!(super::spawn_one_at_a_time(&RUNNING, "t1", move || {
            let _ = go_rx.recv();
            let _ = done_tx.send(());
        }));
        // still running: a second one is not started (and returns at once)
        assert!(!super::spawn_one_at_a_time(
            &RUNNING,
            "t2",
            || unreachable!()
        ));
        go_tx.send(()).unwrap();
        done_rx.recv().unwrap();
        let t0 = std::time::Instant::now();
        while RUNNING.load(Ordering::Acquire) && t0.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::yield_now();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(super::spawn_one_at_a_time(&RUNNING, "t3", move || {
            let _ = tx.send(3);
        }));
        assert_eq!(rx.recv().unwrap(), 3);
    }

    #[test]
    fn cancel_names_the_app_not_only_its_environment() {
        let app = crate::apps::parse_list(
            r#"{"apps":[{"id":"x","name":"n","env":"e","exe":"C:\\\\a.exe"}]}"#,
        )
        .remove(0);
        let args = super::cancel_args(&app);
        assert_eq!(args["env"], "e");
        assert_eq!(args["exe"], "C:\\\\a.exe");
    }

    #[test]
    fn cancel_of_a_store_game_names_the_client_its_open_starts() {
        let app = crate::apps::parse_list(
            r#"{"apps":[{"id":"x","name":"n","env":"e","exe":"C:\\g.exe","store":{"client":"C:\\Steam\\steam.exe","appid":7}}]}"#,
        )
        .remove(0);
        assert_eq!(
            super::cancel_args(&app)["exe"],
            crate::apps::launch_args(&app)["exe"]
        );
        assert_eq!(super::cancel_args(&app)["exe"], "C:\\Steam\\steam.exe");
    }

    use super::*;

    #[test]
    fn end_session_names_the_apps_own_folder() {
        assert_eq!(
            app_folder("C:\\Program Files (x86)\\Pidgin\\pidgin.exe").as_deref(),
            Some("C:\\Program Files (x86)\\Pidgin")
        );
        assert_eq!(
            app_folder("C:\\vmmate\\install\\putty.exe").as_deref(),
            Some("C:\\vmmate\\install")
        );
        assert_eq!(app_folder("C:\\Program Files\\x.exe"), None);
        assert_eq!(app_folder("C:\\windows\\system32\\notepad.exe"), None);
        assert_eq!(app_folder("putty.exe"), None);
    }

    #[test]
    fn reaping_clears_the_cancel_hook_first() {
        let c = Cancel::new();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h2 = hits.clone();
        c.on_cancel(move || {
            h2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        assert!(reap(&mut child, &c).is_some_and(|s| s.success()));
        // a cancel after the reap runs no hook (the pid may belong to another process now)
        c.cancel();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn rosetta_only_for_non_native_engines() {
        assert!(!manifest_needs_rosetta(Some(
            r#"{"name":"wine-arm64x-wow-dev-pkg","arch":"arm64"}"#
        )));
        assert!(manifest_needs_rosetta(Some(
            r#"{"name":"wine-cx26.3-vmm6","arch":"x86_64"}"#
        )));
        assert!(manifest_needs_rosetta(Some(
            r#"{"name":"wine-cx26.3-vmm6"}"#
        )));
        assert!(manifest_needs_rosetta(Some("not json")));
        assert!(manifest_needs_rosetta(None));
    }

    #[test]
    fn df_and_versions() {
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/disk3s5 971350180 600000000 812345 43% /System/Volumes/Data\n";
        assert_eq!(parse_df(df), Some(812345 * 1024));
        assert!(version_lt("13.6.1", "14.0"));
        assert!(!version_lt("14.0", "14.0"));
        assert!(!version_lt("27.0", "14.0"));
        assert!(version_lt("14", "14.0.1"));
    }

    /// `cancelled: false` (no install running yet) and a failed call are not a Cancel delivered.
    #[test]
    fn cancel_reached_only_when_an_install_was_running() {
        assert!(cancel_reached(&Ok(json!({"env": "e", "cancelled": true}))));
        assert!(!cancel_reached(&Ok(
            json!({"env": "e", "cancelled": false})
        )));
        assert!(!cancel_reached(&Ok(json!({}))));
        assert!(!cancel_reached(&Err(ToolError {
            kind: "spawn".into(),
            message: "x".into(),
        })));
    }

    #[test]
    fn stop_app_treats_not_running_as_stopped_without_error() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "vmm-sb-stop-notrunning-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let log = root.join("calls.log");
        let bin = root.join("fake-vmmate.sh");
        let script = format!(
            "#!/bin/sh\necho \"$1 $2\" >> \"{}\"\nif [ \"$1\" = \"call\" ] && [ \"$2\" = \"windows\" ]; then\n  printf '%s\\n' '{{\"error\":{{\"kind\":\"not_running\",\"message\":\"not running: environment e has nothing running\"}}}}'\n  exit 1\nfi\nexit 1\n",
            log.display()
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let b = CliBackend::new(Config {
            bin: bin.clone(),
            home: root.join("home"),
            windows_base: "b".into(),
        });
        let app = crate::apps::parse_list(
            r#"{"apps":[{"id":"x","name":"n","env":"e","exe":"C:\\\\a.exe"}]}"#,
        )
        .remove(0);

        assert_eq!(b.stop_app(&app, false), Ok(Stopped::Stopped));
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls.lines().collect::<Vec<_>>(), vec!["call windows"]);

        // Other error kinds still surface as an error.
        let err_script = "#!/bin/sh\nprintf '%s\\n' '{\"error\":{\"kind\":\"busy\",\"message\":\"busy: held\"}}'\nexit 1\n";
        std::fs::write(&bin, err_script).unwrap();
        let err = b.stop_app(&app, false).unwrap_err();
        assert!(err.contains("busy"), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The controller's own words for it (`busy_with_app`), and no other reason to be busy.
    #[test]
    fn only_a_running_app_reads_as_already_open() {
        let e = |kind: &str, message: &str| ToolError {
            kind: kind.into(),
            message: message.into(),
        };
        let words = " already has a running app (";
        assert!(include_str!("../../vmmate/src/runtime.rs").contains(words));
        assert!(already_running(&e(
            "busy",
            "busy: environment e1 already has a running app (C:\\vmmate\\install\\setup.exe, run 1); an environment runs one app at a time."
        )));
        for other in [
            "busy: environment e1: its wineserver did not stop within 10 s; launch again once it has",
            "busy: environment e1 is used by another controller",
        ] {
            assert!(!already_running(&e("busy", other)), "{other}");
        }
        assert!(!already_running(&e(
            "io",
            "e1 already has a running app (x)"
        )));
    }

    #[test]
    fn the_space_asked_for_covers_setup_and_what_the_controller_asks() {
        const { assert!(DISK_FIRST_RUN >= 2_506_440_704 + 50_000_000) };
        let home = std::env::temp_dir().join(format!("vmm-sb-need-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(disk_need(&home, "b"), DISK_FIRST_RUN);
        // interrupted: a downloaded engine is there, the base is not made yet
        std::fs::create_dir_all(home.join("engines/e")).unwrap();
        assert_eq!(disk_need(&home, "b"), DISK_FIRST_RUN);
        // set up, with the engine inside the app: nothing in `engines`
        std::fs::remove_dir_all(home.join("engines")).unwrap();
        std::fs::create_dir_all(home.join("bases/b")).unwrap();
        assert_eq!(disk_need(&home, "b"), vmmate_brand::DISK_RESERVE);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Finding 174: a program whose only window is minimized is found too.
    #[test]
    fn a_minimized_window_is_found_when_none_is_on_screen() {
        let w = |ws: Value| window_pid(&json!({"host_windows": ws}));
        assert_eq!(
            w(json!([{"pid": 5, "onscreen": false}, {"pid": 7, "onscreen": true}])),
            Some((7, true))
        );
        assert_eq!(w(json!([{"pid": 5, "onscreen": false}])), Some((5, false)));
        assert_eq!(w(json!([])), None);
        assert_eq!(w(json!([{"pid": 0, "onscreen": false}])), None);
        assert_eq!(window_pid(&json!({})), None);
    }

    #[test]
    fn call_output_ok_and_error() {
        assert_eq!(
            parse_call_output(br#"{"passed":true,"probes":[]}"#, true).unwrap()["passed"],
            true
        );
        let e = parse_call_output(
            br#"{"error":{"kind":"engine_missing","message":"no engine at /x"}}"#,
            false,
        )
        .unwrap_err();
        assert_eq!(e.kind, "engine_missing");
        assert_eq!(setup_failure(e).kind, FailureKind::DownloadFailed);
        assert!(parse_call_output(b"garbage", true).is_err());
    }

    #[test]
    fn mcp_tool_result() {
        let ok = json!({"jsonrpc":"2.0","id":3,"result":{"isError":false,"structuredContent":{"env":"e1","dir":"/d"}}});
        assert_eq!(parse_tool_result(&ok).unwrap()["env"], "e1");
        let err = json!({"jsonrpc":"2.0","id":3,"result":{"isError":true,"structuredContent":{"error":{"kind":"policy_violation","message":"pin pending"}}}});
        assert_eq!(
            parse_tool_result(&err).unwrap_err().kind,
            "policy_violation"
        );
    }

    #[test]
    fn setup_lines_and_results() {
        assert_eq!(
            setup_step(&json!({"step":"checking","what":"engine"})),
            Some(SetupEvent::Checking)
        );
        assert_eq!(
            setup_step(&json!({"step":"preparing","what":"engine_warm"})),
            Some(SetupEvent::Preparing)
        );
        assert_eq!(
            setup_step(&json!({"step":"selftest"})),
            Some(SetupEvent::SelfTest)
        );
        let ok = parse_setup_windows(&json!({"result":{"passed":true,"selftest":{"passed":true}}}))
            .unwrap();
        assert!(ok.passed);
        assert!(
            !parse_setup_windows(&json!({"result":{"passed":false,"selftest":{"probes":[]}}}))
                .unwrap()
                .passed
        );
        assert_eq!(
            parse_setup_windows(&json!({"error":{"kind":"engine_missing","message":"no engine"}}))
                .unwrap_err()
                .kind,
            FailureKind::DownloadFailed
        );
    }

    #[test]
    fn diag_answers_are_parsed_and_the_zip_must_be_ours() {
        let home = std::env::temp_dir().join(format!("vmm-sb-diagsave-{}", std::process::id()));
        std::fs::create_dir_all(home.join("diagnostics")).unwrap();
        let zip = home.join("diagnostics/vmmate-diagnostics-x.zip");
        std::fs::write(&zip, "PK").unwrap();
        let p = parse_diag_preview(
            &json!({"listing": "2 items", "text": "t", "items": [{}, {}], "total": 9}),
        )
        .unwrap();
        assert_eq!((p.items, p.total, p.text.as_str()), (2, 9, "t"));
        assert!(parse_diag_preview(&json!({})).is_err());
        assert_eq!(parse_diag_saved(&json!({"zip": zip}), &home).unwrap(), zip);
        assert!(parse_diag_saved(&json!({"zip": "/etc/hosts"}), &home).is_err());
        assert!(
            parse_diag_saved(&json!({"zip": home.join("diagnostics/missing.zip")}), &home).is_err()
        );
        assert!(parse_diag_saved(&json!({}), &home).is_err());
        let files = parse_app_files(&json!({"ok": {"folder": "/d/Documents"}})).unwrap();
        assert!(!files.checked, "unknown is not checked");
        assert!(parse_app_files(&json!({"ok": {"folder": "Documents"}})).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn apps_install_lines_and_results() {
        assert_eq!(
            install_step(&json!({"step": "copying"}), false),
            Some(InstallEvent::Preparing)
        );
        assert_eq!(
            install_step(&json!({"step": "installer_open"}), false),
            Some(InstallEvent::InstallerOpen)
        );
        assert_eq!(install_step(&json!({"result": {}}), false), None);
        let ok = parse_install(&json!({"result": {"env": "e9", "kind": "installer", "apps": [
            {"name": "7-Zip File Manager", "exe": "C:\\Program Files\\7-Zip\\7zFM.exe", "icon": "/h/apps/icons/e9-0.ico"},
            {"name": "broken"}
        ]}}))
        .unwrap();
        assert!(!ok.program);
        assert_eq!(ok.apps.len(), 1);
        assert_eq!(ok.apps[0].id, "e9-0");
        assert_eq!(ok.apps[0].env, "e9");
        assert_eq!(
            ok.apps[0].icon.as_deref(),
            Some(Path::new("/h/apps/icons/e9-0.ico"))
        );
        assert!(
            parse_install(&json!({"result": {"env": "e", "kind": "program", "apps": [{"name": "p", "exe": "C:\\p.exe"}]}}))
                .unwrap()
                .program
        );
        let e =
            |k: &str| parse_install(&json!({"error": {"kind": k, "message": "m"}})).unwrap_err();
        assert_eq!(e("not_supported"), InstallError::NotSupported("m".into()));
        assert_eq!(e("nothing_installed"), InstallError::NothingInstalled);
        assert_eq!(e("needs_license"), InstallError::NeedsLicence);
        assert_eq!(
            e("installer_failed"),
            InstallError::InstallerFailed("m".into())
        );
        assert_eq!(e("cancelled"), InstallError::Cancelled);
        assert_eq!(e("io"), InstallError::Other("io: m".into()));
        assert!(matches!(
            parse_install(&Value::Null),
            Err(InstallError::Other(_))
        ));
    }

    #[test]
    fn install_end_keeps_installed_app_on_cancel() {
        let inst = json!({"result": {"env": "e1", "kind": "installer", "apps": [
            {"name": "Notepad++", "exe": "C:\\Program Files\\Notepad++\\notepad++.exe"}
        ]}});
        let prog = json!({"result": {"env": "e2", "kind": "program", "apps": [
            {"name": "PuTTY", "exe": "C:\\vmmate\\install\\putty.exe"}
        ]}});
        let err = json!({"error": {"kind": "cancelled", "message": "cancelled; nothing was kept"}});
        let kept = install_end(&inst, true).unwrap();
        assert_eq!(kept.apps.len(), 1);
        assert_eq!(kept.apps[0].name, "Notepad++");
        assert!(!kept.program);
        // a program that was started stays too, and is not opened by the cancel
        let kept = install_end(&prog, true).unwrap();
        assert_eq!(kept.apps[0].name, "PuTTY");
        assert!(!kept.program);
        assert_eq!(
            install_end(&err, true).unwrap_err(),
            InstallError::Cancelled
        );
        assert_eq!(
            install_end(&Value::Null, true).unwrap_err(),
            InstallError::Cancelled
        );
        assert!(install_end(&prog, false).unwrap().program);
    }

    #[test]
    fn running_windows_and_pids() {
        let st = json!({"status": [
            {"env": "a", "state": "running"},
            {"env": "bg", "state": "background"},
            {"env": "b", "state": "exited"},
            {"env": "c", "live_run": null}
        ]});
        assert_eq!(live_envs(&st), vec!["a".to_string()]);
        assert_eq!(background_envs(&st), vec!["bg".to_string()]);
        assert_eq!(unstopped_envs(&st), vec!["a".to_string(), "bg".to_string()]);
        // stop_status: running, background with names from starter.running + unclear, stopped
        let st_stop = json!({"status": [
            {"env": "run", "state": "running"},
            {"env": "bg", "state": "background", "starter": {
                "running": [{"program": "C:\\App\\helper.exe", "mac_pid": 1}],
                "unclear": [
                    {"program": "C:\\Other\\svc.exe", "mac_pid": 2},
                    {"program": "C:\\App\\HELPER.EXE", "mac_pid": 3}
                ]
            }},
            {"env": "done", "state": "exited"}
        ]});
        assert_eq!(stop_status(&st_stop, "run"), Stopped::Asking);
        assert_eq!(
            stop_status(&st_stop, "bg"),
            Stopped::Background(vec!["helper.exe".into(), "svc.exe".into()])
        );
        assert_eq!(stop_status(&st_stop, "done"), Stopped::Stopped);
        assert_eq!(stop_status(&st_stop, "missing"), Stopped::Stopped);
        // launch_result: starter_ended becomes Err with a copy.rs sentence (or starter.note)
        assert_eq!(
            launch_result("Pidgin", &json!({"state": "running"})),
            Ok(vec![])
        );
        assert_eq!(
            launch_result(
                "Pidgin",
                &json!({
                    "state": "starter_ended",
                    "starter": {"exit_code": 7, "note": "the starter ended with code 7, no window found"}
                })
            ),
            Err("Pidgin ended with code 7 and showed no window.".into())
        );
        assert_eq!(
            launch_result(
                "Pidgin",
                &json!({
                    "state": "starter_ended",
                    "starter": {"note": "the starter ended, no window found"}
                })
            ),
            Err("the starter ended, no window found".into())
        );
        // the controller's crash notice, for the environment asked about only
        let st = json!({"status": [
            {"env": "a", "live_run": null, "crash_notice": {"run": "r1", "program": "App.exe",
                "details": "/h/runs/r1/record/crash-x.txt", "at_ms": 5, "why": "window_up"}},
            {"env": "b", "live_run": "r2", "state": "running"},
            {"env": "c", "crash_notice": {"run": "", "details": "/x"}},
            {"env": "d", "crash_notice": {"run": "r4\u{7}", "details": "/y\n"}}
        ]});
        assert_eq!(
            parse_crash_notice(&st, "a"),
            Some(CrashNotice {
                run: "r1".into(),
                program: "App.exe".into(),
                details: "/h/runs/r1/record/crash-x.txt".into(),
                at_ms: 5,
            })
        );
        assert_eq!(parse_crash_notice(&st, "b"), None);
        assert_eq!(parse_crash_notice(&st, "c"), None, "no run id");
        assert_eq!(parse_crash_notice(&st, "nope"), None);
        let d = parse_crash_notice(&st, "d").unwrap();
        assert_eq!((d.run.as_str(), d.details.as_str()), ("r4", "/y"));
        assert_eq!(parse_crash_notice(&json!({}), "a"), None);
        let w = json!({"windows": [
            {"hwnd": 10, "parent": null},
            {"hwnd": 11, "parent": 10},
            {"hwnd": 12}
        ], "host_windows": [{"pid": 5, "onscreen": false}, {"pid": 7, "onscreen": true}]});
        assert_eq!(top_windows(&w), vec![10, 12]);
        assert_eq!(window_pid(&w), Some((7, true)));
    }

    #[cfg(unix)]
    #[test]
    fn poll_envs_feeds_running_and_background_from_one_status_call() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "vmm-sb-poll-envs-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let bin = root.join("fake-vmmate");
        let log = root.join("calls.log");
        let log_q = log.to_string_lossy().replace('\'', "'\\''");
        let script = format!(
            "#!/bin/sh\nprintf '%s %s\\n' \"$1\" \"$2\" >> '{log_q}'\nprintf '%s\\n' '{{\"status\":[{{\"env\":\"a\",\"state\":\"running\"}},{{\"env\":\"bg\",\"state\":\"background\"}},{{\"env\":\"done\",\"state\":\"exited\"}}]}}'\n"
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();

        let b = CliBackend::new(Config {
            bin,
            home,
            windows_base: "b".into(),
        });
        let (running, background) = b.poll_envs();
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(calls.lines().collect::<Vec<_>>(), vec!["call status"]);
        assert_eq!(running, Some(vec!["a".to_string()]));
        assert_eq!(background, Some(vec!["bg".to_string()]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn no_call_starts_the_controller_while_the_app_is_replaced() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("vmm-sb-replacing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let (bin, log) = (root.join("fake-vmmate"), root.join("calls.log"));
        let script = format!(
            "#!/bin/sh\necho \"$1 $2\" >> '{}'\necho '{{\"status\":[]}}'\n",
            log.display()
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let b = CliBackend::new(Config {
            bin,
            home: root.join("home"),
            windows_base: "b".into(),
        });
        let calls = || std::fs::read_to_string(&log).unwrap_or_default();

        let replacing = super::Replacing::new(&b.replacing);
        assert_eq!(b.poll_envs(), (None, None));
        assert_eq!(calls(), "");
        drop(replacing);
        assert_eq!(b.poll_envs(), (Some(vec![]), Some(vec![])));
        assert_eq!(calls(), "call status\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_update_also_stops_a_controller_that_came_back() {
        use std::cell::RefCell;
        use std::time::Duration;

        let vmmate = PathBuf::from("/A/vmmate.app/Contents/MacOS/vmmate");
        // the first stop ends 10; somebody starts 11, which is idle
        let up = RefCell::new(Some(10));
        let stops = RefCell::new(vec![]);
        let r = super::stop_and_wait(
            true,
            Duration::from_secs(5),
            |force| {
                stops.borrow_mut().push(force);
                *up.borrow_mut() = (stops.borrow().len() == 1).then_some(11);
                false
            },
            || {
                up.borrow()
                    .map(|pid| json!({"running": true, "idle": true, "pid": pid}))
            },
            || {
                Ok(up
                    .borrow()
                    .map(|pid| (pid, vmmate.clone()))
                    .into_iter()
                    .collect())
            },
        );
        assert_eq!(r, Ok(()));
        assert_eq!(
            *stops.borrow(),
            [true, false],
            "only the person's yes forces"
        );

        // one with a Windows program is never asked again, and a refusal asks the person
        let mut stops = 0;
        let r = super::stop_and_wait(
            true,
            Duration::from_millis(1500),
            |_| {
                stops += 1;
                false
            },
            || Some(json!({"running": true, "idle": false, "pid": 12})),
            || Ok(vec![(12, vmmate.clone())]),
        );
        assert!(matches!(r, Err(super::UpdateError::Failed(_))));
        assert_eq!(stops, 1);
        let r = super::stop_and_wait(false, Duration::ZERO, |_| true, || None, || Ok(vec![]));
        assert_eq!(r, Err(super::UpdateError::AppsOpen));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_refused_update_names_ai_agents_only_when_one_is_there() {
        let at = |pid, exe: &str| (pid, PathBuf::from(format!("/A/vmmate.app/Contents/{exe}")));
        let text = |left: &[(i32, PathBuf)]| super::still_running(left, |pid| pid == 30);
        // our controller, a Windows program's helper and its engine
        let mut left = vec![
            at(10, "MacOS/vmmate"),
            at(11, "MacOS/vmmate"),
            at(20, "SharedSupport/engine/bin/wineserver"),
        ];
        assert_eq!(
            text(&left),
            "VMMate hasn’t finished closing everything. Wait a moment, then try again"
        );
        left.push(at(30, "MacOS/vmmate"));
        assert_eq!(
            text(&left),
            "An AI agent is still using VMMate. Close its session, then try again"
        );
        let mut c = std::process::Command::new("/bin/sh")
            .args(["-c", "read x; :", "vmmate", "mcp"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let agent = super::is_agent(c.id() as i32);
        let _ = c.kill();
        let _ = c.wait();
        assert!(agent);
        assert!(!super::is_agent(std::process::id() as i32));
    }

    #[test]
    fn launch_notices_take_only_the_controllers_own_lines() {
        use serde_json::json;
        let v = json!({"runtimes": {"notices": [
            "VMMate installed DirectX 9 runtime (Microsoft license)",
            "something else",
            7,
            "VMMate installed x\nsecond line",
            format!("VMMate installed {}", "x".repeat(200)),
            "VMMate installed OpenAL runtime (Creative license)",
        ]}});
        assert_eq!(
            super::launch_notices(&v),
            [
                "VMMate installed DirectX 9 runtime (Microsoft license)",
                "VMMate installed OpenAL runtime (Creative license)"
            ]
        );
        assert!(super::launch_notices(&json!({"pid": 1})).is_empty());
        let many: Vec<String> = (0..9)
            .map(|i| format!("VMMate installed r{i} (X license)"))
            .collect();
        assert_eq!(
            super::launch_notices(&json!({"runtimes": {"notices": many}})).len(),
            4
        );
    }

    #[test]
    fn launch_result_keeps_after_quit_and_windows_update_notices() {
        let after_quit = "VMMate installs Microsoft Visual C++ 2015-2022 Redistributable (x64) only while the app is closed. Quit the app completely, then open it again.";
        let update = "VMMate finished an interrupted update of this app's Windows files. Your files were kept.";
        assert_eq!(
            launch_result(
                "Pidgin",
                &json!({
                    "state": "starter_ended",
                    "starter": {"exit_code": 7},
                    "runtimes": {"after_quit": after_quit},
                    "windows_update": {"notice": update},
                })
            ),
            Err(format!(
                "Pidgin ended with code 7 and showed no window.\n{after_quit}\n{update}"
            ))
        );
        assert_eq!(
            launch_result(
                "Pidgin",
                &json!({
                    "state": "running",
                    "runtimes": {"after_quit": after_quit},
                })
            ),
            Ok(vec![after_quit.to_string()])
        );
        assert!(
            super::launch_notices(&json!({"runtimes": {"after_quit": "not vmmate"}})).is_empty()
        );
        assert!(
            super::launch_notices(
                &json!({"runtimes": {"after_quit": "VMMate installs x\nsecond line"}})
            )
            .is_empty()
        );
        assert!(
            super::launch_notices(
                &json!({"runtimes": {"after_quit": format!("VMMate installs {}", "x".repeat(300))}})
            )
            .is_empty()
        );
    }

    #[test]
    fn runtimes_pending_is_bounded_and_skips_bad_rows() {
        let v = serde_json::json!({"runtimes_pending": [
            {"runtime": "vcredist-x64", "app": "Microsoft Visual C++ 2015-2022 Redistributable (x64)", "bytes": 25635768},
            {"app": "no id"},
            {"runtime": "x".repeat(500)},
        ]});
        let p = parse_runtimes_pending(&v);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].bytes, Some(25_635_768));
        assert_eq!(p[1].id.chars().count(), 120);
        assert!(parse_runtimes_pending(&serde_json::json!({})).is_empty());
        let many: Vec<_> = (0..20)
            .map(|i| serde_json::json!({"runtime": format!("r{i}")}))
            .collect();
        assert_eq!(
            parse_runtimes_pending(&serde_json::json!({"runtimes_pending": many})).len(),
            8
        );
        let u = parse_runtimes_pending(&serde_json::json!({
            "runtimes_pending": [{"runtime": "vcredist-x64"}],
            "runtimes_unavailable": [{"runtime": "dotnet48", "why": "x"}],
        }));
        assert_eq!(
            u.iter().map(|r| r.unavailable).collect::<Vec<_>>(),
            [false, true]
        );
        assert!(parse_dlss_offer(&serde_json::json!({"dlss_offer": true})));
        assert!(!parse_dlss_offer(&serde_json::json!({"dlss_offer": false})));
        assert!(!parse_dlss_offer(&serde_json::json!({"dlss_offer": "yes"})));
        assert!(!parse_dlss_offer(&serde_json::json!({})));
    }

    #[test]
    fn windows_update_pending_is_first_and_notice_is_filtered() {
        use serde_json::json;
        let p = parse_runtimes_pending(&json!({
            "windows_update": true,
            "runtimes_pending": [{"runtime": "vcredist-x64", "app": "VC++", "bytes": 1000}],
        }));
        assert_eq!(p.len(), 2);
        assert_eq!(
            p[0],
            PendingRuntime {
                id: crate::backend::WINDOWS_UPDATE_ID.into(),
                app: "Windows files".into(),
                bytes: None,
                unavailable: false,
                not_now: false,
            }
        );
        assert_eq!(p[1].id, "vcredist-x64");

        let ok = "VMMate finished an interrupted update of this app's Windows files. Your files were kept.";
        assert_eq!(
            super::launch_notices(&json!({"windows_update": {"notice": ok}})),
            vec![ok]
        );
        assert!(
            super::launch_notices(&json!({"windows_update": {"notice": "not vmmate"}})).is_empty()
        );
        assert!(
            super::launch_notices(&json!({"windows_update": {"notice": "VMMate bad\nline"}}))
                .is_empty()
        );
        assert!(
            super::launch_notices(
                &json!({"windows_update": {"notice": format!("VMMate {}", "x".repeat(200))}})
            )
            .is_empty()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn recover_update_handles_active_matching_mismatch_and_lock_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use vmmate_update::{Journal, State, install};

        let root = std::env::temp_dir().join(format!(
            "vmm-sb-recover-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let apps = root.join("Applications");
        let app = apps.join("vmmate.app");
        let staging = apps.join(".vmmate-update-rec-1");
        let backup = staging.join("vmmate.app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        let journal = root.join("home/update/journal.json");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();

        let make_journal = |rollback: bool, failed: &str| Journal {
            state: State::Swapped,
            app: app.clone(),
            dir: staging.clone(),
            from_version: "0.1.0".into(),
            from_build: 100,
            to_version: "0.1.1".into(),
            to_build: 200,
            pid: 999_999,
            pid_start: 1,
            reason: String::new(),
            at: install::now_s(),
            protocol: install::PROTOCOL,
            txn: "txn-recover-1".into(),
            rollback,
            app_pid: 0,
            app_start: 0,
            beat: 0,
            failed: failed.into(),
        };

        // 1. Active matching finisher (rollback=true, and also failed!=empty): returns Ok(())
        //    without verifying backup or spawning another finisher, even while bundle drains.
        for (rb, fail) in [(true, ""), (false, "its self-test failed")] {
            make_journal(rb, fail).write(&journal).unwrap();
            let mut fin = install::finisher_lock_checked(&journal).unwrap();
            fin.bind("txn-recover-1").unwrap();
            let verified = AtomicUsize::new(0);
            let spawned = AtomicUsize::new(0);
            let res = super::recover_update_with(
                &journal,
                "txn-recover-1",
                &app,
                |_, _| Ok(Some("1 processes still run".into())),
                |_, _| {
                    verified.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                |_| {
                    spawned.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            );
            assert_eq!(res, Ok(()));
            assert_eq!(verified.load(Ordering::SeqCst), 0);
            assert_eq!(spawned.load(Ordering::SeqCst), 0);
            assert!(backup.exists());
            drop(fin);
        }

        // 2. Mismatched active finisher (other txn, or unbound lock): returns Err, never spawns,
        //    keeps backup intact.
        make_journal(true, "").write(&journal).unwrap();
        let mut other_fin = install::finisher_lock_checked(&journal).unwrap();
        other_fin.bind("txn-other").unwrap();
        let spawned = AtomicUsize::new(0);
        let err = super::recover_update_with(
            &journal,
            "txn-recover-1",
            &app,
            |_, _| Ok(None),
            |_, _| Ok(()),
            |_| {
                spawned.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("already running"), "{err}");
        assert_eq!(spawned.load(Ordering::SeqCst), 0);
        assert!(backup.exists());
        other_fin.clear().unwrap();
        assert!(
            super::recover_update_with(
                &journal,
                "txn-recover-1",
                &app,
                |_, _| Ok(None),
                |_, _| Ok(()),
                |_| Ok(()),
            )
            .is_err()
        );
        drop(other_fin);

        // 3. Idle lock + clean procs: verifies backup and spawns finisher once.
        let spawned = AtomicUsize::new(0);
        assert_eq!(
            super::recover_update_with(
                &journal,
                "txn-recover-1",
                &app,
                |_, _| Ok(None),
                |b, from| {
                    assert_eq!(b, backup.as_path());
                    assert_eq!(from.build, 100);
                    Ok(())
                },
                |_| {
                    spawned.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            ),
            Ok(())
        );
        assert_eq!(spawned.load(Ordering::SeqCst), 1);

        // 4. Lock error (symlinked finisher.lock): returns Err (never treated as active match),
        //    never spawns, keeps backup.
        let lock_path = journal.parent().unwrap().join("finisher.lock");
        let _ = std::fs::remove_file(&lock_path);
        std::os::unix::fs::symlink("/dev/null", &lock_path).unwrap();
        let spawned = AtomicUsize::new(0);
        assert!(
            super::recover_update_with(
                &journal,
                "txn-recover-1",
                &app,
                |_, _| Ok(None),
                |_, _| Ok(()),
                |_| {
                    spawned.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .is_err()
        );
        assert_eq!(spawned.load(Ordering::SeqCst), 0);
        assert!(backup.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The first Open's search runs out of time and the game starts without a question; the second
    /// finds DirectX and asks. A finished search that finds nothing is not repeated.
    #[test]
    fn a_timed_out_search_is_asked_again_at_the_next_open() {
        use std::collections::{BTreeMap, BTreeSet};
        use std::os::unix::fs::PermissionsExt;
        use vmmate_store::consent::Component;
        let root = std::env::temp_dir().join(format!("vmm-sb-dxlate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bin = root.join("vmmate");
        std::fs::write(
            &bin,
            "#!/bin/sh\nd=${0%/*}\necho \"$2 $3\" >> \"$d/calls\"\n\
             if [ \"$2\" = profile_explain ]; then /bin/cat \"$d/explain\"; else echo '{}'; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let b = CliBackend::new(Config {
            bin,
            home: root.join("home"),
            windows_base: "b".into(),
        });
        let app: AppRecord = serde_json::from_value(json!({
            "id": "e1-0", "name": "Orbiter", "env": "e1", "exe": "C:\\Orbiter\\go.cmd",
        }))
        .unwrap();
        let open = |explain: &str| {
            std::fs::write(root.join("explain"), explain).unwrap();
            crate::model::plan_open_with_dlss(
                b.explain_open(&app),
                &app,
                &BTreeMap::new(),
                &BTreeSet::new(),
                None,
                false,
            )
        };
        use crate::model::OpenDecision;
        assert!(matches!(
            open(r#"{"runtimes_incomplete": true}"#),
            OpenDecision::Proceed { .. }
        ));
        b.open_app(&app).unwrap();
        let calls = || std::fs::read_to_string(root.join("calls")).unwrap();
        assert!(calls().contains(r#""runtimes":true"#), "{}", calls());
        assert!(matches!(
            open(
                r#"{"runtimes_pending": [{"runtime": "directx-jun2010", "app": "DirectX", "consent": "needed"}]}"#
            ),
            OpenDecision::NeedConsent(Component::DirectX)
        ));

        open("{}");
        let n = calls().lines().count();
        open(r#"{"runtimes_incomplete": true}"#);
        assert_eq!(calls().lines().count(), n, "a finished search is kept");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_copy_built_from_the_source_never_updates_itself() {
        assert!(super::updates_off_here(false, false).is_some());
        assert_eq!(
            super::updates_off_here(true, false),
            None,
            "the official app"
        );
        assert_eq!(
            super::updates_off_here(false, true),
            None,
            "a local test feed"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_update_offer_carries_the_older_versions() {
        let version = |text: &str, build| vmmate_update::AppVersion::parse(text, build).unwrap();
        let release = |text: &str, build, min_macos| vmmate_update::Release {
            version: version(text, build),
            url: format!("https://example.invalid/{text}.zip"),
            size: 10,
            sha256: [0; 32],
            installed_size: 20,
            bundle_id: "id".into(),
            team_id: "team".into(),
            min_macos,
            notes: String::new(),
        };
        let feed = vmmate_update::Feed {
            sequence: 1,
            issued_at: 1,
            expires_at: 2,
            key_id: String::new(),
            release: release("1.2.0", "202703011200", (28, 0)),
            earlier: vec![
                release("1.1.0", "202702011200", (27, 0)),
                release("1.0.0", "202701011200", (27, 0)),
            ],
            security_build: 202_702_011_200,
            revoked_keys: vec![],
        };
        let builds = |cur: &vmmate_update::AppVersion, macos| -> Vec<(u64, bool)> {
            super::update_offer(&feed, cur, macos)
                .iter()
                .flat_map(|o| std::iter::once(o).chain(&o.earlier))
                .map(|o| (o.build, o.security_fix))
                .collect()
        };
        let first = version("1.0.0", "202701011200");
        assert_eq!(
            builds(&first, (28, 0)),
            [(202_703_011_200, true), (202_702_011_200, true)]
        );
        assert_eq!(builds(&first, (27, 0)), [(202_702_011_200, true)]);
        let second = version("1.1.0", "202702011200");
        assert_eq!(builds(&second, (28, 0)), [(202_703_011_200, false)]);
        assert!(builds(&second, (27, 0)).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn update_check_respects_exclusive_home_lease_before_state_writes() {
        let root = std::env::temp_dir().join(format!(
            "vmm-sb-updcheck-lease-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join(".vmmate");
        std::fs::create_dir_all(&home).unwrap();
        let b = CliBackend::new(Config {
            bin: "/nonexistent/vmmate".into(),
            home: home.clone(),
            windows_base: "b".into(),
        });
        assert!(!home.join("update").exists());

        let excl = vmmate_update::install::acquire_home_lease(&home, true).unwrap();
        match b.update_check() {
            UpdateCheck::Failed(e) => assert!(e.contains("removing its data"), "{e}"),
            other => panic!("expected Failed under exclusive home lease, got {other:?}"),
        }
        assert!(!home.join("update").exists());
        drop(excl);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn recover_and_spawn_finisher_respect_home_lease_and_never_recreate_removed_update_dir() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use vmmate_update::{Journal, State, install};

        let root = std::env::temp_dir().join(format!(
            "vmm-sb-rec-lease-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let apps = root.join("Applications");
        let app = apps.join("vmmate.app");
        let staging = apps.join(".vmmate-update-rec-lease-1");
        let backup = staging.join("vmmate.app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        let home = root.join(".vmmate");
        let update_dir = home.join("update");
        let journal = update_dir.join("journal.json");
        std::fs::create_dir_all(&update_dir).unwrap();
        let j = Journal {
            state: State::Swapped,
            app: app.clone(),
            dir: staging.clone(),
            from_version: "0.1.0".into(),
            from_build: 100,
            to_version: "0.1.1".into(),
            to_build: 200,
            pid: 999_999,
            pid_start: 1,
            reason: String::new(),
            at: install::now_s(),
            protocol: install::PROTOCOL,
            txn: "txn-rec-lease".into(),
            rollback: true,
            app_pid: 0,
            app_start: 0,
            beat: 0,
            failed: "hang".into(),
        };
        j.write(&journal).unwrap();

        // 1. Exclusive home lease blocks both recover_update_with and spawn_finisher before any
        //    log file or lock creation.
        let excl = install::acquire_home_lease(&home, true).unwrap();
        let err = super::recover_update_with(
            &journal,
            "txn-rec-lease",
            &app,
            |_, _| Ok(None),
            |_, _| Ok(()),
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(err.contains("removing its data"), "{err}");
        let err = super::spawn_finisher(
            &backup,
            &journal,
            &update_dir,
            Some("txn-rec-lease"),
            "rollback finisher",
        )
        .unwrap_err();
        assert!(err.contains("removing its data"), "{err}");
        assert!(!update_dir.join("finish.log").exists());
        assert!(!update_dir.join("journal.lock").exists());
        drop(excl);

        // 2. recover_update_with holds the shared home lease continuously across verify_backup.
        let saw_busy = AtomicBool::new(false);
        let home_for_verify = home.clone();
        assert_eq!(
            super::recover_update_with(
                &journal,
                "txn-rec-lease",
                &app,
                |_, _| Ok(None),
                |_, _| {
                    saw_busy.store(
                        install::acquire_home_lease(&home_for_verify, true).err()
                            == Some(install::HomeLeaseError::Busy),
                        Ordering::SeqCst,
                    );
                    Ok(())
                },
                |_| Ok(()),
            ),
            Ok(())
        );
        assert!(saw_busy.load(Ordering::SeqCst));

        // 3. After home removal (even after the exclusive lease is released), neither recovery nor
        //    spawn_finisher recreates `<home>`, `<home>/update`, `journal.lock`, or `finish.log`.
        let excl2 = install::acquire_home_lease(&home, true).unwrap();
        std::fs::remove_dir_all(&home).unwrap();
        drop(excl2);
        assert!(!home.exists());
        assert!(
            super::recover_update_with(
                &journal,
                "txn-rec-lease",
                &app,
                |_, _| Ok(None),
                |_, _| Ok(()),
                |_| Ok(()),
            )
            .is_err()
        );
        assert!(
            super::spawn_finisher(
                &backup,
                &journal,
                &update_dir,
                Some("txn-rec-lease"),
                "rollback finisher",
            )
            .is_err()
        );
        assert!(!home.exists());
        assert!(!update_dir.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn update_startup_maps_superseded_without_arming_recovery_and_delivers_rolled_back() {
        use vmmate_update::{AppVersion, Journal, State, install};

        let root = std::env::temp_dir().join(format!(
            "vmm-sb-superseded-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let apps = root.join("Applications");
        let app = apps.join("vmmate.app");
        let macos = app.join("Contents/MacOS");
        let staging = apps.join(".vmmate-update-sup-1");
        let backup = staging.join("vmmate.app");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(
            app.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>vmmate-statusbar</string>
<key>CFBundleIdentifier</key><string>com.oleg.vmmate</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.1.0</string>
<key>CFBundleVersion</key><string>100</string>
</dict></plist>
"#,
        )
        .unwrap();
        let exe = macos.join(install::MAIN_EXE);
        // Distinct valid signed Mach-O (different kernel cdhash from this test binary).
        std::fs::copy("/usr/bin/true", &exe).unwrap();

        let home = root.join(".vmmate");
        let journal = home.join("update/journal.json");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let j = Journal {
            state: State::RolledBack,
            app: app.clone(),
            dir: staging.clone(),
            from_version: "0.1.0".into(),
            from_build: 100,
            to_version: "0.1.1".into(),
            to_build: 200,
            pid: 999_999,
            pid_start: 1,
            reason: "the new version did not start".into(),
            at: install::now_s(),
            protocol: install::PROTOCOL,
            txn: "0123456789abcdef0123456789abcdef".into(),
            rollback: true,
            app_pid: 0,
            app_start: 0,
            beat: 0,
            failed: "the new version did not start".into(),
        };
        j.write(&journal).unwrap();
        let saved = std::fs::read(&journal).unwrap();

        let backend = CliBackend::new(Config {
            bin: "/nonexistent/vmmate".into(),
            home: home.clone(),
            windows_base: "b".into(),
        });
        let from_v = AppVersion::parse("0.1.0", "100").unwrap();
        let to_v = AppVersion::parse("0.1.1", "200").unwrap();

        // Wrong executing image (both stale own=from and pre-swap own=to) returns Superseded,
        // preserves journal & staging, and does not arm update_txn for recovery.
        assert_eq!(
            backend.update_startup_for_bundle(journal.clone(), app.clone(), &from_v, None),
            UpdateStartup::Superseded
        );
        assert_eq!(
            backend.update_startup_for_bundle(journal.clone(), app.clone(), &to_v, None),
            UpdateStartup::Superseded
        );
        assert!(backend.update_txn.lock().unwrap().is_none());
        assert!(backend.update_recover().is_err());
        assert_eq!(std::fs::read(&journal).unwrap(), saved);
        assert!(staging.exists());

        // Genuine restored image matches current_exe(), consumes RolledBack once, cleans up, then
        // becomes inert.
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        assert_eq!(
            backend.update_startup_for_bundle(journal.clone(), app.clone(), &from_v, None),
            UpdateStartup::RolledBack {
                version: "0.1.0".into(),
                reason: "the new version did not start".into(),
            }
        );
        assert!(backend.update_txn.lock().unwrap().is_none());
        assert!(!journal.exists());
        assert!(!staging.exists());
        assert_eq!(
            backend.update_startup_for_bundle(journal.clone(), app.clone(), &from_v, None),
            UpdateStartup::Nothing
        );

        // Bundled startup boundary (protocol 2 + legacy): restored-first disappearance before fast
        // path / j0, stale-ID Nothing, own-plist parse failure, interrupted reversal (Swapped +
        // AlreadySwapped), uncertain image, matching no-journal, and non-bundle behavior.
        let update_dir = home.join("update");
        let base_plist = std::fs::read_to_string(app.join("Contents/Info.plist")).unwrap();
        let write_plist = |bundle: &Path, short: &str, build: &str| {
            std::fs::create_dir_all(bundle.join("Contents")).unwrap();
            let s = base_plist
                .replace("0.1.0", short)
                .replace(">100<", &format!(">{build}<"));
            std::fs::write(bundle.join("Contents/Info.plist"), s).unwrap();
        };
        let start =
            |txn: Option<&str>| backend.update_startup_for_app(journal.clone(), app.clone(), txn);
        let me = std::env::current_exe().unwrap();
        for (protocol, txn) in [
            (install::PROTOCOL, "0123456789abcdef0123456789abcdef"),
            (0, ""),
        ] {
            let mut pj = j.clone();
            pj.protocol = protocol;
            pj.txn = txn.into();
            pj.rollback = protocol >= 2;
            pj.failed = if protocol >= 2 {
                j.failed.clone()
            } else {
                String::new()
            };

            // Restored consumes RolledBack first; mismatched UI gets Superseded before fast path
            // (creating no state), before j0, on stale-ID Nothing, and on own-plist parse error.
            std::fs::create_dir_all(&update_dir).unwrap();
            write_plist(&backup, "0.1.1", "200");
            pj.write(&journal).unwrap();
            std::fs::copy(&me, &exe).unwrap();
            assert!(matches!(start(None), UpdateStartup::RolledBack { .. }));
            assert!(!journal.exists() && !staging.exists());

            std::fs::copy("/usr/bin/true", &exe).unwrap();
            std::fs::remove_dir_all(&update_dir).unwrap();
            assert_eq!(start(None), UpdateStartup::Superseded);
            assert!(!update_dir.exists());
            assert_eq!(
                backend.update_startup_for_bundle(journal.clone(), app.clone(), &from_v, None),
                UpdateStartup::Superseded
            );
            std::fs::create_dir_all(&update_dir).unwrap();
            pj.write(&journal).unwrap();
            let saved_rb = std::fs::read(&journal).unwrap();
            assert_eq!(start(Some("other")), UpdateStartup::Superseded);
            assert_eq!(std::fs::read(&journal).unwrap(), saved_rb);
            write_plist(&app, "0.1.0", "bad");
            assert_eq!(start(None), UpdateStartup::Superseded);
            std::fs::write(app.join("Contents/Info.plist"), &base_plist).unwrap();

            // Interrupted reversal (Swapped + AlreadySwapped, own=from and pre-swap own=to):
            // wrong -> Superseded (preserving journal bytes and staged backup), uncertain ->
            // Nothing (both preserve pair), verified restored -> cleans pair.
            write_plist(&backup, "0.1.1", "200");
            pj.state = State::Swapped;
            pj.write(&journal).unwrap();
            let saved_swapped = std::fs::read(&journal).unwrap();
            assert_eq!(start(None), UpdateStartup::Superseded);
            assert!(journal.exists() && staging.exists());
            assert_eq!(
                backend.update_startup_for_bundle(journal.clone(), app.clone(), &to_v, None),
                UpdateStartup::Superseded
            );
            assert_eq!(std::fs::read(&journal).unwrap(), saved_swapped);
            assert!(staging.exists() && backup.exists());
            if protocol >= 2 {
                assert_eq!(
                    backend.update_startup_for_bundle(
                        journal.clone(),
                        app.clone(),
                        &to_v,
                        Some(txn),
                    ),
                    UpdateStartup::Superseded
                );
                assert_eq!(std::fs::read(&journal).unwrap(), saved_swapped);
                assert!(staging.exists() && backup.exists());
            }
            assert!(backend.update_txn.lock().unwrap().is_none());
            std::fs::write(&exe, b"not signed").unwrap();
            assert_eq!(start(None), UpdateStartup::Nothing);
            assert!(journal.exists() && staging.exists());
            std::fs::copy(&me, &exe).unwrap();
            assert_eq!(start(None), UpdateStartup::Nothing);
            assert!(!journal.exists() && !staging.exists());

            // Matching no-journal stays Nothing without recreating missing state.
            std::fs::remove_dir_all(&update_dir).unwrap();
            assert_eq!(start(None), UpdateStartup::Nothing);
            assert!(!update_dir.exists() && backend.update_txn.lock().unwrap().is_none());
        }
        assert_eq!(backend.update_startup(), UpdateStartup::Nothing);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn setup_windows_maps_engine_blocked_precisely() {
        for msg in [
            "engine blocked: macOS stopped the Windows engine as it started (its loader /Applications/vmmate.app/Contents/Resources/wine/bin/wine was killed at launch: its code signature or entitlements are not accepted on this Mac), so no Windows app can run. Install VMMate again from its download.",
            "engine blocked: engine warmup failed: Notepad did not open a window",
        ] {
            let f = parse_setup_windows(&json!({
                "error": {"kind": "engine_blocked", "message": msg}
            }))
            .unwrap_err();
            assert_eq!(f.kind, FailureKind::EngineBlocked);
            assert!(f.details.contains(msg), "{}", f.details);
        }

        assert_eq!(
            parse_setup_windows(&json!({"error":{"kind":"engine_missing","message":"missing"}}))
                .unwrap_err()
                .kind,
            FailureKind::DownloadFailed
        );
        assert_eq!(
            parse_setup_windows(&json!({"error":{"kind":"download_failed","message":"net"}}))
                .unwrap_err()
                .kind,
            FailureKind::DownloadFailed
        );
        assert_eq!(
            parse_setup_windows(&json!({"error":{"kind":"sandbox_unavailable","message":"sb"}}))
                .unwrap_err()
                .kind,
            FailureKind::Sandbox
        );
        for other in ["io", "disk_quota", "cancelled", "unknown_kind"] {
            assert_eq!(
                parse_setup_windows(&json!({"error":{"kind":other,"message":"m"}}))
                    .unwrap_err()
                    .kind,
                FailureKind::Unexpected,
                "{other}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn engine_blocked_json_reports_failure_and_recovers_synthetic_journal() {
        use crate::model::{App, Effect, Msg};
        use crate::prefs::Prefs;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use vmmate_update::{Journal, State, install};

        let root = std::env::temp_dir().join(format!(
            "vmm-sb-eb-rb-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let apps = root.join("Applications");
        let app_bundle = apps.join("vmmate.app");
        let staging = apps.join(".vmmate-update-eb-1");
        let backup = staging.join("vmmate.app");
        std::fs::create_dir_all(&app_bundle).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        let journal = root.join("home/update/journal.json");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();

        for (idx, payload) in [
            json!({"error":{"kind":"engine_blocked","message":"engine blocked: macOS stopped the Windows engine as it started"}}),
            json!({"error":{"kind":"engine_blocked","message":"engine blocked: engine warmup failed: Notepad did not open a window"}}),
        ]
        .into_iter()
        .enumerate()
        {
            let txn = format!("txn-engine-blocked-{idx}");
            Journal {
                state: State::Swapped,
                app: app_bundle.clone(),
                dir: staging.clone(),
                from_version: "0.1.0".into(),
                from_build: 100,
                to_version: "0.1.1".into(),
                to_build: 200,
                pid: 999_999,
                pid_start: 1,
                reason: String::new(),
                at: install::now_s(),
                protocol: install::PROTOCOL,
                txn: txn.clone(),
                rollback: false,
                app_pid: 0,
                app_start: 0,
                beat: 0,
                failed: String::new(),
            }
            .write(&journal)
            .unwrap();

            let failure = parse_setup_windows(&payload).unwrap_err();
            assert_eq!(failure.kind, FailureKind::EngineBlocked);

            let mut model = App::new(
                Prefs {
                    launched: true,
                    setup_done: true,
                    auto_update: false,
                    ..Prefs::default()
                },
                Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
                '.',
                1_000,
            );
            model.update(Msg::UpdateStartup(UpdateStartup::Pending {
                from: "0.1.0".into(),
                to: "0.1.1".into(),
            }));
            let fx = model.update(Msg::SetupDone(Err(failure)));
            let reasons: Vec<String> = fx
                .into_iter()
                .filter_map(|e| match e {
                    Effect::UpdateFailed(r) => Some(r),
                    _ => None,
                })
                .collect();
            assert_eq!(reasons, vec!["its engine check failed".to_string()]);

            install::report_failure(&journal, &txn, &reasons[0]);
            let j = Journal::read(&journal).unwrap();
            assert_eq!(j.failed, "its engine check failed");
            assert_eq!(j.state, State::Swapped);
            assert!(!install::commit(&journal, &txn));
            install::beat(&journal, &txn);
            assert_eq!(Journal::read(&journal).unwrap().beat, 0);

            let spawned = AtomicUsize::new(0);
            assert_eq!(
                super::recover_update_with(
                    &journal,
                    &txn,
                    &app_bundle,
                    |_, _| Ok(None),
                    |b, from| {
                        assert_eq!(b, backup.as_path());
                        assert_eq!(from.build, 100);
                        Ok(())
                    },
                    |_| {
                        spawned.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                ),
                Ok(())
            );
            assert_eq!(spawned.load(Ordering::SeqCst), 1);
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
