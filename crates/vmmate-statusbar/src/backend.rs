//! The status-bar app's only door to the controller: a small trait, implemented by the thin
//! `vmmate` CLI/MCP adapter (`cli.rs`) and by a scripted fake (`fake.rs`) for tests and the
//! dev launch mode. Nothing here links controller internals.
//!
//! Every method blocks and runs on a worker thread; progress goes through the `sink`
//! callbacks. Results are plain data the state machine (`model.rs`) understands.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// A first-launch check that blocks setup (design 3, "First-launch preflight"; 2A).
#[derive(Debug, Clone, PartialEq)]
pub enum Issue {
    NotAppleSilicon,
    MacosTooOld {
        have: String,
        need: String,
    },
    /// Bytes needed vs available on the volume holding VMMate's data.
    Disk {
        need: u64,
        have: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Preflight {
    pub issues: Vec<Issue>,
    pub rosetta_missing: bool,
}

/// The background refresh of the Windows bases after an engine update (controller
/// `vmmate setup bases`, VMMATE_BASE_AUTOREFRESH): which base, and how far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseRefresh {
    pub base: String,
    pub done: u64,
    pub total: u64,
}

/// Progress of the one-time setup (2A rows "Downloading engine" … "Self-test").
#[derive(Debug, Clone, PartialEq)]
pub enum SetupEvent {
    Downloading {
        done: u64,
        total: u64,
        eta_s: Option<u64>,
    },
    /// No network: the download waits and resumes by itself.
    Offline,
    Checking,
    Preparing,
    SelfTest,
    /// Setup finished without building a runtime layer because the person has not agreed yet.
    ConsentNeeded(vmmate_store::consent::Component),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelfTest {
    pub passed: bool,
    /// What "Copy diagnostics" copies when the self-test failed (probe verdicts only).
    pub diagnostics: String,
}

/// The setup failure kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    DownloadFailed,
    EngineBlocked,
    Sandbox,
    Unexpected,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub kind: FailureKind,
    /// The error text for "Technical details".
    pub details: String,
}

impl Failure {
    pub fn new(kind: FailureKind, details: impl Into<String>) -> Self {
        Failure {
            kind,
            details: details.into(),
        }
    }
}

/// A verified update the feed offers (docs/designs/updater.md): what the menu shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOffer {
    /// "0.2.0"
    pub version: String,
    pub build: u64,
    /// Download size, bytes.
    pub size: u64,
    pub notes: String,
    /// The UTC day it was built (days since 1970-01-01), which a license key includes or not.
    pub day: Option<u16>,
    /// It brings a needed security fix this copy doesn't have: free for every key.
    pub security_fix: bool,
    /// Older versions that are updates too, newest first (empty in each of them).
    pub earlier: Vec<UpdateOffer>,
}

impl UpdateOffer {
    /// The version to install with this license and, when it includes none of them, the last day
    /// it includes. Without licensing (`None`) it is always the newest.
    pub fn choose(&self, licence: Option<vmmate_key::State>) -> (&UpdateOffer, Option<u16>) {
        let renewal = |o: &UpdateOffer| licence.and_then(|l| l.renewal(o.day, o.security_fix));
        std::iter::once(self)
            .chain(&self.earlier)
            .find(|o| renewal(o).is_none())
            .map_or_else(|| (self, renewal(self)), |o| (o, None))
    }
}

/// The answer of an update check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheck {
    UpToDate,
    Available(UpdateOffer),
    /// No feed key or no download address in this build: nothing was fetched.
    NotConfigured(String),
    Failed(String),
}

/// Progress of "Install & Relaunch".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStep {
    Starting,
    Downloading {
        done: u64,
        total: u64,
    },
    /// The download's hash, the unpack, the code signature.
    Verifying,
    /// Stopping the controller and its environments.
    Stopping,
    /// Swapping the app and checking it in place.
    Installing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateError {
    /// Windows apps or warm sessions are open: the user must agree to stop them.
    AppsOpen,
    /// The saved licence key includes none of the offered versions, and none is a needed security fix.
    NeedsRenewal,
    /// Nothing changed (or everything was put back); the text says why.
    Failed(String),
}

