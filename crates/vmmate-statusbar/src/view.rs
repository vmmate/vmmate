//! What the menu-bar icon, the menu (1B) and the task window show for a state (2A, 1C, 1D,
//! 2B, 3A). Pure descriptions; `app/` renders them with standard AppKit controls.

use std::path::PathBuf;

use crate::backend::{Failure, FailureKind};
use crate::copy;
use crate::model::{
    Action, App, AppBusy, AppOp, Consent, DlssAsk, Install, InstallStep, LicenceAsk, Pane, Setup,
};
use crate::prefs::NvidiaIdent;

/// Menu-bar icon states (2A "Icon" column). Template images; artwork comes later.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Icon {
    Idle,
    /// Progress ring; `None` = indeterminate.
    Progress(Option<f64>),
    Attention,
    Error,
    /// Small dot: update available.
    Update,
}

impl Icon {
    pub fn a11y(&self) -> &'static str {
        match self {
            Icon::Idle | Icon::Update => "VMMate",
            Icon::Progress(_) => "VMMate, working",
            Icon::Attention => "VMMate, needs attention",
            Icon::Error => "VMMate, can’t run safely",
        }
    }
}

pub fn icon(app: &App) -> Icon {
    match &app.setup {
        Setup::Blocked(_) | Setup::NeedsRosetta { .. } | Setup::SetupFailed(_) => Icon::Attention,
        Setup::SelfTestFailed { .. } => Icon::Error,
        Setup::Downloading { done, total, .. } if *total > 0 => {
            Icon::Progress(Some(*done as f64 / *total as f64))
        }
        Setup::Starting
        | Setup::Downloading { .. }
        | Setup::CheckingDownload
        | Setup::Preparing
        | Setup::SelfTest => Icon::Progress(None),
        Setup::Ready => {
            // a paused install waits for the person
            if app
                .install
                .as_ref()
                .is_some_and(|i| i.step == InstallStep::Paused)
            {
                Icon::Attention
            } else if app.installing() || app.base_refresh.is_some() || app.updating.is_some() {
                Icon::Progress(None)
            } else if app.update_ready() {
                Icon::Update
            } else {
                Icon::Idle
            }
        }
    }
}

