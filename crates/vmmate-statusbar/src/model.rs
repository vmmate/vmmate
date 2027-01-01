//! The app's state machine (UI spec 2A), pure Rust. Backend results and user actions come in
//! as `Msg`; `App::update` changes state and returns `Effect`s for the AppKit shell to carry
//! out (spawn a backend call, open a panel, copy text, announce, …). What the menu, icon and
//! task window show is derived from the state in `view.rs`. Nothing here touches AppKit, so
//! every state and transition is unit-tested.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

use vmmate_store::consent::{Answer, Component};
use vmmate_store::dlssask::Answer as DlssAnswer;

use crate::apps::{Beside, FolderPick, OpenedFile, Source};
use crate::backend::{
    AppFiles, AppRecord, BaseRefresh, DiagPreview, Failure, FailureKind, InstallError,
    InstallEvent, Installed, Issue, Preflight, SelfTest, SetupEvent, Stopped, UpdateCheck,
    UpdateError, UpdateOffer, UpdateStartup, UpdateStep,
};
use crate::copy;
use crate::prefs::{NvidiaIdent, Prefs};

/// Preflight blocked: recheck by itself every few seconds (2A).
pub const RECHECK_MS: u64 = 5_000;
/// Automatic update checks: at most once a day (docs/designs/updater.md).
pub const UPDATE_EVERY_S: u64 = 24 * 3600;
/// How often the menu-bar app reads the trial by itself.
const LICENCE_READ_MS: u64 = 24 * 3600 * 1000;
/// A due automatic check runs this long after launch (setup goes first).
pub const UPDATE_FIRST_MS: u64 = 30_000;
/// After a failed automatic check, try again this much later, doubling after each further failure
/// up to `UPDATE_EVERY_S` (an unreachable host, e.g. before updates.vmmate.com is live, costs one
/// quiet attempt a day; nothing is shown: only a manual check says it couldn't check).
pub const UPDATE_RETRY_S: u64 = 3600;
/// The wait before the next automatic check after `failures` unreached ones in a row (at least 1):
/// `UPDATE_RETRY_S`, doubled each time, never more than `UPDATE_EVERY_S`.
pub fn update_retry_s(failures: u32) -> u64 {
    let n = failures.saturating_sub(1).min(16);
    UPDATE_RETRY_S.saturating_mul(1 << n).min(UPDATE_EVERY_S)
}
/// How often a pending protocol-2 update sends a startup heartbeat.
pub const UPDATE_BEAT_MS: u64 = 5_000;
/// While an app runs (or was just opened or stopped), its running state is read this often.
pub const POLL_MS: u64 = 5_000;
/// How long an Open waits for the window of an app that runs, or for its end, and how often it
/// looks meanwhile (above `apps::FORWARD_EVERY`).
pub const REOPEN_MS: u64 = 8_000;
const REOPEN_LOOK_MS: u64 = 1_100;
/// How often the background base refresh's progress is read while it runs.
pub const BASE_REFRESH_POLL_MS: u64 = 2_000;
/// How long a Cancel that found no runtime install running waits before it asks again.
pub const CANCEL_OPEN_RETRY: std::time::Duration = std::time::Duration::from_millis(500);

/// What the window shows once vmmate is set up: the person's Windows apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Pane {
    #[default]
    Apps,
}

/// Note `vmmate_compatdb` adds for untested files; `copy.rs` leaves it out.
pub(crate) const UNTESTED_NOTE: &str = "VMMate has not tested this yet";

/// What a look for an app's window found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shown {
    OnScreen,
    /// Only one that is not on screen (minimized, in another space or never shown), and this look
    /// asked it to come forward.
    Hidden,
    /// None on screen, and none was asked to come forward.
    Nothing,
}

impl Shown {
    /// What a look found, and the process to bring forward. The `first` look of an Open asks any
    /// window; a later one takes the focus only for a window on screen, and only with `forward`.
    pub fn seen(w: Option<(i32, bool)>, first: bool, forward: bool) -> (Shown, Option<i32>) {
        match w {
            Some((pid, true)) => (Shown::OnScreen, (first || forward).then_some(pid)),
            Some((pid, false)) if first => (Shown::Hidden, Some(pid)),
            _ => (Shown::Nothing, None),
        }
    }
}

/// An Open whose app runs, until its window is in front.
#[derive(Debug, Clone, PartialEq)]
pub struct Reopen {
    /// The app's id.
    pub id: String,
    pub until_ms: u64,
    /// The last look found no window on screen.
    pub no_window: bool,
    /// A window that is not on screen (minimized, in another space) was brought forward already:
    /// later looks leave the focus alone.
    pub forward: bool,
}

/// One "Install Windows App…" in progress or just ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Install {
    /// The picked file's name.
    pub name: String,
    /// The picked file.
    pub path: PathBuf,
    /// Which pick this is (counts up per pick): a late "Will it run?" answer for an earlier pick
    /// of the same file is dropped.
    pub pick: u64,
    pub step: InstallStep,
    pub cancelling: bool,
    /// "Will it run?" for the picked file, once checked (docs/designs/will-it-run.md).
    pub will_run: Option<WillRun>,
    /// "Add Steam": the store whose client is added (no file was picked; block LS1).
    pub store: Option<String>,
    /// "Add Steam" done: the client came up signed in already (no sign-in to ask for).
    pub signed_in: bool,
    /// The folder beside a picked `.exe`, once the person chose "Copy Folder".
    pub folder: Option<FolderPick>,
}

/// The verdict for a picked installer, as the install screen shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct WillRun {
    pub verdict: vmmate_compatdb::Verdict,
    /// As shown: the verdict's words, or "Blocked by anti-cheat".
    pub label: String,
    /// Our own test result (else a prediction from the file).
    pub tested: bool,
    /// From the public anti-cheat list (not our test, not the file).
    pub listed: bool,
    /// Date of that result.
    pub date: Option<String>,
    pub notes: Vec<String>,
    /// vmmate has a profile for this title (docs/designs/no-bottles.md §3.9): the runtimes it
    /// names, installed at the first Open (empty: only settings).
    pub setup: Option<Vec<String>>,
}

impl WillRun {
    /// [`WillRun::from_answer`] plus the title profile the answer's entry has in `db`.
    pub fn from_answer_in(db: &vmmate_compatdb::Db, a: &vmmate_compatdb::Answer) -> WillRun {
        let mut w = WillRun::from_answer(a);
        w.setup = a
            .matched
            .as_ref()
            .and_then(|m| db.profile_for_entry(&m.id))
            .map(|p| p.runtimes.iter().take(4).cloned().collect());
        w
    }

    pub fn from_answer(a: &vmmate_compatdb::Answer) -> WillRun {
        WillRun {
            setup: None,
            verdict: a.verdict,
            label: a.label.to_string(),
            tested: a.source == vmmate_compatdb::Source::Tested,
            listed: a.source == vmmate_compatdb::Source::AntiCheatList,
            date: a.tested.clone(),
            notes: a.notes.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum InstallStep {
    /// "Will it run?" is reading the picked file; nothing is installed yet.
    Checking,
    /// "Problem found": waiting for Install Anyway or Cancel.
    Paused,
    Preparing,
    InstallerOpen,
    Finding,
    /// "Add Steam": downloading and checking the client's installer.
    Downloading,
    /// Its silent install.
    SettingUp,
    /// Its first start (it updates itself).
    FirstStart,
    /// Installed: the ids of the new apps.
    Done(Vec<String>),
    Failed(InstallError),
}

impl Install {
    pub fn working(&self) -> bool {
        matches!(
            self.step,
            InstallStep::Checking
                | InstallStep::Paused
                | InstallStep::Preparing
                | InstallStep::InstallerOpen
                | InstallStep::Finding
                | InstallStep::Downloading
                | InstallStep::SettingUp
                | InstallStep::FirstStart
        )
    }

    /// The installer has been started (a worker runs that Cancel has to stop).
    pub fn started(&self) -> bool {
        matches!(
            self.step,
            InstallStep::Preparing
                | InstallStep::InstallerOpen
                | InstallStep::Finding
                | InstallStep::Downloading
                | InstallStep::SettingUp
                | InstallStep::FirstStart
        )
    }
}

/// What a person can do to one app (its row in the window, its submenu).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppOp {
    Open,
    Stop,
    ForceStop,
    Remove,
    AddLauncher,
    ShowLauncher,
    /// Show the files saved in this app in the Finder: always possible, also after the trial.
    ShowFiles,
    /// Cancel the runtime install this app's Open is doing first.
    CancelSetup,
    /// Toggle per-game DLSS offer ("Offer DLSS in This Game").
    ToggleDlss,
}

impl AppOp {
    /// Tags leave room for this many operations per app.
    pub const STRIDE: isize = 16;
    pub const ALL: [AppOp; 9] = [
        AppOp::Open,
        AppOp::Stop,
        AppOp::ForceStop,
        AppOp::Remove,
        AppOp::AddLauncher,
        AppOp::ShowLauncher,
        AppOp::CancelSetup,
        AppOp::ToggleDlss,
        AppOp::ShowFiles,
    ];
    pub fn index(self) -> usize {
        AppOp::ALL.iter().position(|o| *o == self).unwrap_or(0)
    }
}

/// What the row keeps of an Open's runtimes: the first one it installs and the first it can't.
pub fn runtime_notes(
    pending: Vec<crate::backend::PendingRuntime>,
) -> Vec<crate::backend::PendingRuntime> {
    let (missing, install): (Vec<_>, Vec<_>) = pending.into_iter().partition(|r| r.unavailable);
    install
        .into_iter()
        .take(1)
        .chain(missing.into_iter().take(1))
        .collect()
}

/// Why a licence key was not accepted or saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LicenceProblem {
    Incomplete,
    NotGenuine,
    NewerVersion,
    NotSaved,
}

impl From<vmmate_key::KeyError> for LicenceProblem {
    fn from(e: vmmate_key::KeyError) -> Self {
        match e {
            vmmate_key::KeyError::Incomplete => LicenceProblem::Incomplete,
            vmmate_key::KeyError::NotGenuine => LicenceProblem::NotGenuine,
            vmmate_key::KeyError::NewerVersion => LicenceProblem::NewerVersion,
        }
    }
}

/// Active licence screen state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LicenceAsk {
    Offer,
    Enter {
        text: String,
        problem: Option<LicenceProblem>,
        from_offer: bool,
    },
    Thanks(vmmate_key::Key),
}

/// One Microsoft component consent prompt currently shown or queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consent {
    pub component: Component,
    /// App ids waiting on this answer before their Open continues.
    pub waiting: Vec<String>,
}

/// One per-game DLSS question currently shown or queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DlssAsk {
    pub id: String,
    pub name: String,
    pub env: String,
    pub exe: String,
    /// Start the game right after the question ends (true for Open from VMMate, false for a
    /// launcher notification shown after the game exits).
    pub launch_after: bool,
    /// Microsoft components this Open proceeded without (carried from `explain_open`).
    pub lacks: Vec<Component>,
    /// Runtime status notes carried from `explain_open`.
    pub notes: Vec<crate::backend::PendingRuntime>,
}

/// A game launch waiting for `set_nvidia_ident(Auto)` to settle before `open_app` runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DlssLaunch {
    pub id: String,
    pub lacks: Vec<Component>,
    pub notes: Vec<crate::backend::PendingRuntime>,
}

/// What an Open worker does before calling `open_app`, given the app's pending runtimes,
/// recorded consent answers, and components skipped in this session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenPlan {
    NeedConsent(Component),
    Proceed {
        lacks: Vec<Component>,
        notes: Vec<crate::backend::PendingRuntime>,
    },
}

/// What an Open worker decides from `explain_open`: Microsoft consent comes first, then the
/// first-launch DLSS question, then the launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenDecision {
    NeedConsent(Component),
    NeedDlss {
        lacks: Vec<Component>,
        notes: Vec<crate::backend::PendingRuntime>,
    },
    Proceed {
        lacks: Vec<Component>,
        notes: Vec<crate::backend::PendingRuntime>,
    },
}

/// Pure Open worker consent + DLSS offer check shared by the AppKit shell and headless drive mode.
pub fn plan_open_with_dlss(
    explained: crate::backend::OpenExplain,
    app: &AppRecord,
    answers: &BTreeMap<Component, Answer>,
    skipped: &BTreeSet<Component>,
    dlss_answer: Option<DlssAnswer>,
    nvidia_chosen: bool,
) -> OpenDecision {
    match plan_open(explained.runtimes, answers, skipped) {
        OpenPlan::NeedConsent(c) => OpenDecision::NeedConsent(c),
        OpenPlan::Proceed { lacks, notes } => {
            if explained.dlss_offer
                && app.store.is_none()
                && dlss_answer.is_none()
                && !nvidia_chosen
            {
                OpenDecision::NeedDlss { lacks, notes }
            } else {
                OpenDecision::Proceed { lacks, notes }
            }
        }
    }
}

/// Pure Open worker consent check shared by the AppKit shell and headless drive mode.
pub fn plan_open(
    pending: Vec<crate::backend::PendingRuntime>,
    answers: &BTreeMap<Component, Answer>,
    skipped: &BTreeSet<Component>,
) -> OpenPlan {
    let pending: Vec<_> = pending
        .into_iter()
        .map(|mut r| {
            if !r.unavailable
                && vmmate_store::consent::of_dependency(&r.id).is_some_and(|c| !c.offered())
            {
                r.unavailable = true;
            }
            r
        })
        .collect();
    let mut distinct = Vec::new();
    for r in &pending {
        if !r.unavailable
            && let Some(c) = vmmate_store::consent::of_dependency(&r.id)
            && !distinct.contains(&c)
        {
            distinct.push(c);
        }
    }
    let mut lacks = Vec::new();
    for c in distinct {
        if c == Component::DirectX {
            if answers.get(&c) == Some(&Answer::Agreed) {
                continue;
            }
            let not_now = pending.iter().any(|r| {
                !r.unavailable
                    && r.not_now
                    && vmmate_store::consent::of_dependency(&r.id) == Some(c)
            });
            if not_now || skipped.contains(&c) {
                lacks.push(c);
            } else {
                return OpenPlan::NeedConsent(c);
            }
            continue;
        }
        match answers.get(&c).copied() {
            Some(Answer::Agreed) => {}
            Some(Answer::NotNow) => lacks.push(c),
            None if skipped.contains(&c) => lacks.push(c),
            None => return OpenPlan::NeedConsent(c),
        }
    }
    let kept: Vec<_> = pending
        .into_iter()
        .filter(|r| {
            r.unavailable
                || vmmate_store::consent::of_dependency(&r.id).is_none_or(|c| !lacks.contains(&c))
        })
        .collect();
    OpenPlan::Proceed {
        lacks,
        notes: runtime_notes(kept),
    }
}

/// An app operation in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppBusy {
    Opening,
    Stopping,
    Removing,
    AddingLauncher,
}

/// What an app operation did.
#[derive(Debug, Clone, PartialEq)]
pub enum AppOpDone {
    /// With the launch's notices (a runtime licence accepted for the person), one notification
    /// each.
    Opened(Vec<String>),
    Stopped(Stopped),
    Removed,
    Launcher(PathBuf),
}

/// "Collect Diagnostics…" in progress (one at a time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagStage {
    /// `diagnostics preview` is running.
    Collecting,
    /// The preview is shown: Save or Cancel.
    Asking,
    /// `diagnostics save` is running.
    Saving,
}

/// Tags of per-app buttons: `APP_TAG + index * STRIDE + op`.
pub const APP_TAG: isize = 10_000;

/// One-time setup (2A rows above "Ready").
#[derive(Debug, Clone, PartialEq)]
pub enum Setup {
    /// Before the preflight answer.
    Starting,
    Blocked(Vec<Issue>),
    NeedsRosetta {
        installing: bool,
    },
    Downloading {
        done: u64,
        total: u64,
        eta_s: Option<u64>,
        offline: bool,
    },
    CheckingDownload,
    Preparing,
    SelfTest,
    SelfTestFailed {
        diagnostics: String,
    },
    /// Engine setup failed (download failed, blocked engine, …).
    SetupFailed(Failure),
    Ready,
}

impl Setup {
    /// Setup is doing work right now (removal refuses, quit cleans up).
    pub fn busy(&self) -> bool {
        matches!(
            self,
            Setup::Starting
                | Setup::Downloading { .. }
                | Setup::CheckingDownload
                | Setup::Preparing
                | Setup::SelfTest
        ) || matches!(self, Setup::NeedsRosetta { installing: true })
    }
}

/// Every user command, from buttons and menu items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    CopyDiagnostics,
    CheckUpdates,
    InstallUpdate,
    TryAgain,
    CheckAgain,
    InstallRosetta,
    ToggleDetails,
    ConnectAgent,
    AddToPath,
    OpenSettings,
    About,
    RemoveData,
    Quit,
    /// The "Windows apps can use the internet" switch (new environments; network.md).
    ToggleInternet,
    /// The "Allow internet access for AI agents" switch (controller `share agent-internet`).
    ToggleAgentInternet,
    /// A choice of the "Offer DLSS in games" submenu
    /// (docs/designs/perfmode.md PM4).
    SetNvidia(NvidiaIdent),
    /// "Install Windows App…": the open panel.
    InstallApp,
    /// The window, showing the app list.
    ShowApps,
    CancelInstall,
    /// "Done" after an install ended.
    CloseInstall,
    /// "Open <app>" after an install.
    OpenInstalled,
    /// "Install Anyway" on a paused install ("Problem found").
    InstallAnyway,
    /// "Collect Diagnostics…": preview, then Save or Cancel.
    CollectDiagnostics,
    /// "Report a Problem…" in the menu.
    ReportProblem,
    /// "Report a Problem…" on an install that failed.
    ReportInstall,
    /// "Add Games to Mac Steam" (block LS2).
    AddToMacSteam,
    /// "Remove Games from Mac Steam" (block LS2).
    UndoMacSteam,
    /// An operation on the app at this index of the list.
    App(u16, AppOp),
    /// "Add Steam…" (block LS1; with VMMATE_STORE_STEAM1=1).
    AddSteam,
    /// Agree to Microsoft's license terms on the active consent screen.
    ConsentAgree,
    /// Decline for now on the active consent screen.
    ConsentNotNow,
    /// Open Microsoft's license terms URL for the active consent screen.
    ConsentTerms,
    /// "Microsoft Components…": ask offered components not yet agreed.
    Components,
    /// "Turn On for All DLSS Games" on the DLSS question screen.
    DlssAll,
    /// "Only This Game" on the DLSS question screen.
    DlssThisGame,
    /// "Not Now" on the DLSS question screen.
    DlssNotNow,
    /// Open the licence screen from Settings.
    LicenceWindow,
    /// "Buy…" on the licence offer screen.
    LicenceBuy,
    /// "Enter Key…" on the licence offer screen.
    LicenceEnter,
    /// "Not Now" on the licence offer screen.
    LicenceNotNow,
    /// "Use Key" on the enter-key screen.
    LicenceUseKey,
    /// "Find My Key" on the enter-key screen.
    LicenceFindKey,
    /// "Cancel" on the enter-key screen.
    LicenceCancel,
    /// "Done" on the thank-you screen.
    LicenceDone,
    /// "Renew…" on the update-renewal alert.
    LicenceRenew,
    /// "Use VMMate" in Settings: open .exe and .msi files with VMMate.
    OpenWithVmmate,
}