/// What a starting app learns about an update it is part of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStartup {
    Nothing,
    /// This is the new version, started after an update.
    Updated {
        from: String,
        to: String,
    },
    /// This is the new version (protocol 2), awaiting startup readiness before confirming.
    Pending {
        from: String,
        to: String,
    },
    /// A rollback was already decided for this update; the backup's finisher must finish it.
    Recover,
    /// This is the old version again: the new one did not start.
    RolledBack {
        version: String,
        reason: String,
    },
    /// This process's executing image is positively not the restored regular executable installed
    /// for a `RolledBack` journal; exit immediately before UI or setup.
    Superseded,
}

/// A Windows app the person installed: one entry of the app list, kept in
/// `<home>/apps/apps.json` (`apps.rs`). Its environment is its own.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AppRecord {
    /// Stable id: `<env>-<n>`.
    pub id: String,
    pub name: String,
    pub env: String,
    /// The program, a `C:\` path in the environment.
    pub exe: String,
    /// Its icon (`.ico`), when the program has one.
    #[serde(default)]
    pub icon: Option<PathBuf>,
    /// Its launcher app in ~/Applications/vmmate, once made.
    #[serde(default)]
    pub launcher: Option<PathBuf>,
    /// The kernel-level anti-cheat the install found in it (`"anticheat"` of the install result
    /// and app record, crates/vmmate apps/anticheat.rs), e.g. "Easy Anti-Cheat".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anticheat: Option<String>,
    /// `"supported": false` of the install result: vmmate can't run it as it should (the person
    /// may still open it).
    #[serde(default = "supported_default")]
    pub supported: bool,
    /// A store game (block LS2, VMMATE_STORE_MACSTEAM=1): its client opens it, and when the
    /// client uninstalls it, its record and launcher go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreRef>,
}

/// A launch's one crash notice, as the controller decided it (never a modal dialog).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashNotice {
    /// The launch (its run id): one notice per launch.
    pub run: String,
    /// The program's file name, for an environment the app list does not name.
    pub program: String,
    /// Where the details are: the crash report in the run's record, else its log.
    pub details: String,
    /// When the controller decided it (Unix ms).
    pub at_ms: u64,
}

/// The store client that opens a store game, and the game's id in it (`apps open` runs
/// `<client> -silent -applaunch <appid>`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoreRef {
    /// `C:\...\steam.exe`
    pub client: String,
    pub appid: u64,
}

/// What `vmmate macsteam games` found: the environments whose client was read, and their
/// installed games.
pub type StoreScan = (Vec<String>, Vec<vmmate_macsteam::store::Game>);

/// A `vmmate macsteam` command's failure: (kind, message); kinds `steam_running`,
/// `steam_unknown`, `no_mac_steam`, `damaged`, `off`, `io`.
pub type MacSteamError = (String, String);

fn supported_default() -> bool {
    true
}

impl AppRecord {
    /// "Blocked by <name> anti-cheat" (or "Known problem"), for an app vmmate can't run
    /// as it should; None for the others.
    pub fn not_supported_label(&self) -> Option<String> {
        match (&self.anticheat, self.supported) {
            (Some(ac), _) => Some(crate::copy::not_supported_anticheat(ac)),
            (None, false) => Some(crate::copy::APP_NOT_SUPPORTED.into()),
            (None, true) => None,
        }
    }
}

/// Progress of "Install Windows App…".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallEvent {
    /// Making the app's space and copying the file in.
    Preparing,
    /// The installer's windows are open: the person answers them.
    InstallerOpen,
    /// The installer closed: finding what it installed.
    Finding,
    /// "Add Steam": the store client's installer is downloaded and checked.
    Downloading,
    /// Its silent install runs.
    SettingUp,
    /// Its first start on this Mac: it updates itself, then shows its sign-in window.
    FirstStart,
}

/// What an install added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub apps: Vec<AppRecord>,
    /// The file was a program, not an installer: it is the app (and opens at once).
    pub program: bool,
    /// "Add Steam": the client came up signed in already (`first_run.reached` "home").
    pub signed_in: bool,
}

