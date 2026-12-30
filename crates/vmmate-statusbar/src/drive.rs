//! A scripted user and a headless shell, for driving the app end to end without a person:
//! the live test (`tests/live.rs`: the model against the real `vmmate` CLI) and the AppKit
//! app's drive mode (`VMMATE_STATUSBAR_DRIVE`: the real window, screenshots per state).
//!
//! A script is a list of steps, each waiting for the state it needs:
//! `removedata` (Settings > "Remove…", answered "Remove"; vmmate then quits),
//! `menu:copymcp|addpath|diag|collectdiag|report|checkupdates|settings|about|apps|install|addsteam`
//! (a menu item, once setup has settled; collectdiag's preview is answered "Save"),
//! `wait:ready|updatechecked|diagsaved`, separated by `;`. The app flow:
//! `install:<file>` (the file the open panel would return, once vmmate is set up),
//! `app:<n>:open|stop|forcestop|remove|launcher` (the n-th app's button, once it is idle;
//! Remove's question is answered "Remove"), `app:<n>:cancelsetup` (its Cancel, once its Open is
//! installing a runtime), `cancelinstall`, `installanyway` (past a "Problem found" pause),
//! `closeinstall`, `openinstalled`, `launch:<n>` (open the n-th app's launcher app as Finder or
//! the Dock would), `pause:<ms>` (wait that long, reading the running state meanwhile), and
//! `wait:appsready|installer|installed|installfailed|running:<n>|stopped:<n>|asking:<n>|settled:<n>|launcher:<n>|apps:<count>`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::backend::{Backend, Cancel};
use crate::model::{Action, App, AppOp, AppOpDone, Effect, InstallStep, Msg, Setup};
use crate::view::MenuId;

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Settings > "Remove…", its question answered "Remove" (once setup has settled).
    RemoveData,
    /// A menu item, chosen once setup has settled (Ready).
    Menu(MenuId),
    Wait(Want),
    /// Install this file (what the open panel would return).
    Install(PathBuf),
    /// A button of the n-th app.
    App(usize, AppOp),
    CancelInstall,
    /// "Install Anyway" on an install paused by "Problem found".
    InstallAnyway,
    CloseInstall,
    OpenInstalled,
    /// Open the n-th app's launcher (Finder/Dock's way, outside vmmate's menu).
    Launch(usize),
    /// Wait this long (ms), reading the running state meanwhile.
    Pause(u64),
    /// Answer or close the per-game DLSS question (`dlss:all|this|notnow|close`).
    Dlss(DlssStep),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DlssStep {
    All,
    ThisGame,
    NotNow,
    Close,
}