impl Action {
    pub const ALL: [Action; 47] = [
        Action::CopyDiagnostics,
        Action::CheckUpdates,
        Action::InstallUpdate,
        Action::TryAgain,
        Action::CheckAgain,
        Action::InstallRosetta,
        Action::ToggleDetails,
        Action::ConnectAgent,
        Action::AddToPath,
        Action::OpenSettings,
        Action::About,
        Action::RemoveData,
        Action::Quit,
        Action::ToggleInternet,
        Action::SetNvidia(NvidiaIdent::Off),
        Action::SetNvidia(NvidiaIdent::Auto),
        Action::SetNvidia(NvidiaIdent::On),
        Action::InstallApp,
        Action::ShowApps,
        Action::CancelInstall,
        Action::CloseInstall,
        Action::OpenInstalled,
        Action::InstallAnyway,
        Action::CollectDiagnostics,
        Action::AddSteam,
        Action::AddToMacSteam,
        Action::UndoMacSteam,
        Action::ToggleAgentInternet,
        Action::ConsentAgree,
        Action::ConsentNotNow,
        Action::ConsentTerms,
        Action::Components,
        Action::DlssAll,
        Action::DlssThisGame,
        Action::DlssNotNow,
        Action::ReportProblem,
        Action::ReportInstall,
        Action::LicenceWindow,
        Action::LicenceBuy,
        Action::LicenceEnter,
        Action::LicenceNotNow,
        Action::LicenceUseKey,
        Action::LicenceFindKey,
        Action::LicenceCancel,
        Action::LicenceDone,
        Action::LicenceRenew,
        Action::OpenWithVmmate,
    ];
    /// Stable integer for AppKit tags.
    pub fn tag(self) -> isize {
        if let Action::App(i, op) = self {
            return APP_TAG + i as isize * AppOp::STRIDE + op.index() as isize;
        }
        Action::ALL.iter().position(|a| *a == self).unwrap_or(0) as isize
    }
    pub fn from_tag(t: isize) -> Option<Action> {
        if t >= APP_TAG {
            let r = t - APP_TAG;
            let i = u16::try_from(r / AppOp::STRIDE).ok()?;
            return AppOp::ALL
                .get((r % AppOp::STRIDE) as usize)
                .map(|op| Action::App(i, *op));
        }
        usize::try_from(t)
            .ok()
            .and_then(|i| Action::ALL.get(i).copied())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Launched,
    Preflight(Preflight),
    RosettaAgreed,
    RosettaDone(Result<(), String>),
    Setup(SetupEvent),
    SetupDone(Result<SelfTest, Failure>),
    /// An update check finished (`manual`: the user asked, so the answer is shown).
    UpdateChecked {
        manual: bool,
        result: UpdateCheck,
    },
    UpdateProgress(UpdateStep),
    UpdateDone(Result<(), UpdateError>),
    /// The user agreed to stop the open Windows apps for the update.
    UpdateStopConfirmed,
    /// The "Check for updates automatically" box.
    AutoUpdate(bool),
    UpdateStartup(UpdateStartup),
    /// Result of the async protocol-2 journal commit (`true` = confirmed, `false` = rejected).
    UpdateCommitted(bool),
    /// The new version is installed but the relaunch could not be started: the user quits and
    /// reopens vmmate.
    RelaunchFailed,
    Tick(u64),
    Act(Action),
    ValueEdited(String),
    QuitConfirmed,
    RemoveDataConfirmed,
    DataRemoved(Result<(), String>),
    /// The app list as saved (at launch).
    AppsLoaded(Vec<AppRecord>),
    /// A file to install: picked in the open panel or dropped on the menu-bar icon.
    InstallFile(PathBuf),
    /// Files opened from the Finder: Windows installers and programs, and how many others there
    /// were (another kind of file, or gone).
    FilesOpened {
        files: Vec<OpenedFile>,
        other: usize,
    },
    /// [`Effect::OpenedNotice`] was read, or not shown yet: another question is on screen.
    OpenedNoticed {
        shown: bool,
    },
    /// The answer to [`Effect::AskOpened`].
    OpenedAnswer(OpenedFile, OpenedAnswer),
    /// The files apps were added from, as saved (at launch, before [`Msg::AppsLoaded`]).
    SourcesLoaded(Vec<Source>),
    /// The file the running install was made from (just before its [`Msg::InstallDone`]).
    InstalledFrom(OpenedFile),
    Install(InstallEvent),
    /// "Will it run?" for a picked file (`None`: it could not be checked; the install goes on).
    InstallVerdict {
        pick: u64,
        path: PathBuf,
        will_run: Option<WillRun>,
    },
    /// What [`Effect::LookBeside`] found beside a picked `.exe`.
    BesideLooked {
        pick: u64,
        path: PathBuf,
        beside: Beside,
    },
    /// The person's answer to [`Effect::AskFolder`].
    FolderAnswer {
        pick: u64,
        answer: FolderAnswer,
    },
    InstallDone(Result<Installed, InstallError>),
    /// The person confirmed removing this app (by id).
    RemoveAppConfirmed(String),
    AppDone {
        id: String,
        op: AppOp,
        result: Result<AppOpDone, String>,
    },
    /// The app's Open installs this runtime first (the row says so until the Open ends).
    /// A Cancel found no runtime install running yet ([`Effect::CancelOpen`], after
    /// [`CANCEL_OPEN_RETRY`]): it is asked again while that Open runs.
    CancelOpenMissed(String),
    AppRuntime {
        id: String,
        runtime: crate::backend::PendingRuntime,
    },
    /// The background base refresh's progress (None: none runs).
    BaseRefresh(Option<BaseRefresh>),
    /// The environments with a live app (None: couldn't tell).
    Running(Option<Vec<String>>),
    /// The environments with background leftovers only (None: couldn't tell).
    Background(Option<Vec<String>>),
    /// The controller says environment `0`'s launch has a crash notice (a wake-up only: any
    /// process can post it, so the notice itself is read from the controller).
    CrashNoticePosted(String),
    /// What the controller holds for that environment (None: no notice).
    CrashNotice {
        env: String,
        notice: Option<crate::backend::CrashNotice>,
    },
    /// The menu is opening: refresh the running state (the menu shows what is known now).
    MenuOpened,
    /// Open a file or app the way Finder does (an app's launcher).
    OpenPath(PathBuf),
    /// The person confirmed "Force Quit <App>…" (by id).
    ForceQuitConfirmed(String),
    /// An app command chosen in a menu, for the app (by id) the menu showed.
    AppMenu {
        id: String,
        op: AppOp,
    },
    /// "Collect Diagnostics…": the preview, or why there is none.
    DiagPreviewed(Result<DiagPreview, String>),
    /// The person chose Save under the preview.
    DiagSaveConfirmed,
    /// The person chose Cancel under the preview.
    DiagCancelled,
    /// Saved: the zip in vmmate's data folder, or why not.
    DiagSaved(Result<PathBuf, String>),
    /// The store games installed now (block LS2), or why they could not be read.
    StoreGames(Result<crate::backend::StoreScan, String>),
    /// Store games' launchers made: (app id, the launcher or why not).
    StoreLaunchers(Vec<(String, Result<PathBuf, String>)>),
    /// The controller did not take the "Offer DLSS in games" choice
    /// `mode`: the menu's check mark goes back to `previous`.
    NvidiaFailed {
        mode: NvidiaIdent,
        previous: Option<NvidiaIdent>,
    },
    /// The controller did not take the internet default `on`, and why.
    NetworkFailed {
        on: bool,
        error: String,
    },
    /// The controller took the internet default.
    NetworkDone,
    /// The controller's internet default, read when Settings opens.
    NetworkRead(bool),
    /// The controller took an "Offer DLSS in games" choice.
    NvidiaDone,
    /// The controller's "Offer DLSS in games" setting, read at menu open
    /// (None: no choice made).
    NvidiaRead(Option<NvidiaIdent>),
    /// A `vmmate macsteam` command ended.
    MacSteamDone {
        op: MacSteamOp,
        result: Result<serde_json::Value, crate::backend::MacSteamError>,
    },
    /// "Report a Problem…" on the alert about an app that didn't open.
    ReportApp(String),
    /// Distributed notification wake-up: check the controller for waiting AI agent requests.
    AgentRequestPosted,
    /// Waiting AI agent requests returned by `vmmate share requests --json`.
    AgentRequestsFetched(Result<Vec<crate::agentask::AgentRequest>, String>),
    /// Outcome of showing one AI agent approval question to the person.
    AgentRequestDecision {
        id: String,
        decision: crate::agentask::Decision,
    },
    /// Result of sending the person's allow/deny decision to `vmmate share answer`.
    AgentRequestAnswered {
        id: String,
        result: Result<(), crate::agentask::AnswerError>,
    },
    /// Initial state of "Allow internet access for AI agents" read from the controller at start.
    AgentInternetLoaded(Result<bool, String>),
    /// The person confirmed turning "Allow internet access for AI agents" on.
    AgentInternetOnConfirmed,
    /// Result of toggling "Allow internet access for AI agents" via the controller.
    AgentInternetChanged(Result<bool, String>),
    /// Recorded Microsoft component consent answers read at launch.
    ConsentRead(BTreeMap<Component, Answer>),
    /// Recorded per-game DirectX "Not Now" keys read from `component-games.json`.
    DirectXGamesRead(BTreeSet<String>),
    /// The person's DirectX "Not Now" could not be saved: it counts until VMMate quits.
    DirectXNotNowUnsaved,
    /// `vmmate apps open` notified that this app needs DirectX (already ran: attach without
    /// relaunching afterwards).
    DirectXConsentNotified(String),
    /// A component needs the person's agreement (`app`: Some from Open, None from a launcher).
    ConsentNeeded {
        component: Component,
        app: Option<String>,
    },
    /// Recording the person's consent answer finished.
    ConsentRecorded {
        component: Component,
        result: Result<Answer, String>,
    },
    /// Drive/scripted run skipped consent without recording an answer.
    ConsentSkipped(Component),
    /// An app's Open proceeded without this Microsoft component.
    AppLacks {
        id: String,
        component: Component,
    },
    /// Recorded per-game DLSS answers and global-served game keys (`answers: None`: damaged file).
    DlssRead {
        answers: Option<BTreeMap<String, DlssAnswer>>,
        seen: BTreeSet<String>,
    },
    /// Pending asks recorded by `vmmate apps open` while VMMate was closed.
    PendingAsks(vmmate_store::asks::Pending),
    /// An Open from VMMate found a DLSS offer with no recorded answer.
    DlssNeeded {
        id: String,
        lacks: Vec<Component>,
        notes: Vec<crate::backend::PendingRuntime>,
    },
    /// Recording a per-game DLSS answer finished.
    DlssRecorded {
        id: String,
        env: String,
        exe: String,
        answer: DlssAnswer,
        result: Result<(), String>,
    },
    /// `vmmate apps open` posted `app.vmmate.dlss-offer` for this app id.
    DlssOfferPosted(String),
    /// Current licence state read from the data folder (`None`: switch off).
    LicenceRead(Option<vmmate_key::Licence>),
    /// `Effect::ShowAppFiles` finished for the app called `name`.
    AppFiles {
        name: String,
        result: Result<AppFiles, String>,
    },
    /// Entering a licence key finished.
    LicenceEntered(Result<vmmate_key::Key, LicenceProblem>),
    /// `Effect::ShowApp` or `FindApp` ended for this app.
    AppShown(String, Shown),
    /// The task window was closed by the person.
    WindowClosed,
    /// The person opened VMMate again while it runs.
    Reopened,
    /// The person chose VMMate for .exe and .msi files in Settings, and it opens both now.
    OpensWindowsFiles,
    /// The person chose "Use VMMate" while macOS's earlier question is still open.
    OpenWithAsking,
}

/// What is asked of Mac Steam (block LS2, `vmmate macsteam`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacSteamOp {
    /// Whether vmmate's games are in it (at launch).
    Status,
    /// After store games came or went: follow them (only once the person added them).
    Sync,
    /// "Add Games to Mac Steam".
    Add,
    /// "Remove Games from Mac Steam".
    Undo,
}

impl MacSteamOp {
    pub fn args(self) -> &'static [&'static str] {
        match self {
            MacSteamOp::Status => &["status"],
            MacSteamOp::Sync => &["sync"],
            MacSteamOp::Add => &["sync", "--add"],
            MacSteamOp::Undo => &["undo"],
        }
    }
}

/// What saving a DirectX "Not Now" says: a failed save never keeps the game from starting.
pub(crate) fn directx_not_now_saved(r: std::io::Result<()>) -> Msg {
    match r {
        Ok(()) => Msg::ConsentRecorded {
            component: Component::DirectX,
            result: Ok(Answer::NotNow),
        },
        Err(e) => {
            eprintln!("vmmate-statusbar: DirectX Not Now was not saved: {e}");
            Msg::DirectXNotNowUnsaved
        }
    }
}

/// How often the store clients' installs are read again while the switch is on.
pub const STORE_SCAN_MS: u64 = 60_000;

/// At most this many files opened from the Finder wait for their question.
pub const OPENED_MAX: usize = 10;
/// Another question was on screen: a file's own question is tried again this much later.
pub const OPENED_RETRY_MS: u64 = 1_000;

/// The person's answer to the question about a file opened from the Finder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenedAnswer {
    Open,
    Cancel,
    /// The files that wait are dropped too.
    CancelAll,
    /// Not asked yet: another question is on screen.
    Later,
}

/// The person's answer to [`Effect::AskFolder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderAnswer {
    Folder,
    File,
    Cancel,
    /// Not asked yet: another modal alert is on screen.
    Later,
}