/// Why an install ended without an app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    /// Not something vmmate runs; the text says what to do.
    NotSupported(String),
    /// The installer finished, but no app was found.
    NothingInstalled,
    /// The installer stopped or failed (details).
    InstallerFailed(String),
    Cancelled,
    /// The trial has ended and no licence key is saved.
    NeedsLicence,
    /// Anything else (details).
    Other(String),
}

/// How a Stop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stopped {
    Stopped,
    /// The app still shows a window after being asked to quit (a "save changes?" question):
    /// the person answers it, or chooses Force Quit.
    Asking,
    /// The app's windows are closed, but background processes (program file names) are still
    /// running in its environment: Force Quit ends them.
    Background(Vec<String>),
}

type Hook = Box<dyn FnMut() + Send>;

/// Cancellation shared by the UI and a worker. `cancel()` sets the flag and runs the hook a
/// worker registered (the CLI adapter kills its own child there), so cancel is immediate.
#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    hook: Arc<Mutex<Option<Hook>>>,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        if let Ok(mut h) = self.hook.lock()
            && let Some(f) = h.as_mut()
        {
            f();
        }
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
    /// Register what `cancel()` runs; runs it at once if already cancelled.
    pub fn on_cancel(&self, f: impl FnMut() + Send + 'static) {
        if let Ok(mut h) = self.hook.lock() {
            *h = Some(Box::new(f));
            if self.is_cancelled()
                && let Some(f) = h.as_mut()
            {
                f();
            }
        }
    }
    pub fn clear_hook(&self) {
        if let Ok(mut h) = self.hook.lock() {
            *h = None;
        }
    }
}

/// `vmmate apps files`: the folder to show, and whether everything on the app's drive was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppFiles {
    pub folder: PathBuf,
    pub checked: bool,
}

/// What "Collect Diagnostics…" would save (`vmmate diagnostics --json preview`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DiagPreview {
    /// One line per item (name, size, description) and what is never included.
    pub listing: String,
    /// The collected, redacted text (shown under "Details", cut for the alert).
    pub text: String,
    pub items: usize,
    pub total: u64,
}

/// What the app needs from the controller. Implemented by `cli::CliBackend` (shells out to the
/// bundled `vmmate`) and `fake::FakeBackend`.
/// A runtime an Open installs before the app starts (`profile_explain`'s `runtimes_pending`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRuntime {
    /// The catalogue id ("vcredist-x64").
    pub id: String,
    /// The controller's name for it (the publisher's product name).
    pub app: String,
    pub bytes: Option<u64>,
    /// This build cannot install it (no approved installer): Open goes on without it.
    pub unavailable: bool,
    /// Controller reported `"consent": "not-now"` for this game/runtime.
    pub not_now: bool,
}

/// What `profile_explain` tells Open before it launches the app: runtimes to install first,
/// and whether the game qualifies for the first-launch DLSS question.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpenExplain {
    pub runtimes: Vec<PendingRuntime>,
    pub dlss_offer: bool,
}

/// Synthetic [`PendingRuntime::id`] when `profile_explain` says the next Open updates the app's
/// Windows files first (`windows_update: true`).
pub const WINDOWS_UPDATE_ID: &str = "windows-update";

/// `open_app`'s error when the person stopped the update of the app's Windows files before it.
pub const OPEN_UPDATE_STOPPED: &str = "windows-update-stopped";

/// `open_app`'s error when the person cancelled the runtime install before it.
pub const OPEN_CANCELLED: &str = "cancelled";

/// `open_app`'s error when the trial has ended and no licence key is saved.
pub const OPEN_NEEDS_LICENCE: &str = "needs_license";

/// `open_app`'s error when a program of the app's environment runs already.
pub const OPEN_ALREADY: &str = "already-open";