impl DlssStep {
    fn msg(self) -> Msg {
        match self {
            DlssStep::All => Msg::Act(Action::DlssAll),
            DlssStep::ThisGame => Msg::Act(Action::DlssThisGame),
            DlssStep::NotNow => Msg::Act(Action::DlssNotNow),
            DlssStep::Close => Msg::WindowClosed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// vmmate is set up: apps can be installed.
    AppsReady,
    /// The installer's windows are open.
    Installer,
    Installed,
    InstallFailed,
    Running(usize),
    Stopped(usize),
    Asking(usize),
    /// Idle after a Quit: quit, or still open and asking (Force Quit is offered).
    Settled(usize),
    Launcher(usize),
    /// This many apps in the list, none busy.
    Apps(usize),
    Ready,
    /// A manual update check has answered.
    UpdateChecked,
    /// "Collect Diagnostics…" saved its zip.
    DiagSaved,
    /// "Remove vmmate data…" has ended (removed, or failed). Not a script word: the
    /// `removedata` step waits for it, so the script does not end (and drive mode quit the
    /// app) while the confirmation's size walk and the removal still run (rc11 QA: the app
    /// quit 1.5 s after the step, before either, and left ~/.vmmate and the vmmate link).
    DataRemoved,
    /// The per-game DLSS question screen is shown (`wait:dlssask`).
    DlssAsk,
}

impl Want {
    fn met(self, app: &App) -> bool {
        let idle = |n: usize| {
            app.apps
                .get(n)
                .is_some_and(|a| !app.busy.contains_key(&a.id))
        };
        let step = app.install.as_ref().map(|i| &i.step);
        match self {
            Want::AppsReady => app.engine_ready(),
            Want::Installer => matches!(step, Some(InstallStep::InstallerOpen)),
            Want::Installed => matches!(step, Some(InstallStep::Done(_))) && app.busy.is_empty(),
            Want::InstallFailed => matches!(step, Some(InstallStep::Failed(_))),
            Want::Running(n) => idle(n) && app.app_running(&app.apps[n]),
            Want::Stopped(n) => {
                idle(n) && !app.app_running(&app.apps[n]) && !app.asking.contains(&app.apps[n].id)
            }
            Want::Asking(n) => idle(n) && app.asking.contains(&app.apps[n].id),
            Want::Settled(n) => idle(n),
            Want::Launcher(n) => idle(n) && app.apps[n].launcher.is_some(),
            Want::Apps(c) => app.apps.len() == c && app.busy.is_empty(),
            Want::Ready => app.setup == Setup::Ready,
            Want::UpdateChecked => app.update_checking.is_none(),
            Want::DiagSaved => app.diag_collect.is_none() && app.last_diag_zip.is_some(),
            Want::DataRemoved => app.data_removed.is_some(),
            Want::DlssAsk => app.dlss_ask.is_some(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Script {
    steps: VecDeque<Step>,
    /// The end of the pause under way.
    pause_until: Option<Instant>,
}

impl Script {
    pub fn parse(text: &str) -> Result<Script, String> {
        let mut steps = VecDeque::new();
        for part in text.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            let (k, v) = part.split_once(':').unwrap_or((part, ""));
            steps.push_back(match k {
                "removedata" => Step::RemoveData,
                "menu" => Step::Menu(match v {
                    "copymcp" => MenuId::ConnectAgent,
                    "addpath" => MenuId::AddToPath,
                    "diag" => MenuId::CopyDiagnostics,
                    "collectdiag" => MenuId::CollectDiagnostics,
                    "report" => MenuId::ReportProblem,
                    "checkupdates" => MenuId::CheckUpdates,
                    "settings" => MenuId::Settings,
                    "about" => MenuId::About,
                    "apps" => MenuId::AllApps,
                    "install" => MenuId::InstallApp,
                    "addsteam" => MenuId::AddSteam,
                    "agentinternet" => MenuId::AgentInternet,
                    _ => return Err(format!("unknown menu item {v:?}")),
                }),
                "wait" => Step::Wait(match v {
                    "ready" => Want::Ready,
                    "updatechecked" => Want::UpdateChecked,
                    "diagsaved" => Want::DiagSaved,
                    "appsready" => Want::AppsReady,
                    "installer" => Want::Installer,
                    "installed" => Want::Installed,
                    "installfailed" => Want::InstallFailed,
                    "dlssask" => Want::DlssAsk,
                    w => {
                        let (k, n) = w
                            .split_once(':')
                            .ok_or_else(|| format!("unknown wait {v:?}"))?;
                        let n: usize = n.parse().map_err(|_| format!("bad number: {part:?}"))?;
                        match k {
                            "running" => Want::Running(n),
                            "stopped" => Want::Stopped(n),
                            "asking" => Want::Asking(n),
                            "settled" => Want::Settled(n),
                            "launcher" => Want::Launcher(n),
                            "apps" => Want::Apps(n),
                            _ => return Err(format!("unknown wait {v:?}")),
                        }
                    }
                }),
                "install" if !v.is_empty() => Step::Install(PathBuf::from(v)),
                "app" => {
                    let (n, op) = v
                        .split_once(':')
                        .ok_or_else(|| format!("app step needs <n>:<op>: {part:?}"))?;
                    let n: usize = n.parse().map_err(|_| format!("bad app number: {part:?}"))?;
                    Step::App(
                        n,
                        match op {
                            "open" => AppOp::Open,
                            "stop" => AppOp::Stop,
                            "forcestop" => AppOp::ForceStop,
                            "remove" => AppOp::Remove,
                            "launcher" => AppOp::AddLauncher,
                            "files" => AppOp::ShowFiles,
                            "cancelsetup" => AppOp::CancelSetup,
                            "dlss" => AppOp::ToggleDlss,
                            _ => return Err(format!("unknown app action {op:?}")),
                        },
                    )
                }
                "cancelinstall" => Step::CancelInstall,
                "installanyway" => Step::InstallAnyway,
                "closeinstall" => Step::CloseInstall,
                "openinstalled" => Step::OpenInstalled,
                "launch" => {
                    Step::Launch(v.parse().map_err(|_| format!("bad app number: {part:?}"))?)
                }
                "pause" => Step::Pause(v.parse().map_err(|_| format!("bad ms: {part:?}"))?),
                "dlss" => Step::Dlss(match v {
                    "all" => DlssStep::All,
                    "this" => DlssStep::ThisGame,
                    "notnow" => DlssStep::NotNow,
                    "close" => DlssStep::Close,
                    _ => return Err(format!("unknown dlss action {v:?}")),
                }),
                _ => return Err(format!("unknown step {part:?}")),
            });
        }
        Ok(Script {
            steps,
            pause_until: None,
        })
    }

    pub fn finished(&self) -> bool {
        self.steps.is_empty()
    }

    pub fn remaining(&self) -> usize {
        self.steps.len()
    }

    /// The messages the scripted user sends now, given the app's state (empty: wait).
    /// Waits already met are passed at once.
    pub fn next(&mut self, app: &App) -> Vec<Msg> {
        while let Some(Step::Wait(w)) = self.steps.front()
            && w.met(app)
        {
            self.steps.pop_front();
        }
        let Some(step) = self.steps.front().cloned() else {
            return vec![];
        };
        if let Step::Pause(ms) = step {
            let until = *self
                .pause_until
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(ms));
            if Instant::now() >= until {
                self.pause_until = None;
                self.steps.pop_front();
                return self.next(app);
            }
            return if app.polling {
                vec![]
            } else {
                vec![Msg::MenuOpened]
            };
        }
        // A wait on the running state reads it again now and then (an app may have been
        // opened or quit outside vmmate: its launcher, its own window).
        if let Step::Wait(Want::Running(_) | Want::Stopped(_)) = step {
            // (drive mode paces each move by 0.4 s, so this is about twice a second)
            return if app.polling || !app.busy.is_empty() {
                vec![]
            } else {
                vec![Msg::MenuOpened]
            };
        }
        let removes = step == Step::RemoveData;
        let msgs = match step {
            Step::RemoveData if app.setup == Setup::Ready => {
                vec![Msg::Act(Action::RemoveData)]
            }
            Step::Menu(id) if app.setup == Setup::Ready && app.update_checking != Some(true) => {
                id.msg().into_iter().collect()
            }
            Step::Install(p) if app.engine_ready() && !app.installing() => {
                vec![Msg::InstallFile(p)]
            }
            // Cancel is the one button of a busy app: it waits for the runtime install instead
            Step::App(n, AppOp::CancelSetup) => match app.apps.get(n) {
                Some(a) if app.runtime_note.contains_key(&a.id) => {
                    vec![Msg::Act(Action::App(n as u16, AppOp::CancelSetup))]
                }
                _ => return vec![],
            },
            Step::App(n, op)
                if app
                    .apps
                    .get(n)
                    .is_some_and(|a| !app.busy.contains_key(&a.id)) =>
            {
                vec![Msg::Act(Action::App(n as u16, op))]
            }
            Step::Launch(n) => match app.apps.get(n).and_then(|a| a.launcher.clone()) {
                Some(l) => vec![Msg::OpenPath(l)],
                None => return vec![],
            },
            Step::CancelInstall if app.installing() => vec![Msg::Act(Action::CancelInstall)],
            Step::InstallAnyway
                if app
                    .install
                    .as_ref()
                    .is_some_and(|i| i.step == InstallStep::Paused) =>
            {
                vec![Msg::Act(Action::InstallAnyway)]
            }
            Step::CloseInstall if app.install.as_ref().is_some_and(|i| !i.working()) => {
                vec![Msg::Act(Action::CloseInstall)]
            }
            Step::OpenInstalled
                if matches!(
                    app.install.as_ref().map(|i| &i.step),
                    Some(InstallStep::Done(_))
                ) =>
            {
                vec![Msg::Act(Action::OpenInstalled)]
            }
            Step::Dlss(choice) if app.dlss_ask.is_some() => vec![choice.msg()],
            Step::Wait(w) if w.met(app) => vec![],
            _ => return vec![],
        };
        self.steps.pop_front();
        if removes {
            self.steps.push_front(Step::Wait(Want::DataRemoved));
        }
        msgs
    }
}

/// A short name for what the app shows now (screenshot names, logs).
pub fn state_key(app: &App) -> String {
    if let Some(ask) = &app.licence_ask {
        return match ask {
            crate::model::LicenceAsk::Offer => "licence-offer",
            crate::model::LicenceAsk::Enter { .. } => "licence-key",
            crate::model::LicenceAsk::Thanks(_) => "licence-thanks",
        }
        .into();
    }
    if let Some(c) = &app.consent {
        return format!("consent-{}", c.component.id());
    }
    if let Some(d) = &app.dlss_ask {
        return if d.launch_after {
            "dlss-ask".into()
        } else {
            "dlss-ask-next".into()
        };
    }
    let setup = format!("{:?}", app.setup);
    let setup = setup
        .split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or("");
    if app.setup != Setup::Ready {
        return setup.to_string();
    }
    // The app flow: the install screen, else the app list with its counts.
    if let Some(i) = &app.install {
        return match &i.step {
            InstallStep::Checking => "install-checking".into(),
            InstallStep::Paused => "install-paused".into(),
            InstallStep::Preparing => "install-preparing".into(),
            InstallStep::InstallerOpen => "install-installer".into(),
            InstallStep::Finding => "install-finding".into(),
            InstallStep::Downloading => "install-downloading".into(),
            InstallStep::SettingUp => "install-settingup".into(),
            InstallStep::FirstStart => "install-firststart".into(),
            InstallStep::Done(_) => "install-done".into(),
            InstallStep::Failed(_) => "install-failed".into(),
        };
    }
    let busy: Vec<String> = app
        .busy
        .values()
        .map(|b| format!("{b:?}").to_lowercase())
        .collect();
    let mut k = format!("apps-{}-running{}", app.apps.len(), app.running.len());
    if !busy.is_empty() {
        k.push_str(&format!("-{}", busy.join("-")));
    }
    if !app.runtime_cancelling.is_empty() {
        k.push_str("-cancelling");
    } else if app
        .runtime_note
        .values()
        .any(|r| r.id == crate::backend::WINDOWS_UPDATE_ID)
    {
        k.push_str("-windows-update");
    } else if !app.runtime_note.is_empty() {
        k.push_str("-runtime");
    }
    if !app.asking.is_empty() {
        k.push_str("-asking");
    }
    let launchers = app.apps.iter().filter(|a| a.launcher.is_some()).count();
    if launchers > 0 {
        k.push_str(&format!("-launchers{launchers}"));
    }
    k
}

/// What a headless shell did that a window would have shown or done.
#[derive(Debug, Clone, PartialEq)]
pub enum Outside {
    ShowInFinder(PathBuf),
    Copy(String),
    Notify(String),
    Other(String),
}

/// The AppKit shell without AppKit: backend calls on threads posting messages back, the
/// model on the caller's thread. Same effects, same order.
pub struct Headless {
    pub app: App,
    backend: Arc<dyn Backend>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    install_cancel: Option<Cancel>,
    will_run_cancel: Option<Cancel>,
    t0: Instant,
    pub outside: Vec<Outside>,
    /// (ms since start, state key) each time the state key changed.
    pub states: Vec<(u64, String)>,
}

impl Headless {
    pub fn new(app: App, backend: Arc<dyn Backend>) -> Headless {
        let (tx, rx) = mpsc::channel();
        let mut h = Headless {
            app,
            backend,
            tx,
            rx,
            install_cancel: None,
            will_run_cancel: None,
            t0: Instant::now(),
            outside: vec![],
            states: vec![],
        };
        h.app.now_ms = 0;
        h
    }

    fn now(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    /// Feed one message, carry out its effects.
    pub fn send(&mut self, m: Msg) {
        let mut queue = VecDeque::from([m]);
        while let Some(m) = queue.pop_front() {
            self.app.now_ms = self.now();
            for e in self.app.update(m) {
                queue.extend(self.perform(e));
            }
        }
        let key = state_key(&self.app);
        if self.states.last().is_none_or(|(_, k)| *k != key) {
            self.states.push((self.now(), key));
        }
    }

    fn spawn(&self, f: impl FnOnce(&dyn Backend, &mpsc::Sender<Msg>) + Send + 'static) {
        let b = Arc::clone(&self.backend);
        let tx = self.tx.clone();
        std::thread::spawn(move || f(&*b, &tx));
    }

    fn perform(&mut self, e: Effect) -> Vec<Msg> {
        match e {
            Effect::Preflight => self.spawn(|b, tx| {
                let _ = tx.send(Msg::Preflight(b.preflight()));
            }),
            Effect::Prepare => self.spawn(|b, tx| {
                let r = b.prepare(&|ev| {
                    let _ = tx.send(Msg::Setup(ev));
                });
                let _ = tx.send(Msg::SetupDone(r));
            }),
            Effect::LoadApps => self.spawn(|b, tx| {
                let _ = tx.send(Msg::AppsLoaded(crate::apps::load(&b.home())));
            }),
            Effect::SaveApps => {
                let _ = crate::apps::save(&self.backend.home(), &self.app.apps);
            }
            Effect::CheckWillRun { pick, path } => {
                let c = Cancel::new();
                let c2 = c.clone();
                if let Some(old) = self.will_run_cancel.replace(c) {
                    old.cancel();
                }
                self.spawn(move |_, tx| {
                    let db = vmmate_compatdb::Db::current();
                    let r = vmmate_compatdb::check_file_until(
                        &db,
                        &path,
                        vmmate_compatdb::APP_HASH_MAX,
                        &|| c2.is_cancelled(),
                    );
                    if c2.is_cancelled() {
                        return;
                    }
                    let will_run = r
                        .ok()
                        .map(|c| crate::model::WillRun::from_answer_in(&db, &c.answer));
                    let _ = tx.send(Msg::InstallVerdict {
                        pick,
                        path,
                        will_run,
                    });
                });
            }
            Effect::CancelWillRun => {
                if let Some(c) = self.will_run_cancel.take() {
                    c.cancel();
                }
            }
            Effect::LookBeside { pick, path } => {
                let c = Cancel::new();
                let c2 = c.clone();
                if let Some(old) = self.will_run_cancel.replace(c) {
                    old.cancel();
                }
                self.spawn(move |b, tx| {
                    let user = crate::cli::user_home();
                    let Some(beside) =
                        crate::apps::beside(&b.home(), user.as_deref(), &path, &|| {
                            c2.is_cancelled()
                        })
                    else {
                        return;
                    };
                    if c2.is_cancelled() {
                        return;
                    }
                    let _ = tx.send(Msg::BesideLooked { pick, path, beside });
                });
            }
            Effect::AskFolder { pick, file, beside } => {
                let title = match &beside {
                    crate::apps::Beside::Folder(fp) => crate::copy::folder_title(&fp.name),
                    crate::apps::Beside::Refused { name, .. } => {
                        crate::copy::folder_refused_title(name)
                    }
                    crate::apps::Beside::Alone => crate::copy::folder_title(&file),
                };
                self.outside
                    .push(Outside::Other(format!("ask_folder:{title}")));
                return vec![Msg::FolderAnswer {
                    pick,
                    answer: crate::model::FolderAnswer::File,
                }];
            }
            Effect::StartInstall(file) => {
                let c = Cancel::new();
                let c2 = c.clone();
                self.install_cancel = Some(c);
                self.spawn(move |b, tx| {
                    let r = b.install_app(
                        &file,
                        false,
                        &|ev| {
                            let _ = tx.send(Msg::Install(ev));
                        },
                        &c2,
                    );
                    let _ = tx.send(Msg::InstallDone(r));
                });
            }
            Effect::StartStore(store) => {
                let c = Cancel::new();
                let c2 = c.clone();
                self.install_cancel = Some(c);
                self.spawn(move |b, tx| {
                    let r = b.add_store(
                        &store,
                        &|ev| {
                            let _ = tx.send(Msg::Install(ev));
                        },
                        &c2,
                    );
                    let _ = tx.send(Msg::InstallDone(r));
                });
            }
            Effect::CancelInstall => {
                if let Some(c) = &self.install_cancel {
                    c.cancel();
                }
            }
            Effect::OpenApp(a) => {
                let mut skipped = self.app.consent_skipped.clone();
                if self.app.directx_skipped.contains(&a.id) {
                    skipped.insert(vmmate_store::consent::Component::DirectX);
                }
                let nvidia_pref = self.app.prefs.nvidia_ident.is_some();
                self.spawn(move |b, tx| {
                    let explained = b.explain_open(&a);
                    let answers = vmmate_store::consent::answers(&b.home());
                    let dlss_answer = vmmate_store::dlssask::get(&b.home(), &a.env, &a.exe);
                    let nvidia_chosen =
                        nvidia_pref || crate::prefs::nvidia_from_home(&b.home()).is_some();
                    match crate::model::plan_open_with_dlss(
                        explained,
                        &a,
                        &answers,
                        &skipped,
                        dlss_answer,
                        nvidia_chosen,
                    ) {
                        crate::model::OpenDecision::NeedConsent(component) => {
                            let _ = tx.send(Msg::ConsentNeeded {
                                component,
                                app: Some(a.id.clone()),
                            });
                        }
                        crate::model::OpenDecision::NeedDlss { lacks, notes } => {
                            let _ = tx.send(Msg::DlssNeeded {
                                id: a.id.clone(),
                                lacks,
                                notes,
                            });
                        }
                        crate::model::OpenDecision::Proceed { lacks, notes } => {
                            for component in lacks {
                                let _ = tx.send(Msg::AppLacks {
                                    id: a.id.clone(),
                                    component,
                                });
                            }
                            for runtime in notes {
                                let _ = tx.send(Msg::AppRuntime {
                                    id: a.id.clone(),
                                    runtime,
                                });
                            }
                            let result = b.open_app(&a).map(AppOpDone::Opened);
                            let _ = tx.send(Msg::AppDone {
                                id: a.id.clone(),
                                op: AppOp::Open,
                                result,
                            });
                        }
                    }
                });
            }
            Effect::LaunchApp(a) => self.spawn(move |b, tx| {
                let result = b.open_app(&a).map(AppOpDone::Opened);
                let _ = tx.send(Msg::AppDone {
                    id: a.id.clone(),
                    op: AppOp::Open,
                    result,
                });
            }),
            Effect::CancelOpen(a) => self.spawn(move |b, tx| {
                if !b.cancel_open(&a) {
                    std::thread::sleep(crate::model::CANCEL_OPEN_RETRY);
                    let _ = tx.send(Msg::CancelOpenMissed(a.id.clone()));
                }
            }),
            Effect::StopApp { app, force } => self.spawn(move |b, tx| {
                let result = b.stop_app(&app, force).map(AppOpDone::Stopped);
                let _ = tx.send(Msg::AppDone {
                    id: app.id.clone(),
                    op: if force { AppOp::ForceStop } else { AppOp::Stop },
                    result,
                });
            }),
            // The scripted person answers "Remove".
            Effect::ConfirmRemoveApp { app, .. } => return vec![Msg::RemoveAppConfirmed(app.id)],
            Effect::ConfirmForceQuit(app) => return vec![Msg::ForceQuitConfirmed(app.id)],
            Effect::RemoveApp(group) => self.spawn(move |b, tx| {
                if let Some(first) = group.first() {
                    let result = b.remove_app(first).map(|()| AppOpDone::Removed);
                    let _ = tx.send(Msg::AppDone {
                        id: first.id.clone(),
                        op: AppOp::Remove,
                        result,
                    });
                }
            }),
            Effect::PollRunning => self.spawn(|b, tx| {
                let (running, background) = b.poll_envs();
                let _ = tx.send(Msg::Running(running));
                let _ = tx.send(Msg::Background(background));
            }),
            Effect::PollBaseRefresh => self.spawn(|b, tx| {
                let _ = tx.send(Msg::BaseRefresh(b.base_refresh()));
            }),
            Effect::DiagPreview => self.spawn(|b, tx| {
                let _ = tx.send(Msg::DiagPreviewed(b.diag_preview()));
            }),
            // The scripted person answers "Save".
            Effect::ConfirmDiagSave(_) => return vec![Msg::DiagSaveConfirmed],
            Effect::DiagSave => self.spawn(|b, tx| {
                let _ = tx.send(Msg::DiagSaved(b.diag_save()));
            }),
            Effect::FetchAgentRequests => self.spawn(|b, tx| {
                let _ = tx.send(Msg::AgentRequestsFetched(b.agent_requests()));
            }),
            Effect::AnswerAgentRequest { id, allow } => self.spawn(move |b, tx| {
                let result = b.answer_agent_request(&id, allow);
                let _ = tx.send(Msg::AgentRequestAnswered { id, result });
            }),
            Effect::FetchAgentInternet => self.spawn(|b, tx| {
                let _ = tx.send(Msg::AgentInternetLoaded(b.agent_internet_status()));
            }),
            Effect::SetAgentInternet(on) => self.spawn(move |b, tx| {
                let _ = tx.send(Msg::AgentInternetChanged(b.set_agent_internet(on)));
            }),
            Effect::ShowInFinder(p) => self.outside.push(Outside::ShowInFinder(p)),
            Effect::ShowAppFiles(a) => self.spawn(move |b, tx| {
                let result = b.app_files(&a);
                let _ = tx.send(Msg::AppFiles {
                    name: a.name,
                    result,
                });
            }),
            Effect::ConnectAgent(t) => self.outside.push(Outside::Copy(t)),
            Effect::Notify(t) => self.outside.push(Outside::Notify(t)),
            Effect::RemindOfTrial(days) => self
                .outside
                .push(Outside::Notify(crate::copy::licence_notice(days))),
            Effect::NotifyCrash { text, .. } => self.outside.push(Outside::Notify(text)),
            // The person declines Apple's licence in a headless run.
            Effect::ConfirmRosetta => {}
            Effect::ReadConsent => {
                let home = self.backend.home();
                return vec![
                    Msg::ConsentRead(vmmate_store::consent::answers(&home)),
                    Msg::DirectXGamesRead(vmmate_store::dxgames::not_now(&home)),
                ];
            }
            // Scripted runs never agree to Microsoft's terms or record consent.
            Effect::AskConsent(c) => return vec![Msg::ConsentSkipped(c)],
            Effect::RecordConsent { component, answer } => {
                let msg = if answer == vmmate_store::consent::Answer::Agreed {
                    "scripted runs cannot agree to licence terms"
                } else {
                    "scripted runs do not record consent"
                };
                return vec![Msg::ConsentRecorded {
                    component,
                    result: Err(msg.into()),
                }];
            }
            Effect::RecordDirectXNotNow(_) if !self.backend.scripted_answers() => {
                return vec![Msg::ConsentRecorded {
                    component: vmmate_store::consent::Component::DirectX,
                    result: Err("scripted runs cannot answer for the person".into()),
                }];
            }
            Effect::RecordDirectXNotNow(games) => {
                return vec![crate::model::directx_not_now_saved(
                    vmmate_store::dxgames::record_not_now(&self.backend.home(), &games),
                )];
            }
            Effect::SetNvidiaIdent { mode, previous } if !self.backend.scripted_answers() => {
                return vec![Msg::NvidiaFailed { mode, previous }];
            }
            Effect::SetNvidiaIdent { mode, previous } => {
                self.spawn(move |b, tx| match b.set_nvidia_ident(mode) {
                    Ok(()) => {
                        let _ = tx.send(Msg::NvidiaDone);
                    }
                    Err(_) => {
                        let _ = tx.send(Msg::NvidiaFailed { mode, previous });
                    }
                })
            }
            Effect::ReadNvidia => {
                return vec![Msg::NvidiaRead(crate::prefs::nvidia_from_home(
                    &self.backend.home(),
                ))];
            }
            Effect::ReadDlss => {
                let home = self.backend.home();
                return vec![Msg::DlssRead {
                    answers: vmmate_store::dlssask::answers(&home),
                    seen: vmmate_store::dlssask::seen(&home),
                }];
            }
            Effect::TakePendingAsks if !self.backend.scripted_answers() => {}
            Effect::TakePendingAsks => {
                let home = self.backend.home();
                let pending = vmmate_store::asks::take(&home);
                if !pending.is_empty() {
                    let mut msgs = vec![
                        Msg::ConsentRead(vmmate_store::consent::answers(&home)),
                        Msg::DirectXGamesRead(vmmate_store::dxgames::not_now(&home)),
                        Msg::DlssRead {
                            answers: vmmate_store::dlssask::answers(&home),
                            seen: vmmate_store::dlssask::seen(&home),
                        },
                    ];
                    if self.app.nvidia_sets == 0
                        && let Some(mode) = crate::prefs::nvidia_from_home(&home)
                    {
                        msgs.push(Msg::NvidiaRead(Some(mode)));
                    }
                    msgs.push(Msg::PendingAsks(pending));
                    return msgs;
                }
            }
            Effect::RecordDlss {
                id,
                env,
                exe,
                answer,
            } if !self.backend.scripted_answers() => {
                return vec![Msg::DlssRecorded {
                    id,
                    env,
                    exe,
                    answer,
                    result: Err("scripted runs cannot answer for the person".into()),
                }];
            }
            Effect::RecordDlss {
                id,
                env,
                exe,
                answer,
            } => {
                let result = vmmate_store::dlssask::set(&self.backend.home(), &env, &exe, answer)
                    .map_err(|e| e.to_string());
                return vec![Msg::DlssRecorded {
                    id,
                    env,
                    exe,
                    answer,
                    result,
                }];
            }
            Effect::ReadLicence => {
                let home = self.backend.home();
                return vec![Msg::LicenceRead(vmmate_key::current(
                    vmmate_key::on(),
                    &home,
                ))];
            }
            Effect::EnterLicence(_) if !self.backend.scripted_answers() => {
                return vec![Msg::LicenceEntered(Err(
                    crate::model::LicenceProblem::NotSaved,
                ))];
            }
            Effect::EnterLicence(text) => {
                let home = self.backend.home();
                let res =
                    vmmate_key::enter(&home, &text, &vmmate_key::trusted()).map_err(|e| match e {
                        vmmate_key::EnterError::Key(k) => k.into(),
                        vmmate_key::EnterError::Save(err) => {
                            eprintln!("vmmate-statusbar: couldn't save license key: {err}");
                            crate::model::LicenceProblem::NotSaved
                        }
                    });
                return vec![Msg::LicenceEntered(res)];
            }
            Effect::BuildVcLayer => self.spawn(|b, _| b.build_vc_layer()),
            Effect::OpenUrl(url) => self.outside.push(Outside::Other(format!("url:{url}"))),
            e => self.outside.push(Outside::Other(format!("{e:?}"))),
        }
        vec![]
    }

    /// Pump backend messages and the script until it is finished and `until` holds, or
    /// `timeout`. True when both happened.
    pub fn run(
        &mut self,
        script: &mut Script,
        timeout: Duration,
        until: impl Fn(&App) -> bool,
    ) -> bool {
        let end = Instant::now() + timeout;
        loop {
            for m in script.next(&self.app) {
                self.send(m);
            }
            if script.finished() && until(&self.app) {
                return true;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            match self.rx.recv_timeout(left.min(Duration::from_millis(50))) {
                Ok(m) => self.send(m),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // A tick, as the shell's timer gives while running.
                    self.send(Msg::Tick(self.now()));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_parse_and_refuse_typos() {
        let s = Script::parse("wait:appsready; install:/f.exe; wait:installed; closeinstall; app:0:open; wait:running:0; pause:100; cancelinstall").unwrap();
        assert_eq!(s.remaining(), 8);
        assert!(Script::parse("install:/f.exe;bogus:1").is_err());
        assert!(Script::parse("app:0").is_err());
        assert!(Script::parse("wait:ready;removedata").is_ok());
        assert!(Script::parse("wait:never").is_err());
        let m = Script::parse(
            "menu:copymcp;menu:addpath;menu:diag;menu:checkupdates;wait:updatechecked;menu:about",
        )
        .unwrap();
        assert_eq!(m.remaining(), 6);
        assert!(Script::parse("menu:quit").is_err());
        assert!(Script::parse("wait:dataremoved").is_err(), "internal want");
    }

    #[test]
    fn menu_steps_wait_for_settled_setup_and_update_check() {
        let mut a = App::new(
            crate::prefs::Prefs {
                launched: true,
                setup_done: true,
                auto_update: false,
                ..Default::default()
            },
            std::path::Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
            '.',
            1_000,
        );
        let mut s = Script::parse("menu:checkupdates;wait:updatechecked;menu:copymcp").unwrap();
        // still setting up: nothing chosen yet
        assert!(s.next(&a).is_empty());
        a.setup = Setup::Ready;
        let m = s.next(&a);
        assert_eq!(m, vec![Msg::Act(Action::CheckUpdates)]);
        for m in m {
            a.update(m);
        }
        assert_eq!(a.update_checking, Some(true));
        // the check is out: the script waits
        assert!(s.next(&a).is_empty());
        a.update(Msg::UpdateChecked {
            manual: true,
            result: crate::backend::UpdateCheck::NotConfigured("no key".into()),
        });
        assert_eq!(s.next(&a), vec![Msg::Act(Action::ConnectAgent)]);
        assert!(s.finished());
    }

    /// rc11 QA: the script ended (and drive mode quit the app) as soon as `removedata` sent
    /// its action, before the confirmation's size walk and the removal: ~/.vmmate was left.
    #[test]
    fn removedata_waits_until_the_data_is_gone() {
        let mut a = App::new(
            crate::prefs::Prefs {
                launched: true,
                setup_done: true,
                auto_update: false,
                ..Default::default()
            },
            std::path::Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
            '.',
            1_000,
        );
        a.setup = Setup::Ready;
        let mut s = Script::parse("menu:addpath;removedata").unwrap();
        assert_eq!(s.next(&a), vec![Msg::Act(Action::AddToPath)]);
        assert_eq!(s.next(&a), vec![Msg::Act(Action::RemoveData)]);
        assert!(!s.finished(), "waits for the removal");
        assert!(s.next(&a).is_empty());
        a.update(Msg::RemoveDataConfirmed);
        assert!(!s.finished());
        a.update(Msg::DataRemoved(Ok(())));
        assert!(s.next(&a).is_empty());
        assert!(s.finished());
    }
}