/// What "Copy diagnostics" copies (the self-test verdicts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Diag {
    SelfTest(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Preflight,
    ConfirmRosetta,
    InstallRosetta,
    Prepare,
    ShowInFinder(PathBuf),
    /// Show the files saved in this app in the Finder.
    ShowAppFiles(AppRecord),
    /// The reminder of the trial's last days, unless it was shown before, here or by a launcher.
    RemindOfTrial(u64),
    ConnectAgent(String),
    CopyDiagnostics(Diag),
    CheckUpdates {
        manual: bool,
    },
    /// Ask: install the offered update now?
    OfferUpdate(String),
    /// Tell the user the offered update needs a renewal.
    OfferRenewal(String),
    InstallUpdate {
        force_stop: bool,
    },
    ConfirmStopForUpdate,
    /// Start the finisher and quit; the new version opens.
    Relaunch,
    /// Confirm a just-installed update, or learn of a rollback.
    UpdateStartup,
    /// Protocol 2: send a startup heartbeat to the finisher.
    UpdateBeat,
    /// Protocol 2: confirm the update once startup reaches Ready.
    UpdateCommit,
    /// Protocol 2: report a rollback-worthy startup failure to the finisher.
    UpdateFailed(String),
    /// Protocol 2: spawn the backup's finisher for a postponed rollback.
    UpdateRecover,
    AddToPath,
    OpenSettings,
    ShowAbout,
    ConfirmRemoveData,
    RemoveData,
    Alert(String),
    /// A plain-language alert; `details` (the raw controller message) sits in a "Details"
    /// disclosure under it, closed.
    AlertDetails {
        text: String,
        details: String,
        /// The app that didn't open: the alert offers "Report a Problem…" about it.
        report: Option<String>,
    },
    /// Ask macOS to open .exe and .msi files with VMMate (`open_with`), by itself or because the
    /// person chose it in Settings ([`Msg::OpensWindowsFiles`] answers).
    OpenWithVmmate {
        by_person: bool,
    },
    /// Ask, then open the public report form in the browser, about this program when there is one.
    ReportProblem(Option<String>),
    Terminate,
    Announce(String),
    Notify(String),
    /// Read the controller's crash notice for this environment ([`Msg::CrashNotice`] answers).
    FetchCrashNotice(String),
    /// A launch's one crash notice: a notification of its own (by run), never a dialog.
    NotifyCrash {
        run: String,
        text: String,
    },
    SavePrefs,
    /// "Remove vmmate data…": clear vmmate's saved settings (its defaults domain).
    ClearPrefs,
    OpenWindow,
    /// Tell the controller the person's default for new environments' internet.
    /// ([`Msg::NetworkDone`] or [`Msg::NetworkFailed`] answers).
    SetNetworkDefault(bool),
    /// Read that default from the controller's home ([`Msg::NetworkRead`] answers).
    ReadNetworkDefault,
    /// Tell the controller the person's "Offer DLSS in games" choice; if
    /// it refuses, [`Msg::NvidiaFailed`] puts `previous` back.
    SetNvidiaIdent {
        mode: NvidiaIdent,
        previous: Option<NvidiaIdent>,
    },
    /// Read the controller's "Offer DLSS in games" setting (its
    /// `nvidia-ident.json`), so the check mark follows `vmmate call nvidia_set`; answered by
    /// [`Msg::NvidiaRead`] before the menu is built.
    ReadNvidia,
    LoadApps,
    SaveApps,
    /// The open panel for an installer or program.
    PickInstaller,
    /// Say something about files opened from the Finder, never on top of another question
    /// ([`Msg::OpenedNoticed`] answers).
    OpenedNotice(String),
    /// Ask about a file opened from the Finder ([`Msg::OpenedAnswer`] answers); `more` others wait.
    AskOpened {
        file: OpenedFile,
        more: usize,
    },
    /// "Will it run?" for a picked file, before anything is installed.
    CheckWillRun {
        pick: u64,
        path: PathBuf,
    },
    /// Stop the running "Will it run?" file check (its pick was cancelled): it stops reading and
    /// hashing at once instead of finishing up to 512 MiB for nothing.
    CancelWillRun,
    /// Look at the folder beside a picked `.exe` (`Msg::BesideLooked` answers).
    LookBeside {
        pick: u64,
        path: PathBuf,
    },
    /// Ask whether to copy the whole folder or only the file (`Msg::FolderAnswer` answers).
    AskFolder {
        pick: u64,
        file: String,
        beside: Beside,
    },
    StartInstall(PathBuf),
    /// "Add Steam": `vmmate store add <store>` (block LS1).
    StartStore(String),
    CancelInstall,
    ConfirmQuitInstall,
    OpenApp(AppRecord),
    /// Start the app directly (`open_app`) after pre-open questions finished.
    LaunchApp(AppRecord),
    /// Bring a running app's window to the front.
    ShowApp(AppRecord),
    /// Look for the app's window again after [`Effect::ShowApp`] found none on screen, and with
    /// `forward` bring it forward once it is there.
    FindApp {
        app: AppRecord,
        forward: bool,
    },
    /// Cancel the runtime install this app's Open is doing.
    CancelOpen(AppRecord),
    StopApp {
        app: AppRecord,
        force: bool,
    },
    /// Ask: remove this app (and the others installed with it)?
    ConfirmRemoveApp {
        app: AppRecord,
        also: Vec<String>,
    },
    /// Remove the app's environment (every app of it) and launchers.
    RemoveApp(Vec<AppRecord>),
    MakeLauncher(AppRecord),
    PollRunning,
    /// Read the background base refresh's progress ([`Msg::BaseRefresh`] answers).
    PollBaseRefresh,
    OpenPath(PathBuf),
    /// Ask: force quit this app? Unsaved changes will be lost.
    ConfirmForceQuit(AppRecord),
    /// Collect what "Collect Diagnostics…" would save (backend `diag_preview`).
    DiagPreview,
    /// Show the preview with Save and Cancel.
    ConfirmDiagSave(DiagPreview),
    /// Save it (backend `diag_save`).
    DiagSave,
    /// Read the store clients' installed games (backend `store_games`).
    ScanStoreGames,
    /// Make these store games' launchers, quietly (no Finder window, no alert).
    MakeStoreLaunchers(Vec<AppRecord>),
    /// Remove these store games' launchers and icons (their client uninstalled them).
    ForgetStoreApps(Vec<AppRecord>),
    /// A `vmmate macsteam` command, after the app list is saved (it reads the launchers there).
    MacSteam(MacSteamOp),
    /// Read waiting AI agent requests from the controller (`vmmate share requests --json`).
    FetchAgentRequests,
    /// Ask the person to allow or deny one waiting AI agent request.
    AskAgentRequest(crate::agentask::AgentRequest),
    /// Send the person's decision for one request (`vmmate share answer`).
    AnswerAgentRequest {
        id: String,
        allow: bool,
    },
    /// Read the controller's current "Allow internet access for AI agents" state.
    FetchAgentInternet,
    /// Confirm before turning "Allow internet access for AI agents" on.
    ConfirmAgentInternetOn,
    /// Update "Allow internet access for AI agents" in the controller.
    SetAgentInternet(bool),
    /// Read recorded Microsoft component consent answers (`Msg::ConsentRead`).
    ReadConsent,
    /// Notify the shell that a consent screen is shown (drive/headless returns `ConsentSkipped`).
    AskConsent(Component),
    /// Record the person's consent answer (`Msg::ConsentRecorded`).
    RecordConsent {
        component: Component,
        answer: Answer,
    },
    /// Record per-game DirectX "Not Now" answers for `(env, exe)` pairs (`Msg::ConsentRecorded`).
    RecordDirectXNotNow(Vec<(String, String)>),
    /// Build the default base's Visual C++ runtime layer after the person agreed.
    BuildVcLayer,
    /// Open an external URL in the person's default browser.
    OpenUrl(&'static str),
    /// Read recorded per-game DLSS answers and global-served game keys (`Msg::DlssRead`).
    ReadDlss,
    /// Take pending asks recorded while VMMate was closed (`Msg::PendingAsks` when non-empty).
    TakePendingAsks,
    /// Record a per-game DLSS answer (`Msg::DlssRecorded`).
    RecordDlss {
        id: String,
        env: String,
        exe: String,
        answer: DlssAnswer,
    },
    /// Read the licence key and trial state (`Msg::LicenceRead`).
    ReadLicence,
    /// Verify and save a pasted licence key (`Msg::LicenceEntered`).
    EnterLicence(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct App {
    pub setup: Setup,
    pub prefs: Prefs,
    /// A verified update the feed offers.
    pub update: Option<UpdateOffer>,
    /// "Install & Relaunch" is running.
    pub updating: Option<UpdateStep>,
    /// A check is running (`true`: the user asked for it).
    pub update_checking: Option<bool>,
    /// When the next automatic check is due (monotonic ms), if one is planned.
    pub update_check_at_ms: Option<u64>,
    /// When the trial is read again (monotonic ms): daily, for a person who never opens the menu.
    pub licence_read_at_ms: Option<u64>,
    /// Automatic checks in a row that did not reach the feed (the retry backoff; not saved).
    pub update_failures: u32,
    /// Protocol 2: the version being confirmed once startup reaches Ready.
    pub update_pending: Option<String>,
    /// Protocol 2: commit has been dispatched (latched once; cleared only on `UpdateCommitted(true)`).
    pub update_committing: bool,
    /// Protocol 2: a postponed rollback is owed; refuse new installs until resolved.
    pub update_recover_owed: bool,
    /// When the next startup heartbeat is due (monotonic ms), while `update_pending` is set.
    pub update_beat_at_ms: Option<u64>,
    pub now_ms: u64,
    /// Wall-clock Unix seconds (for the once-a-day rule across launches).
    pub wall_s: u64,
    pub recheck_at_ms: Option<u64>,
    pub selftest_diag: Option<String>,
    pub details_open: bool,
    pub quit_pending: bool,
    /// The user's decimal separator (from the locale).
    pub sep: char,
    /// `claude mcp add --scope user vmmate -- <cli> mcp`.
    pub mcp_command: String,
    pub pane: Pane,
    /// The person's Windows apps, in the order installed.
    pub apps: Vec<AppRecord>,
    /// "Add Steam…" is offered (VMMATE_STORE_STEAM1=1 in the app's environment; block LS1).
    pub store_steam: bool,
    /// Environments with a live app.
    pub running: BTreeSet<String>,
    /// Environments with background leftovers only (`status` `"background"`).
    pub background: BTreeSet<String>,
    /// App id → the operation in flight.
    pub busy: BTreeMap<String, AppBusy>,
    /// Apps that were asked to stop and still show a question or background leftovers.
    pub asking: BTreeSet<String>,
    /// Apps in [`Self::asking`] whose windows are closed while background processes remain
    /// (program file names).
    pub asking_bg: BTreeMap<String, Vec<String>>,
    /// Apps whose Open is installing a runtime first, and which one.
    pub runtime_note: BTreeMap<String, crate::backend::PendingRuntime>,
    /// Apps whose runtime install the person cancelled, until that Open ends.
    pub runtime_cancelling: BTreeSet<String>,
    /// Apps whose Open needs a runtime vmmate can't install: named if that Open fails.
    pub runtime_missing: BTreeMap<String, crate::backend::PendingRuntime>,
    pub install: Option<Install>,
    /// Picks so far (each install's `pick`).
    pub install_pick: u64,
    /// When the running state is read next.
    pub poll_at_ms: Option<u64>,
    /// The Open that found its app running and waits for the app's window, or its end.
    pub reopen: Option<Reopen>,
    pub polling: bool,
    /// The Windows bases being refreshed for a new engine, in the background (the status line
    /// says so); read again at `base_refresh_at_ms`.
    pub base_refresh: Option<BaseRefresh>,
    pub base_refresh_at_ms: Option<u64>,
    /// "Offer DLSS in games" choices the controller has not answered yet.
    pub nvidia_sets: u32,
    /// In-flight `SetNvidia(Off)` choices, so `ReadDlss` re-reads cleared per-game answers on done.
    pub nvidia_off_sets: u32,
    /// The internet default on its way to the controller. One at a time, so the last choice wins.
    pub network_sending: Option<bool>,
    /// "Collect Diagnostics…" in progress.
    pub diag_collect: Option<DiagStage>,
    /// The last diagnostics zip saved.
    pub last_diag_zip: Option<PathBuf>,
    /// "Remove vmmate data…" is in flight (latched on `RemoveDataConfirmed` before
    /// `Effect::RemoveData` through failure or success + termination).
    pub removing_data: bool,
    /// How the last "Remove vmmate data…" ended (drive mode waits for it: the confirmation's
    /// size walk and the removal run off the main thread).
    pub data_removed: Option<Result<(), String>>,
    /// `VMMATE_STORE_MACSTEAM=1` at launch (block LS2): store games get launchers, and "Add
    /// Games to Mac Steam" is offered.
    pub store_on: bool,
    /// Ask whether to copy the whole folder beside a `.exe` (`VMMATE_FOLDER_INSTALL`).
    pub folder_question: bool,
    /// When the store clients are read next.
    pub store_scan_at_ms: Option<u64>,
    pub store_scanning: bool,
    /// vmmate's games are in Mac Steam (its last status, sync or undo said so).
    pub mac_steam_added: bool,
    /// A `vmmate macsteam` change (Add, Undo or a sync) is running: one at a time.
    pub mac_steam_busy: bool,
    /// A sync is owed (asked while another ran, or refused while Steam was open): retried at the
    /// next read of the store clients.
    pub mac_steam_sync_pending: bool,
    /// Store games missing from the last read: removed only when the next read misses them too
    /// (a manifest Steam is rewriting, or a game updating, reads as absent once).
    pub store_missing: BTreeSet<String>,
    /// Environments whose crash notice is being read; true: a wake-up came meanwhile, so it is
    /// read once more when the answer is back (one read at a time per environment).
    pub crash_fetching: BTreeMap<String, bool>,
    /// The launch (run id) whose crash notice was shown last, by environment: one notice per
    /// launch (the controller keeps only an environment's last one).
    pub crash_shown: BTreeMap<String, String>,
    /// When this app started (Unix ms): a notice the controller decided before it is not shown
    /// (it was the previous app's to show; after a restart any post would show it again).
    pub crash_since_ms: u64,
    /// AI agent approval prompts and the "Allow internet access for AI agents" switch in Settings.
    pub agent_ask: crate::agentask::AgentAskState,
    /// Active Microsoft component consent screen.
    pub consent: Option<Consent>,
    /// Queued Microsoft component consent screens (one shown at a time).
    pub consent_queue: VecDeque<Consent>,
    /// Component consent owed once `SetupDone` passes.
    pub consent_owed: Option<Component>,
    /// Recorded consent answers per component.
    pub consent_answers: BTreeMap<Component, Answer>,
    /// Components skipped in this session (scripted/drive runs only; never recorded).
    pub consent_skipped: BTreeSet<Component>,
    /// App ids whose DirectX question was skipped in this session (never leaks to other games).
    pub directx_skipped: BTreeSet<String>,
    /// Persisted game keys that chose Not Now for DirectX (`component-games.json`).
    pub directx_not_now: BTreeSet<String>,
    /// App ids attached to a DirectX prompt from `PendingAsks` or a live notification (already
    /// ran: Not Now saves per game for them without relaunching them).
    pub directx_notify_apps: Vec<String>,
    /// Apps whose Open proceeded without a Microsoft component.
    pub lacking: BTreeMap<String, Component>,
    /// `(app id, component)` notices already shown in this session.
    pub lacking_told: BTreeSet<(String, Component)>,
    /// Active per-game DLSS question screen.
    pub dlss_ask: Option<DlssAsk>,
    /// Queued per-game DLSS question screens (one shown at a time).
    pub dlss_queue: VecDeque<DlssAsk>,
    /// Launcher DLSS offers waiting for the game to exit (`id -> fresh poll issued`).
    pub dlss_deferred: BTreeMap<String, bool>,
    /// Game launches waiting for `set_nvidia_ident(Auto)` to settle before `LaunchApp`.
    pub dlss_wait_auto: Vec<DlssLaunch>,
    /// Whether an in-flight `set_nvidia_ident(Auto)` came from the DLSS question screen.
    pub dlss_wait_auto_prompt: bool,
    /// Recorded per-game DLSS answers (`None`: damaged file, reads as Off for every game).
    pub dlss_answers: Option<BTreeMap<String, DlssAnswer>>,
    /// Games previously served through global Auto or On (`nvidia-seen.json`).
    pub dlss_seen: BTreeSet<String>,
    /// Whether `Msg::AppsLoaded` has arrived at least once.
    pub apps_loaded: bool,
    /// Whether `Msg::Running` has arrived at least once.
    pub running_known: bool,
    /// Whether `Effect::TakePendingAsks` has been dispatched for this start.
    pub pending_asks_taken: bool,
    /// Files opened from the Finder that wait for their question, oldest first (never saved: a
    /// quit or an update forgets them).
    pub opened: VecDeque<OpenedFile>,
    /// That they wait for setup has been said.
    pub opened_told: bool,
    /// The notice about opened files that waits (the newest), and the one on screen.
    pub opened_notice: Option<String>,
    pub opened_noticed: Option<String>,
    /// The file whose question is on screen.
    pub opened_asking: Option<PathBuf>,
    /// When the question or notice is tried again (another one was on screen).
    pub opened_retry_at_ms: Option<u64>,
    /// The file the person answered Open for, as it was then: it is installed only unchanged.
    pub opened_agreed: Option<OpenedFile>,
    /// The program files apps were added from.
    pub sources: Vec<Source>,
    /// The file the running install was made from.
    pub installed_from: Option<OpenedFile>,
    /// Loaded licence state (`None`: switch off).
    pub licence: Option<vmmate_key::Licence>,
    /// Active licence screen.
    pub licence_ask: Option<LicenceAsk>,
    /// Files opened from the Finder wait behind the licence window: the trial has ended.
    pub opened_refused: bool,
    /// Last pick whose "Will it run?" verdict has already moved past the verdict step.
    verdict_done_pick: u64,
    /// Active (or retrying) folder-copy question: `(pick, shown file name, beside)`.
    folder_asking: Option<(u64, String, Beside)>,
    /// When a deferred [`Effect::AskFolder`] (`FolderAnswer::Later`) is tried again.
    folder_retry_at_ms: Option<u64>,
    /// Settings offers to open .exe and .msi files with VMMate (the installed app only).
    pub open_with_offered: bool,
    /// VMMate has not asked macOS for that in this account yet: once it is ready, it does.
    pub open_with_due: bool,
}

impl App {
    pub fn new(prefs: Prefs, cli: &std::path::Path, sep: char, now_ms: u64) -> Self {
        App {
            setup: Setup::Starting,
            prefs,
            update: None,
            updating: None,
            update_checking: None,
            update_check_at_ms: None,
            licence_read_at_ms: None,
            update_failures: 0,
            update_pending: None,
            update_committing: false,
            update_recover_owed: false,
            update_beat_at_ms: None,
            now_ms,
            wall_s: 0,
            recheck_at_ms: None,
            selftest_diag: None,
            details_open: false,
            quit_pending: false,
            sep,
            mcp_command: mcp_command(cli),
            pane: Pane::Apps,
            apps: Vec::new(),
            store_steam: false,
            running: BTreeSet::new(),
            background: BTreeSet::new(),
            busy: BTreeMap::new(),
            asking: BTreeSet::new(),
            asking_bg: BTreeMap::new(),
            runtime_note: BTreeMap::new(),
            runtime_cancelling: BTreeSet::new(),
            runtime_missing: BTreeMap::new(),
            install: None,
            install_pick: 0,
            poll_at_ms: None,
            reopen: None,
            polling: false,
            base_refresh: None,
            base_refresh_at_ms: None,
            nvidia_sets: 0,
            nvidia_off_sets: 0,
            network_sending: None,
            diag_collect: None,
            last_diag_zip: None,
            removing_data: false,
            data_removed: None,
            store_on: false,
            folder_question: false,
            store_scan_at_ms: None,
            store_scanning: false,
            mac_steam_added: false,
            mac_steam_busy: false,
            mac_steam_sync_pending: false,
            store_missing: BTreeSet::new(),
            crash_fetching: BTreeMap::new(),
            crash_shown: BTreeMap::new(),
            crash_since_ms: 0,
            agent_ask: crate::agentask::AgentAskState::default(),
            consent: None,
            consent_queue: VecDeque::new(),
            consent_owed: None,
            consent_answers: BTreeMap::new(),
            consent_skipped: BTreeSet::new(),
            directx_skipped: BTreeSet::new(),
            directx_not_now: BTreeSet::new(),
            directx_notify_apps: Vec::new(),
            lacking: BTreeMap::new(),
            lacking_told: BTreeSet::new(),
            dlss_ask: None,
            dlss_queue: VecDeque::new(),
            dlss_deferred: BTreeMap::new(),
            dlss_wait_auto: Vec::new(),
            dlss_wait_auto_prompt: false,
            dlss_answers: Some(BTreeMap::new()),
            dlss_seen: BTreeSet::new(),
            apps_loaded: false,
            running_known: false,
            pending_asks_taken: false,
            opened: VecDeque::new(),
            opened_told: false,
            opened_notice: None,
            opened_noticed: None,
            opened_asking: None,
            opened_retry_at_ms: None,
            opened_agreed: None,
            sources: Vec::new(),
            installed_from: None,
            licence: None,
            licence_ask: None,
            opened_refused: false,
            verdict_done_pick: 0,
            folder_asking: None,
            folder_retry_at_ms: None,
            open_with_offered: false,
            open_with_due: false,
        }
    }

    /// Effective licensing state at `self.wall_s`, or `None` when licensing is off.
    pub fn licence_state(&self) -> Option<vmmate_key::State> {
        self.licence.map(|l| l.state(self.wall_s))
    }

    /// The offered version the saved key includes (the newest one without licensing), or the
    /// newest version and the last day the key includes when it needs a renewal.
    pub fn update_choice(&self) -> Option<(&UpdateOffer, Option<u16>)> {
        Some(self.update.as_ref()?.choose(self.licence_state()))
    }

    /// Last day included by the saved key if every offered version needs a renewal.
    pub fn update_renewal(&self) -> Option<u16> {
        self.update_choice()?.1
    }

    /// Whether an update is offered and installs without a renewal.
    pub fn update_ready(&self) -> bool {
        self.update.is_some() && self.update_renewal().is_none()
    }

    /// Whether licensing is active and the trial has ended.
    pub fn licence_ended(&self) -> bool {
        self.licence_state() == Some(vmmate_key::State::Ended)
    }

    /// The "Remove all data" question; it names the licence key when one is saved.
    pub fn remove_confirm(&self, size: u64, home: &str) -> String {
        match self.licence_state() {
            Some(vmmate_key::State::Licensed(_)) => copy::remove_confirm_with_key(size, home),
            _ => copy::remove_confirm(size, home),
        }
    }

    fn show_licence_offer(&mut self, fx: &mut Vec<Effect>) {
        if self.licence_ask.is_none() {
            self.licence_ask = Some(LicenceAsk::Offer);
        }
        Self::open_window_once(fx);
    }

    fn refuse_ended(&mut self, fx: &mut Vec<Effect>) -> bool {
        if !self.licence_ended() {
            return false;
        }
        self.show_licence_offer(fx);
        true
    }

    /// Effective per-game DLSS answer for `a` (`Some(Off)` when `nvidia-games.json` is damaged).
    pub fn dlss_answer(&self, a: &AppRecord) -> Option<DlssAnswer> {
        match &self.dlss_answers {
            Some(map) => map
                .get(&vmmate_store::gamefile::key(&a.env, &a.exe))
                .copied(),
            None => Some(DlssAnswer::Off),
        }
    }

    /// Saved per-game DLSS answer for `a`.
    pub fn has_saved_dlss_answer(&self, a: &AppRecord) -> Option<DlssAnswer> {
        self.dlss_answers.as_ref().and_then(|map| {
            map.get(&vmmate_store::gamefile::key(&a.env, &a.exe))
                .copied()
        })
    }

    /// Whether the per-game "Offer DLSS in This Game" menu item shows for `a`.
    pub fn show_dlss_toggle(&self, a: &AppRecord) -> bool {
        a.store.is_none()
            && (self.has_saved_dlss_answer(a).is_some()
                || self
                    .dlss_seen
                    .contains(&vmmate_store::gamefile::key(&a.env, &a.exe)))
    }

    /// Effective DLSS state for `a` (used for the per-game check mark and toggle).
    pub fn dlss_effective_on(&self, a: &AppRecord) -> bool {
        match self.dlss_answer(a) {
            Some(DlssAnswer::On) => true,
            Some(DlssAnswer::Off) => false,
            Some(DlssAnswer::NotNow) | None => matches!(
                self.prefs.nvidia_ident,
                Some(NvidiaIdent::Auto | NvidiaIdent::On)
            ),
        }
    }

    fn consent_pending(&self, c: Component) -> bool {
        self.consent.as_ref().is_some_and(|x| x.component == c)
            || self.consent_queue.iter().any(|x| x.component == c)
    }

    fn maybe_take_pending_asks(&mut self, fx: &mut Vec<Effect>) {
        if !self.pending_asks_taken
            && self.engine_ready()
            && self.apps_loaded
            && (self.apps.is_empty() || self.running_known)
        {
            self.pending_asks_taken = true;
            fx.push(Effect::TakePendingAsks);
        }
    }

    /// Whether app `id` is currently waiting on a per-game DLSS question.
    pub fn waiting_on_dlss(&self, id: &str) -> bool {
        self.dlss_ask.as_ref().is_some_and(|d| d.id == id)
            || self.dlss_queue.iter().any(|d| d.id == id)
            || self.dlss_wait_auto.iter().any(|l| l.id == id)
    }

    fn start_dlss_launch(&mut self, launch: DlssLaunch, fx: &mut Vec<Effect>) {
        let Some(a) = self.apps.iter().find(|a| a.id == launch.id).cloned() else {
            return;
        };
        if self.busy.contains_key(&a.id) {
            return;
        }
        self.busy.insert(a.id.clone(), AppBusy::Opening);
        for c in launch.lacks {
            self.lacking.insert(a.id.clone(), c);
        }
        for r in launch.notes {
            if r.unavailable {
                self.runtime_missing.insert(a.id.clone(), r);
            } else {
                self.runtime_note.insert(a.id.clone(), r);
            }
        }
        fx.push(Effect::LaunchApp(a));
    }

    fn deferred_game_running(&self) -> bool {
        self.dlss_deferred.keys().any(|id| {
            self.apps
                .iter()
                .any(|a| a.id == *id && self.running.contains(&a.env))
        })
    }

    fn open_window_once(fx: &mut Vec<Effect>) {
        if !fx.contains(&Effect::OpenWindow) {
            fx.push(Effect::OpenWindow);
        }
    }

    fn unmask_question(&self, fx: &mut Vec<Effect>) {
        if self.consent.is_some() {
            Self::open_window_once(fx);
        } else if let Some(d) = &self.dlss_ask
            && (d.launch_after || !self.deferred_game_running())
        {
            Self::open_window_once(fx);
        }
    }

    fn promote_queued_dlss(&mut self) {
        if self.dlss_ask.is_none()
            && self.consent.is_none()
            && let Some(next) = self.dlss_queue.pop_front()
        {
            self.dlss_ask = Some(next);
        }
    }

    fn ask_dlss(&mut self, ask: DlssAsk, fx: &mut Vec<Effect>) {
        let deferred_running = self.deferred_game_running();
        if let Some(cur) = &mut self.dlss_ask {
            if cur.id == ask.id {
                if ask.launch_after {
                    cur.launch_after = true;
                    cur.lacks = ask.lacks;
                    cur.notes = ask.notes;
                }
                if cur.launch_after || !deferred_running {
                    Self::open_window_once(fx);
                }
                return;
            }
            let open = ask.launch_after;
            if let Some(q) = self.dlss_queue.iter_mut().find(|q| q.id == ask.id) {
                if ask.launch_after {
                    q.launch_after = true;
                    q.lacks = ask.lacks;
                    q.notes = ask.notes;
                }
            } else {
                self.dlss_queue.push_back(ask);
            }
            if open {
                Self::open_window_once(fx);
            }
            return;
        }
        let pos = self.dlss_queue.iter().position(|q| q.id == ask.id);
        if let Some(mut existing) = pos.and_then(|p| self.dlss_queue.remove(p)) {
            if ask.launch_after {
                existing.launch_after = true;
                existing.lacks = ask.lacks;
                existing.notes = ask.notes;
            }
            self.dlss_ask = Some(existing);
        } else if !ask.launch_after
            && let Some(first) = self.dlss_queue.pop_front()
        {
            self.dlss_ask = Some(first);
            self.dlss_queue.push_back(ask);
        } else {
            self.dlss_ask = Some(ask);
        }
        if self
            .dlss_ask
            .as_ref()
            .is_some_and(|d| d.launch_after || !deferred_running)
        {
            Self::open_window_once(fx);
        }
    }

    fn next_dlss(&mut self, fx: &mut Vec<Effect>) {
        if self.dlss_ask.is_none()
            && let Some(next) = self.dlss_queue.pop_front()
        {
            let open = next.launch_after || !self.deferred_game_running();
            self.dlss_ask = Some(next);
            if open {
                Self::open_window_once(fx);
            }
        }
    }

    fn end_dlss_for_global_choice(
        &mut self,
        from_prompt: bool,
        wait_for_set: bool,
        fx: &mut Vec<Effect>,
    ) {
        let mut ended = Vec::new();
        if let Some(d) = self.dlss_ask.take() {
            ended.push(d);
        }
        ended.extend(self.dlss_queue.drain(..));
        self.dlss_deferred.clear();
        if from_prompt {
            self.dlss_wait_auto_prompt = true;
        }
        for d in ended {
            if !d.launch_after {
                continue;
            }
            let launch = DlssLaunch {
                id: d.id,
                lacks: d.lacks,
                notes: d.notes,
            };
            if wait_for_set {
                if self.apps.iter().any(|a| a.id == launch.id)
                    && !self.busy.contains_key(&launch.id)
                {
                    self.busy.insert(launch.id.clone(), AppBusy::Opening);
                    self.dlss_wait_auto.push(launch);
                }
            } else {
                self.start_dlss_launch(launch, fx);
            }
        }
    }

    fn check_dlss_deferred(&mut self, fx: &mut Vec<Effect>) {
        let ids: Vec<String> = self.dlss_deferred.keys().cloned().collect();
        let mut need_fresh_poll = false;
        for id in ids {
            let Some(a) = self.apps.iter().find(|a| a.id == id).cloned() else {
                self.dlss_deferred.remove(&id);
                continue;
            };
            if a.store.is_some()
                || self.prefs.nvidia_ident.is_some()
                || self.dlss_answer(&a).is_some()
            {
                self.dlss_deferred.remove(&id);
                continue;
            }
            let polled = self.dlss_deferred.get(&id).copied().unwrap_or(false);
            if !polled {
                if !self.polling {
                    self.dlss_deferred.insert(id, true);
                    need_fresh_poll = true;
                }
            } else if !self.running.contains(&a.env) && !self.deferred_game_running() {
                self.dlss_deferred.remove(&id);
                self.ask_dlss(
                    DlssAsk {
                        id: a.id,
                        name: a.name,
                        env: a.env,
                        exe: a.exe,
                        launch_after: false,
                        lacks: vec![],
                        notes: vec![],
                    },
                    fx,
                );
            }
        }
        if need_fresh_poll {
            self.poll_now(fx);
        }
    }

    /// Whether app `id` is currently waiting on a Microsoft component consent answer.
    pub fn waiting_on_consent(&self, id: &str) -> bool {
        self.consent
            .as_ref()
            .is_some_and(|c| c.waiting.iter().any(|w| w == id))
            || self
                .consent_queue
                .iter()
                .any(|c| c.waiting.iter().any(|w| w == id))
    }

    fn ask_consent(&mut self, component: Component, app: Option<String>, fx: &mut Vec<Effect>) {
        if !component.offered() {
            return;
        }
        if let Some(cur) = &mut self.consent {
            if cur.component == component {
                if let Some(id) = app
                    && !cur.waiting.contains(&id)
                {
                    cur.waiting.push(id);
                }
                Self::open_window_once(fx);
                return;
            }
            let open = app.is_some();
            if let Some(q) = self
                .consent_queue
                .iter_mut()
                .find(|q| q.component == component)
            {
                if let Some(id) = app
                    && !q.waiting.contains(&id)
                {
                    q.waiting.push(id);
                }
            } else {
                self.consent_queue.push_back(Consent {
                    component,
                    waiting: app.into_iter().collect(),
                });
            }
            if open {
                Self::open_window_once(fx);
            }
            return;
        }
        self.consent = Some(Consent {
            component,
            waiting: app.into_iter().collect(),
        });
        fx.push(Effect::AskConsent(component));
        Self::open_window_once(fx);
    }

    /// The game the DirectX question names (as `view::consent_screen` does): "Not Now" is for it.
    fn directx_named(&self) -> Option<&AppRecord> {
        let c = self
            .consent
            .as_ref()
            .filter(|c| c.component == Component::DirectX)?;
        let id = c.waiting.first().or(self.directx_notify_apps.first())?;
        self.apps.iter().find(|a| &a.id == id)
    }

    /// "Not Now" on the DirectX question: the named game goes on without the runtime, and any
    /// other game is asked about by its own name.
    fn directx_not_now_done(&mut self, saved: bool, fx: &mut Vec<Effect>) {
        let Some(c) = self
            .consent
            .as_mut()
            .filter(|c| c.component == Component::DirectX)
        else {
            return;
        };
        let launch = !c.waiting.is_empty();
        let id = if launch {
            Some(c.waiting.remove(0))
        } else if self.directx_notify_apps.is_empty() {
            None
        } else {
            Some(self.directx_notify_apps.remove(0))
        };
        let more = !c.waiting.is_empty();
        if let Some(id) = id {
            self.directx_notify_apps.retain(|x| *x != id);
            if let Some(a) = self.apps.iter().find(|a| a.id == id).cloned() {
                if saved {
                    self.directx_not_now
                        .insert(vmmate_store::gamefile::key(&a.env, &a.exe));
                } else {
                    self.directx_skipped.insert(id.clone());
                }
                if launch && !self.busy.contains_key(&id) {
                    self.busy.insert(id, AppBusy::Opening);
                    fx.push(Effect::OpenApp(a));
                }
            }
        }
        if more || !self.directx_notify_apps.is_empty() {
            fx.push(Effect::AskConsent(Component::DirectX));
            Self::open_window_once(fx);
        } else {
            self.consent = None;
            self.finish_consent(fx);
        }
    }

    fn next_consent(&mut self, fx: &mut Vec<Effect>) {
        if self.consent.is_none()
            && let Some(next) = self.consent_queue.pop_front()
        {
            let component = next.component;
            self.consent = Some(next);
            fx.push(Effect::AskConsent(component));
            fx.push(Effect::OpenWindow);
        }
    }

    fn finish_consent(&mut self, fx: &mut Vec<Effect>) {
        self.next_consent(fx);
        if self.consent.is_none() {
            if self.dlss_ask.is_some() {
                self.unmask_question(fx);
            } else if !self.dlss_queue.is_empty() {
                self.next_dlss(fx);
            }
        }
    }

    fn drop_waiting(&mut self, id: &str) {
        if let Some(c) = &mut self.consent {
            c.waiting.retain(|w| w != id);
        }
        for c in &mut self.consent_queue {
            c.waiting.retain(|w| w != id);
        }
        self.directx_notify_apps.retain(|w| w != id);
        if self.dlss_ask.as_ref().is_some_and(|d| d.id == id) {
            self.dlss_ask = None;
        }
        self.dlss_queue.retain(|d| d.id != id);
        self.dlss_deferred.remove(id);
        self.dlss_wait_auto.retain(|l| l.id != id);
    }

    /// Ask Mac Steam for `op`, one change at a time (a sync asked meanwhile runs after).
    fn mac_steam(&mut self, op: MacSteamOp, fx: &mut Vec<Effect>) {
        if op == MacSteamOp::Status {
            fx.push(Effect::MacSteam(op));
            return;
        }
        if self.mac_steam_busy {
            if op == MacSteamOp::Sync {
                self.mac_steam_sync_pending = true;
            }
            return;
        }
        if op == MacSteamOp::Sync {
            self.mac_steam_sync_pending = false;
        }
        self.mac_steam_busy = true;
        fx.push(Effect::MacSteam(op));
    }

    /// Store games with a launcher: what "Add Games to Mac Steam" adds.
    pub fn store_launchers(&self) -> usize {
        self.apps
            .iter()
            .filter(|a| a.store.is_some() && a.launcher.is_some())
            .count()
    }

    /// Read the store clients now, unless a read is running or the switch is off.
    fn scan_store(&mut self, fx: &mut Vec<Effect>) {
        if self.store_on && !self.store_scanning {
            self.store_scanning = true;
            self.store_scan_at_ms = None;
            fx.push(Effect::ScanStoreGames);
        }
    }

    /// The store games found now: records and launchers for new ones, none for those gone.
    fn store_games(&mut self, scan: crate::backend::StoreScan, fx: &mut Vec<Effect>) {
        let (scanned, games) = scan;
        let p =
            vmmate_macsteam::store::plan(self.apps.iter().map(|a| a.id.as_str()), &scanned, &games);
        // gone only when two reads in a row miss it; an app whose operation is running (an Open)
        // keeps its record until a later read
        let missed_before = std::mem::take(&mut self.store_missing);
        let gone: Vec<AppRecord> = self
            .apps
            .iter()
            .filter(|a| {
                p.remove.contains(&a.id)
                    && missed_before.contains(&a.id)
                    && !self.busy.contains_key(&a.id)
            })
            .cloned()
            .collect();
        self.store_missing = p
            .remove
            .iter()
            .filter(|id| !gone.iter().any(|g| &g.id == *id))
            .cloned()
            .collect();
        let added: Vec<AppRecord> = p.add.iter().map(crate::apps::store_record).collect();
        if gone.is_empty() && added.is_empty() {
            return;
        }
        self.apps.retain(|a| !gone.iter().any(|g| g.id == a.id));
        self.apps.extend(added.iter().cloned());
        fx.push(Effect::SaveApps);
        if !gone.is_empty() {
            fx.push(Effect::ForgetStoreApps(gone));
            if self.mac_steam_added {
                self.mac_steam(MacSteamOp::Sync, fx);
            }
        }
        if !added.is_empty() {
            fx.push(Effect::MakeStoreLaunchers(added));
        }
    }

    /// The app list holds a Windows Steam client (added here, or installed from its installer).
    pub fn has_steam(&self) -> bool {
        self.apps.iter().any(|a| {
            a.exe
                .rsplit(['\\', '/'])
                .next()
                .is_some_and(|f| f.eq_ignore_ascii_case("steam.exe"))
        })
    }

    /// The engine is set up and the self-test passed: apps can be installed and opened.
    pub fn engine_ready(&self) -> bool {
        self.setup == Setup::Ready
    }

    /// An install is working (not just showing its result).
    pub fn installing(&self) -> bool {
        self.install.as_ref().is_some_and(Install::working)
    }

    /// A store game's environment is its client's, open most of the time: whether the game
    /// itself runs is not known, so it never reads as running (Open always goes to the client).
    pub fn app_running(&self, a: &AppRecord) -> bool {
        a.store.is_none() && self.running.contains(&a.env)
    }

    /// Whether `a`'s environment has background leftovers only (`status` `"background"`).
    pub fn app_background(&self, a: &AppRecord) -> bool {
        a.store.is_none() && self.background.contains(&a.env)
    }

    /// Retain `asking` (and its background notes) only for apps still running or in background.
    fn retain_asking(&mut self) {
        let running = &self.running;
        let background = &self.background;
        let apps = &self.apps;
        self.asking.retain(|id| {
            apps.iter()
                .any(|a| &a.id == id && (running.contains(&a.env) || background.contains(&a.env)))
        });
        let asking = &self.asking;
        self.asking_bg.retain(|id, _| asking.contains(id));
    }

    fn app_index(&self, id: &str) -> Option<usize> {
        self.apps.iter().position(|a| a.id == id)
    }

    /// Read the running state again in POLL_MS (while something runs or just changed).
    fn plan_poll(&mut self) {
        if self.poll_at_ms.is_none() && !self.apps.is_empty() {
            self.poll_at_ms = Some(self.now_ms + POLL_MS);
        }
    }

    /// An Open found its app running: its window comes forward. The running state may be some
    /// seconds old, or the app may be starting or ending: without a window it is looked at again
    /// ([`Msg::AppShown`]), and an app that has ended opens after all (finding 178).
    fn show_opened(&mut self, a: AppRecord, fx: &mut Vec<Effect>) {
        if self.reopen.as_ref().is_none_or(|r| r.id != a.id) {
            self.reopen = Some(Reopen {
                id: a.id.clone(),
                until_ms: self.now_ms + REOPEN_MS,
                no_window: false,
                forward: false,
            });
        }
        fx.push(Effect::ShowApp(a));
        self.reopen_poll();
    }

    fn reopen_poll(&mut self) {
        let at = self.now_ms + REOPEN_LOOK_MS;
        self.poll_at_ms = Some(self.poll_at_ms.map_or(at, |t| t.min(at)));
    }

    /// The running state was read: go on with an Open that waits.
    fn reopen_next(&mut self, fx: &mut Vec<Effect>) {
        let Some(r) = &mut self.reopen else {
            return;
        };
        let Some(a) = self.apps.iter().find(|a| a.id == r.id).cloned() else {
            self.reopen = None;
            return;
        };
        let leaving = self.quit_pending || self.removing_data || self.updating.is_some();
        if self.busy.contains_key(&a.id) {
            // its Open is on its way, and a refusal must not start a new wait
        } else if leaving || self.now_ms >= r.until_ms {
            self.reopen = None;
        } else if r.no_window && !self.running.contains(&a.env) {
            // refused while the old run still ends: the wait goes on, until `until_ms`
            r.no_window = false;
            self.open_app(a, fx);
        } else {
            let forward = !r.forward;
            fx.push(Effect::FindApp { app: a, forward });
            self.reopen_poll();
        }
    }

    fn poll_now(&mut self, fx: &mut Vec<Effect>) {
        // `vmmate call status` starts the controller that an update waits for ([`Self::update_ended`])
        if !self.polling && !self.apps.is_empty() && self.updating.is_none() {
            self.polling = true;
            fx.push(Effect::PollRunning);
        }
    }

    /// The update stopped without replacing this app: the running state is read again.
    fn update_ended(&mut self, fx: &mut Vec<Effect>) {
        self.updating = None;
        // a check that is still under way was refused
        self.polling = false;
        self.poll_now(fx);
    }

    /// When the shell must wake the app next (ms from now). None = sleep until an event:
    /// idle costs no timers (budget ~0 % CPU idle).
    pub fn next_wake(&self) -> Option<u64> {
        let mut w: Option<u64> = None;
        let mut at = |t: u64| {
            let d = t.saturating_sub(self.now_ms).max(1);
            w = Some(w.map_or(d, |x| x.min(d)));
        };
        if !self.removing_data
            && let Some(t) = self.update_check_at_ms
        {
            at(t);
        }
        if !self.removing_data
            && let Some(t) = self.licence_read_at_ms
        {
            at(t);
        }
        if let Some(t) = self.update_beat_at_ms {
            at(t);
        }
        if let Some(t) = self.poll_at_ms {
            at(t);
        }
        if let Some(t) = self.base_refresh_at_ms {
            at(t);
        }
        // only with VMMATE_STORE_MACSTEAM=1: one read a minute
        if let Some(t) = self.store_scan_at_ms {
            at(t);
        }
        if let Some(t) = self.opened_retry_at_ms {
            at(t);
        }
        if let Some(t) = self.folder_retry_at_ms {
            at(t);
        }
        if matches!(self.setup, Setup::Blocked(_))
            && let Some(t) = self.recheck_at_ms
        {
            at(t);
        }
        w
    }

    pub fn update(&mut self, msg: Msg) -> Vec<Effect> {
        let mut fx = Vec::new();
        match msg {
            Msg::Launched => {
                self.setup = Setup::Starting;
                fx.push(Effect::LoadApps);
                fx.push(Effect::UpdateStartup);
                fx.push(Effect::ReadConsent);
                fx.push(Effect::ReadDlss);
                fx.push(Effect::ReadLicence);
                self.plan_update_check();
                fx.push(Effect::Preflight);
                fx.push(Effect::FetchAgentInternet);
                let blocked = self.quit_pending || self.removing_data;
                self.agent_ask.request_fetch(blocked, &mut fx);
                if !self.prefs.launched {
                    self.prefs.launched = true;
                    fx.push(Effect::SavePrefs);
                    fx.push(Effect::OpenWindow);
                }
            }
            Msg::Preflight(p) => {
                if !p.issues.is_empty() {
                    self.setup = Setup::Blocked(p.issues);
                    self.recheck_at_ms = Some(self.now_ms + RECHECK_MS);
                } else if p.rosetta_missing {
                    self.recheck_at_ms = None;
                    if !matches!(self.setup, Setup::NeedsRosetta { installing: true }) {
                        self.setup = Setup::NeedsRosetta { installing: false };
                    }
                } else {
                    self.recheck_at_ms = None;
                    self.setup = Setup::Starting;
                    fx.push(Effect::Prepare);
                }
            }
            Msg::RosettaAgreed => {
                if matches!(self.setup, Setup::NeedsRosetta { installing: false }) {
                    self.setup = Setup::NeedsRosetta { installing: true };
                    fx.push(Effect::InstallRosetta);
                }
            }
            Msg::RosettaDone(r) => {
                self.setup = Setup::NeedsRosetta { installing: false };
                if r.is_ok() {
                    fx.push(Effect::Preflight);
                }
            }
            Msg::Setup(SetupEvent::ConsentNeeded(c)) => {
                if c.offered() && c != Component::DirectX {
                    self.consent_owed = Some(c);
                }
            }
            Msg::Setup(ev) => {
                self.setup = match ev {
                    SetupEvent::Downloading { done, total, eta_s } => Setup::Downloading {
                        done,
                        total,
                        eta_s,
                        offline: false,
                    },
                    SetupEvent::Offline => match &self.setup {
                        Setup::Downloading {
                            done, total, eta_s, ..
                        } => Setup::Downloading {
                            done: *done,
                            total: *total,
                            eta_s: *eta_s,
                            offline: true,
                        },
                        _ => Setup::Downloading {
                            done: 0,
                            total: 0,
                            eta_s: None,
                            offline: true,
                        },
                    },
                    SetupEvent::Checking => Setup::CheckingDownload,
                    SetupEvent::Preparing => Setup::Preparing,
                    SetupEvent::SelfTest => Setup::SelfTest,
                    SetupEvent::ConsentNeeded(_) => unreachable!(),
                };
            }
            Msg::SetupDone(Ok(st)) => {
                if st.passed {
                    self.selftest_diag = None;
                    if !self.prefs.setup_done {
                        self.prefs.setup_done = true;
                        fx.push(Effect::SavePrefs);
                        fx.push(Effect::Notify(copy::READY_NOTIFICATION.into()));
                        fx.push(Effect::Announce(copy::A_SETUP_DONE.into()));
                    }
                    self.setup = Setup::Ready;
                    if let Some(c) = self.consent_owed.take()
                        && c.offered()
                        && self.consent_answers.get(&c) != Some(&Answer::NotNow)
                        && self.consent_answers.get(&c) != Some(&Answer::Agreed)
                    {
                        self.ask_consent(c, None, &mut fx);
                    }
                    self.maybe_take_pending_asks(&mut fx);
                } else {
                    self.consent_owed = None;
                    self.selftest_diag = Some(st.diagnostics.clone());
                    self.setup = Setup::SelfTestFailed {
                        diagnostics: st.diagnostics,
                    };
                }
                // setup may have left a base refresh running in the background
                fx.push(Effect::PollBaseRefresh);
            }
            Msg::SetupDone(Err(f)) => {
                if f.kind == FailureKind::Sandbox {
                    self.selftest_diag = Some(f.details.clone());
                    self.setup = Setup::SelfTestFailed {
                        diagnostics: f.details,
                    };
                } else {
                    self.setup = Setup::SetupFailed(f);
                }
            }
            Msg::UpdateChecked { manual, result } => self.update_checked(manual, result, &mut fx),
            Msg::UpdateProgress(st) => {
                if self.updating.is_some() {
                    self.updating = Some(st);
                }
            }
            Msg::UpdateDone(r) => match r {
                Ok(()) => fx.push(Effect::Relaunch),
                Err(UpdateError::AppsOpen) => {
                    self.update_ended(&mut fx);
                    fx.push(Effect::ConfirmStopForUpdate);
                }
                Err(UpdateError::NeedsRenewal) => {
                    self.update_ended(&mut fx);
                    if let Some((offer, Some(last))) = self.update_choice() {
                        fx.push(Effect::OfferRenewal(copy::update_renewal(offer, last)));
                    } else {
                        fx.push(Effect::ReadLicence);
                        fx.push(Effect::Alert(copy::UPDATE_NEEDS_RENEWAL.into()));
                    }
                }
                Err(UpdateError::Failed(e)) => {
                    self.update_ended(&mut fx);
                    fx.push(Effect::Alert(copy::update_failed(&e)));
                }
            },
            Msg::RelaunchFailed => {
                self.updating = None;
                self.update = None;
                fx.push(Effect::Alert(copy::RELAUNCH_BY_HAND.into()));
            }
            Msg::UpdateStopConfirmed => {
                if self.update_ready() && self.updating.is_none() && self.update_refusal().is_none()
                {
                    self.updating = Some(UpdateStep::Starting);
                    fx.push(Effect::InstallUpdate { force_stop: true });
                }
            }
            Msg::AutoUpdate(on) => {
                if self.prefs.auto_update != on {
                    self.prefs.auto_update = on;
                    fx.push(Effect::SavePrefs);
                }
                if on {
                    if self.update_check_at_ms.is_none() {
                        self.plan_update_check();
                    }
                } else {
                    self.update_check_at_ms = None;
                }
            }
            Msg::UpdateStartup(st) => match st {
                UpdateStartup::Nothing | UpdateStartup::Superseded => {}
                UpdateStartup::Updated { to, .. } => {
                    fx.push(Effect::Announce(copy::updated_to(&to)));
                }
                UpdateStartup::Pending { to, .. } => {
                    self.update_pending = Some(to);
                    self.update_committing = false;
                    self.update_beat_at_ms = Some(self.now_ms + UPDATE_BEAT_MS);
                }
                UpdateStartup::Recover => {
                    self.update_recover_owed = true;
                    fx.push(Effect::UpdateRecover);
                }
                UpdateStartup::RolledBack { version, reason } => {
                    fx.push(Effect::Alert(copy::update_rolled_back(&version, &reason)));
                }
            },
            Msg::UpdateCommitted(ok) => {
                if !self.update_committing {
                    return fx;
                }
                if ok {
                    self.update_committing = false;
                    self.update_beat_at_ms = None;
                    if let Some(to) = self.update_pending.take() {
                        fx.push(Effect::Announce(copy::updated_to(&to)));
                    }
                } else {
                    // Rejected (rollback already decided or journal gone): never announce updated,
                    // keep `update_pending` and the `update_committing` latch so overlapping
                    // installs stay refused and commit is never re-dispatched.
                    self.update_beat_at_ms = None;
                }
            }
            Msg::Tick(now) => {
                self.now_ms = now;
                if self.opened_retry_at_ms.is_some_and(|t| now >= t) {
                    self.opened_retry_at_ms = None;
                }
                if self.folder_retry_at_ms.is_some_and(|t| now >= t) {
                    self.folder_retry_at_ms = None;
                    if self.quit_pending || self.removing_data {
                        self.folder_asking = None;
                        if self
                            .install
                            .as_ref()
                            .is_some_and(|i| i.step == InstallStep::Checking)
                        {
                            self.install = None;
                            self.opened_agreed = None;
                        }
                    } else if let Some((pick, file, beside)) = self.folder_asking.clone() {
                        if self
                            .install
                            .as_ref()
                            .is_some_and(|i| i.pick == pick && i.step == InstallStep::Checking)
                        {
                            fx.push(Effect::AskFolder { pick, file, beside });
                        } else {
                            self.folder_asking = None;
                        }
                    }
                }
                if self.update_pending.is_some()
                    && !self.update_committing
                    && self.update_beat_at_ms.is_some_and(|t| now >= t)
                {
                    self.update_beat_at_ms = Some(now + UPDATE_BEAT_MS);
                    fx.push(Effect::UpdateBeat);
                }
                if self.licence_read_at_ms.is_some_and(|t| now >= t) {
                    self.licence_read_at_ms = None;
                    if !self.removing_data {
                        fx.push(Effect::ReadLicence);
                    }
                }
                if self.update_check_at_ms.is_some_and(|t| now >= t) {
                    self.update_check_at_ms = None;
                    if !self.removing_data
                        && self.prefs.auto_update
                        && self.update_checking.is_none()
                        && self.updating.is_none()
                    {
                        self.update_checking = Some(false);
                        fx.push(Effect::CheckUpdates { manual: false });
                    }
                }
                if self.poll_at_ms.is_some_and(|t| now >= t) {
                    self.poll_at_ms = None;
                    self.poll_now(&mut fx);
                }
                if self.base_refresh_at_ms.is_some_and(|t| now >= t) {
                    self.base_refresh_at_ms = None;
                    fx.push(Effect::PollBaseRefresh);
                }
                if self.store_scan_at_ms.is_some_and(|t| now >= t) {
                    if self.installing() || self.updating.is_some() {
                        // not during an install or an update: the next minute
                        self.store_scan_at_ms = Some(now + STORE_SCAN_MS);
                    } else {
                        self.scan_store(&mut fx);
                    }
                }
                if matches!(self.setup, Setup::Blocked(_))
                    && self.recheck_at_ms.is_some_and(|t| now >= t)
                {
                    self.recheck_at_ms = Some(now + RECHECK_MS);
                    fx.push(Effect::Preflight);
                }
            }
            Msg::Act(a) => self.act(a, &mut fx),
            Msg::ValueEdited(t) => {
                if let Some(LicenceAsk::Enter { text, problem, .. }) = &mut self.licence_ask {
                    *text = t.chars().take(4096).collect();
                    *problem = None;
                }
            }
            Msg::QuitConfirmed => {
                self.quit_pending = true;
                if self.installing() {
                    if self.install.as_ref().is_some_and(Install::started) {
                        if let Some(i) = &mut self.install {
                            i.cancelling = true;
                        }
                        fx.push(Effect::CancelInstall);
                    } else {
                        // only checking or paused: nothing runs yet
                        self.clear_folder_ask();
                        self.opened_agreed = None;
                        if self
                            .install
                            .take()
                            .is_some_and(|i| i.step == InstallStep::Checking)
                        {
                            fx.push(Effect::CancelWillRun);
                        }
                        fx.push(Effect::Terminate);
                    }
                } else {
                    fx.push(Effect::Terminate);
                }
            }
            Msg::RemoveDataConfirmed => {
                if let Some(refusal) = self.remove_refusal() {
                    fx.push(Effect::Alert(refusal));
                } else {
                    self.removing_data = true;
                    self.update_check_at_ms = None;
                    fx.push(Effect::RemoveData);
                }
            }
            Msg::DataRemoved(r) => {
                if !self.removing_data {
                    return fx;
                }
                self.data_removed = Some(r.clone());
                match r {
                    Ok(()) => {
                        // Stay latched through termination so nothing starts in the exit window.
                        self.setup = Setup::Starting;
                        self.selftest_diag = None;
                        // vmmate's settings went with the data (the defaults domain is cleared);
                        // the window does not open by itself again.
                        self.prefs = Prefs {
                            launched: true,
                            ..Prefs::default()
                        };
                        self.last_diag_zip = None;
                        self.apps.clear();
                        self.running.clear();
                        self.background.clear();
                        self.busy.clear();
                        self.asking.clear();
                        self.runtime_note.clear();
                        self.runtime_cancelling.clear();
                        self.runtime_missing.clear();
                        self.consent = None;
                        self.consent_queue.clear();
                        self.consent_owed = None;
                        self.consent_answers.clear();
                        self.consent_skipped.clear();
                        self.directx_skipped.clear();
                        self.directx_not_now.clear();
                        self.directx_notify_apps.clear();
                        self.lacking.clear();
                        self.lacking_told.clear();
                        self.dlss_ask = None;
                        self.dlss_queue.clear();
                        self.dlss_deferred.clear();
                        self.dlss_wait_auto.clear();
                        self.dlss_wait_auto_prompt = false;
                        self.dlss_answers = Some(BTreeMap::new());
                        self.dlss_seen.clear();
                        self.licence = None;
                        self.licence_ask = None;
                        self.nvidia_off_sets = 0;
                        self.apps_loaded = false;
                        self.running_known = false;
                        self.pending_asks_taken = false;
                        self.asking_bg.clear();
                        self.install = None;
                        self.poll_at_ms = None;
                        self.pane = Pane::Apps;
                        self.agent_ask = crate::agentask::AgentAskState::default();
                        fx.push(Effect::ClearPrefs);
                        // and vmmate quits: setting itself up again would recreate the data the
                        // person just removed (decided 2026-11-03)
                        fx.push(Effect::Terminate);
                    }
                    Err(e) => {
                        self.removing_data = false;
                        if self.update_check_at_ms.is_none() {
                            self.plan_update_check();
                        }
                        fx.push(Effect::AlertDetails {
                            text: copy::REMOVE_DATA_FAILED.into(),
                            details: e,
                            report: None,
                        });
                    }
                }
            }
            Msg::AppsLoaded(apps) => {
                self.apps_loaded = true;
                let added = std::mem::replace(&mut self.apps, apps);
                if !added.is_empty() {
                    for a in added {
                        self.apps.retain(|x| x.id != a.id);
                        self.apps.push(a);
                    }
                    fx.push(Effect::SaveApps);
                }
                self.poll_now(&mut fx);
                if self.store_on {
                    self.mac_steam(MacSteamOp::Status, &mut fx);
                    self.scan_store(&mut fx);
                }
                self.maybe_take_pending_asks(&mut fx);
            }
            Msg::StoreGames(r) => {
                self.store_scanning = false;
                self.store_scan_at_ms = Some(self.now_ms + STORE_SCAN_MS);
                match r {
                    Ok(scan) => self.store_games(scan, &mut fx),
                    Err(e) => eprintln!("vmmate-statusbar: reading store games: {e}"),
                }
                if self.mac_steam_sync_pending && self.mac_steam_added {
                    self.mac_steam(MacSteamOp::Sync, &mut fx);
                }
            }
            Msg::StoreLaunchers(made) => {
                let mut names = Vec::new();
                for (id, r) in made {
                    match (r, self.app_index(&id)) {
                        (Ok(p), Some(i)) => {
                            self.apps[i].launcher = Some(p);
                            names.push(self.apps[i].name.clone());
                        }
                        (Err(e), _) => eprintln!("vmmate-statusbar: launcher of {id}: {e}"),
                        (Ok(_), None) => {}
                    }
                }
                if !names.is_empty() {
                    fx.push(Effect::SaveApps);
                    fx.push(Effect::Notify(copy::store_launchers_made(&names)));
                    if self.mac_steam_added {
                        self.mac_steam(MacSteamOp::Sync, &mut fx);
                    }
                }
            }
            Msg::NetworkFailed { on, error } => {
                self.network_sending = None;
                // unless it was switched back meanwhile
                if self.prefs.apps_internet == on {
                    self.prefs.apps_internet = !on;
                    fx.push(Effect::SavePrefs);
                }
                fx.push(Effect::ReadNetworkDefault);
                fx.push(Effect::Alert(copy::internet_failed(&error)));
            }
            Msg::NetworkDone => {
                let want = self.prefs.apps_internet;
                if self.network_sending.take().is_some_and(|sent| sent != want) {
                    self.network_sending = Some(want);
                    fx.push(Effect::SetNetworkDefault(want));
                } else {
                    fx.push(Effect::ReadNetworkDefault);
                }
            }
            Msg::NetworkRead(on) => {
                if self.network_sending.is_none() && self.prefs.apps_internet != on {
                    self.prefs.apps_internet = on;
                    fx.push(Effect::SavePrefs);
                }
            }
            Msg::NvidiaFailed { mode, previous } => {
                self.nvidia_sets = self.nvidia_sets.saturating_sub(1);
                if mode == NvidiaIdent::Off {
                    self.nvidia_off_sets = self.nvidia_off_sets.saturating_sub(1);
                }
                // a later choice made meanwhile stays
                if self.prefs.nvidia_ident == Some(mode) {
                    self.prefs.nvidia_ident = previous;
                    fx.push(Effect::SavePrefs);
                }
                if self.nvidia_sets == 0 {
                    self.nvidia_off_sets = 0;
                    let launches = std::mem::take(&mut self.dlss_wait_auto);
                    let from_prompt = std::mem::take(&mut self.dlss_wait_auto_prompt);
                    if !launches.is_empty() {
                        fx.push(Effect::Notify(copy::DLSS_SAVE_FAILED_OPEN.into()));
                        for launch in launches {
                            self.busy.remove(&launch.id);
                            self.start_dlss_launch(launch, &mut fx);
                        }
                    } else if from_prompt {
                        fx.push(Effect::Notify(copy::DLSS_SAVE_FAILED.into()));
                    }
                }
            }
            Msg::NvidiaDone => {
                self.nvidia_sets = self.nvidia_sets.saturating_sub(1);
                if self.nvidia_off_sets > 0 {
                    if self.nvidia_sets == 0 {
                        self.nvidia_off_sets = 0;
                    }
                    fx.push(Effect::ReadDlss);
                }
                if self.nvidia_sets == 0 {
                    self.dlss_wait_auto_prompt = false;
                    for launch in std::mem::take(&mut self.dlss_wait_auto) {
                        self.busy.remove(&launch.id);
                        self.start_dlss_launch(launch, &mut fx);
                    }
                }
            }
            Msg::NvidiaRead(mode) => {
                // a choice still on its way to the controller wins over the file
                if self.nvidia_sets == 0 && self.prefs.nvidia_ident != mode {
                    self.prefs.nvidia_ident = mode;
                    fx.push(Effect::SavePrefs);
                }
                if self.nvidia_sets == 0 && mode.is_some() {
                    self.end_dlss_for_global_choice(false, false, &mut fx);
                }
            }
            Msg::MacSteamDone { op, result } => {
                if op != MacSteamOp::Status {
                    self.mac_steam_busy = false;
                }
                match (op, result) {
                    (MacSteamOp::Status, Ok(v)) => {
                        self.mac_steam_added = v["can_undo"].as_bool().unwrap_or(false);
                    }
                    (MacSteamOp::Sync, Ok(_)) | (MacSteamOp::Status, Err(_)) => {}
                    // a sync after an install or uninstall is retried at the next read (Steam open)
                    (MacSteamOp::Sync, Err((kind, message))) => {
                        self.mac_steam_sync_pending = true;
                        eprintln!("vmmate-statusbar: Mac Steam sync: {kind}: {message}");
                    }
                    (MacSteamOp::Add, Ok(v)) => {
                        self.mac_steam_added = true;
                        let n = v["added"].as_array().map_or(0, Vec::len);
                        fx.push(Effect::Alert(copy::mac_steam_added(n)));
                    }
                    (MacSteamOp::Undo, Ok(_)) => {
                        self.mac_steam_added = false;
                        fx.push(Effect::Alert(copy::MAC_STEAM_REMOVED.into()));
                    }
                    (MacSteamOp::Add | MacSteamOp::Undo, Err((kind, message))) => {
                        fx.push(Effect::AlertDetails {
                            text: copy::mac_steam_failed(&kind),
                            details: copy::plain_details(&message),
                            report: None,
                        });
                    }
                }
            }
            Msg::InstallFile(p) => {
                if !self.engine_ready() {
                    fx.push(Effect::Alert(copy::INSTALL_NOT_READY.into()));
                } else if self.updating.is_some() {
                    fx.push(Effect::Alert(copy::UPDATE_BUSY.into()));
                } else if self.installing() {
                    fx.push(Effect::Alert(copy::INSTALL_BUSY.into()));
                } else if !self.refuse_ended(&mut fx) {
                    self.licence_ask = None;
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.install_pick += 1;
                    let pick = self.install_pick;
                    self.clear_folder_ask();
                    self.install = Some(Install {
                        name,
                        path: p.clone(),
                        pick,
                        step: InstallStep::Checking,
                        cancelling: false,
                        will_run: None,
                        store: None,
                        signed_in: false,
                        folder: None,
                    });
                    self.pane = Pane::Apps;
                    // "Will it run?" first: a "Problem found" pauses
                    // before anything is installed
                    fx.push(Effect::CheckWillRun { pick, path: p });
                    fx.push(Effect::OpenWindow);
                    fx.push(Effect::Announce(copy::A_INSTALL_STARTED.into()));
                }
            }
            Msg::FilesOpened { files, other } => self.files_opened(files, other, &mut fx),
            Msg::OpenedNoticed { shown } => {
                let t = self.opened_noticed.take();
                if !shown {
                    self.opened_notice = self.opened_notice.take().or(t);
                    self.opened_retry_at_ms = Some(self.now_ms + OPENED_RETRY_MS);
                }
            }
            Msg::OpenedAnswer(f, answer) => {
                self.opened_asking = None;
                match answer {
                    OpenedAnswer::Open if self.quit_pending || self.removing_data => {}
                    // something else began while the question was open: it is asked again after that
                    OpenedAnswer::Open
                        if self.installing()
                            || self.updating.is_some()
                            || !self.engine_ready()
                            || self.licence_ended() =>
                    {
                        self.opened.push_front(f);
                    }
                    OpenedAnswer::Open => {
                        let path = f.path.clone();
                        self.opened_agreed = Some(f);
                        fx.extend(self.update(Msg::InstallFile(path)));
                    }
                    OpenedAnswer::Cancel => {}
                    OpenedAnswer::CancelAll => self.opened.clear(),
                    OpenedAnswer::Later => {
                        self.opened.push_front(f);
                        self.opened_retry_at_ms = Some(self.now_ms + OPENED_RETRY_MS);
                    }
                }
            }
            Msg::SourcesLoaded(sources) => {
                let added = std::mem::replace(&mut self.sources, sources);
                added.into_iter().for_each(|s| self.add_source(s));
            }
            Msg::InstalledFrom(f) => self.installed_from = Some(f),
            Msg::InstallVerdict {
                pick,
                path,
                will_run,
            } => {
                // only for the pick it was checked for (a cancelled pick's late answer, or a
                // duplicate verdict after moving on to the folder look, is dropped)
                if self.verdict_done_pick == pick {
                    return fx;
                }
                let Some(i) = self.install.as_mut().filter(|i| {
                    i.pick == pick && i.path == path && i.step == InstallStep::Checking
                }) else {
                    return fx;
                };
                self.verdict_done_pick = pick;
                let blocked = will_run
                    .as_ref()
                    .is_some_and(|w| w.verdict == vmmate_compatdb::Verdict::DoesntWorkYet);
                i.will_run = will_run;
                if blocked {
                    i.step = InstallStep::Paused;
                    fx.push(Effect::Announce(copy::paused_headline(&i.name)));
                } else {
                    self.after_verdict(&mut fx);
                }
            }
            Msg::BesideLooked { pick, path, beside } => {
                let matches = self.install.as_ref().is_some_and(|i| {
                    i.pick == pick && i.path == path && i.step == InstallStep::Checking
                });
                if !matches
                    || self
                        .folder_asking
                        .as_ref()
                        .is_some_and(|(p, _, _)| *p == pick)
                {
                    return fx;
                }
                if self.quit_pending || self.removing_data {
                    self.clear_folder_ask();
                    self.install = None;
                    self.opened_agreed = None;
                    return fx;
                }
                match beside {
                    Beside::Alone => {
                        if let Some(i) = self.install.as_mut() {
                            i.step = InstallStep::Preparing;
                            fx.push(Effect::StartInstall(path));
                        }
                    }
                    beside @ (Beside::Folder(_) | Beside::Refused { .. }) => {
                        let file = shown_name(&path);
                        self.folder_asking = Some((pick, file.clone(), beside.clone()));
                        self.folder_retry_at_ms = None;
                        fx.push(Effect::AskFolder { pick, file, beside });
                    }
                }
            }
            Msg::FolderAnswer { pick, answer } => {
                let matches_install = self
                    .install
                    .as_ref()
                    .is_some_and(|i| i.pick == pick && i.step == InstallStep::Checking);
                let matches_ask = self
                    .folder_asking
                    .as_ref()
                    .is_some_and(|(p, _, _)| *p == pick);
                if !matches_install || !matches_ask {
                    return fx;
                }
                if self.quit_pending || self.removing_data {
                    self.clear_folder_ask();
                    self.install = None;
                    self.opened_agreed = None;
                    return fx;
                }
                match answer {
                    FolderAnswer::Folder => {
                        let Some((_, _, Beside::Folder(folder_pick))) = self.folder_asking.take()
                        else {
                            self.clear_folder_ask();
                            self.install = None;
                            self.opened_agreed = None;
                            return fx;
                        };
                        self.folder_retry_at_ms = None;
                        if let Some(i) = self.install.as_mut() {
                            i.folder = Some(folder_pick);
                            i.step = InstallStep::Preparing;
                            fx.push(Effect::StartInstall(i.path.clone()));
                        }
                    }
                    FolderAnswer::File => {
                        self.clear_folder_ask();
                        if let Some(i) = self.install.as_mut() {
                            i.folder = None;
                            i.step = InstallStep::Preparing;
                            fx.push(Effect::StartInstall(i.path.clone()));
                        }
                    }
                    FolderAnswer::Cancel => {
                        self.clear_folder_ask();
                        self.install = None;
                        self.opened_agreed = None;
                    }
                    FolderAnswer::Later => {
                        self.folder_retry_at_ms = Some(self.now_ms + OPENED_RETRY_MS);
                    }
                }
            }
            Msg::Install(ev) => {
                if let Some(i) = self.install.as_mut().filter(|i| i.started()) {
                    i.step = match ev {
                        InstallEvent::Preparing => InstallStep::Preparing,
                        InstallEvent::InstallerOpen => InstallStep::InstallerOpen,
                        InstallEvent::Finding => InstallStep::Finding,
                        InstallEvent::Downloading => InstallStep::Downloading,
                        InstallEvent::SettingUp => InstallStep::SettingUp,
                        InstallEvent::FirstStart => InstallStep::FirstStart,
                    };
                }
            }
            Msg::InstallDone(r) => {
                let from = self.installed_from.take();
                if !self.installing() {
                    return fx;
                }
                match r {
                    Ok(inst) => {
                        let names: Vec<String> = inst.apps.iter().map(|a| a.name.clone()).collect();
                        let ids: Vec<String> = inst.apps.iter().map(|a| a.id.clone()).collect();
                        for a in &inst.apps {
                            self.apps.retain(|x| x.id != a.id);
                            self.apps.push(a.clone());
                        }
                        if inst.program
                            && let (Some(f), [a]) = (from, inst.apps.as_slice())
                        {
                            self.add_source(Source {
                                app: a.id.clone(),
                                path: f.path,
                                size: f.size,
                                modified: f.modified,
                            });
                        }
                        fx.push(Effect::SaveApps);
                        fx.push(Effect::Announce(copy::installed_headline(&names)));
                        if inst.program
                            && let Some(a) = inst.apps.first()
                        {
                            // A plain program is the app: it opens now.
                            self.busy.insert(a.id.clone(), AppBusy::Opening);
                            fx.push(Effect::OpenApp(a.clone()));
                        } else {
                            // The installer may have opened it already.
                            self.poll_now(&mut fx);
                            self.plan_poll();
                        }
                        self.install = self.install.take().map(|i| Install {
                            step: InstallStep::Done(ids),
                            signed_in: inst.signed_in,
                            ..i
                        });
                    }
                    Err(InstallError::Cancelled) => self.install = None,
                    Err(InstallError::NeedsLicence) => {
                        self.install = None;
                        self.show_licence_offer(&mut fx);
                        fx.push(Effect::ReadLicence);
                    }
                    Err(e) => {
                        fx.push(Effect::Announce(copy::install_failed(&e).0));
                        self.install = self.install.take().map(|i| Install {
                            step: InstallStep::Failed(e),
                            ..i
                        });
                    }
                }
                if self.quit_pending {
                    fx.push(Effect::Terminate);
                }
            }
            Msg::RemoveAppConfirmed(id) => {
                if let Some(a) = self.apps.iter().find(|a| a.id == id).cloned()
                    && !self.busy.contains_key(&id)
                {
                    // Every app of its environment goes with it.
                    let group: Vec<AppRecord> = self
                        .apps
                        .iter()
                        .filter(|x| x.env == a.env)
                        .cloned()
                        .collect();
                    let had_dlss = self.dlss_ask.is_some();
                    for g in &group {
                        self.drop_waiting(&g.id);
                        self.busy.insert(g.id.clone(), AppBusy::Removing);
                    }
                    fx.push(Effect::RemoveApp(group));
                    if had_dlss && self.dlss_ask.is_none() {
                        self.next_dlss(&mut fx);
                    }
                }
            }
            // The Open may still wait for its turn (the environment's exclusive gate) with its
            // install to come, and the row already says "Cancelling…". Open's end clears
            // `runtime_cancelling`, so this ends then, and a late answer starts nothing.
            Msg::CancelOpenMissed(id) => {
                if self.busy.get(&id) == Some(&AppBusy::Opening)
                    && self.runtime_cancelling.contains(&id)
                    && let Some(a) = self.apps.iter().find(|a| a.id == id).cloned()
                {
                    fx.push(Effect::CancelOpen(a));
                }
            }
            Msg::AppRuntime { id, runtime } => {
                // only while that Open still runs (a late note after it ended is dropped)
                if self.busy.get(&id) == Some(&AppBusy::Opening) {
                    if runtime.unavailable {
                        self.runtime_missing.insert(id, runtime);
                    } else {
                        self.runtime_note.insert(id, runtime);
                    }
                }
            }
            Msg::AppDone { id, op, result } => {
                self.busy.remove(&id);
                self.runtime_note.remove(&id);
                self.runtime_cancelling.remove(&id);
                let missing = self.runtime_missing.remove(&id);
                let Some(a) = self.apps.iter().find(|a| a.id == id).cloned() else {
                    if op == AppOp::Open {
                        fx.push(Effect::ReadLicence);
                    }
                    return fx;
                };
                // only an Open refused by a run that still ends goes on waiting
                if op == AppOp::Open
                    && !matches!(&result, Err(e) if e == crate::backend::OPEN_ALREADY)
                {
                    self.reopen = None;
                }
                match result {
                    Ok(AppOpDone::Opened(notices)) => {
                        self.running.insert(a.env.clone());
                        self.background.remove(&a.env);
                        self.asking.remove(&id);
                        self.asking_bg.remove(&id);
                        fx.push(Effect::Announce(copy::a_app_running(&a.name)));
                        fx.extend(notices.into_iter().map(Effect::Notify));
                        if let Some(&c) = self.lacking.get(&id)
                            && self.lacking_told.insert((id.clone(), c))
                        {
                            fx.push(Effect::Notify(copy::app_lacks(&a.name, c)));
                        }
                        self.plan_poll();
                    }
                    Ok(AppOpDone::Stopped(Stopped::Stopped)) => {
                        self.running.remove(&a.env);
                        self.background.remove(&a.env);
                        self.asking.remove(&id);
                        self.asking_bg.remove(&id);
                        fx.push(Effect::Announce(copy::a_app_stopped(&a.name)));
                        let mut matched = false;
                        for (did, polled) in &mut self.dlss_deferred {
                            if self.apps.iter().any(|x| x.id == *did && x.env == a.env) {
                                *polled = true;
                                matched = true;
                            }
                        }
                        if matched {
                            self.check_dlss_deferred(&mut fx);
                        }
                    }
                    Ok(AppOpDone::Stopped(Stopped::Asking)) => {
                        // Its question is in front of the person; Force Quit is offered.
                        fx.push(Effect::ShowApp(a.clone()));
                        self.asking.insert(id.clone());
                        self.asking_bg.remove(&id);
                        fx.push(Effect::Announce(copy::APP_ASKING.into()));
                        self.plan_poll();
                    }
                    Ok(AppOpDone::Stopped(Stopped::Background(names))) => {
                        // Windows are closed (no ShowApp); Force Quit is offered to end leftovers.
                        self.running.remove(&a.env);
                        self.background.insert(a.env.clone());
                        self.asking.insert(id.clone());
                        let msg = copy::app_background_after_quit(&a.name, &names);
                        self.asking_bg.insert(id, names);
                        fx.push(Effect::Announce(msg));
                        self.plan_poll();
                    }
                    Ok(AppOpDone::Removed) => {
                        let env = a.env.clone();
                        self.apps.retain(|x| x.env != env);
                        for x in self.busy.keys().cloned().collect::<Vec<_>>() {
                            if x.starts_with(&format!("{env}-")) {
                                self.busy.remove(&x);
                            }
                        }
                        self.asking.retain(|x| !x.starts_with(&format!("{env}-")));
                        self.lacking
                            .retain(|x, _| !x.starts_with(&format!("{env}-")));
                        self.lacking_told
                            .retain(|(x, _)| !x.starts_with(&format!("{env}-")));
                        self.directx_skipped
                            .retain(|x| !x.starts_with(&format!("{env}-")));
                        self.directx_notify_apps
                            .retain(|x| !x.starts_with(&format!("{env}-")));
                        self.asking_bg
                            .retain(|x, _| !x.starts_with(&format!("{env}-")));
                        self.running.remove(&env);
                        self.background.remove(&env);
                        fx.push(Effect::SaveApps);
                        fx.push(Effect::Announce(copy::a_app_removed(&a.name)));
                        // its store games' launchers went with it: Mac Steam follows
                        if self.mac_steam_added {
                            self.mac_steam(MacSteamOp::Sync, &mut fx);
                        }
                    }
                    Ok(AppOpDone::Launcher(p)) => {
                        if let Some(i) = self.app_index(&id) {
                            self.apps[i].launcher = Some(p.clone());
                        }
                        fx.push(Effect::SaveApps);
                        fx.push(Effect::ShowInFinder(p));
                        fx.push(Effect::Alert(copy::launcher_made(&a.name)));
                    }
                    // the person's own Cancel: no failure to report
                    Err(e) if op == AppOp::Open && e == crate::backend::OPEN_CANCELLED => {
                        fx.push(Effect::Announce(copy::a_app_setup_cancelled(&a.name)));
                    }
                    Err(e) if op == AppOp::Open && e == crate::backend::OPEN_UPDATE_STOPPED => {
                        fx.push(Effect::Announce(copy::a_app_windows_update_cancelled(
                            &a.name,
                        )));
                    }
                    Err(e) if op == AppOp::Open && e == crate::backend::OPEN_NEEDS_LICENCE => {
                        self.show_licence_offer(&mut fx);
                    }
                    // Open already, only the list didn't know yet: its window comes forward.
                    Err(e) if op == AppOp::Open && e == crate::backend::OPEN_ALREADY => {
                        self.running.insert(a.env.clone());
                        self.background.remove(&a.env);
                        self.show_opened(a.clone(), &mut fx);
                        self.poll_now(&mut fx);
                        self.plan_poll();
                    }
                    Err(e) => {
                        if op == AppOp::Remove {
                            for x in self.apps.iter().filter(|x| x.env == a.env) {
                                self.busy.remove(&x.id);
                            }
                        }
                        if op == AppOp::Open {
                            self.plan_poll();
                        }
                        fx.push(Effect::AlertDetails {
                            text: match op {
                                AppOp::Open => match copy::windows_update_failed(&e).or_else(|| {
                                    copy::no_space(&e)
                                        .map(|t| format!("{}\n{t}", copy::NO_SPACE_TITLE))
                                }) {
                                    Some(t) => t,
                                    None => match self.lacking.get(&id).copied() {
                                        Some(c) => copy::app_lacks(&a.name, c),
                                        None => match &missing {
                                            Some(r) => {
                                                copy::app_needs_runtime(&a.name, &r.id, &r.app)
                                            }
                                            None => copy::app_open_failed(&a.name),
                                        },
                                    },
                                },
                                AppOp::Stop | AppOp::ForceStop => copy::app_stop_failed(&a.name),
                                AppOp::Remove => copy::app_remove_failed(&a.name),
                                AppOp::AddLauncher | AppOp::ShowLauncher => {
                                    copy::launcher_failed(&a.name)
                                }
                                AppOp::CancelSetup | AppOp::ToggleDlss | AppOp::ShowFiles => {
                                    String::new()
                                }
                            },
                            details: copy::plain_details(&e),
                            // without a component the person was asked about, it is no surprise
                            report: (op == AppOp::Open && !self.lacking.contains_key(&id))
                                .then(|| a.name.clone()),
                        });
                    }
                }
                if op == AppOp::Open {
                    fx.push(Effect::ReadLicence);
                }
            }
            Msg::ReportApp(name) => fx.push(Effect::ReportProblem(Some(name))),
            Msg::BaseRefresh(r) => {
                self.base_refresh_at_ms = r.as_ref().map(|_| self.now_ms + BASE_REFRESH_POLL_MS);
                self.base_refresh = r;
            }
            Msg::Running(r) => {
                self.polling = false;
                self.running_known = true;
                let got = r.is_some();
                if let Some(envs) = r {
                    self.running = envs
                        .into_iter()
                        .filter(|e| self.apps.iter().any(|a| &a.env == e))
                        .collect();
                    for e in &self.running {
                        self.background.remove(e);
                    }
                    // A window is back for these envs: drop the "windows are closed" note while
                    // keeping `asking` so Force Quit stays. Dropping `asking` for apps that quit
                    // waits for the `Msg::Background` that follows (an env leaving `running` may
                    // have moved to `background`).
                    let running = &self.running;
                    let apps = &self.apps;
                    self.asking_bg.retain(|id, _| {
                        !apps.iter().any(|a| &a.id == id && running.contains(&a.env))
                    });
                }
                if got && !self.dlss_deferred.is_empty() {
                    self.check_dlss_deferred(&mut fx);
                }
                if got {
                    self.reopen_next(&mut fx);
                }
                if !self.running.is_empty()
                    || !self.background.is_empty()
                    || !self.busy.is_empty()
                    || !self.dlss_deferred.is_empty()
                {
                    self.plan_poll();
                }
                self.maybe_take_pending_asks(&mut fx);
            }
            Msg::Background(r) => {
                if let Some(envs) = r {
                    self.background = envs
                        .into_iter()
                        .filter(|e| {
                            !self.running.contains(e) && self.apps.iter().any(|a| &a.env == e)
                        })
                        .collect();
                    self.retain_asking();
                }
                // A waiting DLSS question still needs the next poll (this one may have failed).
                if !self.running.is_empty()
                    || !self.background.is_empty()
                    || !self.busy.is_empty()
                    || !self.dlss_deferred.is_empty()
                {
                    self.plan_poll();
                } else {
                    self.poll_at_ms = None;
                }
            }
            Msg::CrashNoticePosted(env) => {
                // only an environment of the app list; one read at a time for each
                if self.apps.iter().any(|a| a.env == env) {
                    if let Some(again) = self.crash_fetching.get_mut(&env) {
                        *again = true;
                    } else {
                        self.crash_fetching.insert(env.clone(), false);
                        fx.push(Effect::FetchCrashNotice(env));
                    }
                }
            }
            Msg::CrashNotice { env, notice } => {
                if self.crash_fetching.remove(&env) == Some(true) {
                    self.crash_fetching.insert(env.clone(), false);
                    fx.push(Effect::FetchCrashNotice(env.clone()));
                }
                if let Some(n) = notice {
                    // one notice per launch: a repeated wake-up shows nothing, nor does a notice
                    // decided before this app started
                    let new = n.at_ms >= self.crash_since_ms
                        && self.crash_shown.get(&env) != Some(&n.run);
                    if new {
                        self.crash_shown.insert(env.clone(), n.run.clone());
                        let name = self
                            .apps
                            .iter()
                            .find(|a| a.env == env)
                            .map_or(n.program.clone(), |a| a.name.clone());
                        fx.push(Effect::NotifyCrash {
                            run: n.run,
                            text: copy::crash_notice(&name, &n.details),
                        });
                    }
                }
            }
            Msg::MenuOpened => {
                if self.nvidia_sets == 0 {
                    fx.push(Effect::ReadNvidia);
                }
                fx.push(Effect::ReadConsent);
                fx.push(Effect::ReadDlss);
                fx.push(Effect::ReadLicence);
                self.poll_now(&mut fx);
            }
            Msg::OpenPath(p) => fx.push(Effect::OpenPath(p)),
            Msg::AppMenu { id, op } => {
                if let Some(i) = self.apps.iter().position(|a| a.id == id)
                    && let Ok(i) = u16::try_from(i)
                {
                    self.app_act(i, op, &mut fx);
                }
            }
            Msg::ForceQuitConfirmed(id) => {
                self.reopen = None;
                if let Some(a) = self.apps.iter().find(|a| a.id == id).cloned()
                    && !self.busy.contains_key(&id)
                {
                    self.asking.remove(&id);
                    self.asking_bg.remove(&id);
                    self.busy.insert(id, AppBusy::Stopping);
                    fx.push(Effect::StopApp {
                        app: a,
                        force: true,
                    });
                }
            }
            Msg::DiagPreviewed(r) => {
                if self.diag_collect != Some(DiagStage::Collecting) {
                    return fx;
                }
                match r {
                    Ok(p) => {
                        self.diag_collect = Some(DiagStage::Asking);
                        fx.push(Effect::ConfirmDiagSave(p));
                    }
                    Err(e) => {
                        self.diag_collect = None;
                        fx.push(Effect::AlertDetails {
                            text: copy::DIAG_FAILED.into(),
                            details: e,
                            report: None,
                        });
                    }
                }
            }
            Msg::DiagSaveConfirmed => {
                if self.diag_collect == Some(DiagStage::Asking) {
                    self.diag_collect = Some(DiagStage::Saving);
                    fx.push(Effect::DiagSave);
                }
            }
            Msg::DiagCancelled => {
                if self.diag_collect == Some(DiagStage::Asking) {
                    self.diag_collect = None;
                }
            }
            Msg::DiagSaved(r) => {
                if self.diag_collect != Some(DiagStage::Saving) {
                    return fx;
                }
                self.diag_collect = None;
                match r {
                    Ok(zip) => {
                        self.last_diag_zip = Some(zip.clone());
                        fx.push(Effect::ShowInFinder(zip.clone()));
                        fx.push(Effect::Alert(copy::diag_saved(&zip.to_string_lossy())));
                    }
                    Err(e) => fx.push(Effect::AlertDetails {
                        text: copy::DIAG_SAVE_FAILED.into(),
                        details: e,
                        report: None,
                    }),
                }
            }
            Msg::AgentRequestPosted => {
                let blocked = self.quit_pending || self.removing_data;
                self.agent_ask.request_fetch(blocked, &mut fx);
            }
            Msg::AgentRequestsFetched(r) => {
                let blocked = self.quit_pending || self.removing_data;
                self.agent_ask.on_fetched(r, blocked, &mut fx);
            }
            Msg::AgentRequestDecision { id, decision } => {
                let blocked = self.quit_pending || self.removing_data;
                self.agent_ask.on_decision(&id, decision, blocked, &mut fx);
            }
            Msg::AgentRequestAnswered { id, result } => {
                let blocked = self.quit_pending || self.removing_data;
                self.agent_ask.on_answered(&id, result, blocked, &mut fx);
            }
            Msg::AgentInternetLoaded(r) => self.agent_ask.on_internet_loaded(r),
            Msg::AgentInternetOnConfirmed => self.agent_ask.on_confirm_internet_on(&mut fx),
            Msg::AgentInternetChanged(r) => self.agent_ask.on_internet_changed(r),
            Msg::ConsentRead(answers) => {
                self.consent_answers = answers;
            }
            Msg::DirectXGamesRead(keys) => {
                self.directx_not_now = keys;
            }
            Msg::DirectXConsentNotified(id) => {
                if self.consent_answers.get(&Component::DirectX) == Some(&Answer::Agreed)
                    || self.directx_skipped.contains(&id)
                {
                    return fx;
                }
                let Some(a) = self.apps.iter().find(|a| a.id == id) else {
                    return fx;
                };
                if self
                    .directx_not_now
                    .contains(&vmmate_store::gamefile::key(&a.env, &a.exe))
                {
                    return fx;
                }
                if !self.directx_notify_apps.contains(&id) && !self.waiting_on_consent(&id) {
                    self.directx_notify_apps.push(id);
                }
                self.ask_consent(Component::DirectX, None, &mut fx);
            }
            Msg::ConsentNeeded { component, app } => {
                if let Some(id) = &app {
                    self.busy.remove(id);
                    self.runtime_note.remove(id);
                    self.runtime_cancelling.remove(id);
                }
                if !component.offered() {
                    return fx;
                }
                let settled = if component == Component::DirectX {
                    self.consent_answers.get(&component) == Some(&Answer::Agreed)
                        || app.as_ref().is_some_and(|id| {
                            self.directx_skipped.contains(id)
                                || self.apps.iter().find(|a| a.id == *id).is_some_and(|a| {
                                    self.directx_not_now
                                        .contains(&vmmate_store::gamefile::key(&a.env, &a.exe))
                                })
                        })
                } else {
                    self.consent_answers.contains_key(&component)
                        || self.consent_skipped.contains(&component)
                };
                if settled {
                    if let Some(id) = app
                        && let Some(a) = self.apps.iter().find(|a| a.id == id).cloned()
                        && !self.busy.contains_key(&id)
                    {
                        self.busy.insert(id, AppBusy::Opening);
                        // the file decides: an answer it lost is asked again, not looped over
                        fx.push(Effect::ReadConsent);
                        fx.push(Effect::OpenApp(a));
                    }
                } else {
                    if component == Component::DirectX
                        && let Some(id) = &app
                    {
                        self.directx_notify_apps.retain(|x| x != id);
                    }
                    self.ask_consent(component, app, &mut fx);
                }
            }
            Msg::DirectXNotNowUnsaved => self.directx_not_now_done(false, &mut fx),
            Msg::ConsentRecorded {
                component: Component::DirectX,
                result: Ok(Answer::NotNow),
            } => self.directx_not_now_done(true, &mut fx),
            Msg::ConsentRecorded { component, result } => {
                let waiting = if self
                    .consent
                    .as_ref()
                    .is_some_and(|c| c.component == component)
                {
                    self.consent.take().map_or_else(Vec::new, |c| c.waiting)
                } else {
                    return fx;
                };
                if component == Component::DirectX {
                    self.directx_notify_apps.clear();
                }
                match result {
                    Ok(answer) => {
                        self.consent_answers.insert(component, answer);
                        if component == Component::DirectX {
                            self.directx_skipped.clear();
                        } else {
                            self.consent_skipped.remove(&component);
                        }
                        if answer == Answer::Agreed {
                            self.lacking.retain(|_, c| *c != component);
                            self.lacking_told.retain(|(_, c)| *c != component);
                            if component == Component::VisualCpp {
                                fx.push(Effect::BuildVcLayer);
                            }
                        }
                        for id in waiting {
                            if let Some(a) = self.apps.iter().find(|a| a.id == id).cloned()
                                && !self.busy.contains_key(&id)
                            {
                                self.busy.insert(id, AppBusy::Opening);
                                fx.push(Effect::OpenApp(a));
                            }
                        }
                    }
                    Err(details) => {
                        fx.push(Effect::AlertDetails {
                            text: copy::CONSENT_SAVE_FAILED.into(),
                            details: copy::plain_details(&details),
                            report: None,
                        });
                    }
                }
                self.finish_consent(&mut fx);
            }
            Msg::ConsentSkipped(component) => {
                let waiting = if self
                    .consent
                    .as_ref()
                    .is_some_and(|c| c.component == component)
                {
                    self.consent.take().map_or_else(Vec::new, |c| c.waiting)
                } else {
                    return fx;
                };
                if component == Component::DirectX {
                    for id in &waiting {
                        self.directx_skipped.insert(id.clone());
                    }
                    for id in self.directx_notify_apps.drain(..) {
                        self.directx_skipped.insert(id);
                    }
                } else {
                    self.consent_skipped.insert(component);
                }
                for id in waiting {
                    if let Some(a) = self.apps.iter().find(|a| a.id == id).cloned()
                        && !self.busy.contains_key(&id)
                    {
                        self.busy.insert(id, AppBusy::Opening);
                        fx.push(Effect::OpenApp(a));
                    }
                }
                self.finish_consent(&mut fx);
            }
            Msg::AppLacks { id, component } => {
                self.lacking.insert(id, component);
            }
            Msg::DlssRead { answers, seen } => {
                self.dlss_answers = answers;
                self.dlss_seen = seen;
            }
            Msg::PendingAsks(pending) => {
                if !self.engine_ready() {
                    return fx;
                }
                for c in pending.components {
                    if c.offered()
                        && c != Component::DirectX
                        && !self.consent_answers.contains_key(&c)
                        && !self.consent_skipped.contains(&c)
                        && !self.consent_pending(c)
                    {
                        self.ask_consent(c, None, &mut fx);
                    }
                }
                if self.consent_answers.get(&Component::DirectX) != Some(&Answer::Agreed) {
                    let mut ask_dx = false;
                    for id in pending.directx {
                        let Some(a) = self.apps.iter().find(|a| a.id == id) else {
                            continue;
                        };
                        if self.directx_skipped.contains(&id)
                            || self
                                .directx_not_now
                                .contains(&vmmate_store::gamefile::key(&a.env, &a.exe))
                        {
                            continue;
                        }
                        if !self.directx_notify_apps.contains(&id) && !self.waiting_on_consent(&id)
                        {
                            self.directx_notify_apps.push(id);
                        }
                        ask_dx = true;
                    }
                    if ask_dx {
                        self.ask_consent(Component::DirectX, None, &mut fx);
                    }
                }
                if self.prefs.nvidia_ident.is_none() {
                    for id in pending.dlss {
                        let Some(a) = self.apps.iter().find(|a| a.id == id).cloned() else {
                            continue;
                        };
                        if a.store.is_some()
                            || self.app_running(&a)
                            || self.dlss_answer(&a).is_some()
                            || self.waiting_on_dlss(&id)
                            || self.dlss_deferred.contains_key(&id)
                        {
                            continue;
                        }
                        self.ask_dlss(
                            DlssAsk {
                                id: a.id,
                                name: a.name,
                                env: a.env,
                                exe: a.exe,
                                launch_after: false,
                                lacks: vec![],
                                notes: vec![],
                            },
                            &mut fx,
                        );
                    }
                }
            }
            Msg::DlssNeeded { id, lacks, notes } => {
                self.busy.remove(&id);
                self.runtime_note.remove(&id);
                self.runtime_cancelling.remove(&id);
                let Some(a) = self.apps.iter().find(|a| a.id == id).cloned() else {
                    return fx;
                };
                if self.nvidia_sets > 0 && self.prefs.nvidia_ident.is_some() {
                    self.dlss_deferred.remove(&id);
                    self.busy.insert(id.clone(), AppBusy::Opening);
                    self.dlss_wait_auto.retain(|l| l.id != id);
                    self.dlss_wait_auto.push(DlssLaunch { id, lacks, notes });
                    return fx;
                }
                if a.store.is_some()
                    || self.prefs.nvidia_ident.is_some()
                    || self.dlss_answer(&a).is_some()
                {
                    self.start_dlss_launch(DlssLaunch { id, lacks, notes }, &mut fx);
                    return fx;
                }
                self.dlss_deferred.remove(&id);
                self.ask_dlss(
                    DlssAsk {
                        id: a.id,
                        name: a.name,
                        env: a.env,
                        exe: a.exe,
                        launch_after: true,
                        lacks,
                        notes,
                    },
                    &mut fx,
                );
            }
            Msg::DlssRecorded {
                id,
                env,
                exe,
                answer,
                result,
            } => {
                let from_ask = if self.dlss_ask.as_ref().is_some_and(|d| d.id == id) {
                    self.dlss_ask.take()
                } else {
                    None
                };
                match result {
                    Ok(()) => {
                        if let Some(map) = &mut self.dlss_answers {
                            map.insert(vmmate_store::gamefile::key(&env, &exe), answer);
                        }
                    }
                    Err(_) => {
                        let text = if from_ask.as_ref().is_some_and(|d| d.launch_after) {
                            copy::DLSS_SAVE_FAILED_OPEN
                        } else {
                            copy::DLSS_SAVE_FAILED
                        };
                        fx.push(Effect::Notify(text.into()));
                    }
                }
                if let Some(ask) = from_ask {
                    if ask.launch_after {
                        self.start_dlss_launch(
                            DlssLaunch {
                                id: ask.id,
                                lacks: ask.lacks,
                                notes: ask.notes,
                            },
                            &mut fx,
                        );
                    }
                    self.next_dlss(&mut fx);
                }
            }
            Msg::DlssOfferPosted(id) => {
                let Some(a) = self.apps.iter().find(|a| a.id == id).cloned() else {
                    return fx;
                };
                if a.store.is_some()
                    || self.prefs.nvidia_ident.is_some()
                    || self.dlss_answer(&a).is_some()
                    || self.waiting_on_dlss(&id)
                    || self.dlss_deferred.contains_key(&id)
                {
                    return fx;
                }
                let fresh_started = !self.polling;
                self.dlss_deferred.insert(id, fresh_started);
                if fresh_started {
                    self.poll_now(&mut fx);
                }
            }
            Msg::LicenceRead(l) => {
                self.licence = l;
                self.licence_read_at_ms = l.map(|_| self.now_ms + LICENCE_READ_MS);
                if let Some(vmmate_key::State::Trial { days_left }) = self.licence_state()
                    && days_left <= vmmate_key::NOTICE_DAYS
                {
                    fx.push(Effect::RemindOfTrial(days_left));
                }
            }
            Msg::AppFiles { name, result } => match result {
                Ok(f) => {
                    if !f.checked {
                        fx.push(Effect::Alert(copy::app_files_unchecked(&name)));
                    }
                    fx.push(Effect::ShowInFinder(f.folder));
                }
                Err(_) => {
                    let text = copy::no_app_files(&name, !self.licence_ended());
                    fx.push(Effect::Alert(text));
                }
            },
            Msg::LicenceEntered(r) => match r {
                Ok(key) => {
                    fx.push(Effect::ReadLicence);
                    if matches!(self.licence_ask, Some(LicenceAsk::Enter { .. })) {
                        self.licence_ask = Some(LicenceAsk::Thanks(key));
                        fx.push(Effect::Announce(copy::LICENCE_THANKS_TITLE.into()));
                    }
                }
                Err(p) => {
                    if let Some(LicenceAsk::Enter { problem, .. }) = &mut self.licence_ask {
                        *problem = Some(p);
                        fx.push(Effect::Announce(copy::licence_problem(&p).into()));
                    }
                }
            },
            Msg::AppShown(id, Shown::OnScreen) => {
                self.reopen = self.reopen.take().filter(|r| r.id != id);
            }
            Msg::AppShown(id, shown) => {
                if let Some(r) = self.reopen.as_mut().filter(|r| r.id == id) {
                    r.forward |= shown == Shown::Hidden;
                    // the first look of an Open reads the state at once, later ones at their time
                    if !std::mem::replace(&mut r.no_window, true) {
                        self.poll_now(&mut fx);
                    }
                }
            }
            Msg::WindowClosed => {
                if self.licence_ask.take().is_some() {
                    // The question under it still waits for its answer.
                    if self.question_in_window() {
                        Self::open_window_once(&mut fx);
                    }
                } else if self.consent.is_some() {
                    return fx;
                } else if let Some(ask) = self.dlss_ask.take() {
                    if ask.launch_after {
                        self.start_dlss_launch(
                            DlssLaunch {
                                id: ask.id,
                                lacks: ask.lacks,
                                notes: ask.notes,
                            },
                            &mut fx,
                        );
                    }
                    let pos = self.dlss_queue.iter().position(|d| d.launch_after);
                    if let Some(next) = pos.and_then(|p| self.dlss_queue.remove(p)) {
                        self.dlss_ask = Some(next);
                        Self::open_window_once(&mut fx);
                    }
                }
            }
            Msg::Reopened => fx.push(Effect::OpenWindow),
            Msg::OpenWithAsking => fx.push(Effect::Alert(copy::OPEN_WITH_ASKING.into())),
            Msg::OpensWindowsFiles => fx.push(Effect::Alert(copy::OPEN_WITH_DONE.into())),
        }
        self.update_outcome(&mut fx);
        self.next_opened(&mut fx);
        self.ask_open_with(&mut fx);
        fx
    }

    /// Ask macOS once to open .exe and .msi files with VMMate: when it is ready and nothing else
    /// is going on or waits for the person.
    fn ask_open_with(&mut self, fx: &mut Vec<Effect>) {
        if self.open_with_due
            && self.engine_ready()
            && self.apps_loaded
            && !self.installing()
            && self.busy.is_empty()
            && self.opened.is_empty()
            && self.opened_notice.is_none()
            && self.opened_noticed.is_none()
            && self.opened_asking.is_none()
            && self.folder_asking.is_none()
            && self.consent.is_none()
            && self.dlss_ask.is_none()
            && self.licence_ask.is_none()
            && self.updating.is_none()
            && self.update_pending.is_none()
            && !self.quit_pending
            && !self.removing_data
        {
            self.open_with_due = false;
            fx.push(Effect::OpenWithVmmate { by_person: false });
        }
    }

    /// One source per app and per file: the newest.
    fn add_source(&mut self, s: Source) {
        self.sources.retain(|x| x.app != s.app && x.path != s.path);
        self.sources.push(s);
    }

    /// The app list and the files its apps were added from, to be saved.
    pub fn lists(&self) -> (Vec<AppRecord>, Vec<Source>) {
        let known = |s: &&Source| self.apps.iter().any(|a| a.id == s.app);
        let sources = self.sources.iter().filter(known).cloned().collect();
        (self.apps.clone(), sources)
    }

    /// The app that was added from this file, while it is in the list and the file is unchanged.
    fn added_from(&self, f: &OpenedFile) -> Option<usize> {
        let s = self.sources.iter().find(|s| s.is(f))?;
        self.apps.iter().position(|a| a.id == s.app)
    }

    /// Files opened from the Finder wait here for [`Self::next_opened`]; what keeps them waiting is
    /// said once.
    fn files_opened(&mut self, files: Vec<OpenedFile>, other: usize, fx: &mut Vec<Effect>) {
        if self.quit_pending || self.removing_data {
            return;
        }
        if self.updating.is_some() {
            self.notice_opened(copy::OPENED_UPDATING.into());
            return;
        }
        let mut over = false;
        for f in files {
            // the same file again (a second double-click) while it waits, asks or installs
            if self.opened.iter().any(|x| x.path == f.path)
                || self.opened_asking.as_ref() == Some(&f.path)
                || self
                    .install
                    .as_ref()
                    .is_some_and(|i| i.working() && i.path == f.path)
            {
                continue;
            }
            if self.opened.len() < OPENED_MAX {
                self.opened.push_back(f);
            } else {
                over = true;
            }
        }
        let new = self
            .opened
            .iter()
            .find(|f| self.added_from(f).is_none())
            .map(|f| shown_name(&f.path));
        let mut notice = None;
        if let Some(name) = new.filter(|_| self.engine_ready()) {
            if self.installing() {
                self.pane = Pane::Apps;
                fx.push(Effect::OpenWindow);
                notice = Some(copy::opened_waits_install(&name));
            } else if self.question_in_window() {
                fx.push(Effect::OpenWindow);
            }
        }
        if self.opened_refused {
            Self::open_window_once(fx);
        }
        if over {
            notice = Some(copy::opened_too_many(OPENED_MAX));
        } else if other > 0 {
            notice = Some(copy::OPENED_OTHER.into());
        }
        if let Some(t) = notice {
            self.notice_opened(t);
        }
    }

    /// A notice about opened files: one waits at most, and one that is on screen is not repeated.
    fn notice_opened(&mut self, t: String) {
        if self.opened_noticed.as_ref() != Some(&t) {
            self.opened_notice = Some(t);
        }
    }

    /// Clear any active or retrying folder-copy question.
    fn clear_folder_ask(&mut self) {
        self.folder_asking = None;
        self.folder_retry_at_ms = None;
    }

    /// Proceed after "Will it run?" passed (or the person chose Install Anyway): inspect the
    /// folder beside a `.exe` when `folder_question` is enabled, else start the install directly.
    fn after_verdict(&mut self, fx: &mut Vec<Effect>) {
        if self.folder_question && (self.quit_pending || self.removing_data) {
            self.clear_folder_ask();
            self.install = None;
            self.opened_agreed = None;
            return;
        }
        let Some(i) = self.install.as_mut() else {
            return;
        };
        self.verdict_done_pick = i.pick;
        let is_exe = i
            .path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        if self.folder_question && is_exe {
            i.step = InstallStep::Checking;
            fx.push(Effect::LookBeside {
                pick: i.pick,
                path: i.path.clone(),
            });
        } else {
            i.step = InstallStep::Preparing;
            fx.push(Effect::StartInstall(i.path.clone()));
        }
    }

    /// The task window shows the licence, or a question about Microsoft's components or DLSS.
    fn question_in_window(&self) -> bool {
        self.licence_ask.is_some() || self.consent.is_some() || self.dlss_ask.is_some()
    }

    /// Files opened from the Finder: one that an app was added from opens that app, by the rules
    /// of its Open command. Any other is asked about, one at a time, when VMMate is ready and
    /// nothing else is going on; only the answer Open leads to [`Msg::InstallFile`].
    fn next_opened(&mut self, fx: &mut Vec<Effect>) {
        if self.quit_pending || self.removing_data {
            return;
        }
        if self.opened_refused && self.licence_ask.is_none() {
            // The licence window was left: without a key its files are forgotten now, so that a
            // file opened later leads to it again.
            self.opened_refused = false;
            if self.licence_ended() {
                self.opened.clear();
            }
        }
        self.wait_opened(fx);
        // one alert at a time: a notice first, then the question
        if self.opened_noticed.is_some()
            || self.opened_asking.is_some()
            || self.folder_asking.is_some()
            || self.opened_retry_at_ms.is_some()
        {
            return;
        }
        if let Some(t) = self.opened_notice.take() {
            self.opened_noticed = Some(t.clone());
            fx.push(Effect::OpenedNotice(t));
            return;
        }
        if self.opened.is_empty() {
            self.opened_refused = false;
            return;
        }
        if self.updating.is_some()
            || !self.engine_ready()
            || !self.apps_loaded
            || self.installing()
            || self.consent.is_some()
            || self.dlss_ask.is_some()
        {
            return;
        }
        if self.licence_ended() {
            // A file that can't be opened now is not asked about. It waits while the licence
            // window is open, and a key leads on to it.
            if !std::mem::replace(&mut self.opened_refused, true) {
                self.show_licence_offer(fx);
            }
            return;
        }
        self.opened_refused = false;
        if self.licence_ask.is_some() {
            return;
        }
        if let Some(file) = self.opened.pop_front() {
            self.opened_asking = Some(file.path.clone());
            fx.push(Effect::AskOpened {
                file,
                more: self.opened.len(),
            });
        }
    }

    /// The part of [`Self::next_opened`] that needs no alert of its own: opens the apps of known files,
    /// and has a wait for setup said.
    fn wait_opened(&mut self, fx: &mut Vec<Effect>) {
        if self.opened.is_empty() || self.updating.is_some() {
            return;
        }
        if !self.engine_ready() {
            // an ordinary start is over in a moment; the first setup or a failed one is not
            if (!self.prefs.setup_done || !self.setup.busy())
                && !std::mem::replace(&mut self.opened_told, true)
                && let Some(f) = self.opened.front()
            {
                let notice = copy::opened_waits_setup(&shown_name(&f.path));
                fx.push(Effect::OpenWindow);
                self.notice_opened(notice);
            }
            return;
        }
        self.opened_told = false;
        if !self.apps_loaded {
            return;
        }
        let ended = self.licence_ended();
        for f in std::mem::take(&mut self.opened) {
            match self.added_from(&f) {
                Some(i) if !ended || self.app_running(&self.apps[i]) => {
                    self.app_act(i as u16, AppOp::Open, fx)
                }
                _ => self.opened.push_back(f),
            }
        }
    }

    /// Protocol 2: once startup settles, dispatch a single commit or report a rollback-worthy
    /// failure. Transient states (Disk-only block, Rosetta, Downloading, unexpected failure) keep
    /// pending.
    fn update_outcome(&mut self, fx: &mut Vec<Effect>) {
        if self.update_pending.is_none() || self.update_committing {
            return;
        }
        let fail_reason = match &self.setup {
            Setup::Ready => {
                self.update_committing = true;
                self.update_beat_at_ms = None;
                fx.push(Effect::UpdateCommit);
                return;
            }
            Setup::SelfTestFailed { .. } => Some("its self-test failed"),
            Setup::SetupFailed(f)
                if matches!(
                    f.kind,
                    FailureKind::DownloadFailed | FailureKind::EngineBlocked
                ) =>
            {
                Some("its engine check failed")
            }
            Setup::SetupFailed(f) if f.kind == FailureKind::Sandbox => {
                Some("its sandbox check failed")
            }
            Setup::Blocked(issues) => {
                if issues
                    .iter()
                    .any(|i| matches!(i, Issue::MacosTooOld { .. }))
                {
                    Some("it needs a newer macOS")
                } else if issues.iter().any(|i| matches!(i, Issue::NotAppleSilicon)) {
                    Some("it does not run on this Mac")
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(reason) = fail_reason {
            self.update_pending = None;
            self.update_beat_at_ms = None;
            self.update_recover_owed = true;
            fx.push(Effect::UpdateFailed(reason.into()));
        }
    }

    fn open_app(&mut self, a: AppRecord, fx: &mut Vec<Effect>) {
        if self.waiting_on_consent(&a.id) || self.waiting_on_dlss(&a.id) {
            self.licence_ask = None;
            if self.dlss_ask.is_none() {
                let pos = self.dlss_queue.iter().position(|d| d.id == a.id);
                if let Some(next) = pos.and_then(|p| self.dlss_queue.remove(p)) {
                    self.dlss_ask = Some(next);
                }
            }
            fx.push(Effect::OpenWindow);
        } else if self.app_running(&a) {
            self.show_opened(a, fx);
        } else if !self.refuse_ended(fx) {
            self.busy.insert(a.id.clone(), AppBusy::Opening);
            fx.push(Effect::OpenApp(a));
        }
    }

    fn app_act(&mut self, i: u16, op: AppOp, fx: &mut Vec<Effect>) {
        let Some(a) = self.apps.get(i as usize).cloned() else {
            return;
        };
        // the one operation of a busy app
        if op == AppOp::CancelSetup {
            if self.runtime_note.contains_key(&a.id) && self.runtime_cancelling.insert(a.id.clone())
            {
                fx.push(Effect::CancelOpen(a));
            }
            return;
        }
        if op == AppOp::ShowFiles {
            fx.push(Effect::ShowAppFiles(a));
            return;
        }
        if self.busy.contains_key(&a.id) {
            return;
        }
        match op {
            AppOp::CancelSetup | AppOp::ShowFiles => {}
            AppOp::Open => {
                self.reopen = None;
                self.open_app(a, fx);
            }
            // Quit is graceful only: no timer ever kills the app (a "Save changes?" question
            // may be open). Force Quit asks first.
            AppOp::Stop => {
                self.reopen = None;
                self.asking.remove(&a.id);
                self.asking_bg.remove(&a.id);
                self.busy.insert(a.id.clone(), AppBusy::Stopping);
                fx.push(Effect::StopApp {
                    app: a,
                    force: false,
                });
            }
            AppOp::ForceStop => fx.push(Effect::ConfirmForceQuit(a)),
            // a store game is uninstalled in its client: Remove would delete the client's
            // environment (the menu does not offer it; drive mode and window buttons reach here)
            AppOp::Remove if a.store.is_some() && self.store_on => {}
            // the switch is off: a store game's record left from when it was on goes by itself
            // (its record, launcher and icons; never the client's environment)
            AppOp::Remove if a.store.is_some() => {
                self.apps.retain(|x| x.id != a.id);
                fx.push(Effect::SaveApps);
                fx.push(Effect::Announce(copy::a_app_removed(&a.name)));
                fx.push(Effect::ForgetStoreApps(vec![a]));
            }
            AppOp::Remove => {
                let also = self
                    .apps
                    .iter()
                    .filter(|x| x.env == a.env && x.id != a.id)
                    .map(|x| x.name.clone())
                    .collect();
                fx.push(Effect::ConfirmRemoveApp { app: a, also });
            }
            AppOp::AddLauncher => {
                self.busy.insert(a.id.clone(), AppBusy::AddingLauncher);
                fx.push(Effect::MakeLauncher(a));
            }
            AppOp::ShowLauncher => {
                if let Some(l) = a.launcher {
                    fx.push(Effect::ShowInFinder(l));
                }
            }
            AppOp::ToggleDlss => {
                if !self.show_dlss_toggle(&a) {
                    return;
                }
                let next = if self.dlss_effective_on(&a) {
                    DlssAnswer::Off
                } else {
                    DlssAnswer::On
                };
                fx.push(Effect::RecordDlss {
                    id: a.id,
                    env: a.env,
                    exe: a.exe,
                    answer: next,
                });
            }
        }
    }

    fn act(&mut self, a: Action, fx: &mut Vec<Effect>) {
        match a {
            Action::AddSteam => {
                if self.installing() {
                    self.licence_ask = None;
                    self.pane = Pane::Apps;
                    fx.push(Effect::OpenWindow);
                } else if !self.engine_ready() {
                    fx.push(Effect::Alert(copy::INSTALL_NOT_READY.into()));
                } else if self.updating.is_some() {
                    fx.push(Effect::Alert(copy::UPDATE_BUSY.into()));
                } else if self.store_steam && !self.has_steam() && !self.refuse_ended(fx) {
                    self.licence_ask = None;
                    self.install_pick += 1;
                    self.clear_folder_ask();
                    self.install = Some(Install {
                        name: copy::STEAM.into(),
                        path: PathBuf::new(),
                        pick: self.install_pick,
                        step: InstallStep::Preparing,
                        cancelling: false,
                        will_run: None,
                        store: Some(vmmate_store::STEAM.id.into()),
                        signed_in: false,
                        folder: None,
                    });
                    self.pane = Pane::Apps;
                    fx.push(Effect::StartStore(vmmate_store::STEAM.id.into()));
                    fx.push(Effect::OpenWindow);
                    fx.push(Effect::Announce(copy::A_STORE_STARTED.into()));
                }
            }
            Action::InstallApp => {
                if self.installing() {
                    self.licence_ask = None;
                    self.pane = Pane::Apps;
                    fx.push(Effect::OpenWindow);
                } else if !self.engine_ready() {
                    fx.push(Effect::Alert(copy::INSTALL_NOT_READY.into()));
                } else if self.updating.is_some() {
                    fx.push(Effect::Alert(copy::UPDATE_BUSY.into()));
                } else if !self.refuse_ended(fx) {
                    fx.push(Effect::PickInstaller);
                }
            }
            Action::ShowApps => {
                self.licence_ask = None;
                self.pane = Pane::Apps;
                self.promote_queued_dlss();
                fx.push(Effect::OpenWindow);
                self.poll_now(fx);
            }
            Action::CancelInstall => {
                if let Some(i) = self.install.as_mut().filter(|i| i.working())
                    && !i.cancelling
                {
                    if i.started() {
                        i.cancelling = true;
                        fx.push(Effect::CancelInstall);
                    } else {
                        // checking or paused: nothing was started (a late verdict or look is dropped)
                        if i.step == InstallStep::Checking {
                            fx.push(Effect::CancelWillRun);
                        }
                        self.clear_folder_ask();
                        self.install = None;
                        self.opened_agreed = None;
                    }
                }
            }
            Action::InstallAnyway => {
                if self
                    .install
                    .as_ref()
                    .is_some_and(|i| i.step == InstallStep::Paused)
                    && !self.refuse_ended(fx)
                {
                    self.after_verdict(fx);
                }
            }
            Action::CloseInstall => {
                if self.install.as_ref().is_some_and(|i| !i.working()) {
                    self.install = None;
                }
            }
            Action::OpenInstalled => {
                if let Some(Install {
                    step: InstallStep::Done(ids),
                    ..
                }) = &self.install
                    && let Some(i) = ids.first().and_then(|id| self.app_index(id))
                {
                    self.install = None;
                    self.app_act(i as u16, AppOp::Open, fx);
                }
            }
            Action::App(i, op) => self.app_act(i, op, fx),
            Action::CopyDiagnostics => {
                if let Some(d) = self.diag() {
                    fx.push(Effect::CopyDiagnostics(d));
                }
            }
            Action::CheckUpdates => {
                if !self.removing_data
                    && self.updating.is_none()
                    && self.update_checking != Some(true)
                {
                    self.update_checking = Some(true);
                    if self.licence.is_some() {
                        fx.push(Effect::ReadLicence);
                    }
                    fx.push(Effect::CheckUpdates { manual: true });
                }
            }
            Action::InstallUpdate => {
                if self.update.is_none() || self.updating.is_some() {
                    return;
                }
                if let Some((offer, Some(last))) = self.update_choice() {
                    fx.push(Effect::OfferRenewal(copy::update_renewal(offer, last)));
                    return;
                }
                if let Some(r) = self.update_refusal() {
                    fx.push(Effect::Alert(r));
                } else {
                    self.updating = Some(UpdateStep::Starting);
                    fx.push(Effect::InstallUpdate { force_stop: false });
                }
            }
            Action::TryAgain => {
                if matches!(self.setup, Setup::SetupFailed(_)) {
                    self.setup = Setup::Starting;
                    fx.push(Effect::Preflight);
                }
            }
            Action::CheckAgain => {
                if matches!(self.setup, Setup::Blocked(_)) {
                    self.recheck_at_ms = Some(self.now_ms + RECHECK_MS);
                    fx.push(Effect::Preflight);
                }
            }
            Action::InstallRosetta => {
                if matches!(self.setup, Setup::NeedsRosetta { installing: false }) {
                    fx.push(Effect::ConfirmRosetta);
                }
            }
            Action::ToggleDetails => self.details_open = !self.details_open,
            Action::ConnectAgent => fx.push(Effect::ConnectAgent(self.mcp_command.clone())),
            Action::AddToPath => fx.push(Effect::AddToPath),
            Action::OpenWithVmmate => {
                self.open_with_due = false;
                fx.push(Effect::OpenWithVmmate { by_person: true });
            }
            Action::ToggleInternet => {
                self.prefs.apps_internet = !self.prefs.apps_internet;
                fx.push(Effect::SavePrefs);
                if self.network_sending.is_none() {
                    self.network_sending = Some(self.prefs.apps_internet);
                    fx.push(Effect::SetNetworkDefault(self.prefs.apps_internet));
                }
            }
            Action::ToggleAgentInternet => self.agent_ask.on_toggle_internet(fx),
            Action::SetNvidia(mode) => {
                let previous = self.prefs.nvidia_ident;
                self.prefs.nvidia_ident = Some(mode);
                self.nvidia_sets += 1;
                if mode == NvidiaIdent::Off {
                    self.nvidia_off_sets += 1;
                }
                fx.push(Effect::SavePrefs);
                fx.push(Effect::SetNvidiaIdent { mode, previous });
                self.end_dlss_for_global_choice(false, true, fx);
            }
            Action::OpenSettings => {
                if self.nvidia_sets == 0 {
                    fx.push(Effect::ReadNvidia);
                }
                if self.network_sending.is_none() {
                    fx.push(Effect::ReadNetworkDefault);
                }
                fx.push(Effect::ReadLicence);
                fx.push(Effect::OpenSettings);
            }
            Action::About => fx.push(Effect::ShowAbout),
            Action::ReportProblem => fx.push(Effect::ReportProblem(None)),
            Action::ReportInstall => {
                if let Some(Install {
                    name,
                    step: InstallStep::Failed(_),
                    ..
                }) = &self.install
                {
                    fx.push(Effect::ReportProblem(Some(
                        copy::display_install_name(name).into(),
                    )));
                }
            }
            Action::CollectDiagnostics => {
                if self.diag_collect.is_none() {
                    self.diag_collect = Some(DiagStage::Collecting);
                    fx.push(Effect::DiagPreview);
                }
            }
            Action::AddToMacSteam | Action::UndoMacSteam => {
                if self.store_on {
                    let op = if a == Action::AddToMacSteam {
                        MacSteamOp::Add
                    } else {
                        MacSteamOp::Undo
                    };
                    self.mac_steam(op, fx);
                }
            }
            Action::RemoveData => match self.remove_refusal() {
                Some(r) => fx.push(Effect::Alert(r)),
                None => fx.push(Effect::ConfirmRemoveData),
            },
            Action::Quit => {
                if self.installing() {
                    fx.push(Effect::ConfirmQuitInstall);
                } else {
                    fx.push(Effect::Terminate);
                }
            }
            Action::ConsentAgree => {
                if let Some(c) = &self.consent {
                    fx.push(Effect::RecordConsent {
                        component: c.component,
                        answer: Answer::Agreed,
                    });
                }
            }
            Action::ConsentNotNow => {
                if let Some(component) = self.consent.as_ref().map(|c| c.component) {
                    if component == Component::DirectX {
                        let game = self.directx_named().map(|a| (a.env.clone(), a.exe.clone()));
                        match game {
                            Some(g) => fx.push(Effect::RecordDirectXNotNow(vec![g])),
                            None => self.directx_not_now_done(false, fx),
                        }
                    } else {
                        fx.push(Effect::RecordConsent {
                            component,
                            answer: Answer::NotNow,
                        });
                    }
                }
            }
            Action::ConsentTerms => {
                if let Some(c) = &self.consent {
                    fx.push(Effect::OpenUrl(c.component.terms_url()));
                }
            }
            Action::Components => {
                self.licence_ask = None;
                if self.engine_ready() {
                    for c in Component::ALL {
                        if c.offered() && self.consent_answers.get(&c) != Some(&Answer::Agreed) {
                            self.ask_consent(c, None, fx);
                        }
                    }
                }
            }
            Action::DlssAll => {
                if self.dlss_ask.is_some() {
                    let previous = self.prefs.nvidia_ident;
                    self.prefs.nvidia_ident = Some(NvidiaIdent::Auto);
                    self.nvidia_sets += 1;
                    fx.push(Effect::SavePrefs);
                    fx.push(Effect::SetNvidiaIdent {
                        mode: NvidiaIdent::Auto,
                        previous,
                    });
                    self.end_dlss_for_global_choice(true, true, fx);
                }
            }
            Action::DlssThisGame | Action::DlssNotNow => {
                if let Some(ask) = &self.dlss_ask {
                    let answer = if a == Action::DlssThisGame {
                        DlssAnswer::On
                    } else {
                        DlssAnswer::NotNow
                    };
                    fx.push(Effect::RecordDlss {
                        id: ask.id.clone(),
                        env: ask.env.clone(),
                        exe: ask.exe.clone(),
                        answer,
                    });
                }
            }
            Action::LicenceWindow => {
                if matches!(self.licence_ask, Some(LicenceAsk::Enter { .. })) {
                    // open already: what was typed stays
                    Self::open_window_once(fx);
                } else if let Some(state) = self.licence_state() {
                    self.licence_ask = Some(match state {
                        vmmate_key::State::Licensed(_) | vmmate_key::State::KeyUnreadable => {
                            LicenceAsk::Enter {
                                text: String::new(),
                                problem: None,
                                from_offer: false,
                            }
                        }
                        _ => LicenceAsk::Offer,
                    });
                    Self::open_window_once(fx);
                }
            }
            Action::LicenceBuy => {
                fx.push(Effect::OpenUrl(copy::LICENCE_BUY_URL));
                self.licence_ask = Some(LicenceAsk::Enter {
                    text: String::new(),
                    problem: None,
                    from_offer: true,
                });
            }
            Action::LicenceEnter => {
                self.licence_ask = Some(LicenceAsk::Enter {
                    text: String::new(),
                    problem: None,
                    from_offer: true,
                });
            }
            Action::LicenceFindKey => {
                fx.push(Effect::OpenUrl(copy::LICENCE_LOST_URL));
            }
            Action::LicenceCancel => {
                if matches!(
                    self.licence_ask,
                    Some(LicenceAsk::Enter {
                        from_offer: true,
                        ..
                    })
                ) {
                    self.licence_ask = Some(LicenceAsk::Offer);
                } else {
                    self.licence_ask = None;
                }
            }
            Action::LicenceNotNow | Action::LicenceDone => {
                self.licence_ask = None;
            }
            Action::LicenceUseKey => {
                if let Some(LicenceAsk::Enter { text, .. }) = &self.licence_ask
                    && !text.trim().is_empty()
                {
                    fx.push(Effect::EnterLicence(text.clone()));
                }
            }
            Action::LicenceRenew => {
                fx.push(Effect::OpenUrl(copy::LICENCE_RENEW_URL));
            }
        }
    }

    /// Why "Install & Relaunch" must wait now, if it must: an app install, a setup step, a pending
    /// update confirmation, or a postponed rollback is in flight.
    pub fn update_refusal(&self) -> Option<String> {
        if self.installing() {
            return Some(copy::UPDATE_INSTALLING.into());
        }
        (self.setup.busy()
            || self.removing_data
            || self.update_pending.is_some()
            || self.update_recover_owed)
            .then(|| copy::UPDATE_BUSY.to_string())
    }

    /// Plan the next automatic update check: soon after launch when the last one is a day
    /// old, else when it will be.
    fn plan_update_check(&mut self) {
        if !self.prefs.auto_update || self.removing_data {
            self.update_check_at_ms = None;
            return;
        }
        let next_s = self.prefs.last_update_check.saturating_add(UPDATE_EVERY_S);
        // A last check "in the future" (the clock was set ahead, then corrected) waits at most
        // a day, never until that future time plus a day.
        let wait_ms = next_s
            .saturating_sub(self.wall_s)
            .min(UPDATE_EVERY_S)
            .saturating_mul(1000);
        self.update_check_at_ms = Some(self.now_ms + wait_ms.max(UPDATE_FIRST_MS));
    }

    fn update_checked(&mut self, manual: bool, result: UpdateCheck, fx: &mut Vec<Effect>) {
        self.update_checking = None;
        let reached = matches!(result, UpdateCheck::UpToDate | UpdateCheck::Available(_));
        if reached {
            self.prefs.last_update_check = self.wall_s;
            fx.push(Effect::SavePrefs);
        }
        match result {
            UpdateCheck::Available(o) => {
                self.update = Some(o);
                if manual
                    && self.updating.is_none()
                    && let Some((offer, renewal)) = self.update_choice()
                {
                    fx.push(match renewal {
                        Some(last) => Effect::OfferRenewal(copy::update_renewal(offer, last)),
                        None => Effect::OfferUpdate(copy::update_available(offer)),
                    });
                }
            }
            UpdateCheck::UpToDate => {
                self.update = None;
                if manual {
                    fx.push(Effect::Alert(copy::UP_TO_DATE.into()));
                }
            }
            UpdateCheck::NotConfigured(e) => {
                if manual {
                    fx.push(Effect::Alert(copy::updates_off(&e)));
                }
            }
            UpdateCheck::Failed(e) => {
                if manual {
                    fx.push(Effect::Alert(copy::update_check_failed(&e)));
                }
            }
        }
        if reached {
            self.update_failures = 0;
        } else if !manual {
            self.update_failures = self.update_failures.saturating_add(1);
        }
        if self.prefs.auto_update && !self.removing_data {
            let wait_s = if reached {
                UPDATE_EVERY_S
            } else {
                update_retry_s(self.update_failures)
            };
            self.update_check_at_ms = Some(self.now_ms + wait_s * 1000);
        } else {
            self.update_check_at_ms = None;
        }
    }

    /// Protocol 2: true while startup confirmation is still pending (neither committing nor
    /// failed), so tracking/modal run-loop heartbeats should run.
    pub fn update_heartbeat_active(&self) -> bool {
        self.update_pending.is_some() && !self.update_committing
    }

    /// True while any update install, pending confirmation, async commit, or postponed rollback
    /// is unresolved.
    pub fn update_unresolved(&self) -> bool {
        self.updating.is_some()
            || self.update_pending.is_some()
            || self.update_committing
            || self.update_recover_owed
    }

    /// Why "Remove vmmate data…" must refuse now (7B), if it must.
    pub fn remove_refusal(&self) -> Option<String> {
        if self.removing_data {
            Some("VMMate is already removing its data.".into())
        } else if self.update_unresolved() {
            Some("VMMate is installing an update. Remove its data when it has finished.".into())
        } else if self.installing() {
            Some(copy::REMOVE_INSTALLING.into())
        } else if self.setup.busy() {
            Some("VMMate is setting up. Remove its data when setup has finished.".into())
        } else {
            None
        }
    }

    /// What "Copy diagnostics" would copy now.
    pub fn diag(&self) -> Option<Diag> {
        self.selftest_diag.clone().map(Diag::SelfTest)
    }
}

/// A file's name as questions and notices show it.
pub fn shown_name(p: &std::path::Path) -> String {
    crate::apps::shown_file(&p.file_name().unwrap_or_default().to_string_lossy())
}

/// The folder of a file as its question shows it, with ~ for the person's own.
pub fn shown_folder(p: &std::path::Path, user_home: Option<&std::path::Path>) -> String {
    let dir = p.parent().unwrap_or(p);
    let own = user_home.and_then(|h| dir.strip_prefix(h).ok());
    let text = match own {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => dir.display().to_string(),
    };
    crate::apps::shown_file(&text)
}

/// Whether starting VMMate opens a window.
///
/// Opens a window only when it is certain that the person opened the app: an "open application"
/// event without macOS's login mark, "Open at login" off (with it on, a start may be the login's),
/// not the updater's relaunch, and not a dev or scripted run. In doubt no window; opening VMMate
/// again shows it ([`Msg::Reopened`]).
pub fn window_at_start(
    open_event: bool,
    login_mark: bool,
    login_item: bool,
    after_update: bool,
    scripted: bool,
) -> bool {
    open_event && !login_mark && !login_item && !after_update && !scripted
}

/// The command "Connect AI Agent…" copies.
pub fn mcp_command(cli: &std::path::Path) -> String {
    let p = cli.to_string_lossy();
    let quoted = if p
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c))
    {
        p.into_owned()
    } else {
        format!("'{}'", p.replace('\'', "'\\''"))
    };
    format!("claude mcp add --scope user vmmate -- {quoted} mcp")
}