pub trait Backend: Send + Sync {
    /// VMMate's data directory (`~/.vmmate`, or `VMMATE_HOME`): sizes, removal, run folders.
    fn home(&self) -> PathBuf;
    /// Whether a scripted run may record the person's answers: only the fake.
    fn scripted_answers(&self) -> bool {
        false
    }
    /// The `vmmate` binary agents use ("Connect AI Agent…", "Use VMMate in Terminal").
    fn cli_path(&self) -> PathBuf;
    /// Host checks: Apple Silicon, macOS floor, Rosetta, free disk.
    fn preflight(&self) -> Preflight;
    /// Runs Apple's Rosetta installer; called only after the user agreed to Apple's licence.
    fn install_rosetta(&self) -> Result<(), String>;
    /// First-launch order: fetch + verify engine → base_create → engine_warm →
    /// selftest. Returns the self-test verdict; setup errors are failures.
    fn prepare(&self, sink: &dyn Fn(SetupEvent)) -> Result<SelfTest, Failure>;
    /// Build the default base's Visual C++ runtime layer (`vmmate setup vcrun`).
    fn build_vc_layer(&self) {}
    /// Fetch and verify the signed update feed (docs/designs/updater.md).
    fn update_check(&self) -> UpdateCheck;
    /// Download, verify, stop the controller (its live apps too only with `force_stop`), swap
    /// the app in place and check it; on any failure the installed app is unchanged.
    fn update_install(
        &self,
        force_stop: bool,
        sink: &dyn Fn(UpdateStep),
    ) -> Result<(), UpdateError>;
    /// After a successful install: start the detached finisher that opens the new app (the
    /// caller quits right after).
    fn update_relaunch(&self) -> Result<(), String>;
    /// At start: confirm a just-installed update, or learn that one was rolled back.
    fn update_startup(&self) -> UpdateStartup;
    /// Protocol 2: bump the startup heartbeat while the new version is still starting.
    fn update_beat(&self) {}
    /// Protocol 2: confirm the update once ready; returns false if a rollback was already decided.
    fn update_commit(&self) -> bool {
        false
    }
    /// Protocol 2: report a rollback-worthy startup failure to the finisher.
    fn update_failed(&self, _reason: &str) {}
    /// Protocol 2: launch the backup's finisher for a postponed rollback.
    fn update_recover(&self) -> Result<(), String> {
        Err("not supported".into())
    }
    /// The person's default for new environments' internet (`network_set` without env).
    fn set_network_default(&self, on: bool) -> Result<(), String>;
    /// The person's "Offer DLSS in games" setting (`nvidia_set`).
    fn set_nvidia_ident(&self, mode: crate::prefs::NvidiaIdent) -> Result<(), String>;
    /// "Install Windows App…": a new environment from the default base, the file (or its whole
    /// folder when `folder` is true) copied in, an installer run with its windows on the Mac, the
    /// installed programs found. `file` is a copy in vmmate's data folder (the person's pick,
    /// staged by the app).
    fn install_app(
        &self,
        file: &Path,
        folder: bool,
        sink: &dyn Fn(InstallEvent),
        cancel: &Cancel,
    ) -> Result<Installed, InstallError>;
    /// "Add Steam" (block LS1, `vmmate store add <store>`): the store's client in an environment of
    /// its own, started once so the person signs in in its own window. A backend without stores
    /// answers NotSupported.
    fn add_store(
        &self,
        _store: &str,
        _sink: &dyn Fn(InstallEvent),
        _cancel: &Cancel,
    ) -> Result<Installed, InstallError> {
        Err(InstallError::NotSupported(
            crate::copy::STORE_UNAVAILABLE.into(),
        ))
    }
    /// Start the app (its windows on the Mac). Ok: the one-line notices its launch returned (a
    /// runtime licence a silent install accepted for the person: `cli::launch_notices`).
    fn open_app(&self, app: &AppRecord) -> Result<Vec<String>, String>;
    /// The runtimes the app's next Open needs first (its profile names them or the import check
    /// finds them missing), so the row can say so while Open runs. Empty: none, or unknown.
    fn runtimes_pending(&self, _app: &AppRecord) -> Vec<PendingRuntime> {
        vec![]
    }
    /// What `profile_explain` reports before Open starts the app (pending runtimes and whether
    /// the game qualifies for the first-launch DLSS question), in one controller call.
    fn explain_open(&self, app: &AppRecord) -> OpenExplain {
        OpenExplain {
            runtimes: self.runtimes_pending(app),
            dlss_offer: false,
        }
    }
    /// Stop the runtime install the app's Open is doing: it is rolled back and that Open ends
    /// with [`OPEN_CANCELLED`]. Too late: the Open just goes on. `false`: no install was running
    /// to stop (yet: that Open may still be waiting for its turn), so the caller asks again until
    /// that Open ends.
    fn cancel_open(&self, _app: &AppRecord) -> bool {
        true
    }
    /// The process showing one of the app's windows, to bring it to the front, and whether that
    /// window is on screen.
    fn app_window(&self, app: &AppRecord) -> Option<(i32, bool)>;
    /// Quit the app gracefully: WM_CLOSE to its windows, end-session to its hidden ones; if it
    /// is still open after a few seconds, `Asking` (never killed by a timer: a "Save changes?"
    /// question may be up). With `force` (Force Quit, confirmed by the person), stop it now.
    fn stop_app(&self, app: &AppRecord, force: bool) -> Result<Stopped, String>;
    /// Stop the app and delete its environment.
    fn remove_app(&self, app: &AppRecord) -> Result<(), String>;
    /// The environments with a live app (None: unknown).
    fn running_envs(&self) -> Option<Vec<String>>;
    /// Environments whose starter ended and whose leftovers show no window (`status`
    /// `"background"`; None: unknown).
    fn background_envs(&self) -> Option<Vec<String>> {
        Some(vec![])
    }
    /// Both [`Self::running_envs`] and [`Self::background_envs`] in one poll.
    fn poll_envs(&self) -> (Option<Vec<String>>, Option<Vec<String>>) {
        (self.running_envs(), self.background_envs())
    }
    /// Environments that still have processes to stop before deleting data (includes `"background"`
    /// leftovers in addition to [`Self::running_envs`]).
    fn unstopped_envs(&self) -> Option<Vec<String>> {
        self.running_envs()
    }
    /// The background base refresh, while it runs (None: none runs).
    fn base_refresh(&self) -> Option<BaseRefresh> {
        None
    }
    /// The crash notice the controller decided for environment `env`'s last launch (`status`'s
    /// `crash_notice`; VMMATE_CRASH_NOTICE=1, docs/designs/crash-notice.md). None: there is none.
    fn crash_notice(&self, _env: &str) -> Option<CrashNotice> {
        None
    }
    /// "Show Files in Finder": marks what macOS has to ask about, then names the folder.
    fn app_files(&self, app: &AppRecord) -> Result<AppFiles, String>;
    /// "Collect Diagnostics…": what would be saved (`vmmate diagnostics --json preview`).
    fn diag_preview(&self) -> Result<DiagPreview, String>;
    /// Save it (`vmmate diagnostics --json save`): the zip's path, in vmmate's data folder.
    fn diag_save(&self) -> Result<PathBuf, String>;
    /// `vmmate macsteam games`: the store games installed now (block LS2).
    fn store_games(&self) -> Result<StoreScan, String> {
        Err("store games are not available".into())
    }
    /// `vmmate macsteam <args>` (`status`, `sync`, `sync --add`, `undo`): its `ok` value.
    fn mac_steam(&self, _args: &[&str]) -> Result<serde_json::Value, MacSteamError> {
        Err(("io".into(), "Mac Steam is not available".into()))
    }
    /// Waiting AI agent approval requests (`vmmate share requests --json`) so the menu-bar app
    /// can ask the person instead of requiring a terminal.
    fn agent_requests(&self) -> Result<Vec<crate::agentask::AgentRequest>, String> {
        Ok(vec![])
    }
    /// Send the person's allow/deny answer for one waiting request (`vmmate share answer`).
    fn answer_agent_request(
        &self,
        _id: &str,
        _allow: bool,
    ) -> Result<(), crate::agentask::AnswerError> {
        Ok(())
    }
    /// Read whether agent environments may use the internet without asking
    /// (`vmmate share agent-internet status --json`).
    fn agent_internet_status(&self) -> Result<bool, String> {
        Ok(false)
    }
    /// Change whether agent environments may use the internet without asking
    /// (`vmmate share agent-internet on|off --json`), returning the state the controller reports.
    fn set_agent_internet(&self, on: bool) -> Result<bool, String> {
        Ok(on)
    }
}