pub fn status_line(app: &App) -> String {
    if let Some(i) = app.install.as_ref().filter(|i| i.working())
        && app.engine_ready()
    {
        return copy::st_installing(&i.name);
    }
    match &app.setup {
        Setup::Starting | Setup::CheckingDownload | Setup::Preparing | Setup::SelfTest => {
            copy::ST_SETTING_UP.into()
        }
        Setup::Blocked(_) | Setup::SetupFailed(_) => copy::ST_NEEDS_ATTENTION.into(),
        Setup::NeedsRosetta { .. } => copy::ST_NEEDS_ROSETTA.into(),
        Setup::Downloading { done, total, .. } if *total > 0 => {
            copy::st_setting_up_pct(((*done as f64 / *total as f64) * 100.0).floor() as u32)
        }
        Setup::Downloading { .. } => copy::ST_SETTING_UP.into(),
        Setup::SelfTestFailed { .. } => copy::ST_CANT_RUN.into(),
        Setup::Ready => {
            if app.base_refresh.is_some() && app.updating.is_none() {
                app.base_refresh
                    .as_ref()
                    .map_or_else(String::new, |b| copy::st_base_refresh(b.done, b.total))
            } else if let Some(st) = app.updating {
                copy::update_step(st)
            } else if app.update_ready() {
                copy::ST_UPDATE.into()
            } else {
                copy::ST_READY.into()
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuId {
    Status,
    Separator,
    /// "Connect AI Agent…": show and copy the command for Claude Code.
    ConnectAgent,
    /// Add the `vmmate` command to Terminal (scripted runs only).
    AddToPath,
    /// Copy self-test diagnostics (scripted runs only).
    CopyDiagnostics,
    /// "Save Diagnostics" (a saved folder and zip for support; scripted runs only).
    CollectDiagnostics,
    /// "Report a Problem…": the public report form, in the browser.
    ReportProblem,
    About,
    Quit,
    /// "Update available — Install & Relaunch" (or the install's progress, disabled).
    InstallUpdate,
    CheckUpdates,
    /// The internet switch for new Windows environments (a check mark when on).
    AppsInternet,
    /// The "Allow internet access for AI agents" switch (a check mark when on, default off).
    AgentInternet,
    /// "Offer DLSS in games" (docs/designs/perfmode.md PM4).
    Nvidia,
    /// One choice of it (a check mark on the current one).
    NvidiaMode(NvidiaIdent),
    /// "Install Windows App…"
    InstallApp,
    /// "Add Steam…" (block LS1; with VMMATE_STORE_STEAM1=1).
    AddSteam,
    /// "Show All Apps…": the window's app list.
    AllApps,
    /// An app's submenu (its title and icon).
    App(usize),
    /// An item of an app's submenu.
    AppOp(usize, AppOp),
    /// "Add Games to Mac Steam" (block LS2).
    AddToMacSteam,
    /// "Remove Games from Mac Steam" (block LS2).
    UndoMacSteam,
    /// "Microsoft Components…": ask offered components not yet agreed.
    Components,
    /// "Settings…" (⌘,).
    Settings,
    /// Section header "Windows Apps" (`NSMenuItem::sectionHeaderWithTitle:`).
    AppsHeader,
}

/// Tags: apps 300+i, app operations 2000 + i*STRIDE + op.
const APP_MENU_TAG: isize = 300;
const APP_OP_TAG: isize = 2000;

impl MenuId {
    /// Stable AppKit tag.
    pub fn tag(self) -> isize {
        match self {
            MenuId::InstallApp => 13,
            MenuId::AllApps => 14,
            MenuId::App(i) => APP_MENU_TAG + i as isize,
            MenuId::AppOp(i, op) => APP_OP_TAG + i as isize * AppOp::STRIDE + op.index() as isize,
            MenuId::Status => 1,
            MenuId::Separator => 2,
            MenuId::ConnectAgent => 6,
            MenuId::AddToPath => 7,
            MenuId::CopyDiagnostics => 8,
            MenuId::About => 9,
            MenuId::Quit => 10,
            MenuId::InstallUpdate => 11,
            MenuId::CheckUpdates => 12,
            MenuId::AppsInternet => 16,
            MenuId::CollectDiagnostics => 18,
            MenuId::AddSteam => 19,
            MenuId::AddToMacSteam => 20,
            MenuId::UndoMacSteam => 21,
            MenuId::Nvidia => 22,
            MenuId::NvidiaMode(m) => 23 + m as isize,
            MenuId::Settings => 26,
            MenuId::AppsHeader => 27,
            MenuId::Components => 28,
            MenuId::AgentInternet => 29,
            MenuId::ReportProblem => 30,
        }
    }
    pub fn from_tag(t: isize) -> Option<MenuId> {
        Some(match t {
            1 => MenuId::Status,
            2 => MenuId::Separator,
            6 => MenuId::ConnectAgent,
            7 => MenuId::AddToPath,
            8 => MenuId::CopyDiagnostics,
            9 => MenuId::About,
            10 => MenuId::Quit,
            11 => MenuId::InstallUpdate,
            12 => MenuId::CheckUpdates,
            13 => MenuId::InstallApp,
            14 => MenuId::AllApps,
            16 => MenuId::AppsInternet,
            18 => MenuId::CollectDiagnostics,
            19 => MenuId::AddSteam,
            20 => MenuId::AddToMacSteam,
            21 => MenuId::UndoMacSteam,
            22 => MenuId::Nvidia,
            23..=25 => MenuId::NvidiaMode(NvidiaIdent::ALL[(t - 23) as usize]),
            26 => MenuId::Settings,
            27 => MenuId::AppsHeader,
            28 => MenuId::Components,
            29 => MenuId::AgentInternet,
            30 => MenuId::ReportProblem,
            t if (APP_MENU_TAG..APP_MENU_TAG + copy::MENU_APPS_MAX as isize).contains(&t) => {
                MenuId::App((t - APP_MENU_TAG) as usize)
            }
            t if t >= APP_OP_TAG
                && t < APP_OP_TAG + AppOp::STRIDE * copy::MENU_APPS_MAX as isize =>
            {
                let r = t - APP_OP_TAG;
                MenuId::AppOp(
                    (r / AppOp::STRIDE) as usize,
                    *AppOp::ALL.get((r % AppOp::STRIDE) as usize)?,
                )
            }
            _ => return None,
        })
    }
    /// The message a click sends.
    pub fn msg(self) -> Option<crate::model::Msg> {
        use crate::model::Msg;
        Some(match self {
            MenuId::InstallApp => Msg::Act(Action::InstallApp),
            MenuId::AddSteam => Msg::Act(Action::AddSteam),
            MenuId::AllApps => Msg::Act(Action::ShowApps),
            MenuId::AppOp(i, op) => Msg::Act(Action::App(i as u16, op)),
            MenuId::App(_) | MenuId::Nvidia | MenuId::AppsHeader => return None,
            MenuId::ConnectAgent => Msg::Act(Action::ConnectAgent),
            MenuId::AddToPath => Msg::Act(Action::AddToPath),
            MenuId::CopyDiagnostics => Msg::Act(Action::CopyDiagnostics),
            MenuId::CollectDiagnostics => Msg::Act(Action::CollectDiagnostics),
            MenuId::ReportProblem => Msg::Act(Action::ReportProblem),
            MenuId::Settings => Msg::Act(Action::OpenSettings),
            MenuId::About => Msg::Act(Action::About),
            MenuId::Quit => Msg::Act(Action::Quit),
            MenuId::InstallUpdate => Msg::Act(Action::InstallUpdate),
            MenuId::CheckUpdates => Msg::Act(Action::CheckUpdates),
            MenuId::AppsInternet => Msg::Act(Action::ToggleInternet),
            MenuId::AgentInternet => Msg::Act(Action::ToggleAgentInternet),
            MenuId::NvidiaMode(m) => Msg::Act(Action::SetNvidia(m)),
            MenuId::AddToMacSteam => Msg::Act(Action::AddToMacSteam),
            MenuId::UndoMacSteam => Msg::Act(Action::UndoMacSteam),
            MenuId::Components => Msg::Act(Action::Components),
            MenuId::Status | MenuId::Separator => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MenuEntry {
    pub id: MenuId,
    pub title: String,
    pub enabled: bool,
    pub bold: bool,
    /// A checkmark (an app that is running).
    pub checked: bool,
    /// Section header (`NSMenuItem::sectionHeaderWithTitle:`).
    pub section_header: bool,
    /// Command-key equivalent shown in the menu (e.g. `","` for ⌘, and `"q"` for ⌘Q).
    pub key_equivalent: Option<&'static str>,
    /// An image beside the title (an app's icon file).
    pub icon: Option<PathBuf>,
    /// What VoiceOver reads, when it differs from the title.
    pub a11y: Option<String>,
    /// The app an app command was offered for: the list can change while the menu is open.
    pub app: Option<String>,
    pub children: Vec<MenuEntry>,
}

fn entry(id: MenuId, title: &str, enabled: bool) -> MenuEntry {
    MenuEntry {
        id,
        title: title.into(),
        enabled,
        bold: false,
        checked: false,
        section_header: false,
        key_equivalent: None,
        icon: None,
        a11y: None,
        app: None,
        children: vec![],
    }
}

/// What a row or submenu says about an app's state ("" when it is just installed).
pub fn app_state(app: &App, i: usize) -> String {
    let Some(a) = app.apps.get(i) else {
        return String::new();
    };
    match app.busy.get(&a.id) {
        Some(AppBusy::Opening) => match app.runtime_note.get(&a.id) {
            Some(_) if app.runtime_cancelling.contains(&a.id) => copy::APP_CANCELLING_SETUP.into(),
            Some(r) => copy::app_installing_runtime(&r.id, &r.app, r.bytes),
            None => copy::APP_OPENING.into(),
        },
        Some(AppBusy::Stopping) => copy::APP_STOPPING.into(),
        Some(AppBusy::Removing) => copy::APP_REMOVING.into(),
        Some(AppBusy::AddingLauncher) => copy::APP_ADDING.into(),
        None if app.waiting_on_consent(&a.id) || app.waiting_on_dlss(&a.id) => {
            copy::APP_WAITING_CONSENT.into()
        }
        None if app.asking.contains(&a.id) => match app.asking_bg.get(&a.id) {
            Some(names) => copy::app_background_after_quit(&a.name, names),
            None => copy::APP_ASKING.into(),
        },
        None if app.app_running(a) => copy::APP_RUNNING.into(),
        None => a.not_supported_label().unwrap_or_default(),
    }
}

/// The operations an app offers now: (op, title, enabled), in menu order.
pub fn app_ops(app: &App, i: usize) -> Vec<(AppOp, String, bool)> {
    let Some(a) = app.apps.get(i) else {
        return vec![];
    };
    let idle = !app.busy.contains_key(&a.id);
    let stoppable = app.app_running(a) || app.app_background(a);
    let mut v = vec![
        (AppOp::Open, copy::APP_OPEN.to_string(), idle),
        (AppOp::Stop, copy::APP_STOP.to_string(), idle && stoppable),
    ];
    // Quit is graceful only; when the app is still open after it, the person may force it.
    if app.asking.contains(&a.id) {
        v.push((AppOp::ForceStop, copy::force_quit_item(&a.name), idle));
    }
    v.push(match &a.launcher {
        Some(_) => (
            AppOp::ShowLauncher,
            copy::APP_SHOW_LAUNCHER.to_string(),
            true,
        ),
        None => (AppOp::AddLauncher, copy::APP_ADD_LAUNCHER.to_string(), idle),
    });
    v.push((AppOp::ShowFiles, copy::APP_SHOW_FILES.to_string(), true));
    // a store game is uninstalled in its client (Remove would delete the client's environment);
    // its record and launcher then go by themselves. With the switch off, Remove takes only a
    // left-over record
    if a.store.is_none() || !app.store_on {
        v.push((AppOp::Remove, copy::APP_REMOVE.to_string(), idle));
    }
    if app.show_dlss_toggle(a) {
        v.push((AppOp::ToggleDlss, copy::APP_OFFER_DLSS.to_string(), idle));
    }
    if app.runtime_note.contains_key(&a.id) {
        v.push((
            AppOp::CancelSetup,
            copy::APP_CANCEL_SETUP.to_string(),
            !app.runtime_cancelling.contains(&a.id),
        ));
    }
    v
}

/// The menu: status line / update item | Install Windows App…, Add Steam… |
/// section header "Windows Apps", apps with 16 pt icons and submenus, Show All Apps | Mac Steam
/// items | Connect AI Agent…, Microsoft Components… | Settings… (⌘,), Check for Updates…,
/// Report a Problem… | About VMMate, Quit VMMate (⌘Q).
pub fn menu(app: &App) -> Vec<MenuEntry> {
    let mut m = vec![entry(MenuId::Status, &status_line(app), false)];
    if let Some(st) = app.updating {
        m.push(entry(MenuId::InstallUpdate, &copy::update_step(st), false));
    } else if app.update_ready() {
        let mut u = entry(MenuId::InstallUpdate, copy::MENU_INSTALL_UPDATE, true);
        u.bold = true;
        m.push(u);
    } else if app.update_renewal().is_some() {
        m.push(entry(
            MenuId::InstallUpdate,
            copy::MENU_UPDATE_RENEWAL,
            true,
        ));
    }
    m.push(entry(MenuId::Separator, "", false));
    let install_title = match app.install.as_ref().filter(|i| i.working()) {
        Some(i) => copy::st_installing(&i.name),
        None => copy::MENU_INSTALL_APP.to_string(),
    };
    m.push(entry(
        MenuId::InstallApp,
        &install_title,
        app.engine_ready() && app.updating.is_none(),
    ));
    // "Add Steam…" while the app list has no Steam (block LS1, default off)
    if app.store_steam && !app.has_steam() {
        m.push(entry(
            MenuId::AddSteam,
            copy::MENU_ADD_STEAM,
            app.engine_ready() && app.updating.is_none() && !app.installing(),
        ));
    }
    m.push(entry(MenuId::Separator, "", false));
    let mut header = entry(MenuId::AppsHeader, copy::APPS_TITLE, false);
    header.section_header = true;
    m.push(header);
    for (i, a) in app.apps.iter().enumerate().take(copy::MENU_APPS_MAX) {
        let mut e = entry(MenuId::App(i), &a.name, true);
        e.icon = a.icon.clone();
        e.checked = app.app_running(a);
        let state = app_state(app, i);
        if !state.is_empty() {
            e.a11y = Some(format!("{}, {state}", a.name));
        }
        e.children = app_ops(app, i)
            .into_iter()
            .map(|(op, t, on)| MenuEntry {
                app: Some(a.id.clone()),
                checked: op == AppOp::ToggleDlss && app.dlss_effective_on(a),
                ..entry(MenuId::AppOp(i, op), &t, on)
            })
            .collect();
        m.push(e);
    }
    m.push(entry(MenuId::AllApps, copy::MENU_ALL_APPS, true));
    // block LS2 (VMMATE_STORE_MACSTEAM=1): the store games' launchers in Mac Steam's library
    if app.store_on && (app.store_launchers() > 0 || app.mac_steam_added) {
        m.push(entry(MenuId::Separator, "", false));
        m.push(entry(
            MenuId::AddToMacSteam,
            copy::MENU_ADD_MAC_STEAM,
            !app.mac_steam_busy && app.store_launchers() > 0,
        ));
        if app.mac_steam_added {
            m.push(entry(
                MenuId::UndoMacSteam,
                copy::MENU_UNDO_MAC_STEAM,
                !app.mac_steam_busy,
            ));
        }
    }
    m.push(entry(MenuId::Separator, "", false));
    m.push(entry(MenuId::ConnectAgent, copy::MENU_CONNECT_AGENT, true));
    if app.engine_ready()
        && vmmate_store::consent::Component::ALL.into_iter().any(|c| {
            c.offered()
                && app.consent_answers.get(&c) != Some(&vmmate_store::consent::Answer::Agreed)
        })
    {
        m.push(entry(MenuId::Components, copy::MENU_COMPONENTS, true));
    }
    m.push(entry(MenuId::Separator, "", false));
    let mut settings_item = entry(MenuId::Settings, copy::MENU_SETTINGS, true);
    settings_item.key_equivalent = Some(",");
    m.push(settings_item);
    m.push(entry(
        MenuId::CheckUpdates,
        copy::MENU_CHECK_UPDATES,
        app.updating.is_none() && app.update_checking != Some(true),
    ));
    m.push(entry(MenuId::ReportProblem, copy::MENU_REPORT, true));
    m.push(entry(MenuId::Separator, "", false));
    m.push(entry(MenuId::About, copy::MENU_ABOUT, true));
    let mut quit_item = entry(MenuId::Quit, copy::MENU_QUIT, true);
    quit_item.key_equivalent = Some("q");
    m.push(quit_item);
    m
}

// ---------------------------------------------------------------- Settings window (plain Rust)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingId {
    OpenAtLogin,
    AutoUpdate,
    AppsInternet,
    NvidiaIdent,
    AgentInternet,
}

impl SettingId {
    pub fn tag(self) -> isize {
        match self {
            SettingId::OpenAtLogin => 1,
            SettingId::AutoUpdate => 2,
            SettingId::AppsInternet => 3,
            SettingId::NvidiaIdent => 4,
            SettingId::AgentInternet => 5,
        }
    }
    pub fn from_tag(t: isize) -> Option<SettingId> {
        Some(match t {
            1 => SettingId::OpenAtLogin,
            2 => SettingId::AutoUpdate,
            3 => SettingId::AppsInternet,
            4 => SettingId::NvidiaIdent,
            5 => SettingId::AgentInternet,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingControl {
    Switch {
        id: SettingId,
        on: bool,
    },
    PopUp {
        id: SettingId,
        options: Vec<String>,
        selected: usize,
    },
    Button {
        action: Action,
        title: String,
        enabled: bool,
        destructive: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingRow {
    pub label: String,
    pub detail: Option<String>,
    pub control: SettingControl,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingGroup {
    pub title: String,
    pub rows: Vec<SettingRow>,
}

/// The rows of "VMMate Settings", grouped as General, Windows Apps, and Advanced.
pub fn settings(app: &App, open_at_login: bool) -> Vec<SettingGroup> {
    let nvidia_selected = NvidiaIdent::ALL
        .iter()
        .position(|m| *m == app.prefs.nvidia())
        .unwrap_or(0);
    let mut groups = vec![SettingGroup {
        title: copy::SET_GROUP_GENERAL.into(),
        rows: vec![
            SettingRow {
                label: copy::OPEN_AT_LOGIN.into(),
                detail: Some(copy::SET_OPEN_AT_LOGIN_DETAIL.into()),
                control: SettingControl::Switch {
                    id: SettingId::OpenAtLogin,
                    on: open_at_login,
                },
            },
            SettingRow {
                label: copy::AUTO_UPDATE.into(),
                detail: Some(copy::SET_AUTO_UPDATE_DETAIL.into()),
                control: SettingControl::Switch {
                    id: SettingId::AutoUpdate,
                    on: app.prefs.auto_update,
                },
            },
        ],
    }];
    if app.open_with_offered {
        groups[0].rows.push(SettingRow {
            label: copy::SET_OPEN_WITH.into(),
            detail: Some(copy::SET_OPEN_WITH_DETAIL.into()),
            control: SettingControl::Button {
                action: Action::OpenWithVmmate,
                title: copy::SET_OPEN_WITH_BTN.into(),
                enabled: true,
                destructive: false,
            },
        });
    }
    if let Some(state) = app.licence_state() {
        let today = u16::try_from(app.wall_s / 86_400).unwrap_or(u16::MAX);
        let title = match state {
            vmmate_key::State::Licensed(_) | vmmate_key::State::KeyUnreadable => {
                copy::SET_LICENCE_KEY_BTN
            }
            _ => copy::SET_LICENCE_TRIAL_BTN,
        };
        groups.push(SettingGroup {
            title: copy::SET_GROUP_LICENCE.into(),
            rows: vec![SettingRow {
                label: copy::SET_LICENCE.into(),
                detail: Some(copy::licence_status(&state, today)),
                control: SettingControl::Button {
                    action: Action::LicenceWindow,
                    title: title.into(),
                    enabled: true,
                    destructive: false,
                },
            }],
        });
    }
    groups.extend([
        SettingGroup {
            title: copy::SET_GROUP_APPS.into(),
            rows: vec![
                SettingRow {
                    label: copy::SET_INTERNET.into(),
                    detail: Some(copy::SET_INTERNET_DETAIL.into()),
                    control: SettingControl::Switch {
                        id: SettingId::AppsInternet,
                        on: app.prefs.apps_internet,
                    },
                },
                SettingRow {
                    label: crate::agentask::SET_AGENT_INTERNET.into(),
                    detail: Some(crate::agentask::SET_AGENT_INTERNET_DETAIL.into()),
                    control: SettingControl::Switch {
                        id: SettingId::AgentInternet,
                        on: app.agent_ask.agent_internet,
                    },
                },
                SettingRow {
                    label: copy::SET_NVIDIA.into(),
                    detail: Some(copy::SET_NVIDIA_DETAIL.into()),
                    control: SettingControl::PopUp {
                        id: SettingId::NvidiaIdent,
                        options: NvidiaIdent::ALL
                            .into_iter()
                            .map(|m| copy::menu_nvidia_mode(m).to_string())
                            .collect(),
                        selected: nvidia_selected,
                    },
                },
            ],
        },
        SettingGroup {
            title: copy::SET_GROUP_ADVANCED.into(),
            rows: vec![
                SettingRow {
                    label: copy::SET_TERMINAL.into(),
                    detail: Some(copy::SET_TERMINAL_DETAIL.into()),
                    control: SettingControl::Button {
                        action: Action::AddToPath,
                        title: copy::SET_TERMINAL_BTN.into(),
                        enabled: true,
                        destructive: false,
                    },
                },
                SettingRow {
                    label: copy::SET_DIAG.into(),
                    detail: Some(copy::SET_DIAG_DETAIL.into()),
                    control: SettingControl::Button {
                        action: Action::CollectDiagnostics,
                        title: copy::SET_DIAG_BTN.into(),
                        enabled: app.diag_collect.is_none(),
                        destructive: false,
                    },
                },
                SettingRow {
                    label: copy::SET_DATA.into(),
                    detail: Some(copy::SET_DATA_DETAIL.into()),
                    control: SettingControl::Button {
                        action: Action::RemoveData,
                        title: copy::SET_DATA_BTN.into(),
                        enabled: !app.removing_data,
                        destructive: true,
                    },
                },
            ],
        },
    ]);
    groups
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Normal,
    Success,
    Warning,
    Failure,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Button {
    pub action: Action,
    pub title: String,
    pub primary: bool,
    pub enabled: bool,
}

fn btn(action: Action, title: &str, primary: bool) -> Button {
    Button {
        action,
        title: title.into(),
        primary,
        enabled: true,
    }
}

/// One step of a progress checklist (`El::Steps`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepItem {
    pub label: String,
    /// Optional secondary detail in the same row (e.g. `"340 of 798 MB, about 2 min"`).
    pub detail: Option<String>,
}

/// One row of the rounded app list (`El::AppList`).
#[derive(Debug, Clone, PartialEq)]
pub struct AppRow {
    pub id: String,
    pub name: String,
    pub icon: Option<PathBuf>,
    pub state: String,
    pub running: bool,
    /// Single trailing button: `"Open"`, or `"Quit"` while running.
    pub primary: Button,
    /// Remaining operations of [`app_ops`], in the `ellipsis.circle` pull-down menu.
    pub more: Vec<Button>,
}

/// Unified toolbar state (shown only for the app list).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolbarState {
    pub install_enabled: bool,
}

/// One row of the task window, top to bottom (the order is the keyboard order, 6A).
#[derive(Debug, Clone, PartialEq)]
pub enum El {
    Banner {
        text: String,
        button: Option<Button>,
    },
    /// First-run header: 64 pt app icon, Title2 title, secondary subtitle.
    SetupHeader {
        title: String,
        subtitle: String,
    },
    /// SF Symbol (~32 pt, tinted by tone) beside Title2 title (labelColor) and Body text (secondary).
    Status {
        symbol: &'static str,
        tone: Tone,
        title: String,
        text: String,
    },
    /// One preflight-blocked issue row with a warning symbol beside plain text.
    IssueRow {
        symbol: &'static str,
        tone: Tone,
        text: String,
    },
    /// title2 headline.
    Title(String),
    Text(String),
    /// callout, secondaryLabelColor.
    Muted(String),
    /// Named steps; earlier ones are done, `current` is active, later ones wait.
    Steps {
        items: Vec<StepItem>,
        current: usize,
    },
    Progress {
        value: Option<f64>,
        label: String,
    },
    /// A full-width `NSSearchField`; typing sends `ValueEdited`.
    SearchField {
        text: String,
        placeholder: String,
        a11y: String,
    },
    /// A single-line `NSTextField` (licence key entry); typing sends `ValueEdited`.
    KeyField {
        text: String,
        placeholder: String,
        a11y: String,
    },
    Buttons(Vec<Button>),
    Details {
        title: String,
        text: String,
        open: bool,
    },
    /// Rounded group of Windows apps.
    AppList(Vec<AppRow>),
    /// Centred empty state with SF Symbol, title, text, and default button.
    EmptyState {
        symbol: &'static str,
        title: String,
        text: String,
        button: Button,
    },
}

impl El {
    /// Kind name: the shell rebuilds the window when the sequence of kinds changes and
    /// updates controls in place otherwise (keeps focus and typing).
    pub fn kind(&self) -> &'static str {
        match self {
            El::Banner { .. } => "banner",
            El::SetupHeader { .. } => "setup-header",
            El::Status { .. } => "status",
            El::IssueRow { .. } => "issue",
            El::Title(_) => "title",
            El::Text(_) => "text",
            El::Muted(_) => "muted",
            El::Steps { .. } => "steps",
            El::Progress { .. } => "progress",
            El::SearchField { .. } => "search",
            El::KeyField { .. } => "key-field",
            El::Buttons(_) => "buttons",
            El::Details { .. } => "details",
            El::AppList(_) => "app-list",
            El::EmptyState { .. } => "empty-state",
        }
    }
}

/// Where keyboard focus goes when this screen first appears (6A: "focus moves to the first
/// error"; primary action otherwise).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Value,
    Primary,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Screen {
    pub title: String,
    pub toolbar: Option<ToolbarState>,
    pub els: Vec<El>,
    pub focus: Option<Focus>,
}

fn plain_screen(els: Vec<El>, focus: Option<Focus>) -> Screen {
    Screen {
        title: copy::APP.into(),
        toolbar: None,
        els,
        focus,
    }
}

impl Screen {
    pub fn shape(&self) -> Vec<&'static str> {
        self.els.iter().map(El::kind).collect()
    }
    pub fn texts(&self) -> String {
        let mut out = String::new();
        for e in &self.els {
            let t: Vec<String> = match e {
                El::Banner { text, button } => {
                    let mut v = vec![text.clone()];
                    v.extend(button.iter().map(|b| b.title.clone()));
                    v
                }
                El::SetupHeader { title, subtitle } => vec![title.clone(), subtitle.clone()],
                El::Status { title, text, .. } => {
                    let mut v = vec![];
                    if !title.is_empty() {
                        v.push(title.clone());
                    }
                    if !text.is_empty() {
                        v.push(text.clone());
                    }
                    v
                }
                El::IssueRow { text, .. } => vec![text.clone()],
                El::Title(t) | El::Text(t) | El::Muted(t) => {
                    if t.is_empty() {
                        vec![]
                    } else {
                        vec![t.clone()]
                    }
                }
                El::Steps { items, .. } => items
                    .iter()
                    .map(|s| match &s.detail {
                        Some(d) => format!("{} ({d})", s.label),
                        None => s.label.clone(),
                    })
                    .collect(),
                El::Progress { label, .. } => {
                    if label.is_empty() {
                        vec![]
                    } else {
                        vec![label.clone()]
                    }
                }
                El::SearchField { text, .. } | El::KeyField { text, .. } => vec![text.clone()],
                El::Buttons(b) => b.iter().map(|b| b.title.clone()).collect(),
                El::Details { title, text, open } => {
                    if *open {
                        vec![title.clone(), text.clone()]
                    } else {
                        vec![title.clone()]
                    }
                }
                El::AppList(rows) => {
                    let mut v = vec![];
                    for r in rows {
                        v.push(r.name.clone());
                        if !r.state.is_empty() {
                            v.push(r.state.clone());
                        }
                        v.push(r.primary.title.clone());
                        v.extend(r.more.iter().map(|b| b.title.clone()));
                    }
                    v
                }
                El::EmptyState {
                    title,
                    text,
                    button,
                    ..
                } => vec![title.clone(), text.clone(), button.title.clone()],
            };
            for s in t {
                out.push_str(&s);
                out.push('\n');
            }
        }
        out
    }
    pub fn buttons(&self) -> Vec<&Button> {
        self.els
            .iter()
            .flat_map(|e| match e {
                El::Buttons(b) => b.iter().collect(),
                El::Banner {
                    button: Some(b), ..
                } => vec![b],
                El::AppList(rows) => rows
                    .iter()
                    .flat_map(|r| std::iter::once(&r.primary).chain(r.more.iter()))
                    .collect(),
                El::EmptyState { button, .. } => vec![button],
                _ => vec![],
            })
            .collect()
    }
    pub fn primary(&self) -> Option<&Button> {
        self.buttons().into_iter().find(|b| b.primary)
    }
}

const SETUP_STEPS: usize = 4;

fn setup_steps(app: &App) -> Option<El> {
    let (current, first) = match &app.setup {
        Setup::Downloading {
            done,
            total,
            eta_s,
            offline,
        } => (
            0,
            if *offline {
                StepItem {
                    label: copy::STEP_WAITING_NETWORK.into(),
                    detail: None,
                }
            } else {
                StepItem {
                    label: copy::STEP_DOWNLOADING.into(),
                    detail: copy::step_downloading_detail(*done, *total, *eta_s),
                }
            },
        ),
        Setup::CheckingDownload => (
            1,
            StepItem {
                label: copy::STEP_DOWNLOADING.into(),
                detail: None,
            },
        ),
        Setup::Preparing => (
            2,
            StepItem {
                label: copy::STEP_DOWNLOADING.into(),
                detail: None,
            },
        ),
        Setup::SelfTest => (
            3,
            StepItem {
                label: copy::STEP_DOWNLOADING.into(),
                detail: None,
            },
        ),
        _ => return None,
    };
    let items = vec![
        first,
        StepItem {
            label: copy::STEP_CHECKING.into(),
            detail: None,
        },
        StepItem {
            label: copy::STEP_PREPARING.into(),
            detail: None,
        },
        StepItem {
            label: copy::STEP_SELFTEST.into(),
            detail: None,
        },
    ];
    debug_assert_eq!(items.len(), SETUP_STEPS);
    Some(El::Steps { items, current })
}

fn details(title: &str, text: String, open: bool) -> El {
    El::Details {
        title: title.into(),
        text,
        open,
    }
}

/// The primary (first) and other actions for a setup failure kind (2B).
pub fn failure_actions(k: FailureKind) -> Vec<(Action, &'static str)> {
    match k {
        FailureKind::Sandbox => vec![(Action::CopyDiagnostics, copy::MENU_COPY_DIAG)],
        FailureKind::DownloadFailed | FailureKind::EngineBlocked => {
            vec![(Action::TryAgain, copy::TRY_AGAIN)]
        }
        FailureKind::Unexpected => vec![
            (Action::TryAgain, copy::TRY_AGAIN),
            (Action::CopyDiagnostics, copy::MENU_COPY_DIAG),
        ],
    }
}

fn setup_failure_screen(f: &Failure, open: bool) -> Screen {
    let title = if f.kind == FailureKind::Unexpected {
        copy::SETUP_FAILED.into()
    } else {
        copy::failure_headline(f.kind).into()
    };
    let mut els = vec![El::Status {
        symbol: "xmark.circle.fill",
        tone: Tone::Failure,
        title,
        text: String::new(),
    }];
    let buttons: Vec<Button> = failure_actions(f.kind)
        .into_iter()
        .enumerate()
        .map(|(i, (a, t))| btn(a, t, i == 0))
        .collect();
    // Default button rightmost.
    let mut ordered: Vec<Button> = buttons.iter().filter(|b| !b.primary).cloned().collect();
    ordered.extend(buttons.into_iter().filter(|b| b.primary));
    els.push(El::Buttons(ordered));
    if !f.details.is_empty() {
        els.push(details(copy::TECH_DETAILS, f.details.clone(), open));
    }
    plain_screen(els, Some(Focus::Primary))
}

fn apps_toolbar(app: &App) -> ToolbarState {
    ToolbarState {
        install_enabled: app.engine_ready() && app.updating.is_none() && !app.installing(),
    }
}

/// The install in progress or just ended.
fn install_screen(app: &App, i: &Install) -> Screen {
    let mut els = vec![];
    let cancel = || Button {
        enabled: !i.cancelling,
        ..btn(
            Action::CancelInstall,
            if i.cancelling {
                copy::INSTALL_CANCELLING
            } else {
                copy::INSTALL_CANCEL
            },
            false,
        )
    };
    match &i.step {
        InstallStep::Paused => {
            let anti_cheat = i
                .will_run
                .as_ref()
                .is_some_and(|w| w.label == vmmate_compatdb::ANTI_CHEAT_LABEL);
            let title = if anti_cheat {
                copy::paused_headline_anti_cheat(&i.name)
            } else {
                copy::paused_headline(&i.name)
            };
            let text = i
                .will_run
                .as_ref()
                .map(copy::paused_text)
                .unwrap_or_default();
            els.push(El::Status {
                symbol: "exclamationmark.triangle.fill",
                tone: Tone::Warning,
                title,
                text,
            });
            els.push(El::Buttons(vec![
                btn(Action::InstallAnyway, copy::INSTALL_ANYWAY, false),
                btn(Action::CancelInstall, copy::INSTALL_CANCEL, true),
            ]));
            Screen {
                title: copy::APPS_TITLE.into(),
                toolbar: None,
                els,
                focus: Some(Focus::Primary),
            }
        }
        InstallStep::Checking
        | InstallStep::Preparing
        | InstallStep::InstallerOpen
        | InstallStep::Finding
        | InstallStep::Downloading
        | InstallStep::SettingUp
        | InstallStep::FirstStart => {
            let title = copy::installing_title(&i.name);
            els.push(El::Title(title.clone()));
            let label = match i.step {
                InstallStep::Checking => copy::INSTALL_CHECKING,
                InstallStep::Preparing => copy::INSTALL_PREPARING,
                InstallStep::InstallerOpen => copy::INSTALL_INSTALLER_OPEN,
                InstallStep::Downloading => copy::STORE_DOWNLOADING,
                InstallStep::SettingUp => copy::STORE_SETTING_UP,
                InstallStep::FirstStart => copy::STORE_FIRST_START,
                _ => copy::INSTALL_FINDING,
            };
            els.push(El::Progress {
                value: None,
                label: label.into(),
            });
            if let Some(note) = i
                .will_run
                .as_ref()
                .map(copy::install_note)
                .filter(|s| !s.is_empty())
            {
                els.push(El::Muted(note));
            }
            els.push(El::Buttons(vec![cancel()]));
            Screen {
                title,
                toolbar: None,
                els,
                focus: None,
            }
        }
        InstallStep::Done(ids) => {
            let names: Vec<String> = ids
                .iter()
                .filter_map(|id| app.apps.iter().find(|a| &a.id == id))
                .map(|a| a.name.clone())
                .collect();
            let (headline, hint) = match (&i.store, i.signed_in) {
                (Some(_), false) => (copy::STORE_READY.into(), copy::STORE_SIGN_IN_HINT),
                (Some(_), true) => (copy::STORE_SIGNED_IN.into(), copy::INSTALL_DONE_HINT),
                (None, _) => (copy::installed_headline(&names), copy::INSTALL_DONE_HINT),
            };
            els.push(El::Status {
                symbol: "checkmark.circle.fill",
                tone: Tone::Success,
                title: headline,
                text: hint.into(),
            });
            // An app with kernel anti-cheat: said here, before the person opens it (Open stays).
            for a in ids
                .iter()
                .filter_map(|id| app.apps.iter().find(|a| &a.id == id))
            {
                if let Some(l) = a.not_supported_label() {
                    els.push(El::Text(if ids.len() > 1 {
                        format!("{}: {l}", a.name)
                    } else {
                        l
                    }));
                }
            }
            let mut b = vec![btn(Action::CloseInstall, copy::DONE, false)];
            if let Some(first) = names.first() {
                b.push(btn(
                    Action::OpenInstalled,
                    &copy::open_app_button(first),
                    true,
                ));
            }
            els.push(El::Buttons(b));
            Screen {
                title: copy::APPS_TITLE.into(),
                toolbar: None,
                els,
                focus: Some(Focus::Primary),
            }
        }
        InstallStep::Failed(e) => {
            let (head, text) = copy::install_failed(e);
            els.push(El::Status {
                symbol: "xmark.circle.fill",
                tone: Tone::Failure,
                title: head,
                text,
            });
            if let Some(note) = i
                .will_run
                .as_ref()
                .map(copy::install_note)
                .filter(|s| !s.is_empty())
            {
                els.push(El::Muted(note));
            }
            els.push(El::Buttons(vec![
                btn(Action::ReportInstall, copy::MENU_REPORT, false),
                btn(Action::CloseInstall, copy::DONE, false),
                if i.store.is_some() {
                    btn(Action::AddSteam, copy::STORE_TRY_AGAIN, true)
                } else {
                    btn(Action::InstallApp, copy::INSTALL_ANOTHER, true)
                },
            ]));
            let details = match e {
                crate::backend::InstallError::InstallerFailed(d)
                | crate::backend::InstallError::Other(d) => copy::plain_details(d),
                _ => String::new(),
            };
            if !details.is_empty() {
                els.push(details_el(copy::TECH_DETAILS, details, app.details_open));
            }
            Screen {
                title: copy::APPS_TITLE.into(),
                toolbar: None,
                els,
                focus: Some(Focus::Primary),
            }
        }
    }
}

/// The app list (the window's default once vmmate is set up).
fn apps_screen(app: &App) -> Screen {
    if let Some(i) = &app.install {
        return install_screen(app, i);
    }
    let mut els = vec![];
    if app.update_ready() && app.updating.is_none() {
        els.push(El::Banner {
            text: copy::UPDATE_BANNER.into(),
            button: Some(btn(Action::InstallUpdate, copy::UPDATE_INSTALL, false)),
        });
    }
    if app.apps.is_empty() {
        els.push(El::EmptyState {
            symbol: "app.dashed",
            title: copy::APPS_EMPTY_TITLE.into(),
            text: copy::APPS_EMPTY.into(),
            button: Button {
                enabled: app.updating.is_none(),
                ..btn(Action::InstallApp, copy::INSTALL_BUTTON, true)
            },
        });
    } else {
        let mut rows = Vec::with_capacity(app.apps.len());
        for (i, a) in app.apps.iter().enumerate() {
            let running = app.app_running(a);
            // The DLSS choice needs its check mark, which only the menu shows.
            let ops = app_ops(app, i)
                .into_iter()
                .filter(|(op, ..)| *op != AppOp::ToggleDlss);
            // The one thing that helps now: stop a runtime install, force an app that ignored
            // Quit, quit, or open.
            let primary_op = if app.runtime_note.contains_key(&a.id) {
                AppOp::CancelSetup
            } else if app.asking.contains(&a.id) {
                AppOp::ForceStop
            } else if running {
                AppOp::Stop
            } else {
                AppOp::Open
            };
            let mut primary = None;
            let mut more = Vec::new();
            for (op, title, enabled) in ops {
                let b = Button {
                    action: Action::App(i as u16, op),
                    title: if op == AppOp::ForceStop && op == primary_op {
                        copy::ROW_FORCE_QUIT.into()
                    } else {
                        title
                    },
                    primary: false,
                    enabled,
                };
                if op == primary_op && primary.is_none() {
                    primary = Some(b);
                } else {
                    more.push(b);
                }
            }
            let primary = primary.unwrap_or_else(|| Button {
                action: Action::App(i as u16, primary_op),
                title: if running {
                    copy::APP_STOP.into()
                } else {
                    copy::APP_OPEN.into()
                },
                primary: false,
                enabled: false,
            });
            rows.push(AppRow {
                id: a.id.clone(),
                name: a.name.clone(),
                icon: a.icon.clone(),
                state: app_state(app, i),
                running,
                primary,
                more,
            });
        }
        els.push(El::AppList(rows));
        els.push(El::Muted(copy::APPS_HINT.into()));
    }
    Screen {
        title: copy::APPS_TITLE.into(),
        toolbar: Some(apps_toolbar(app)),
        els,
        focus: if app.apps.is_empty() {
            Some(Focus::Primary)
        } else {
            None
        },
    }
}

fn details_el(title: &str, text: String, open: bool) -> El {
    details(title, text, open)
}

fn consent_screen(app: &App, c: &Consent) -> Screen {
    let named_id = c.waiting.first().or_else(|| {
        (c.component == vmmate_store::consent::Component::DirectX)
            .then(|| app.directx_notify_apps.first())
            .flatten()
    });
    let mut text = copy::consent_body(c.component, !c.waiting.is_empty());
    if let Some(a) = named_id.and_then(|id| app.apps.iter().find(|a| &a.id == id)) {
        text = format!("{} {text}", copy::consent_app_needs(&a.name, c.component));
    }
    let mut els = vec![
        El::Status {
            symbol: "arrow.down.circle",
            tone: Tone::Normal,
            title: copy::CONSENT_TITLE.into(),
            text,
        },
        El::Muted(copy::consent_not_now_note(c.component).into()),
    ];
    match c.component {
        vmmate_store::consent::Component::WebView2 => {
            els.push(El::Muted(copy::CONSENT_WEBVIEW2_TERMS_NOTE.into()));
        }
        vmmate_store::consent::Component::DirectX => {
            els.push(El::Muted(copy::CONSENT_DIRECTX_TERMS_NOTE.into()));
        }
        vmmate_store::consent::Component::VisualCpp => {}
    }
    // No button is primary and focus is None so pressing Return by habit cannot agree.
    els.push(El::Buttons(vec![
        btn(Action::ConsentTerms, copy::CONSENT_TERMS, false),
        btn(Action::ConsentNotNow, copy::CONSENT_NOT_NOW, false),
        btn(Action::ConsentAgree, copy::CONSENT_AGREE, false),
    ]));
    plain_screen(els, None)
}

fn dlss_ask_screen(d: &DlssAsk) -> Screen {
    let mut els = vec![El::Status {
        symbol: "gamecontroller",
        tone: Tone::Normal,
        title: d.name.clone(),
        text: copy::DLSS_ASK_BODY.into(),
    }];
    if !d.launch_after {
        els.push(El::Muted(copy::DLSS_ASK_NEXT_TIME.into()));
    }
    els.push(El::Buttons(vec![
        btn(Action::DlssNotNow, copy::DLSS_NOT_NOW, false),
        btn(Action::DlssThisGame, copy::DLSS_THIS_GAME, false),
        btn(Action::DlssAll, copy::DLSS_ALL, true),
    ]));
    plain_screen(els, Some(Focus::Primary))
}

fn licence_screen(app: &App, ask: &LicenceAsk) -> Screen {
    match ask {
        LicenceAsk::Offer => {
            let (tone, title, text) = match app.licence_state() {
                Some(vmmate_key::State::Ended) | None => (
                    Tone::Warning,
                    copy::LICENCE_ENDED_TITLE.into(),
                    copy::LICENCE_ENDED_BODY.into(),
                ),
                Some(vmmate_key::State::Trial { days_left }) => (
                    Tone::Normal,
                    copy::licence_trial_title(days_left),
                    copy::LICENCE_TRIAL_BODY.into(),
                ),
                Some(_) => (
                    Tone::Normal,
                    copy::licence_not_started_title(),
                    copy::LICENCE_NOT_STARTED_BODY.into(),
                ),
            };
            plain_screen(
                vec![
                    El::Status {
                        symbol: "key.fill",
                        tone,
                        title,
                        text,
                    },
                    El::Muted(copy::LICENCE_BUY_NOTE.into()),
                    El::Buttons(vec![
                        btn(Action::LicenceNotNow, copy::LICENCE_NOT_NOW, false),
                        btn(Action::LicenceEnter, copy::LICENCE_ENTER, false),
                        btn(Action::LicenceBuy, copy::LICENCE_BUY, true),
                    ]),
                ],
                Some(Focus::Primary),
            )
        }
        LicenceAsk::Enter { text, problem, .. } => {
            // Always one row under the field: a row that came and went would rebuild the window
            // and take the field away from the person typing in it.
            let (symbol, tone, note) = match problem {
                Some(p) => (
                    "exclamationmark.triangle.fill",
                    Tone::Warning,
                    copy::licence_problem(p),
                ),
                None => ("lock.fill", Tone::Normal, copy::LICENCE_KEY_PRIVATE),
            };
            let els = vec![
                El::Status {
                    symbol: "key.fill",
                    tone: Tone::Normal,
                    title: copy::LICENCE_KEY_TITLE.into(),
                    text: copy::LICENCE_KEY_BODY.into(),
                },
                El::KeyField {
                    text: text.clone(),
                    placeholder: copy::LICENCE_KEY_PLACEHOLDER.into(),
                    a11y: copy::LICENCE_KEY_A11Y.into(),
                },
                El::IssueRow {
                    symbol,
                    tone,
                    text: note.into(),
                },
                El::Buttons(vec![
                    btn(Action::LicenceFindKey, copy::LICENCE_KEY_FIND, false),
                    btn(Action::LicenceCancel, copy::LICENCE_KEY_CANCEL, false),
                    Button {
                        action: Action::LicenceUseKey,
                        title: copy::LICENCE_KEY_USE.into(),
                        primary: true,
                        enabled: !text.trim().is_empty(),
                    },
                ]),
            ];
            plain_screen(els, Some(Focus::Value))
        }
        LicenceAsk::Thanks(key) => plain_screen(
            vec![
                El::Status {
                    symbol: "checkmark.circle.fill",
                    tone: Tone::Success,
                    title: copy::LICENCE_THANKS_TITLE.into(),
                    text: copy::licence_thanks(key),
                },
                El::Buttons(vec![btn(Action::LicenceDone, copy::DONE, true)]),
            ],
            Some(Focus::Primary),
        ),
    }
}

pub fn screen(app: &App) -> Screen {
    if let Some(ask) = &app.licence_ask {
        return licence_screen(app, ask);
    }
    if let Some(c) = &app.consent {
        return consent_screen(app, c);
    }
    if let Some(d) = &app.dlss_ask {
        return dlss_ask_screen(d);
    }
    if app.engine_ready() && app.pane == Pane::Apps {
        return apps_screen(app);
    }
    let setup_header = || El::SetupHeader {
        title: copy::W_SETUP_TITLE.into(),
        subtitle: copy::W_SETUP_SUBTITLE.into(),
    };
    match &app.setup {
        Setup::Starting => plain_screen(
            vec![
                setup_header(),
                El::Progress {
                    value: None,
                    label: copy::W_CHECKING_MAC.into(),
                },
            ],
            None,
        ),
        Setup::Blocked(issues) => {
            let mut els = vec![El::Title(copy::W_SETUP_BLOCKED_TITLE.into())];
            for i in issues {
                els.push(El::IssueRow {
                    symbol: "exclamationmark.triangle.fill",
                    tone: Tone::Warning,
                    text: copy::issue_text(i),
                });
            }
            els.push(El::Muted(
                "VMMate checks again by itself every few seconds.".into(),
            ));
            els.push(El::Buttons(vec![btn(
                Action::CheckAgain,
                copy::W_CHECK_AGAIN,
                true,
            )]));
            plain_screen(els, Some(Focus::Primary))
        }
        Setup::NeedsRosetta { installing } => {
            let mut els = vec![
                El::Title(copy::W_ROSETTA_TITLE.into()),
                El::Text(copy::W_ROSETTA_BODY.into()),
            ];
            if *installing {
                els.push(El::Progress {
                    value: None,
                    label: copy::W_ROSETTA_INSTALLING.into(),
                });
            }
            els.push(El::Buttons(vec![Button {
                enabled: !installing,
                ..btn(Action::InstallRosetta, copy::W_INSTALL_ROSETTA, true)
            }]));
            plain_screen(els, Some(Focus::Primary))
        }
        Setup::Downloading { .. }
        | Setup::CheckingDownload
        | Setup::Preparing
        | Setup::SelfTest => {
            let value = match &app.setup {
                Setup::Downloading { done, total, .. } if *total > 0 => {
                    Some(*done as f64 / *total as f64)
                }
                _ => None,
            };
            let mut els = vec![setup_header()];
            els.extend(setup_steps(app));
            els.push(El::Progress {
                value,
                label: String::new(),
            });
            plain_screen(els, None)
        }
        Setup::SelfTestFailed { diagnostics } => plain_screen(
            vec![
                El::Status {
                    symbol: "xmark.circle.fill",
                    tone: Tone::Failure,
                    title: copy::failure_headline(FailureKind::Sandbox).into(),
                    text: copy::SELFTEST_FAILED.into(),
                },
                El::Buttons(vec![btn(
                    Action::CopyDiagnostics,
                    copy::MENU_COPY_DIAG,
                    true,
                )]),
                details(copy::TECH_DETAILS, diagnostics.clone(), app.details_open),
            ],
            Some(Focus::Primary),
        ),
        Setup::SetupFailed(f) => setup_failure_screen(f, app.details_open),
        Setup::Ready => apps_screen(app),
    }
}
