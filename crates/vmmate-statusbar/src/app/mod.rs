//! The thin AppKit layer: an `NSStatusItem` with a template icon and the 1B menu, one task
//! window (1A), modal confirmations, and worker threads for backend calls. All decisions are
//! in `model`/`view`; this file renders them and carries out `Effect`s.
//!
//! Idle cost: no timers and no polling. Worker threads post results through a channel and
//! wake the main thread with `performSelectorOnMainThread:`; a one-shot `NSTimer` exists only
//! while the model asks for a wake-up (preflight recheck, running-app poll, update checks).

mod capture;
mod icon;
mod render;
mod settings;
mod sys;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{
    AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    sel,
};
use objc2_app_kit::{
    NSAboutPanelOptionApplicationName, NSAboutPanelOptionApplicationVersion,
    NSAboutPanelOptionCredits, NSAboutPanelOptionKey, NSApplication, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSBackingStoreType, NSButton, NSColor, NSControl,
    NSControlTextEditingDelegate, NSDragOperation, NSEventTrackingRunLoopMode, NSFont,
    NSForegroundColorAttributeName, NSMenu, NSMenuDelegate, NSMenuItem, NSModalPanelRunLoopMode,
    NSPasteboard, NSPasteboardTypeFileURL, NSPopUpButton, NSResponder, NSSearchField,
    NSSearchFieldDelegate, NSStatusBar, NSStatusItem, NSSwitch, NSTextField, NSTextFieldDelegate,
    NSToolbarItem, NSVariableStatusItemLength, NSWindow, NSWindowDelegate, NSWindowStyleMask,
    NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSDictionary, NSNotification, NSPoint, NSRect, NSRunLoop, NSSize,
    NSString, NSTimer, NSURL,
};

use crate::backend::{Backend, Cancel};
use crate::copy;
use crate::fake::{FakeBackend, Scenario};
use crate::model::{Action, App, AppOp, AppOpDone, Diag, Effect, Msg, OpenedAnswer, Shown};
use crate::view::{self, Icon, MenuId};

const DEV_TAG: isize = 1000;
/// What `vmmate apps open` posts for an app that is open already (crates/vmmate
/// `apps::BRING_FORWARD`).
pub const BRING_FORWARD: &str = "app.vmmate.bring-forward";
/// What is posted after an open app was brought forward (crates/vmmate `apps::RESTORE_WINDOWS`,
/// crates/vmmate-present `app::RESTORE_WINDOWS`; object: the presenter's pid as decimal text).
pub const RESTORE_WINDOWS: &str = "app.vmmate.restore-windows";
/// What a Windows app's window process posts when macOS brought it an "open again" or files meant
/// for VMMate: it is in the same bundle (crates/vmmate-present `app::OPEN_REQUEST`; the object is
/// read by [`open_request`]).
pub const OPEN_REQUEST: &str = "app.vmmate.open";
/// The receipt for it; the object is the request's token.
pub const OPEN_TAKEN: &str = "app.vmmate.open-taken";
/// What the controller posts when a launch's crash notice is decided (crates/vmmate
/// `apps::CRASH_NOTICE`; its object is the environment id). A wake-up only.
pub const CRASH_NOTICE: &str = "app.vmmate.crash-notice";
/// What the controller posts when an AI agent waits for approval (object: the request id).
/// Treated as a wake-up only; waiting requests are read from the controller.
pub const AGENT_REQUEST: &str = crate::agentask::AGENT_REQUEST_NOTIFICATION;
/// What `vmmate apps open` posts when a pending runtime needs Microsoft component consent
/// (crates/vmmate `apps::COMPONENT_CONSENT`; its object is the app id).
pub const COMPONENT_CONSENT: &str = "app.vmmate.component-consent";
/// What `vmmate apps open` posts when a launched game qualifies for the first-launch DLSS
/// question (crates/vmmate `apps::DLSS_OFFER`; its object is the app id).
pub const DLSS_OFFER: &str = "app.vmmate.dlss-offer";
/// The longest quitting waits for cancelled workers (an installer's environment is destroyed
/// in that time; whatever is left, the controller finishes).
const TERMINATE_WAIT: Duration = Duration::from_secs(15);

/// When this app started (nanoseconds since 1970): staged copies older than this are stale.
static START_NANOS: std::sync::OnceLock<u128> = std::sync::OnceLock::new();

/// The preview's text for its "Details": cut at a line before `DIAG_DETAILS_MAX` bytes.
fn diag_details(text: &str) -> String {
    if text.len() <= copy::DIAG_DETAILS_MAX {
        return text.to_string();
    }
    let mut end = copy::DIAG_DETAILS_MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let end = text[..end].rfind('\n').unwrap_or(end);
    format!("{}\n{}", &text[..end], copy::DIAG_DETAILS_CUT)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Things worker threads send to the main thread.
enum Event {
    Model(Msg),
    Activate(i32),
    ConfirmRemove(u64),
    Removed(Result<(), String>, crate::data::HomeLeaseHandle),
}

/// A worker's handle back to the main thread.
#[derive(Clone)]
struct Post {
    tx: Sender<Event>,
    /// The app delegate (lives as long as the app).
    target: usize,
}

impl Post {
    fn send(&self, e: Event) {
        if self.tx.send(e).is_err() {
            return;
        }
        let obj = self.target as *const AnyObject;
        // SAFETY: the delegate is never deallocated while the app runs, and
        // performSelectorOnMainThread: may be sent from any thread.
        unsafe {
            let _: () = msg_send![&*obj, performSelectorOnMainThread: sel!(drain:), withObject: std::ptr::null::<AnyObject>(), waitUntilDone: false];
        }
    }
    fn model(&self, m: Msg) {
        self.send(Event::Model(m));
    }
}

struct Shell {
    app: App,
    status: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    window: Option<(Retained<TaskWindow>, render::Ui)>,
    settings_window: Option<(Retained<settings::SettingsWindow>, settings::SettingsUi)>,
    timer: Option<Retained<NSTimer>>,
    /// Dedicated main-run-loop heartbeat timer for tracking & modal modes while a protocol-2
    /// update is pending (never scheduled in default mode; never runs `Msg::Tick`).
    update_beat_timer: Option<Retained<NSTimer>>,
    install_cancel: Option<Cancel>,
    /// The running "Will it run?" file check's stop flag.
    will_run_cancel: Option<Cancel>,
    install_worker: Option<JoinHandle<()>>,
    icon: Option<Icon>,
    defaults: sys::Defaults,
}

pub struct Ivars {
    backend: Arc<dyn Backend>,
    dev: bool,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    started: Instant,
    shell: RefCell<Option<Shell>>,
    drive: RefCell<Option<Drive>>,
    update_startup: RefCell<Option<crate::backend::UpdateStartup>>,
    /// True when the updater launched this process (`VMMATE_UPDATE_JOURNAL` was set at start).
    after_update: bool,
    /// Mirrors `app.update_heartbeat_active()` so `updateBeat:` never borrows `RefCell<Shell>`
    /// during nested tracking/modal loops.
    update_beat_active: AtomicBool,
    /// Caps concurrent tracking/modal beat workers to one in flight.
    update_beat_in_flight: Arc<AtomicBool>,
    /// True at quit, so `windowWillClose:` does not post `Msg::WindowClosed`.
    closing_window: Cell<bool>,
    /// Files opened from the Finder before the app had finished launching.
    opened_early: RefCell<Vec<PathBuf>>,
    /// Tokens of the last [`OPEN_REQUEST`]s: a request is repeated until its receipt comes.
    opens_taken: RefCell<OpensTaken>,
}

/// The last [`OPEN_REQUEST`]s this app has taken.
#[derive(Default)]
struct OpensTaken {
    tokens: std::collections::VecDeque<String>,
    last: Option<Instant>,
}

impl OpensTaken {
    /// `(send a receipt, act on it)` for the request `token` at `now`: a repeated one is only
    /// receipted again, and at most one a second is new, so that no program can keep bringing
    /// this app forward. One that comes too soon gets no receipt; its sender repeats it.
    fn take(&mut self, token: &str, now: Instant) -> (bool, bool) {
        if self.tokens.iter().any(|t| t == token) {
            return (true, false);
        }
        if self
            .last
            .is_some_and(|l| now.saturating_duration_since(l) < Duration::from_secs(1))
        {
            return (false, false);
        }
        self.last = Some(now);
        self.tokens.push_back(token.to_string());
        if self.tokens.len() > 32 {
            self.tokens.pop_front();
        }
        (true, true)
    }
}

/// Drive mode (`VMMATE_STATUSBAR_DRIVE=<script>`, `drive.rs`): a scripted user acts on the
/// real window, which is drawn to `VMMATE_STATUSBAR_SHOTS/NN-<state>.png` (with the menu
/// status line and the menu in `.txt`) each time what it shows changes; the app quits when
/// the script is done. Alerts, copied text and the About box are written to
/// `NN-alert.txt` / `NN-copied.txt` / `NN-about.txt` there instead of being shown or put on the
/// pasteboard (a modal alert would stop the scripted user; the person's clipboard stays theirs).
/// For end-to-end evidence with the real backend; off unless the variable is set.
struct Drive {
    script: crate::drive::Script,
    shots: Option<PathBuf>,
    last: String,
    n: usize,
}

/// First lines of the bundle's NOTICES file (carries the licence attribution).
fn about_notices() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("../Resources/NOTICES")))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| t.lines().take(12).collect::<Vec<_>>().join("\n"))
        .unwrap_or_else(|| {
            "Licenses: VMMate's own code is GPL-3.0-or-later; VMMate's Windows engine is Wine (LGPL-2.1-or-later) with VMMate's patches. The full notices ship in the app bundle (Resources/NOTICES).".into()
        })
}

/// Credits shown in the standard About panel: one line on what the app does, then NOTICES.
fn about_credits_text() -> String {
    format!(
        "VMMate runs Windows apps and games on this Mac. It sends no usage data. It checks for updates unless you turn that off.\n\n{}",
        about_notices()
    )
}

/// Open an https address in the person's default browser.
fn open_url(url: &str) {
    let _ = std::process::Command::new("/usr/bin/open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .status();
}

/// Plain-text summary of About (used by drive mode notes).
fn about_text() -> String {
    format!(
        "Version {}\n\n{}",
        vmmate_update::version::current_short_or(env!("CARGO_PKG_VERSION")),
        about_credits_text()
    )
}

/// Options dictionary for `NSApplication::orderFrontStandardAboutPanelWithOptions:`.
pub(super) fn about_options() -> Retained<NSDictionary<NSAboutPanelOptionKey, AnyObject>> {
    let app_name = ns(copy::APP);
    let version = ns(&vmmate_update::version::current_short_or(env!(
        "CARGO_PKG_VERSION"
    )));
    let copyright_key = ns("Copyright");
    let copyright_val = ns("© 2026 VMMate");
    let font = NSFont::systemFontOfSize(11.0);
    let color = NSColor::labelColor();
    // SAFETY: NSFontAttributeName takes an NSFont and NSForegroundColorAttributeName takes an NSColor.
    let attrs = unsafe {
        NSDictionary::from_slices(
            &[
                objc2_app_kit::NSFontAttributeName,
                NSForegroundColorAttributeName,
            ],
            &[&*font as &AnyObject, &*color as &AnyObject],
        )
    };
    // SAFETY: plain attributed-string initializer with valid attribute dictionary.
    let credits = unsafe {
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &ns(&about_credits_text()),
            Some(&attrs),
        )
    };
    // SAFETY: NSAboutPanelOption* statics are immutable AppKit NSString constants, "Copyright" is
    // AppKit's documented copyright key, and every value matches its documented Obj-C type.
    unsafe {
        NSDictionary::from_slices(
            &[
                NSAboutPanelOptionApplicationName,
                NSAboutPanelOptionApplicationVersion,
                &*copyright_key,
                NSAboutPanelOptionCredits,
            ],
            &[
                &*app_name as &AnyObject,
                &*version as &AnyObject,
                &*copyright_val as &AnyObject,
                &*credits as &AnyObject,
            ],
        )
    }
}

/// Whether drive mode is on: a script was loaded and is still running. Not just "the
/// variable is set": a script that failed to parse, or one that has ended, must not swallow
/// alerts, copies and the About box into notes nobody writes (rel-fix review 2026-10-28).
fn drive_active(drive: &RefCell<Option<Drive>>) -> bool {
    drive.try_borrow().map(|d| d.is_some()).unwrap_or(true)
}

/// The menu as drive mode records it: one line per item, indented for submenus,
/// `(disabled)` / `(bold)` marked.
fn menu_text(entries: &[view::MenuEntry], depth: usize, out: &mut String) {
    for e in entries {
        if e.id == MenuId::Separator {
            out.push_str(&format!("{}---\n", "  ".repeat(depth)));
            continue;
        }
        if e.section_header {
            out.push_str(&format!("{}[{}]\n", "  ".repeat(depth), e.title));
            continue;
        }
        out.push_str(&format!(
            "{}{}{}{}\n",
            "  ".repeat(depth),
            e.title,
            if e.enabled { "" } else { " (disabled)" },
            if e.bold { " (bold)" } else { "" }
        ));
        menu_text(&e.children, depth + 1, out);
    }
}

impl Drive {
    fn from_env() -> Option<Drive> {
        Drive::from_text(std::env::var("VMMATE_STATUSBAR_DRIVE").ok().as_deref())
    }

    fn from_text(text: Option<&str>) -> Option<Drive> {
        let text = text?;
        let script = match crate::drive::Script::parse(text) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("vmmate-statusbar: VMMATE_STATUSBAR_DRIVE: {e}");
                return None;
            }
        };
        let shots = std::env::var_os("VMMATE_STATUSBAR_SHOTS").map(PathBuf::from);
        if let Some(d) = &shots {
            let _ = std::fs::create_dir_all(d);
        }
        Some(Drive {
            script,
            shots,
            last: String::new(),
            n: 0,
        })
    }
}

/// The Apple Event that launched the app, read inside `applicationDidFinishLaunching:`:
/// `(open_application_event, login_mark)`.
fn launch_event() -> (bool, bool) {
    const AEVT: u32 = 0x6165_7674; // 'aevt'
    const OAPP: u32 = 0x6f61_7070; // 'oapp'
    const PRDT: u32 = 0x7072_6474; // 'prdt'
    const LGIT: u32 = 0x6c67_6974; // 'lgit'
    const SVIT: u32 = 0x7376_6974; // 'svit'

    let Some(cls) = AnyClass::get(c"NSAppleEventManager") else {
        return (false, false);
    };
    // SAFETY: documented NSAppleEventManager / NSAppleEventDescriptor API, called on the main
    // thread inside `applicationDidFinishLaunching:`. Every pointer is checked non-null before
    // messaging, and all four-char codes are `u32`.
    unsafe {
        let mgr: *mut AnyObject = msg_send![cls, sharedAppleEventManager];
        if mgr.is_null() {
            return (false, false);
        }
        let ev: *mut AnyObject = msg_send![mgr, currentAppleEvent];
        if ev.is_null() {
            return (false, false);
        }
        let class: u32 = msg_send![ev, eventClass];
        let id: u32 = msg_send![ev, eventID];
        let open = class == AEVT && id == OAPP;
        let param: *mut AnyObject = msg_send![ev, paramDescriptorForKeyword: PRDT];
        let mark = if param.is_null() {
            false
        } else {
            let code: u32 = msg_send![param, enumCodeValue];
            code == LGIT || code == SVIT
        };
        (open, mark)
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; Delegate has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMStatusDelegate"]
    #[ivars = Ivars]
    pub struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSApplicationDelegate for Delegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _n: &NSNotification) {
            let (event, mark) = launch_event();
            let scripted = self.ivars().dev || self.ivars().drive.borrow().is_some();
            self.start();
            let login_item = event && sys::login_item_enabled();
            if crate::model::window_at_start(
                event,
                mark,
                login_item,
                self.ivars().after_update,
                scripted,
            ) {
                self.dispatch(Msg::Reopened);
            }
            let early = self.ivars().opened_early.take();
            if !early.is_empty() {
                self.open_files(early);
            }
        }

        /// Files opened from the Finder: a double-click, "Open With", a drop on the app. When they
        /// start VMMate this comes before `applicationDidFinishLaunching:`, so they are kept until then.
        #[unsafe(method(application:openURLs:))]
        fn open_urls(&self, _app: &NSApplication, urls: &NSArray<NSURL>) {
            let files: Vec<PathBuf> = urls
                .iter()
                .filter(|u| u.isFileURL())
                .filter_map(|u| u.to_file_path())
                .collect();
            self.opened_from_finder(files);
        }

        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _app: &NSApplication, _visible: bool) -> bool {
            self.opened_again();
            false
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _n: &NSNotification) {
            self.ivars().closing_window.set(true);
        }
    }

    unsafe impl NSMenuDelegate for Delegate {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            // The top menu opening: read the running state again (the menu shows what is
            // known now; nothing blocks).
            let top = self.with(|s| std::ptr::eq(&*s.menu, menu));
            if top {
                self.dispatch(Msg::MenuOpened);
                self.build_menu();
            }
        }
    }

    unsafe impl NSWindowDelegate for Delegate {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, n: &NSNotification) {
            if !self.ivars().closing_window.get()
                && n.object()
                    .and_then(|o| o.downcast::<TaskWindow>().ok())
                    .is_some()
            {
                self.post().model(Msg::WindowClosed);
            }
        }
    }
    unsafe impl NSControlTextEditingDelegate for Delegate {
        #[unsafe(method(controlTextDidChange:))]
        fn control_text_did_change(&self, n: &NSNotification) {
            let Some(obj) = n.object() else { return };
            let Ok(field) = obj.downcast::<NSTextField>() else {
                return;
            };
            let text = field.stringValue().to_string();
            // AppKit may send this while `render` takes the field down; its text was already sent.
            let Ok(shell) = self.ivars().shell.try_borrow() else {
                return;
            };
            let changed = shell.as_ref().is_some_and(|s| {
                matches!(&s.app.licence_ask,
                    Some(crate::model::LicenceAsk::Enter { text: cur, .. }) if *cur != text)
            });
            drop(shell);
            if changed {
                self.dispatch(Msg::ValueEdited(text));
            }
        }
    }
    unsafe impl NSTextFieldDelegate for Delegate {}
    unsafe impl NSSearchFieldDelegate for Delegate {}

    impl Delegate {
        #[unsafe(method(onAction:))]
        fn on_action(&self, sender: &NSControl) {
            if let Some(a) = Action::from_tag(sender.tag()) {
                self.dispatch(Msg::Act(a));
            }
        }

        #[unsafe(method(onToolbar:))]
        fn on_toolbar(&self, sender: &NSToolbarItem) {
            if let Some(a) = Action::from_tag(sender.tag()) {
                self.dispatch(Msg::Act(a));
            }
        }

        #[unsafe(method(onMenuAction:))]
        fn on_menu_action(&self, sender: &NSMenuItem) {
            match (Action::from_tag(sender.tag()), menu_app(sender)) {
                (Some(Action::App(_, op)), Some(id)) => self.dispatch(Msg::AppMenu { id, op }),
                (Some(a), _) => self.dispatch(Msg::Act(a)),
                (None, _) => {}
            }
        }

        #[unsafe(method(onSearch:))]
        fn on_search(&self, sender: &NSSearchField) {
            let text = sender.stringValue().to_string();
            // AppKit may send this while `render` takes the field down; its text was already sent.
            if self.ivars().shell.try_borrow().is_err() {
                return;
            }
            self.dispatch(Msg::ValueEdited(text));
        }

        #[unsafe(method(onSettingsSwitch:))]
        fn on_settings_switch(&self, sender: &NSSwitch) {
            let on = sender.state() == 1;
            match view::SettingId::from_tag(sender.tag()) {
                Some(view::SettingId::OpenAtLogin) => {
                    if let Err(e) = sys::set_login_item(on) {
                        sys::alert(
                            self.mtm(),
                            copy::OPEN_AT_LOGIN,
                            &e,
                            &["OK"],
                            false,
                            false,
                            None,
                        );
                        sender.setState(if sys::login_item_enabled() { 1 } else { 0 });
                    }
                }
                Some(view::SettingId::AutoUpdate) => self.dispatch(Msg::AutoUpdate(on)),
                Some(view::SettingId::AppsInternet) => {
                    let cur = self.with(|s| s.app.prefs.apps_internet);
                    if on != cur {
                        self.dispatch(Msg::Act(Action::ToggleInternet));
                    }
                }
                Some(view::SettingId::AgentInternet) => {
                    let cur = self.with(|s| s.app.agent_ask.agent_internet);
                    if on != cur {
                        // the switch goes back in the render after this unless it was allowed
                        self.dispatch(Msg::Act(Action::ToggleAgentInternet));
                    }
                }
                _ => {}
            }
        }

        #[unsafe(method(onSettingsPopUp:))]
        fn on_settings_popup(&self, sender: &NSPopUpButton) {
            if view::SettingId::from_tag(sender.tag()) == Some(view::SettingId::NvidiaIdent)
                && let Ok(idx) = usize::try_from(sender.indexOfSelectedItem())
                && let Some(&mode) = crate::prefs::NvidiaIdent::ALL.get(idx)
            {
                self.dispatch(Msg::Act(Action::SetNvidia(mode)));
            }
        }

        /// A launcher found its app open already (`vmmate apps open`): bring it forward here,
        /// where macOS allows it. Only an app of the list, by its id.
        #[unsafe(method(onBringForward:))]
        fn on_bring_forward(&self, n: &NSNotification) {
            let Some(id) = n
                .object()
                .and_then(|o| o.downcast::<NSString>().ok())
                .map(|s| s.to_string())
            else {
                return;
            };
            let app = self.with(|s| s.app.apps.iter().find(|a| a.id == id).cloned());
            if let Some(a) = app {
                self.perform(Effect::ShowApp(a));
            }
        }

        /// [`OPEN_REQUEST`]: as if macOS had brought the event here.
        #[unsafe(method(onOpenRequest:))]
        fn on_open_request(&self, n: &NSNotification) {
            let Some((token, files)) = n
                .object()
                .and_then(|o| o.downcast::<NSString>().ok())
                .and_then(|s| open_request(&s.to_string(), &program_dir()?))
            else {
                return;
            };
            // Without a receipt the sender goes on asking, and starts VMMate once it is gone.
            if self.ivars().shell.try_borrow().is_ok_and(|s| {
                s.as_ref()
                    .is_some_and(|s| s.app.quit_pending || s.app.removing_data)
            }) {
                return;
            }
            let (receipt, act) = self
                .ivars()
                .opens_taken
                .borrow_mut()
                .take(&token, Instant::now());
            if !receipt {
                return;
            }
            // SAFETY: NSDistributedNotificationCenter's documented call; no user info.
            unsafe {
                objc2_foundation::NSDistributedNotificationCenter::defaultCenter()
                    .postNotificationName_object_userInfo_deliverImmediately(
                        &ns(OPEN_TAKEN),
                        Some(&ns(&token)),
                        None,
                        true,
                    );
            }
            if !act {
                return;
            }
            if files.is_empty() {
                self.opened_again();
            } else {
                self.opened_from_finder(files);
            }
        }

        /// The controller decided a crash notice for an environment (VMMATE_CRASH_NOTICE=1):
        /// the model reads it from the controller and shows it once per launch.
        #[unsafe(method(onCrashNotice:))]
        fn on_crash_notice(&self, n: &NSNotification) {
            let Some(env) = n
                .object()
                .and_then(|o| o.downcast::<NSString>().ok())
                .map(|s| s.to_string())
            else {
                return;
            };
            self.dispatch(Msg::CrashNoticePosted(env));
        }

        /// The controller posted that an AI agent is waiting for approval: wake up and
        /// fetch waiting requests from the controller.
        #[unsafe(method(onAgentRequest:))]
        fn on_agent_request(&self, _n: &NSNotification) {
            self.dispatch(Msg::AgentRequestPosted);
        }

        /// `vmmate apps open` found a pending runtime needing Microsoft component consent: check
        /// `runtimes_pending` on a worker and ask for each unanswered component.
        #[unsafe(method(onComponentConsent:))]
        fn on_component_consent(&self, n: &NSNotification) {
            let Some(id) = n
                .object()
                .and_then(|o| o.downcast::<NSString>().ok())
                .map(|s| s.to_string())
            else {
                return;
            };
            let app = self.with(|s| s.app.apps.iter().find(|a| a.id == id).cloned());
            if let Some(a) = app {
                if !self.drive_mode() || self.ivars().backend.scripted_answers() {
                    let _ = vmmate_store::asks::take(&self.ivars().backend.home());
                }
                self.spawn(move |b, p| {
                    let answers = vmmate_store::consent::answers(&b.home());
                    let dx_not_now = vmmate_store::dxgames::not_now(&b.home())
                        .contains(&vmmate_store::gamefile::key(&a.env, &a.exe));
                    let mut seen = Vec::new();
                    for r in b.runtimes_pending(&a) {
                        if !r.unavailable
                            && let Some(c) = vmmate_store::consent::of_dependency(&r.id)
                            && c.offered()
                            && !seen.contains(&c)
                        {
                            let answered = if c == vmmate_store::consent::Component::DirectX {
                                answers.get(&c)
                                    == Some(&vmmate_store::consent::Answer::Agreed)
                                    || r.not_now
                                    || dx_not_now
                            } else {
                                answers.contains_key(&c)
                            };
                            if !answered {
                                seen.push(c);
                                if c == vmmate_store::consent::Component::DirectX {
                                    p.model(Msg::DirectXConsentNotified(a.id.clone()));
                                } else {
                                    p.model(Msg::ConsentNeeded {
                                        component: c,
                                        app: None,
                                    });
                                }
                            }
                        }
                    }
                });
            }
        }

        /// `vmmate apps open` found a game that qualifies for the first-launch DLSS question:
        /// keep it until the game exits, without taking focus.
        #[unsafe(method(onDlssOffer:))]
        fn on_dlss_offer(&self, n: &NSNotification) {
            let Some(id) = n
                .object()
                .and_then(|o| o.downcast::<NSString>().ok())
                .map(|s| s.to_string())
            else {
                return;
            };
            let known = self.with(|s| s.app.apps.iter().any(|a| a.id == id));
            if !known {
                return;
            }
            let home = self.ivars().backend.home();
            if !self.drive_mode() || self.ivars().backend.scripted_answers() {
                let _ = vmmate_store::asks::take(&home);
            }
            if !self.ivars().dev {
                self.dispatch(Msg::DlssRead {
                    answers: vmmate_store::dlssask::answers(&home),
                    seen: vmmate_store::dlssask::seen(&home),
                });
                if self.with(|s| s.app.nvidia_sets == 0) {
                    self.dispatch(Msg::NvidiaRead(crate::prefs::nvidia_from_home(&home)));
                }
            }
            self.dispatch(Msg::DlssOfferPosted(id));
        }

        #[unsafe(method(onAlertDetails:))]
        fn on_alert_details(&self, sender: &NSButton) {
            sys::toggle_details(sender.state() == 1);
        }

        #[unsafe(method(onMenu:))]
        fn on_menu(&self, sender: &NSMenuItem) {
            match (MenuId::from_tag(sender.tag()), menu_app(sender)) {
                (Some(MenuId::AppOp(_, op)), Some(id)) => self.dispatch(Msg::AppMenu { id, op }),
                (id, _) => {
                    if let Some(m) = id.and_then(MenuId::msg) {
                        self.dispatch(m);
                    }
                }
            }
        }

        #[unsafe(method(onDev:))]
        fn on_dev(&self, sender: &NSMenuItem) {
            self.dev_state((sender.tag() - DEV_TAG) as usize);
        }

        #[unsafe(method(drain:))]
        fn drain(&self, _o: Option<&AnyObject>) {
            while let Ok(e) = self.ivars().rx.try_recv() {
                match e {
                    Event::Model(m) => self.dispatch(m),
                    Event::Activate(pid) => {
                        sys::activate_pid(pid);
                        // SAFETY: NSDistributedNotificationCenter's documented call; no user info.
                        unsafe {
                            objc2_foundation::NSDistributedNotificationCenter::defaultCenter()
                                .postNotificationName_object_userInfo_deliverImmediately(
                                    &ns(RESTORE_WINDOWS),
                                    Some(&ns(&pid.to_string())),
                                    None,
                                    true,
                                );
                        }
                    }
                    Event::ConfirmRemove(_) if self.with(|s| s.app.removing_data) => {}
                    Event::ConfirmRemove(size) if self.drive_mode() => {
                        let home = self.ivars().backend.home();
                        let text =
                            self.with(|s| s.app.remove_confirm(size, &home.to_string_lossy()));
                        self.drive_note("confirm", &text);
                        self.dispatch(Msg::RemoveDataConfirmed);
                    }
                    Event::ConfirmRemove(size) => {
                        let home = self.ivars().backend.home();
                        let text =
                            self.with(|s| s.app.remove_confirm(size, &home.to_string_lossy()));
                        let i = sys::alert(
                            self.mtm(),
                            copy::REMOVE_DATA_TITLE,
                            &text,
                            &[copy::REMOVE_OK, copy::CANCEL],
                            true,
                            true,
                            None,
                        );
                        if i == 0 {
                            self.dispatch(Msg::RemoveDataConfirmed);
                        }
                    }
                    Event::Removed(r, lease) => {
                        // On success, keep the exclusive home lease held through main-thread
                        // ClearPrefs and termination dispatch.
                        let held = r.is_ok().then_some(lease);
                        self.dispatch(Msg::DataRemoved(r));
                        drop(held);
                    }
                }
            }
        }

        #[unsafe(method(tick:))]
        fn tick(&self, _t: &NSTimer) {
            self.with(|s| s.timer = None);
            let now = self.now_ms();
            self.dispatch(Msg::Tick(now));
        }

        /// Main-run-loop heartbeat for menu-tracking and modal-panel loops while a protocol-2
        /// update is pending. Never borrows `RefCell<Shell>` and never runs `Msg::Tick`
        /// reentrantly; spawns a worker to write the beat while originating from the main loop.
        #[unsafe(method(updateBeat:))]
        fn update_beat(&self, _t: &NSTimer) {
            if self.ivars().dev || !self.ivars().update_beat_active.load(Ordering::Acquire) {
                return;
            }
            if self
                .ivars()
                .update_beat_in_flight
                .swap(true, Ordering::AcqRel)
            {
                return;
            }
            let b = Arc::clone(&self.ivars().backend);
            let in_flight = Arc::clone(&self.ivars().update_beat_in_flight);
            if std::thread::Builder::new()
                .name("update-beat".into())
                .spawn(move || {
                    b.update_beat();
                    in_flight.store(false, Ordering::Release);
                })
                .is_err()
            {
                self.ivars()
                    .update_beat_in_flight
                    .store(false, Ordering::Release);
            }
        }

        // Files dropped on the menu-bar icon (3D). The status button's window forwards
        // dragging-destination messages to its delegate.
        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, info: &AnyObject) -> NSDragOperation {
            if dropped_file(info).is_some() {
                NSDragOperation::Copy
            } else {
                NSDragOperation::None
            }
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag(&self, info: &AnyObject) -> bool {
            self.drop_file(info)
        }
    }
);

define_class!(
    // SAFETY: NSWindow may be subclassed; TaskWindow adds no ivars and no Drop.
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMTaskWindow"]
    pub struct TaskWindow;

    impl TaskWindow {
        /// Esc closes the window (6A); closing never stops work (1A).
        #[unsafe(method(cancelOperation:))]
        fn cancel_operation(&self, _sender: Option<&AnyObject>) {
            self.performClose(None);
        }

        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, info: &AnyObject) -> NSDragOperation {
            if dropped_file(info).is_some() {
                NSDragOperation::Copy
            } else {
                NSDragOperation::None
            }
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag(&self, info: &AnyObject) -> bool {
            with_delegate(|d| d.drop_file(info)).unwrap_or(false)
        }
    }
);

thread_local! {
    static DELEGATE: RefCell<Option<Retained<Delegate>>> = const { RefCell::new(None) };
}

fn with_delegate<R>(f: impl FnOnce(&Delegate) -> R) -> Option<R> {
    let d = DELEGATE.with(|d| d.borrow().clone())?;
    Some(f(&d))
}

fn dropped_file(info: &AnyObject) -> Option<PathBuf> {
    // SAFETY: `info` is an NSDraggingInfo; draggingPasteboard returns its pasteboard.
    let pb: Option<Retained<NSPasteboard>> = unsafe { msg_send![info, draggingPasteboard] };
    let pb = pb?;
    // SAFETY: NSURL is a valid pasteboard-reading class.
    let objs =
        unsafe { pb.readObjectsForClasses_options(&NSArray::from_slice(&[NSURL::class()]), None) }?;
    objs.to_vec()
        .into_iter()
        .filter_map(|o| o.downcast::<NSURL>().ok())
        .filter_map(|u| u.to_file_path())
        .find(|p| p.is_file() && crate::apps::installable(p))
}

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

/// The folder this program is in, links resolved.
fn program_dir() -> Option<PathBuf> {
    let exe = std::fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    Some(exe.parent()?.to_path_buf())
}

/// An [`OPEN_REQUEST`] for the VMMate whose programs are in `dir`: its token and files. Any
/// process can post one, so it can only say what `open` can, in bounds; the files get the same
/// question and checks as from the Finder.
fn open_request(text: &str, dir: &Path) -> Option<(String, Vec<PathBuf>)> {
    if text.len() > 128 << 10 {
        return None;
    }
    let mut f = text
        .split('\n')
        .map(|f| f.replace("%0A", "\n").replace("%25", "%"));
    let token = f.next().filter(|t| {
        (1..=64).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    })?;
    if Path::new(&f.next()?) != dir {
        return None;
    }
    let files: Vec<PathBuf> = f.map(PathBuf::from).collect();
    (files.len() <= 50 && files.iter().all(|p| p.is_absolute())).then_some((token, files))
}

impl Delegate {
    fn new(
        mtm: MainThreadMarker,
        backend: Arc<dyn Backend>,
        dev: bool,
        update_startup: Option<crate::backend::UpdateStartup>,
        after_update: bool,
    ) -> Retained<Self> {
        let (tx, rx) = channel();
        let this = Self::alloc(mtm).set_ivars(Ivars {
            backend,
            dev,
            tx,
            rx,
            started: Instant::now(),
            shell: RefCell::new(None),
            drive: RefCell::new(Drive::from_env()),
            update_startup: RefCell::new(update_startup),
            after_update,
            update_beat_active: AtomicBool::new(false),
            update_beat_in_flight: Arc::new(AtomicBool::new(false)),
            closing_window: Cell::new(false),
            opened_early: RefCell::new(Vec::new()),
            opens_taken: RefCell::default(),
        });
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }

    /// Drive mode: what a person would have seen in an alert or found on the pasteboard, as
    /// `NN-<kind>.txt` in the shots folder (and on stderr).
    fn drive_note(&self, kind: &str, text: &str) {
        eprintln!("vmmate-statusbar: drive {kind}: {text}");
        let Ok(mut g) = self.ivars().drive.try_borrow_mut() else {
            return;
        };
        let Some(d) = g.as_mut() else { return };
        d.n += 1;
        if let Some(dir) = &d.shots {
            let _ = std::fs::write(dir.join(format!("{:02}-{kind}.txt", d.n)), text);
        }
    }

    fn drive_mode(&self) -> bool {
        drive_active(&self.ivars().drive)
    }

    fn now_ms(&self) -> u64 {
        self.ivars().started.elapsed().as_millis() as u64
    }

    fn post(&self) -> Post {
        Post {
            tx: self.ivars().tx.clone(),
            target: self as *const Self as usize,
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Shell) -> R) -> R {
        let mut g = self.ivars().shell.borrow_mut();
        f(g.as_mut().expect("shell set up at launch"))
    }

    fn spawn(&self, f: impl FnOnce(&dyn Backend, &Post) + Send + 'static) -> JoinHandle<()> {
        let b = Arc::clone(&self.ivars().backend);
        let p = self.post();
        std::thread::spawn(move || f(&*b, &p))
    }

    fn start(&self) {
        let mtm = self.mtm();
        START_NANOS.get_or_init(now_nanos);
        render::set_icon_home(&self.ivars().backend.home());
        // SAFETY: the delegate lives as long as the app; `onBringForward:`, `onComponentConsent:`,
        // `onOpenRequest:`, `onCrashNotice:` and `onAgentRequest:` each take the notification.
        unsafe {
            objc2_foundation::NSDistributedNotificationCenter::defaultCenter()
                .addObserver_selector_name_object(
                    self.as_ref(),
                    sel!(onBringForward:),
                    Some(&ns(BRING_FORWARD)),
                    None,
                );
            objc2_foundation::NSDistributedNotificationCenter::defaultCenter()
                .addObserver_selector_name_object(
                    self.as_ref(),
                    sel!(onComponentConsent:),
                    Some(&ns(COMPONENT_CONSENT)),
                    None,
                );
            objc2_foundation::NSDistributedNotificationCenter::defaultCenter()
                .addObserver_selector_name_object(
                    self.as_ref(),
                    sel!(onOpenRequest:),
                    Some(&ns(OPEN_REQUEST)),
                    None,
                );
            objc2_foundation::NSDistributedNotificationCenter::defaultCenter()
                .addObserver_selector_name_object(
                    self.as_ref(),
                    sel!(onDlssOffer:),
                    Some(&ns(DLSS_OFFER)),
                    None,
                );
            // only with the controller's switch on (on unless =0; this app
            // forwards it: apps.rs VMMATE_SETTINGS), so with it off nothing here listens
            if vmmate_switches::CRASH_NOTICE.on() {
                objc2_foundation::NSDistributedNotificationCenter::defaultCenter()
                    .addObserver_selector_name_object(
                        self.as_ref(),
                        sel!(onCrashNotice:),
                        Some(&ns(CRASH_NOTICE)),
                        None,
                    );
            }
            objc2_foundation::NSDistributedNotificationCenter::defaultCenter()
                .addObserver_selector_name_object(
                    self.as_ref(),
                    sel!(onAgentRequest:),
                    Some(&ns(AGENT_REQUEST)),
                    None,
                );
        }
        let defaults = sys::Defaults::open(self.ivars().dev);
        let prefs = defaults.load();
        let backend = &self.ivars().backend;
        let mut app = App::new(
            prefs,
            &backend.cli_path(),
            sys::decimal_separator(),
            self.now_ms(),
        );
        // the controller's crash notices carry Unix ms
        app.crash_since_ms = (START_NANOS.get_or_init(now_nanos) / 1_000_000) as u64;
        app.store_on = vmmate_macsteam::store::switch_value(
            vmmate_brand::var_os(vmmate_macsteam::store::SWITCH)
                .and_then(|v| v.into_string().ok())
                .as_deref(),
        );
        app.folder_question = crate::apps::folder_switch();
        app.store_steam = vmmate_store::steam1_enabled();
        if !self.ivars().dev && !self.drive_mode() {
            let s = sys::OpenWith::new(&backend.home());
            app.open_with_offered = crate::open_with::System::allowed(&s);
            app.open_with_due = crate::open_with::is_due(&s);
        }

        let status =
            NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));
        status.setMenu(Some(&menu));
        if let Some(b) = status.button(mtm)
            && let Some(w) = b.window()
        {
            // SAFETY: the static is a valid pasteboard type.
            w.registerForDraggedTypes(&NSArray::from_slice(&[unsafe { NSPasteboardTypeFileURL }]));
            w.setDelegate(Some(ProtocolObject::from_ref(self)));
        }
        NSApplication::sharedApplication(mtm).setMainMenu(Some(&main_menu(mtm, self)));

        *self.ivars().shell.borrow_mut() = Some(Shell {
            app,
            status,
            menu,
            window: None,
            settings_window: None,
            timer: None,
            update_beat_timer: None,
            install_cancel: None,
            will_run_cancel: None,
            install_worker: None,
            icon: None,
            defaults,
        });
        if !self.ivars().dev {
            // 7B: run folders older than 30 days are pruned, keeping the last 10.
            self.spawn(|b, _| {
                crate::data::prune_runs(&b.home(), SystemTime::now());
            });
        }
        // Dev harness: VMMATE_STATUSBAR_STATE=<fixture name> shows that state and nothing
        // else (screenshots, VoiceOver passes), without running the fake setup.
        if self.ivars().dev
            && let Ok(name) = std::env::var("VMMATE_STATUSBAR_STATE")
            && let Some(i) = crate::fixtures::states().iter().position(|s| s.0 == name)
        {
            self.dev_state(i);
            return;
        }
        self.dispatch(Msg::Launched);
        let update_startup = self.ivars().update_startup.borrow_mut().take();
        if let Some(st) = update_startup
            && st != crate::backend::UpdateStartup::Nothing
        {
            self.dispatch(Msg::UpdateStartup(st));
        }
    }

    /// Feed a message to the model, carry out its effects, render.
    fn dispatch(&self, first: Msg) {
        let mut queue = VecDeque::from([first]);
        while let Some(m) = queue.pop_front() {
            let now = self.now_ms();
            let wall = SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let fx = self.with(|s| {
                s.app.now_ms = now;
                s.app.wall_s = wall;
                s.app.update(m)
            });
            // Sync the tracking/modal heartbeat timer before running any effects (which may
            // enter nested modal alert loops).
            self.sync_update_beat_timer();
            for e in fx {
                queue.extend(self.perform(e));
            }
        }
        self.render();
    }

    fn perform(&self, e: Effect) -> Vec<Msg> {
        let mtm = self.mtm();
        match e {
            Effect::Preflight => {
                self.spawn(|b, p| p.model(Msg::Preflight(b.preflight())));
            }
            Effect::ConfirmRosetta => {
                let i = sys::alert(
                    mtm,
                    copy::ROSETTA_CONFIRM_TITLE,
                    copy::ROSETTA_CONFIRM_BODY,
                    &[copy::ROSETTA_CONFIRM_OK, copy::CANCEL],
                    false,
                    false,
                    None,
                );
                if i == 0 {
                    return vec![Msg::RosettaAgreed];
                }
            }
            Effect::InstallRosetta => {
                self.spawn(|b, p| p.model(Msg::RosettaDone(b.install_rosetta())));
            }
            Effect::Prepare => {
                self.spawn(|b, p| {
                    let r = b.prepare(&|ev| p.model(Msg::Setup(ev)));
                    p.model(Msg::SetupDone(r));
                });
            }
            Effect::ShowInFinder(p) if self.drive_mode() => {
                self.drive_note("finder", &p.display().to_string());
            }
            Effect::ShowInFinder(p) => sys::show_in_finder(&p),
            Effect::ShowAppFiles(a) => {
                self.spawn(move |b, p| {
                    let result = b.app_files(&a);
                    if let Err(e) = &result {
                        eprintln!("vmmate-statusbar: files of {}: {e}", a.id);
                    }
                    p.model(Msg::AppFiles {
                        name: a.name,
                        result,
                    });
                });
            }
            Effect::ConnectAgent(command) if self.drive_mode() => {
                self.drive_note("copied", &command);
            }
            Effect::ConnectAgent(command) => {
                let i = sys::alert(
                    mtm,
                    copy::AGENT_TITLE,
                    &copy::agent_text(&command),
                    &[copy::AGENT_COPY, copy::CANCEL],
                    false,
                    false,
                    None,
                );
                if i == 0 {
                    sys::copy_text(&command);
                }
            }
            Effect::CopyDiagnostics(Diag::SelfTest(text)) => {
                if self.drive_mode() {
                    self.drive_note("copied", &text);
                } else {
                    sys::copy_text(&text);
                }
            }
            Effect::CheckUpdates { manual } => {
                self.spawn(move |b, p| {
                    let result = b.update_check();
                    if let crate::backend::UpdateCheck::Failed(e) = &result {
                        if manual {
                            eprintln!("vmmate: update check failed: {e}");
                        } else {
                            // an automatic check is silent in the UI (model::update_checked); its
                            // failure goes to the log only
                            eprintln!(
                                "vmmate: automatic update check failed (retrying later): {e}"
                            );
                        }
                    }
                    p.model(Msg::UpdateChecked { manual, result })
                });
            }
            // Drive mode answers "Later".
            Effect::OfferUpdate(text) if self.drive_mode() => self.drive_note("alert", &text),
            Effect::OfferUpdate(text) => {
                let (title, body) = copy::split_alert(&text);
                let i = sys::alert(
                    mtm,
                    title,
                    body,
                    &[copy::UPDATE_INSTALL, copy::UPDATE_LATER],
                    false,
                    false,
                    None,
                );
                if i == 0 {
                    return vec![Msg::Act(Action::InstallUpdate)];
                }
            }
            // Drive mode answers "Later".
            Effect::OfferRenewal(text) if self.drive_mode() => self.drive_note("alert", &text),
            Effect::OfferRenewal(text) => {
                let (title, body) = copy::split_alert(&text);
                let i = sys::alert(
                    mtm,
                    title,
                    body,
                    &[copy::UPDATE_RENEW, copy::LICENCE_ENTER, copy::UPDATE_LATER],
                    false,
                    false,
                    None,
                );
                match i {
                    0 => return vec![Msg::Act(Action::LicenceRenew)],
                    1 => return vec![Msg::Act(Action::LicenceWindow)],
                    _ => {}
                }
            }
            Effect::InstallUpdate { force_stop } => {
                self.spawn(move |b, p| {
                    let r = b.update_install(force_stop, &|st| p.model(Msg::UpdateProgress(st)));
                    if let Err(crate::backend::UpdateError::Failed(e)) = &r {
                        eprintln!("vmmate: update failed: {e}");
                    }
                    p.model(Msg::UpdateDone(r));
                });
            }
            Effect::ConfirmStopForUpdate => {
                let i = sys::alert(
                    mtm,
                    copy::UPDATE_APPS_OPEN_TITLE,
                    copy::UPDATE_APPS_OPEN_BODY,
                    &[copy::UPDATE_APPS_OPEN_OK, copy::CANCEL],
                    true,
                    false,
                    None,
                );
                if i == 0 {
                    return vec![Msg::UpdateStopConfirmed];
                }
            }
            Effect::Relaunch => {
                // The new version is in place and checked: hand over to the finisher (it waits
                // for this process to exit, opens the new app, rolls back if that never starts).
                match self.ivars().backend.update_relaunch() {
                    Ok(()) => self.terminate(),
                    Err(e) => {
                        eprintln!("vmmate-statusbar: relaunch: {e}");
                        return vec![Msg::RelaunchFailed];
                    }
                }
            }
            Effect::UpdateStartup => {
                // Production ran `update_startup()` synchronously in `run()` before
                // `Msg::Launched`, avoiding both a race with setup and a duplicate check.
            }
            Effect::UpdateBeat => {
                if !self.ivars().dev {
                    self.spawn(|b, _| b.update_beat());
                }
            }
            Effect::UpdateCommit => {
                if !self.ivars().dev {
                    self.spawn(|b, p| p.model(Msg::UpdateCommitted(b.update_commit())));
                }
            }
            Effect::UpdateFailed(reason) => {
                if !self.ivars().dev {
                    self.spawn(move |b, _| b.update_failed(&reason));
                }
            }
            Effect::UpdateRecover => {
                // Production already attempted `update_recover()` in `run()` before UI setup;
                // never execute recovery while UI setup is running and never retry-loop if
                // postponed.
            }
            Effect::OpenWithVmmate { .. } if self.ivars().dev || self.drive_mode() => {}
            Effect::OpenWithVmmate { by_person } => {
                // never on top of a question of our own: the next message tries again
                if !by_person
                    && NSApplication::sharedApplication(mtm)
                        .modalWindow()
                        .is_some()
                {
                    self.with(|s| s.app.open_with_due = true);
                    return vec![];
                }
                // macOS answers when the person has: beside everything else
                self.spawn(move |b, p| {
                    use crate::open_with::{Asking, Outcome};
                    static ASKING: Asking = Asking::new();
                    let r = objc2::rc::autoreleasepool(|_| {
                        ASKING.make_default(&sys::OpenWith::new(&b.home()), by_person)
                    });
                    match r {
                        Outcome::StillAsking if by_person => p.model(Msg::OpenWithAsking),
                        Outcome::Done(Some(true)) if by_person => p.model(Msg::OpensWindowsFiles),
                        _ => {}
                    }
                });
            }
            Effect::AddToPath => {
                // (plain text, the technical reason if any)
                let (text, details) = if self.ivars().dev {
                    ("Dev mode: nothing was linked.".to_string(), None)
                } else {
                    let cli = self.ivars().backend.cli_path();
                    let mut dirs = vec![PathBuf::from("/usr/local/bin")];
                    let home = crate::cli::user_home();
                    if let Some(h) = &home {
                        dirs.push(h.join(".local/bin"));
                    }
                    match crate::data::link_on_path(&cli, &dirs) {
                        // ~/.local/bin is not on macOS's default PATH: ~/.zprofile gets one
                        // marked line.
                        Ok(l) => match home.as_deref() {
                            Some(h) if l.starts_with(h.join(".local/bin")) => {
                                match crate::apps::add_path_line(h) {
                                    Ok(added) => {
                                        (copy::path_added(&l.to_string_lossy(), added), None)
                                    }
                                    Err(e) => (copy::PATH_FAILED.to_string(), Some(e)),
                                }
                            }
                            _ => (copy::path_added(&l.to_string_lossy(), false), None),
                        },
                        Err(e) => (copy::PATH_FAILED.to_string(), Some(e)),
                    }
                };
                if self.drive_mode() {
                    let d = details
                        .map(|d| format!("\n{}: {d}", copy::DETAILS))
                        .unwrap_or_default();
                    self.drive_note("alert", &format!("{}\n{text}{d}", copy::TERMINAL_TITLE));
                } else if let Some(d) = details {
                    sys::alert_details(mtm, copy::TERMINAL_TITLE, &text, &d, false, self.as_ref());
                } else {
                    sys::alert(
                        mtm,
                        copy::TERMINAL_TITLE,
                        &text,
                        &["OK"],
                        false,
                        false,
                        None,
                    );
                }
            }
            Effect::OpenSettings if self.drive_mode() => {
                self.drive_note("settings", copy::SETTINGS_TITLE);
            }
            Effect::OpenSettings => self.open_settings(),
            // Drive mode: the About text, nothing changed ("Done").
            Effect::ShowAbout if self.drive_mode() => self.drive_note("about", &about_text()),
            Effect::ShowAbout => self.about(),
            Effect::ConfirmRemoveData => {
                self.spawn(|b, p| p.send(Event::ConfirmRemove(crate::data::dir_size(&b.home()))));
            }
            Effect::RemoveData => {
                // Acquire the exclusive Remove Data lease before ANY destructive step (login
                // item, stopping apps, launchers, PATH links, home deletion) and move the guard
                // to the worker so it stays held continuously without self-reacquiring.
                let user = crate::cli::user_home();
                let home = self.ivars().backend.home();
                let guard = match crate::data::begin_remove_home(&home, user.as_deref()) {
                    Ok(g) => g,
                    Err(e) => return vec![Msg::DataRemoved(Err(e))],
                };
                let apps = self.with(|s| s.app.apps.clone());
                let dev = self.ivars().dev;
                // The login item goes too (SMAppService; nothing to do when it is off).
                if !dev
                    && !self.drive_mode()
                    && sys::login_item_enabled()
                    && let Err(e) = sys::set_login_item(false)
                {
                    eprintln!("vmmate-statusbar: login item: {e}");
                }
                self.spawn(move |b, p| {
                    // The apps stop first; their launchers and the PATH line go with the data.
                    if let Some(live) = b.unstopped_envs() {
                        for a in apps.iter().filter(|a| live.contains(&a.env)) {
                            let _ = b.stop_app(a, true);
                        }
                    }
                    if !dev && let Some(h) = &user {
                        crate::apps::remove_all_launchers(h);
                        let _ = crate::apps::remove_path_line(h);
                        // the `vmmate` links "Add vmmate to PATH" made (ours only)
                        crate::data::remove_path_links(&[
                            PathBuf::from("/usr/local/bin"),
                            h.join(".local/bin"),
                        ]);
                    }
                    let lease = guard.home_lease();
                    let r = crate::data::finish_remove_home(guard);
                    p.send(Event::Removed(r, lease));
                });
            }
            Effect::LoadApps => {
                let started = START_NANOS.get_or_init(now_nanos).to_owned();
                self.spawn(move |b, p| {
                    // Staged copies an interrupted install left (older than this app's start).
                    crate::apps::sweep_staged_before(&b.home(), started);
                    p.model(Msg::SourcesLoaded(crate::apps::load_sources(&b.home())));
                    p.model(Msg::AppsLoaded(crate::apps::load(&b.home())))
                });
            }
            Effect::SaveApps => {
                // Off the main thread (an fsync can take a while); numbered so a late, older
                // save never overwrites a newer one.
                let (apps, sources) = self.with(|s| s.app.lists());
                let n = crate::apps::next_save();
                self.spawn(move |b, _| {
                    if let Err(e) = crate::apps::save_with_sources(&b.home(), &apps, &sources, n) {
                        eprintln!("vmmate-statusbar: saving the app list: {e}");
                    }
                });
            }
            Effect::PickInstaller if self.drive_mode() => {
                self.drive_note("alert", "open panel (drive mode: use install:<file>)");
            }
            Effect::PickInstaller => {
                if let Some(p) = sys::pick_installer(mtm) {
                    return vec![Msg::InstallFile(p)];
                }
            }
            Effect::OpenedNotice(t) => {
                let free = NSApplication::sharedApplication(mtm)
                    .modalWindow()
                    .is_none();
                if self.drive_mode() {
                    self.drive_note("alert", &t);
                } else if free {
                    let (title, body) = copy::split_alert(&t);
                    sys::alert(mtm, title, body, &["OK"], false, false, None);
                } else {
                    return vec![Msg::OpenedNoticed { shown: false }];
                }
                return vec![Msg::OpenedNoticed { shown: true }];
            }
            Effect::AskOpened { file, .. } if self.drive_mode() => {
                self.drive_note(
                    "confirm",
                    &copy::opened_title(&crate::model::shown_name(&file.path)),
                );
                return vec![Msg::OpenedAnswer(file, OpenedAnswer::Cancel)];
            }
            Effect::AskOpened { file, more } => {
                // Never on top of another question: that one comes to the front first.
                if NSApplication::sharedApplication(mtm)
                    .modalWindow()
                    .is_some()
                {
                    sys::activate(mtm);
                    return vec![Msg::OpenedAnswer(file, OpenedAnswer::Later)];
                }
                let folder =
                    crate::model::shown_folder(&file.path, crate::cli::user_home().as_deref());
                let buttons = [copy::OPENED_OPEN, copy::CANCEL, copy::OPENED_CANCEL_ALL];
                let folder_on = self.with(|s| s.app.folder_question);
                let text = if folder_on {
                    copy::opened_text_folder(&folder, file.downloaded, more)
                } else {
                    copy::opened_text(&folder, file.downloaded, more)
                };
                let answer = sys::alert_click(
                    mtm,
                    &copy::opened_title(&crate::model::shown_name(&file.path)),
                    &text,
                    if more > 0 { &buttons } else { &buttons[..2] },
                );
                let answer = match answer {
                    Some(0) => OpenedAnswer::Open,
                    Some(2) => OpenedAnswer::CancelAll,
                    _ => OpenedAnswer::Cancel,
                };
                return vec![Msg::OpenedAnswer(file, answer)];
            }
            Effect::CheckWillRun { pick, path } => {
                // "Will it run?" before the install (this app reads only the file the person
                // picked, as staging does; nothing leaves the Mac; hashed up to 512 MiB). One
                // check at a time: a new one stops the last (its answer would be dropped anyway).
                let c = Cancel::new();
                let c2 = c.clone();
                if let Some(old) = self.with(|s| s.will_run_cancel.replace(c)) {
                    old.cancel();
                }
                self.spawn(move |_, p| {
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
                    p.model(Msg::InstallVerdict {
                        pick,
                        path,
                        will_run,
                    });
                });
            }
            Effect::CancelWillRun => {
                if let Some(c) = self.with(|s| s.will_run_cancel.take()) {
                    c.cancel();
                }
            }
            Effect::LookBeside { pick, path } => {
                let c = Cancel::new();
                let c2 = c.clone();
                if let Some(old) = self.with(|s| s.will_run_cancel.replace(c)) {
                    old.cancel();
                }
                self.spawn(move |b, p| {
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
                    p.model(Msg::BesideLooked { pick, path, beside });
                });
            }
            Effect::AskFolder { pick, file, beside } if self.drive_mode() => {
                let title = match &beside {
                    crate::apps::Beside::Folder(fp) => copy::folder_title(&fp.name),
                    crate::apps::Beside::Refused { name, .. } => copy::folder_refused_title(name),
                    crate::apps::Beside::Alone => copy::folder_title(&file),
                };
                self.drive_note("confirm", &title);
                return vec![Msg::FolderAnswer {
                    pick,
                    answer: crate::model::FolderAnswer::File,
                }];
            }
            Effect::AskFolder { pick, file, beside } => {
                // Never on top of another question: that one comes to the front first.
                if NSApplication::sharedApplication(mtm)
                    .modalWindow()
                    .is_some()
                {
                    sys::activate(mtm);
                    return vec![Msg::FolderAnswer {
                        pick,
                        answer: crate::model::FolderAnswer::Later,
                    }];
                }
                let answer = match &beside {
                    crate::apps::Beside::Folder(fp) => {
                        let buttons = [copy::FOLDER_COPY, copy::FOLDER_ONLY_FILE, copy::CANCEL];
                        let default = if fp.look.own { 0 } else { 1 };
                        match sys::alert_default(
                            mtm,
                            &copy::folder_title(&fp.name),
                            &copy::folder_text(&file, &fp.look),
                            &buttons,
                            default,
                            2,
                        ) {
                            Some(0) => crate::model::FolderAnswer::Folder,
                            Some(1) => crate::model::FolderAnswer::File,
                            _ => crate::model::FolderAnswer::Cancel,
                        }
                    }
                    crate::apps::Beside::Refused { name, why } => {
                        let buttons = [copy::FOLDER_ONLY_FILE, copy::CANCEL];
                        match sys::alert_default(
                            mtm,
                            &copy::folder_refused_title(name),
                            &copy::folder_refused_text(&file, why),
                            &buttons,
                            1,
                            1,
                        ) {
                            Some(0) => crate::model::FolderAnswer::File,
                            _ => crate::model::FolderAnswer::Cancel,
                        }
                    }
                    crate::apps::Beside::Alone => crate::model::FolderAnswer::File,
                };
                return vec![Msg::FolderAnswer { pick, answer }];
            }
            Effect::StartInstall(file) => {
                let c = Cancel::new();
                let c2 = c.clone();
                let (agreed, folder_pick) = self.with(|s| {
                    let agreed = s.app.opened_agreed.take().filter(|f| f.path == file);
                    let folder_pick = s
                        .app
                        .install
                        .as_ref()
                        .filter(|i| i.path == file)
                        .and_then(|i| i.folder.clone());
                    (agreed, folder_pick)
                });
                let h = self.spawn(move |b, p| {
                    // The person's pick is copied by this app (the one they picked it in), so
                    // the controller reads only vmmate's own folder: no privacy prompt.
                    // A file opened from the Finder is installed only as it was when the person
                    // said Open; a changed one is asked about again.
                    use crate::apps::NotStaged;
                    use crate::backend::InstallError;
                    let staged = if let Some(fp) = folder_pick.as_ref() {
                        match crate::apps::stage_agreed_folder(
                            &b.home(),
                            &file,
                            agreed.as_ref(),
                            fp,
                            &|| c2.is_cancelled(),
                        ) {
                            Ok(Some(v)) => Ok(v),
                            Ok(None) => {
                                return p.model(Msg::InstallDone(Err(InstallError::Cancelled)));
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        crate::apps::stage_agreed(&b.home(), &file, agreed.as_ref())
                    };
                    let r = match staged {
                        Ok((staged, from)) => {
                            let r = b.install_app(
                                &staged,
                                folder_pick.is_some(),
                                &|ev| p.model(Msg::Install(ev)),
                                &c2,
                            );
                            crate::apps::unstage(&staged);
                            if let Some(f) = from {
                                p.model(Msg::InstalledFrom(f));
                            }
                            r
                        }
                        Err(NotStaged::Changed(Some(f))) => {
                            p.model(Msg::InstallDone(Err(InstallError::Cancelled)));
                            return p.model(Msg::FilesOpened {
                                files: vec![f],
                                other: 0,
                            });
                        }
                        Err(NotStaged::Changed(None)) => Err(InstallError::Other(
                            copy::opened_gone(&crate::model::shown_name(&file)),
                        )),
                        Err(NotStaged::Failed(e)) => Err(InstallError::Other(e)),
                    };
                    p.model(Msg::InstallDone(r));
                });
                self.with(|s| {
                    s.install_cancel = Some(c);
                    s.install_worker = Some(h);
                });
            }
            Effect::StartStore(store) => {
                let c = Cancel::new();
                let c2 = c.clone();
                let h = self.spawn(move |b, p| {
                    let r = b.add_store(&store, &|ev| p.model(Msg::Install(ev)), &c2);
                    p.model(Msg::InstallDone(r));
                });
                self.with(|s| {
                    s.install_cancel = Some(c);
                    s.install_worker = Some(h);
                });
            }
            Effect::CancelInstall => {
                if let Some(c) = self.with(|s| s.install_cancel.clone()) {
                    c.cancel();
                }
            }
            Effect::ConfirmQuitInstall => {
                let i = sys::alert(
                    mtm,
                    copy::QUIT_INSTALL,
                    copy::QUIT_INSTALL_BODY,
                    &[copy::QUIT_INSTALL_OK, copy::CANCEL],
                    true,
                    true,
                    None,
                );
                if i == 0 {
                    return vec![Msg::QuitConfirmed];
                }
            }
            Effect::OpenApp(a) => {
                let (mut skipped, nvidia_pref) = self.with(|s| {
                    (
                        s.app.consent_skipped.clone(),
                        s.app.prefs.nvidia_ident.is_some(),
                    )
                });
                if self.with(|s| s.app.directx_skipped.contains(&a.id)) {
                    skipped.insert(vmmate_store::consent::Component::DirectX);
                }
                self.spawn(move |b, p| {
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
                            p.model(Msg::ConsentNeeded {
                                component,
                                app: Some(a.id.clone()),
                            });
                        }
                        crate::model::OpenDecision::NeedDlss { lacks, notes } => {
                            p.model(Msg::DlssNeeded {
                                id: a.id.clone(),
                                lacks,
                                notes,
                            });
                        }
                        crate::model::OpenDecision::Proceed { lacks, notes } => {
                            for component in lacks {
                                p.model(Msg::AppLacks {
                                    id: a.id.clone(),
                                    component,
                                });
                            }
                            for runtime in notes {
                                p.model(Msg::AppRuntime {
                                    id: a.id.clone(),
                                    runtime,
                                });
                            }
                            let result = b.open_app(&a).map(AppOpDone::Opened);
                            p.model(Msg::AppDone {
                                id: a.id.clone(),
                                op: AppOp::Open,
                                result,
                            });
                        }
                    }
                });
            }
            Effect::LaunchApp(a) => {
                self.spawn(move |b, p| {
                    let result = b.open_app(&a).map(AppOpDone::Opened);
                    p.model(Msg::AppDone {
                        id: a.id.clone(),
                        op: AppOp::Open,
                        result,
                    });
                });
            }
            Effect::ShowApp(ref a) | Effect::FindApp { app: ref a, .. } => {
                let first = matches!(e, Effect::ShowApp(_));
                let later = matches!(e, Effect::FindApp { forward: true, .. });
                let a = a.clone();
                // one call per app at a time, about one a second (notifications coalesce)
                let gate = crate::apps::forward_gate();
                let go = gate.lock().is_ok_and(|mut g| {
                    if first {
                        g.begin(&a.id, std::time::Instant::now())
                    } else {
                        g.look(&a.id)
                    }
                });
                if go {
                    self.spawn(move |b, p| {
                        struct End<'a>(&'a str);
                        impl Drop for End<'_> {
                            fn drop(&mut self) {
                                if let Ok(mut g) = crate::apps::forward_gate().lock() {
                                    g.end(self.0);
                                }
                            }
                        }
                        let _end = End(&a.id);
                        let (shown, front) = Shown::seen(b.app_window(&a), first, later);
                        if let Some(pid) = front {
                            p.send(Event::Activate(pid));
                        }
                        p.model(Msg::AppShown(a.id.clone(), shown));
                    });
                }
            }
            Effect::CancelOpen(a) => {
                self.spawn(move |b, p| {
                    if !b.cancel_open(&a) {
                        std::thread::sleep(crate::model::CANCEL_OPEN_RETRY);
                        p.model(Msg::CancelOpenMissed(a.id.clone()));
                    }
                });
            }
            Effect::StopApp { app, force } => {
                self.spawn(move |b, p| {
                    let result = b.stop_app(&app, force).map(AppOpDone::Stopped);
                    p.model(Msg::AppDone {
                        id: app.id.clone(),
                        op: if force { AppOp::ForceStop } else { AppOp::Stop },
                        result,
                    });
                });
            }
            Effect::ConfirmRemoveApp { app, also } => {
                // Drive mode: the question is recorded and answered "Remove".
                if self.drive_mode() {
                    self.drive_note(
                        "alert",
                        &format!(
                            "{}\n{}",
                            copy::remove_app_title(&app.name),
                            copy::remove_app_body(&app.name, &also)
                        ),
                    );
                    return vec![Msg::RemoveAppConfirmed(app.id)];
                }
                let i = sys::alert(
                    mtm,
                    &copy::remove_app_title(&app.name),
                    &copy::remove_app_body(&app.name, &also),
                    &[copy::REMOVE_APP_OK, copy::CANCEL],
                    true,
                    true,
                    None,
                );
                if i == 0 {
                    return vec![Msg::RemoveAppConfirmed(app.id)];
                }
            }
            Effect::RemoveApp(group) => {
                let user = crate::cli::user_home();
                self.spawn(move |b, p| {
                    let Some(first) = group.first() else { return };
                    let result = b.remove_app(first).map(|()| {
                        crate::apps::forget_record(&b.home(), &first.env);
                        for a in &group {
                            if let (Some(l), Some(h)) = (&a.launcher, &user) {
                                crate::apps::remove_launcher(l, h, None);
                            }
                            if let Some(i) = &a.icon
                                && i.starts_with(b.home().join("apps"))
                            {
                                let _ = std::fs::remove_file(i);
                            }
                        }
                        AppOpDone::Removed
                    });
                    p.model(Msg::AppDone {
                        id: first.id.clone(),
                        op: AppOp::Remove,
                        result,
                    });
                });
            }
            Effect::MakeLauncher(a) => {
                let dev = self.ivars().dev;
                self.spawn(move |b, p| {
                    // Dev mode makes it in its private home, not in ~/Applications.
                    let user = if dev {
                        Some(b.home())
                    } else {
                        crate::cli::user_home()
                    };
                    let result = match user {
                        Some(h) => crate::apps::make_launcher(&a, &b.cli_path(), &b.home(), &h)
                            .map(AppOpDone::Launcher),
                        None => Err("no home folder".into()),
                    };
                    p.model(Msg::AppDone {
                        id: a.id.clone(),
                        op: AppOp::AddLauncher,
                        result,
                    });
                });
            }
            Effect::ConfirmForceQuit(app) => {
                // Drive mode: the question is recorded and answered "Force Quit".
                if self.drive_mode() {
                    self.drive_note(
                        "alert",
                        &format!(
                            "{}\n{}",
                            copy::force_quit_title(&app.name),
                            copy::FORCE_QUIT_BODY
                        ),
                    );
                    return vec![Msg::ForceQuitConfirmed(app.id)];
                }
                let i = sys::alert(
                    mtm,
                    &copy::force_quit_title(&app.name),
                    copy::FORCE_QUIT_BODY,
                    &[copy::APP_FORCE_STOP, copy::CANCEL],
                    true,
                    true,
                    None,
                );
                if i == 0 {
                    return vec![Msg::ForceQuitConfirmed(app.id)];
                }
            }
            Effect::OpenPath(path) => {
                // LaunchServices, as a double-click in Finder or a Dock click.
                self.spawn(move |_, _| {
                    let _ = std::process::Command::new("/usr/bin/open")
                        .arg(&path)
                        .stdin(std::process::Stdio::null())
                        .status();
                });
            }
            Effect::PollRunning => {
                self.spawn(|b, p| {
                    let (running, background) = b.poll_envs();
                    p.model(Msg::Running(running));
                    p.model(Msg::Background(background));
                });
            }
            Effect::PollBaseRefresh => {
                self.spawn(|b, p| p.model(Msg::BaseRefresh(b.base_refresh())));
            }
            Effect::DiagPreview => {
                self.spawn(|b, p| p.model(Msg::DiagPreviewed(b.diag_preview())));
            }
            Effect::ConfirmDiagSave(prev) => {
                let text = copy::diag_preview(&prev.listing);
                // Drive mode: the preview is recorded and answered "Save".
                if self.drive_mode() {
                    self.drive_note("diag-preview", &format!("{text}\n{}", prev.text));
                    return vec![Msg::DiagSaveConfirmed];
                }
                let details = diag_details(&prev.text);
                let i = sys::alert_details_buttons(
                    mtm,
                    copy::DIAG_TITLE,
                    &text,
                    &details,
                    &[copy::DIAG_SAVE, copy::CANCEL],
                    self.as_ref(),
                );
                return vec![if i == 0 {
                    Msg::DiagSaveConfirmed
                } else {
                    Msg::DiagCancelled
                }];
            }
            Effect::DiagSave => {
                self.spawn(|b, p| p.model(Msg::DiagSaved(b.diag_save())));
            }
            Effect::ScanStoreGames => {
                self.spawn(|b, p| p.model(Msg::StoreGames(b.store_games())));
            }
            Effect::MakeStoreLaunchers(apps) => {
                let dev = self.ivars().dev;
                self.spawn(move |b, p| {
                    // Dev mode makes them in its private home, not in ~/Applications.
                    let user = if dev {
                        Some(b.home())
                    } else {
                        crate::cli::user_home()
                    };
                    let made = apps
                        .iter()
                        .map(|a| {
                            let r = match &user {
                                Some(h) => {
                                    crate::apps::make_launcher(a, &b.cli_path(), &b.home(), h)
                                }
                                None => Err("no home folder".into()),
                            };
                            (a.id.clone(), r)
                        })
                        .collect();
                    p.model(Msg::StoreLaunchers(made));
                });
            }
            Effect::ForgetStoreApps(apps) => {
                let dev = self.ivars().dev;
                self.spawn(move |b, _| {
                    let user = if dev {
                        Some(b.home())
                    } else {
                        crate::cli::user_home()
                    };
                    for a in &apps {
                        crate::apps::forget_store_app(a, &b.home(), user.as_deref());
                    }
                });
            }
            Effect::MacSteam(op) => {
                // `vmmate macsteam sync` reads the launchers from the app list: saved first, in
                // order with the other saves
                let (apps, sources) = self.with(|s| s.app.lists());
                let n = crate::apps::next_save();
                self.spawn(move |b, p| {
                    if op != crate::model::MacSteamOp::Status
                        && let Err(e) =
                            crate::apps::save_with_sources(&b.home(), &apps, &sources, n)
                    {
                        eprintln!("vmmate-statusbar: saving the app list: {e}");
                    }
                    let result = b.mac_steam(op.args());
                    p.model(Msg::MacSteamDone { op, result });
                });
            }
            Effect::AlertDetails { text, details, .. } if self.drive_mode() => {
                self.drive_note("alert", &format!("{text}\n{}: {details}", copy::DETAILS));
            }
            Effect::AlertDetails {
                text,
                details,
                report,
            } => {
                let (title, body) = copy::split_alert(&text);
                if sys::alert_details(mtm, title, body, &details, report.is_some(), self.as_ref())
                    && let Some(name) = report
                {
                    return vec![Msg::ReportApp(name)];
                }
            }
            Effect::ReportProblem(app) if self.drive_mode() => {
                self.drive_note("report", app.as_deref().unwrap_or(""));
            }
            Effect::ReportProblem(app) => {
                let app = app.and_then(|a| {
                    crate::report::people().and_then(|p| crate::report::public_name(&a, &p))
                });
                let i = sys::alert(
                    mtm,
                    &copy::report_title(app.as_deref()),
                    &copy::report_body(app.as_deref()),
                    &[copy::REPORT_OPEN, copy::CANCEL],
                    false,
                    false,
                    None,
                );
                if i == 0 {
                    self.spawn(move |_, _| {
                        open_url(&crate::report::url(
                            &vmmate_update::version::current_short_or(env!("CARGO_PKG_VERSION")),
                            &crate::report::this_mac(),
                            app.as_deref(),
                        ));
                    });
                }
            }
            Effect::Alert(t) if self.drive_mode() => self.drive_note("alert", &t),
            Effect::Alert(t) => {
                let (title, body) = copy::split_alert(&t);
                sys::alert(mtm, title, body, &["OK"], false, false, None);
            }
            Effect::Terminate => self.terminate(),
            Effect::Announce(t) => sys::announce(mtm, &t),
            // Drive mode is a test harness (packaging's clean-Mac simulation runs it on the
            // signing Mac): posting would ask macOS for notification permission there, so the
            // notification is printed instead.
            Effect::Notify(t) if self.drive_mode() => {
                eprintln!("vmmate-statusbar: notification (drive mode, not posted): {t}");
            }
            Effect::Notify(t) => sys::notify(&t),
            Effect::RemindOfTrial(days) if self.drive_mode() => {
                return self.perform(Effect::Notify(copy::licence_notice(days)));
            }
            Effect::RemindOfTrial(days) => {
                sys::remind_of_trial(self.ivars().backend.home(), copy::licence_notice(days));
            }
            Effect::FetchCrashNotice(env) => {
                let _ = self.spawn(move |b, p| {
                    let notice = b.crash_notice(&env);
                    p.send(Event::Model(Msg::CrashNotice { env, notice }));
                });
            }
            Effect::NotifyCrash { text, .. } if self.drive_mode() => {
                eprintln!("vmmate-statusbar: notification (drive mode, not posted): {text}");
            }
            Effect::NotifyCrash { run, text } => {
                sys::notify_as(&format!("vmmate.crash.{run}"), &text)
            }
            Effect::SavePrefs => self.with(|s| s.defaults.save(&s.app.prefs)),
            Effect::ClearPrefs => self.with(|s| s.defaults.clear()),
            Effect::SetNetworkDefault(on) => {
                if self.ivars().dev {
                    return vec![Msg::NetworkDone];
                }
                self.spawn(move |b, p| match b.set_network_default(on) {
                    Ok(()) => p.send(Event::Model(Msg::NetworkDone)),
                    Err(error) => {
                        eprintln!("vmmate-statusbar: network default: {error}");
                        p.send(Event::Model(Msg::NetworkFailed { on, error }));
                    }
                });
            }
            Effect::SetNvidiaIdent { mode, previous }
                if self.drive_mode() && !self.ivars().backend.scripted_answers() =>
            {
                return vec![Msg::NvidiaFailed { mode, previous }];
            }
            Effect::ReadNetworkDefault if !self.ivars().dev => {
                let on = crate::prefs::network_from_home(&self.ivars().backend.home());
                return vec![Msg::NetworkRead(on)];
            }
            Effect::ReadNetworkDefault => {}
            Effect::SetNvidiaIdent { .. } if self.ivars().dev => return vec![Msg::NvidiaDone],
            Effect::SetNvidiaIdent { mode, previous } => {
                self.spawn(move |b, p| match b.set_nvidia_ident(mode) {
                    Ok(()) => p.send(Event::Model(Msg::NvidiaDone)),
                    Err(e) => {
                        eprintln!("vmmate-statusbar: NVIDIA GPU for DLSS games: {e}");
                        p.send(Event::Model(Msg::NvidiaFailed { mode, previous }));
                    }
                });
            }
            // Read here, before menuNeedsUpdate builds the menu, so this open shows it: one
            // small file in the controller's home.
            Effect::ReadNvidia if !self.ivars().dev => {
                let mode = crate::prefs::nvidia_from_home(&self.ivars().backend.home());
                return vec![Msg::NvidiaRead(mode)];
            }
            Effect::ReadNvidia => {}
            Effect::OpenWindow => self.open_window(),
            Effect::FetchAgentRequests => {
                self.spawn(|b, p| {
                    let r = b.agent_requests();
                    if let Err(e) = &r {
                        eprintln!("vmmate-statusbar: agent requests: {e}");
                    }
                    p.model(Msg::AgentRequestsFetched(r));
                });
            }
            Effect::AskAgentRequest(req) => {
                let Some(prompt) = crate::agentask::prompt_for(&req) else {
                    return vec![Msg::AgentRequestDecision {
                        id: req.id,
                        decision: crate::agentask::Decision::Closed,
                    }];
                };
                if self.drive_mode() {
                    self.drive_note(
                        "agent-request",
                        &format!("{}\n{}", prompt.title, prompt.body),
                    );
                    return vec![Msg::AgentRequestDecision {
                        id: req.id,
                        decision: crate::agentask::Decision::Closed,
                    }];
                }
                let decision = match sys::alert_choice(
                    mtm,
                    &prompt.title,
                    &prompt.body,
                    &[crate::agentask::BTN_DONT_ALLOW, crate::agentask::BTN_ALLOW],
                    false,
                    true,
                ) {
                    Some(0) => crate::agentask::Decision::Deny,
                    Some(1) => crate::agentask::Decision::Allow,
                    _ => crate::agentask::Decision::Closed,
                };
                return vec![Msg::AgentRequestDecision {
                    id: req.id,
                    decision,
                }];
            }
            Effect::AnswerAgentRequest { id, allow } => {
                self.spawn(move |b, p| {
                    let result = b.answer_agent_request(&id, allow);
                    p.model(Msg::AgentRequestAnswered { id, result });
                });
            }
            Effect::FetchAgentInternet => {
                self.spawn(|b, p| {
                    let r = b.agent_internet_status();
                    if let Err(e) = &r {
                        eprintln!("vmmate-statusbar: agent internet status: {e}");
                    }
                    p.model(Msg::AgentInternetLoaded(r));
                });
            }
            Effect::ConfirmAgentInternetOn => {
                if self.drive_mode() {
                    self.drive_note(
                        "alert",
                        &format!(
                            "{}\n{}",
                            crate::agentask::AGENT_INTERNET_CONFIRM_TITLE,
                            crate::agentask::AGENT_INTERNET_CONFIRM_BODY
                        ),
                    );
                    return drive_confirm_agent_internet(self.ivars().dev);
                }
                let choice = sys::alert_choice(
                    mtm,
                    crate::agentask::AGENT_INTERNET_CONFIRM_TITLE,
                    crate::agentask::AGENT_INTERNET_CONFIRM_BODY,
                    &[crate::agentask::BTN_CANCEL, crate::agentask::BTN_TURN_ON],
                    false,
                    true,
                );
                if choice == Some(1) {
                    return vec![Msg::AgentInternetOnConfirmed];
                }
            }
            Effect::SetAgentInternet(on) => {
                self.spawn(move |b, p| {
                    let r = b.set_agent_internet(on);
                    if let Err(e) = &r {
                        eprintln!("vmmate-statusbar: agent internet: {e}");
                    }
                    p.model(Msg::AgentInternetChanged(r));
                });
            }
            Effect::ReadConsent => {
                let home = self.ivars().backend.home();
                return vec![
                    Msg::ConsentRead(vmmate_store::consent::answers(&home)),
                    Msg::DirectXGamesRead(vmmate_store::dxgames::not_now(&home)),
                ];
            }
            Effect::AskConsent(c) if self.drive_mode() => {
                self.drive_note("consent-skipped", c.id());
                return vec![Msg::ConsentSkipped(c)];
            }
            Effect::AskConsent(_) => {}
            Effect::RecordConsent { component, answer }
                if self.drive_mode()
                    && (answer == vmmate_store::consent::Answer::Agreed
                        || !self.ivars().backend.scripted_answers()) =>
            {
                let msg = if answer == vmmate_store::consent::Answer::Agreed {
                    "scripted runs cannot agree to licence terms"
                } else {
                    "scripted runs cannot answer for the person"
                };
                return vec![Msg::ConsentRecorded {
                    component,
                    result: Err(msg.into()),
                }];
            }
            Effect::RecordConsent { component, answer } => {
                let at_ms = (now_nanos() / 1_000_000) as u64;
                let result = vmmate_store::consent::record(
                    &self.ivars().backend.home(),
                    component,
                    answer,
                    at_ms,
                )
                .map(|()| answer)
                .map_err(|e| e.to_string());
                if let (vmmate_store::consent::Answer::NotNow, Err(e)) = (answer, &result) {
                    eprintln!("vmmate-statusbar: Not Now was not saved: {e}");
                    return vec![Msg::ConsentSkipped(component)];
                }
                return vec![Msg::ConsentRecorded { component, result }];
            }
            Effect::RecordDirectXNotNow(_)
                if self.drive_mode() && !self.ivars().backend.scripted_answers() =>
            {
                return vec![Msg::ConsentRecorded {
                    component: vmmate_store::consent::Component::DirectX,
                    result: Err("scripted runs cannot answer for the person".into()),
                }];
            }
            Effect::RecordDirectXNotNow(games) => {
                return vec![crate::model::directx_not_now_saved(
                    vmmate_store::dxgames::record_not_now(&self.ivars().backend.home(), &games),
                )];
            }
            Effect::BuildVcLayer => {
                self.spawn(|b, _| b.build_vc_layer());
            }
            Effect::OpenUrl(url) if self.drive_mode() => self.drive_note("url", url),
            Effect::OpenUrl(url) => {
                self.spawn(move |_, _| open_url(url));
            }
            Effect::ReadDlss => {
                let home = self.ivars().backend.home();
                return vec![Msg::DlssRead {
                    answers: vmmate_store::dlssask::answers(&home),
                    seen: vmmate_store::dlssask::seen(&home),
                }];
            }
            Effect::TakePendingAsks
                if self.drive_mode() && !self.ivars().backend.scripted_answers() => {}
            Effect::TakePendingAsks => {
                let home = self.ivars().backend.home();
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
                    if !self.ivars().dev && self.with(|s| s.app.nvidia_sets == 0) {
                        msgs.push(Msg::NvidiaRead(crate::prefs::nvidia_from_home(&home)));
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
            } if self.drive_mode() && !self.ivars().backend.scripted_answers() => {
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
                let result =
                    vmmate_store::dlssask::set(&self.ivars().backend.home(), &env, &exe, answer)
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
                let home = self.ivars().backend.home();
                return vec![Msg::LicenceRead(vmmate_key::current(
                    vmmate_key::on(),
                    &home,
                ))];
            }
            Effect::EnterLicence(_)
                if self.drive_mode() && !self.ivars().backend.scripted_answers() =>
            {
                return vec![Msg::LicenceEntered(Err(
                    crate::model::LicenceProblem::NotSaved,
                ))];
            }
            Effect::EnterLicence(text) => {
                let home = self.ivars().backend.home();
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
        }
        vec![]
    }

    fn terminate(&self) {
        self.ivars().closing_window.set(true);
        self.ivars()
            .update_beat_active
            .store(false, Ordering::Release);
        // An app install in progress destroys its environment before the app exits.
        let (cancel, worker) = self.with(|s| {
            if let Some(t) = s.update_beat_timer.take() {
                t.invalidate();
            }
            (s.install_cancel.take(), s.install_worker.take())
        });
        if let Some(h) = worker.filter(|h| !h.is_finished()) {
            if let Some(c) = cancel {
                c.cancel();
            }
            let t0 = Instant::now();
            while !h.is_finished() && t0.elapsed() < TERMINATE_WAIT {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        if self.ivars().dev {
            let _ = std::fs::remove_dir_all(self.ivars().backend.home());
        }
        NSApplication::sharedApplication(self.mtm()).terminate(None);
    }

    fn about(&self) {
        let mtm = self.mtm();
        let opts = about_options();
        sys::activate(mtm);
        // SAFETY: `about_options()` populates documented NSAboutPanelOptionKey keys with objects
        // of their documented AppKit/Foundation types.
        unsafe {
            NSApplication::sharedApplication(mtm).orderFrontStandardAboutPanelWithOptions(&opts);
        }
    }

    fn open_settings(&self) {
        let mtm = self.mtm();
        let target: &AnyObject = self.as_ref();
        let login_on = sys::login_item_enabled();
        let w = self.with(|s| {
            let groups = view::settings(&s.app, login_on);
            if let Some((w, ui)) = &s.settings_window {
                ui.update(&groups);
                settings::fit_height(w, ui.fitting_height());
                w.clone()
            } else {
                let (w, ui) = settings::create_settings_window(mtm, target, &groups);
                let w2 = w.clone();
                s.settings_window = Some((w, ui));
                w2
            }
        });
        sys::activate(mtm);
        w.makeKeyAndOrderFront(None);
    }

    /// The person opened VMMate while it runs.
    fn opened_again(&self) {
        // A question on screen only comes to the front.
        if NSApplication::sharedApplication(self.mtm())
            .modalWindow()
            .is_some()
        {
            sys::activate(self.mtm());
        } else {
            self.post().model(Msg::Reopened);
        }
    }

    fn opened_from_finder(&self, files: Vec<PathBuf>) {
        if self.ivars().shell.try_borrow().is_ok_and(|s| s.is_none()) {
            self.ivars().opened_early.borrow_mut().extend(files);
        } else {
            self.open_files(files);
        }
    }

    /// Look at files opened from the Finder off the main thread (a network disk can hang).
    fn open_files(&self, files: Vec<PathBuf>) {
        if files.is_empty() {
            return;
        }
        self.spawn(move |_, p| {
            let sent = files.len();
            let files: Vec<_> = files
                .iter()
                .filter_map(|f| crate::apps::opened_file(f))
                .collect();
            let other = sent - files.len();
            p.model(Msg::FilesOpened { files, other });
        });
    }

    fn drop_file(&self, info: &AnyObject) -> bool {
        match dropped_file(info) {
            // An installer or program dropped on the icon or the window: install it.
            Some(p) => {
                self.dispatch(Msg::InstallFile(p));
                true
            }
            None => false,
        }
    }

    fn dev_state(&self, i: usize) {
        let states = crate::fixtures::states();
        let Some((_, mut a)) = states.into_iter().nth(i) else {
            return;
        };
        let now = self.now_ms();
        self.with(|s| {
            a.prefs = s.app.prefs.clone();
            a.sep = s.app.sep;
            a.mcp_command = s.app.mcp_command.clone();
            if a.recheck_at_ms.is_none() && matches!(a.setup, crate::model::Setup::Blocked(_)) {
                a.recheck_at_ms = Some(now + crate::model::RECHECK_MS);
            }
            a.now_ms = now;
            s.app = a;
        });
        self.open_window();
        self.render();
    }

    fn open_window(&self) {
        let mtm = self.mtm();
        let exists = self.with(|s| s.window.is_some());
        if !exists {
            let (w, ui) = create_task_window(mtm);
            w.setDelegate(Some(ProtocolObject::from_ref(self)));
            self.with(|s| s.window = Some((w, ui)));
        }
        self.render();
        sys::activate(mtm);
        if let Some(w) = self.with(|s| s.window.as_ref().map(|w| w.0.clone())) {
            w.makeKeyAndOrderFront(None);
        }
    }

    fn render(&self) {
        let mtm = self.mtm();
        let target: &AnyObject = self.as_ref();
        let search_delegate = ProtocolObject::from_ref(self);
        let text_delegate = ProtocolObject::from_ref(self);
        self.with(|s| {
            let icon = view::icon(&s.app);
            if s.icon != Some(icon) {
                if let Some(b) = s.status.button(mtm) {
                    b.setImage(Some(&icon::image(icon)));
                }
                s.icon = Some(icon);
            }
            if let Some(b) = s.status.button(mtm) {
                b.setToolTip(Some(&ns(&format!(
                    "VMMate — {}",
                    view::status_line(&s.app)
                ))));
            }
            if let Some((w, ui)) = &mut s.window {
                let screen = view::screen(&s.app);
                let t = render::Targets {
                    mtm,
                    target,
                    search_delegate,
                    text_delegate,
                    reduce_motion: sys::reduce_motion(),
                };
                ui.render(w, &screen, &t);
                fit_height(w, ui.fitting_height());
            }
            if let Some((w, sui)) = &s.settings_window
                && w.isVisible()
            {
                sui.update(&view::settings(&s.app, sys::login_item_enabled()));
                settings::fit_height(w, sui.fitting_height());
            }
        });
        self.schedule();
        self.drive_step();
    }

    /// Drive mode: a screenshot when the state changed, then the scripted user's next move.
    fn drive_step(&self) {
        let mut g = self.ivars().drive.borrow_mut();
        let Some(d) = g.as_mut() else { return };
        let (key, status, menu, png, msgs) = self.with(|s| {
            let key = crate::drive::state_key(&s.app);
            let png = if key != d.last {
                s.window.as_ref().and_then(|(w, _)| sys::window_png(w))
            } else {
                None
            };
            let mut menu = String::new();
            menu_text(&view::menu(&s.app), 0, &mut menu);
            (
                key,
                view::status_line(&s.app),
                menu,
                png,
                d.script.next(&s.app),
            )
        });
        if key != d.last {
            d.n += 1;
            if let Some(dir) = &d.shots {
                let stem = dir.join(format!("{:02}-{key}", d.n));
                if let Some(png) = png {
                    let _ = std::fs::write(stem.with_extension("png"), png);
                }
                let _ = std::fs::write(
                    stem.with_extension("txt"),
                    format!("{} ms\nmenu: {status}\n\n{menu}", self.now_ms()),
                );
            }
            d.last = key;
        }
        let finished = d.script.finished();
        drop(g);
        if !msgs.is_empty() {
            self.spawn(move |_, p| {
                // Let the window show the state first (a person's pace, and its shot).
                std::thread::sleep(Duration::from_millis(400));
                for m in msgs {
                    p.model(m);
                }
            });
        } else if finished {
            *self.ivars().drive.borrow_mut() = None;
            self.spawn(|_, p| {
                std::thread::sleep(Duration::from_millis(1500));
                p.model(Msg::QuitConfirmed);
            });
        }
    }

    /// Keep the dedicated tracking/modal update heartbeat timer armed iff a protocol-2 update
    /// is pending (not committing or failed). Scheduled only in `NSEventTrackingRunLoopMode` and
    /// `NSModalPanelRunLoopMode` so default-mode `NSTimer` (`tick:`) stays unchanged.
    fn sync_update_beat_timer(&self) {
        let (want, has_timer) = self.with(|s| {
            (
                !self.ivars().dev && s.app.update_heartbeat_active(),
                s.update_beat_timer.is_some(),
            )
        });
        self.ivars()
            .update_beat_active
            .store(want, Ordering::Release);
        if want && !has_timer {
            // SAFETY: `updateBeat:` exists on the delegate, which outlives the timer;
            // mainRunLoop and AppKit run-loop mode statics are valid on the main thread.
            let t = unsafe {
                let t = NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
                    crate::model::UPDATE_BEAT_MS as f64 / 1000.0,
                    self.as_ref(),
                    sel!(updateBeat:),
                    None,
                    true,
                );
                let rl = NSRunLoop::mainRunLoop();
                rl.addTimer_forMode(&t, NSEventTrackingRunLoopMode);
                rl.addTimer_forMode(&t, NSModalPanelRunLoopMode);
                t
            };
            self.with(|s| s.update_beat_timer = Some(t));
        } else if !want
            && has_timer
            && let Some(t) = self.with(|s| s.update_beat_timer.take())
        {
            t.invalidate();
        }
    }

    /// One-shot timer only while the model wants a wake-up.
    fn schedule(&self) {
        self.sync_update_beat_timer();
        let wake = self.with(|s| {
            if let Some(t) = s.timer.take() {
                t.invalidate();
            }
            s.app.next_wake()
        });
        if let Some(ms) = wake {
            // SAFETY: `tick:` exists on the delegate, which outlives the timer.
            let t = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    ms as f64 / 1000.0,
                    self.as_ref(),
                    sel!(tick:),
                    None,
                    false,
                )
            };
            self.with(|s| s.timer = Some(t));
        }
    }

    /// The 1B menu, built when it opens (no work while closed).
    fn build_menu(&self) {
        let mtm = self.mtm();
        let target: &AnyObject = self.as_ref();
        let dev = self.ivars().dev;
        self.with(|s| {
            s.menu.removeAllItems();
            for e in view::menu(&s.app) {
                s.menu.addItem(&menu_item(mtm, target, &e));
            }
            if dev {
                s.menu.addItem(&NSMenuItem::separatorItem(mtm));
                let dev_menu = NSMenu::new(mtm);
                dev_menu.setAutoenablesItems(false);
                for (i, (name, _)) in crate::fixtures::states().iter().enumerate() {
                    let it = item(mtm, target, name, sel!(onDev:), DEV_TAG + i as isize);
                    dev_menu.addItem(&it);
                }
                let top = item(mtm, target, "Dev: show state", sel!(onDev:), 0);
                top.setSubmenu(Some(&dev_menu));
                s.menu.addItem(&top);
            }
        });
    }
}

/// Create the task window and its `render::Ui` without ordering it on screen.
fn create_task_window(mtm: MainThreadMarker) -> (Retained<TaskWindow>, render::Ui) {
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(render::WINDOW_W, 240.0));
    let style =
        NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable;
    // SAFETY: designated initializer of NSWindow, inherited by TaskWindow.
    let w: Retained<TaskWindow> = unsafe {
        msg_send![TaskWindow::alloc(mtm), initWithContentRect: rect, styleMask: style, backing: NSBackingStoreType::Buffered, defer: false]
    };
    // SAFETY: we keep our own reference; AppKit must not release it on close.
    unsafe { w.setReleasedWhenClosed(false) };
    w.setTitle(&ns(copy::APP));
    w.setAutorecalculatesKeyViewLoop(true);
    // SAFETY: the static is a valid pasteboard type.
    w.registerForDraggedTypes(&NSArray::from_slice(&[unsafe { NSPasteboardTypeFileURL }]));
    w.center();
    let ui = render::Ui::new(&w, mtm);
    (w, ui)
}

/// Fit the task window's height to its content (the top edge stays put; above 640 pt the
/// `NSScrollView` scrolls). Its width is fixed.
fn fit_height(w: &NSWindow, content_h: f64) {
    let want = content_h.clamp(1.0, render::MAX_CONTENT_H).ceil();
    let content = w.contentRectForFrameRect(w.frame());
    if (content.size.height - want).abs() < 1.0 {
        return;
    }
    let mut c = content;
    c.origin.y += c.size.height - want;
    c.size.height = want;
    let f = w.frameRectForContentRect(c);
    w.setFrame_display(f, true);
}

fn item(
    mtm: MainThreadMarker,
    target: &AnyObject,
    title: &str,
    action: objc2::runtime::Sel,
    tag: isize,
) -> Retained<NSMenuItem> {
    // SAFETY: designated initializer; the action exists on the target (the delegate).
    let it = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns(title),
            Some(action),
            &ns(""),
        )
    };
    // SAFETY: the delegate outlives every menu item.
    unsafe { it.setTarget(Some(target)) };
    it.setTag(tag);
    it
}

/// The app a menu item was made for (`render::set_menu_app`).
fn menu_app(item: &NSMenuItem) -> Option<String> {
    item.representedObject()?
        .downcast::<NSString>()
        .ok()
        .map(|s| s.to_string())
}

fn menu_item(
    mtm: MainThreadMarker,
    target: &AnyObject,
    e: &view::MenuEntry,
) -> Retained<NSMenuItem> {
    if e.id == MenuId::Separator {
        return NSMenuItem::separatorItem(mtm);
    }
    if e.section_header {
        return NSMenuItem::sectionHeaderWithTitle(&ns(&e.title), mtm);
    }
    let it = item(mtm, target, &e.title, sel!(onMenu:), e.id.tag());
    it.setEnabled(e.enabled);
    if let Some(id) = &e.app {
        render::set_menu_app(&it, id);
    }
    if let Some(key) = e.key_equivalent {
        it.setKeyEquivalent(&ns(key));
    }
    if e.checked {
        // NSControlStateValueOn
        it.setState(1);
    }
    if let Some(p) = &e.icon {
        it.setImage(Some(&render::app_image(Some(p), 16.0)));
    } else if matches!(e.id, MenuId::App(_)) {
        it.setImage(Some(&render::app_image(None, 16.0)));
    }
    if matches!(e.id, MenuId::App(_)) {
        // macOS 27 hides menu images unless the item asks for its own (NSMenuItem.h).
        // SAFETY: a plain NSInteger setter, checked with respondsToSelector first.
        unsafe {
            let ok: bool = msg_send![&*it, respondsToSelector: sel!(setPreferredImageVisibility:)];
            if ok {
                const VISIBLE: isize = 1;
                let _: () = msg_send![&*it, setPreferredImageVisibility: VISIBLE];
            }
        }
    }
    if let Some(a) = &e.a11y {
        // SAFETY: plain setter; checked with respondsToSelector first.
        unsafe {
            let ok: bool = msg_send![&*it, respondsToSelector: sel!(setAccessibilityLabel:)];
            if ok {
                let _: () = msg_send![&*it, setAccessibilityLabel: &*ns(a)];
            }
        }
    }
    if e.bold {
        let font = NSFont::boldSystemFontOfSize(NSFont::systemFontSize());
        // SAFETY: NSFontAttributeName takes an NSFont.
        let attrs = unsafe {
            NSDictionary::from_slices(
                &[objc2_app_kit::NSFontAttributeName],
                &[&*font as &AnyObject],
            )
        };
        // SAFETY: plain attributed-string initializer.
        let s = unsafe {
            NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &ns(&e.title),
                Some(&attrs),
            )
        };
        it.setAttributedTitle(Some(&s));
    }
    if !e.children.is_empty() {
        let sub = NSMenu::new(mtm);
        sub.setAutoenablesItems(false);
        for c in &e.children {
            sub.addItem(&menu_item(mtm, target, c));
        }
        it.setSubmenu(Some(&sub));
    }
    it
}

/// A hidden main menu so text editing shortcuts (⌘X/C/V/A/Z) and ⌘W, ⌘Q work in the window.
fn main_menu(mtm: MainThreadMarker, d: &Delegate) -> Retained<NSMenu> {
    let main = NSMenu::new(mtm);
    let edit = NSMenu::new(mtm);
    for (title, action, key) in [
        ("Undo", sel!(undo:), "z"),
        ("Cut", sel!(cut:), "x"),
        ("Copy", sel!(copy:), "c"),
        ("Paste", sel!(paste:), "v"),
        ("Select All", sel!(selectAll:), "a"),
        ("Close Window", sel!(performClose:), "w"),
    ] {
        // SAFETY: nil target: the action goes through the responder chain.
        let it = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &ns(title),
                Some(action),
                &ns(key),
            )
        };
        edit.addItem(&it);
    }
    let settings = item(
        mtm,
        d.as_ref(),
        copy::MENU_SETTINGS,
        sel!(onMenu:),
        MenuId::Settings.tag(),
    );
    settings.setKeyEquivalent(&ns(","));
    edit.addItem(&settings);
    let quit = item(
        mtm,
        d.as_ref(),
        copy::MENU_QUIT,
        sel!(onMenu:),
        MenuId::Quit.tag(),
    );
    quit.setKeyEquivalent(&ns("q"));
    edit.addItem(&quit);
    let top = NSMenuItem::new(mtm);
    top.setSubmenu(Some(&edit));
    main.addItem(&top);
    main
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; QuietDelegate has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMQuietDelegate"]
    /// While the app only says why it can't run here: a file that started it is not opened, and
    /// AppKit shows no message of its own about it.
    struct QuietDelegate;

    unsafe impl NSObjectProtocol for QuietDelegate {}

    unsafe impl NSApplicationDelegate for QuietDelegate {
        #[unsafe(method(application:openURLs:))]
        fn open_urls(&self, _app: &NSApplication, _urls: &NSArray<NSURL>) {}
    }
);

/// The application object for one alert before the app proper ([`refuse`], [`ask_to_move`]). The
/// delegate must be kept while the alert is open.
fn quiet_app(mtm: MainThreadMarker) -> Retained<QuietDelegate> {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    // SAFETY: NSObject's init.
    let quiet: Retained<QuietDelegate> = unsafe { msg_send![QuietDelegate::alloc(mtm), init] };
    app.setDelegate(Some(ProtocolObject::from_ref(&*quiet)));
    quiet
}

/// Start the app. `dev`: Some(flags) runs the fake backend in a private temp home.
/// A release build on an account with development data (`vmmate_brand::release_refusal`): the
/// reason in one alert; the caller quits.
pub fn refuse(text: &str) {
    let mtm = MainThreadMarker::new().expect("vmmate-statusbar must start on the main thread");
    let _quiet = quiet_app(mtm);
    sys::alert(
        mtm,
        "VMMate can’t run in this macOS account",
        text,
        &["Quit"],
        true,
        false,
        None,
    );
}

/// Started from a disk image, AppTranslocation, or external volume: ask the person to move
/// VMMate to Applications, open `/Applications` in Finder if asked, and return so the caller
/// quits.
pub fn ask_to_move() {
    let mtm = MainThreadMarker::new().expect("vmmate-statusbar must start on the main thread");
    let _quiet = quiet_app(mtm);
    let choice = sys::alert(
        mtm,
        copy::MOVE_TITLE,
        copy::MOVE_BODY,
        &[copy::MOVE_OPEN, copy::MOVE_QUIT],
        false,
        false,
        None,
    );
    if choice == 0 {
        let url = NSURL::fileURLWithPath_isDirectory(&ns("/Applications"), true);
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

/// Drive mode must never confirm enabling all-agent internet on the person's behalf against
/// the real backend; only the fake backend (`dev == true`) auto-confirms for scripted UI runs.
fn drive_confirm_agent_internet(dev: bool) -> Vec<Msg> {
    if dev {
        vec![Msg::AgentInternetOnConfirmed]
    } else {
        vec![]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StartupRoute {
    /// Exit early before `NSApplication`, `Delegate`, UI, `LoadApps`, or setup.
    Exit,
    /// Continue normal launch with this `UpdateStartup` result for `Delegate::start`.
    Continue(crate::backend::UpdateStartup),
}

fn route_update_startup(
    startup: crate::backend::UpdateStartup,
    recover: impl FnOnce() -> Result<(), String>,
) -> StartupRoute {
    match startup {
        crate::backend::UpdateStartup::Superseded => StartupRoute::Exit,
        crate::backend::UpdateStartup::Recover => match recover() {
            Ok(()) => StartupRoute::Exit,
            Err(e) => {
                eprintln!("vmmate-statusbar: update recover: {e}");
                StartupRoute::Continue(crate::backend::UpdateStartup::Recover)
            }
        },
        st => StartupRoute::Continue(st),
    }
}

/// Dev-only capture mode (`--dev=capture --capture-dir=<DIR> [--capture-icons=<DIR>]`):
/// renders every fixture window, Settings window, About panel, alert, menu-bar icon, and menu
/// to PNGs and text files, then exits.
pub fn run_capture(dir: PathBuf, icons_dir: Option<PathBuf>) -> Result<(), String> {
    capture::run(dir, icons_dir)
}

pub fn run(dev: Option<String>) {
    let mtm = MainThreadMarker::new().expect("vmmate-statusbar must start on the main thread");
    let backend: Arc<dyn Backend> = match &dev {
        Some(flags) => {
            // Never created: the fake backend writes nothing ("Remove vmmate data…" in dev
            // mode removes only this path, if something made it).
            let home =
                std::env::temp_dir().join(format!("vmmate-statusbar-dev-{}", std::process::id()));
            Arc::new(FakeBackend::new(home, Scenario::parse(flags)))
        }
        None => Arc::new(crate::cli::CliBackend::new(crate::cli::Config::from_env())),
    };
    let after_update = std::env::var_os(vmmate_update::install::JOURNAL_ENV).is_some();
    // Run the updater startup check before AppKit setup, LoadApps, or Preflight so a superseded
    // image (`Superseded`) exits immediately without recovery or UI and an owed rollback
    // (`Recover`) spawns the backup's finisher and exits before any delegate or shell exists.
    let update_startup = if dev.is_none() {
        match route_update_startup(backend.update_startup(), || backend.update_recover()) {
            StartupRoute::Exit => return,
            StartupRoute::Continue(st) => Some(st),
        }
    } else {
        None
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let delegate = Delegate::new(mtm, backend, dev.is_some(), update_startup, after_update);
    DELEGATE.with(|d| *d.borrow_mut() = Some(delegate.clone()));
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text is made in crates/vmmate-present (`the_message_keeps_every_name`).
    #[test]
    fn open_requests_are_read() {
        let dir = Path::new("/Applications/VMMate.app/Contents/MacOS");
        let head = "7-1\n/Applications/VMMate.app/Contents/MacOS";
        let files = "\n/Users/me/Müller's \"50%25\" 微信.exe\n/a%0Ab%250A.msi";
        assert_eq!(
            open_request(&format!("{head}{files}"), dir),
            Some((
                "7-1".into(),
                vec![
                    "/Users/me/Müller's \"50%\" 微信.exe".into(),
                    "/a\nb%0A.msi".into()
                ]
            ))
        );
        assert_eq!(open_request(head, dir), Some(("7-1".into(), vec![])));
        // another VMMate's, no token, a relative path, too many, too long
        assert_eq!(
            open_request(head, Path::new("/Users/me/VMMate.app/Contents/MacOS")),
            None
        );
        for bad in [
            String::new(),
            "7-1".into(),
            head.replace("7-1", ""),
            head.replace("7-1", "x"),
            format!("{head}\na.exe"),
            format!("{head}\n"),
            format!("{head}{}", "\n/a.exe".repeat(51)),
            format!("{head}\n/{}", "a".repeat(128 << 10)),
        ] {
            assert_eq!(open_request(&bad, dir), None, "{}", bad.len());
        }
        assert!(open_request(&format!("{head}{}", "\n/a.exe".repeat(50)), dir).is_some());
    }

    #[test]
    fn an_open_request_is_acted_on_once_and_at_most_one_a_second() {
        let mut t = OpensTaken::default();
        let at = Instant::now();
        let ms = |n| at + Duration::from_millis(n);
        assert_eq!(t.take("1", ms(0)), (true, true));
        assert_eq!(t.take("1", ms(250)), (true, false));
        assert_eq!(t.take("2", ms(999)), (false, false));
        assert_eq!(t.take("2", ms(1000)), (true, true));
        assert_eq!(t.take("1", ms(5000)), (true, false));
        for i in 0..100 {
            t.take(&i.to_string(), ms(10_000 + i * 1000));
        }
        assert_eq!(t.tokens.len(), 32);
    }

    #[test]
    fn drive_mode_needs_a_loaded_running_script() {
        // set but unparsable: no drive mode (alerts and copies go to the person)
        let bad = RefCell::new(Drive::from_text(Some("menu:nosuchitem")));
        assert!(!drive_active(&bad));
        assert!(!drive_active(&RefCell::new(Drive::from_text(None))));
        let ok = RefCell::new(Drive::from_text(Some("wait:ready")));
        assert!(drive_active(&ok));
        // the script ended: drive_step clears it
        *ok.borrow_mut() = None;
        assert!(!drive_active(&ok));
    }

    #[test]
    fn modal_update_heartbeat_timer_uses_tracking_and_modal_modes_without_shell_borrow() {
        let src = include_str!("mod.rs");
        let sync_start = src
            .find("fn sync_update_beat_timer(&self)")
            .expect("sync_update_beat_timer present");
        let sync_end = sync_start
            + src[sync_start..]
                .find("\n    }")
                .expect("sync_update_beat_timer end");
        let sync_body = &src[sync_start..sync_end];
        assert!(sync_body.contains("timerWithTimeInterval_target_selector_userInfo_repeats"));
        assert!(sync_body.contains("sel!(updateBeat:)"));
        assert!(sync_body.contains("NSRunLoop::mainRunLoop()"));
        assert!(sync_body.contains("addTimer_forMode(&t, NSEventTrackingRunLoopMode)"));
        assert!(sync_body.contains("addTimer_forMode(&t, NSModalPanelRunLoopMode)"));
        assert!(!sync_body.contains("NSRunLoopCommonModes"));
        assert!(!sync_body.contains("NSDefaultRunLoopMode"));

        let cb_start = src
            .find("fn update_beat(&self, _t: &NSTimer)")
            .expect("update_beat callback present");
        let cb_end = cb_start + src[cb_start..].find("\n        }").unwrap();
        let cb_body = &src[cb_start..cb_end];
        assert!(cb_body.contains("b.update_beat()"));
        assert!(!cb_body.contains(".shell"));
        assert!(!cb_body.contains("self.with("));
        assert!(!cb_body.contains("Msg::Tick"));
    }

    #[test]
    fn remove_data_effect_holds_guard_from_before_login_item_through_finish() {
        let src = include_str!("mod.rs");
        let start = src
            .find("Effect::RemoveData =>")
            .expect("Effect::RemoveData arm present");
        let end = start
            + src[start..]
                .find("Effect::LoadApps =>")
                .expect("Effect::LoadApps arm present");
        let body = &src[start..end];
        let begin_pos = body
            .find("crate::data::begin_remove_home(")
            .expect("acquires guard before side effects");
        let login_pos = body
            .find("sys::set_login_item(false)")
            .expect("login item step present");
        let finish_pos = body
            .find("crate::data::finish_remove_home(guard)")
            .expect("finishes with moved guard");
        let lease_pos = body
            .find("guard.home_lease()")
            .expect("clones home lease before finishing");
        let send_pos = body
            .find("Event::Removed(r, lease)")
            .expect("sends home lease back to main thread");
        assert!(begin_pos < login_pos);
        assert!(login_pos < lease_pos);
        assert!(lease_pos < finish_pos);
        assert!(finish_pos < send_pos);
        assert!(!body.contains("crate::data::remove_home("));
        assert!(!body.contains("crate::data::removable_home("));

        let drain_start = src
            .find("Event::Removed(r, lease) =>")
            .expect("drain handles Event::Removed");
        let drain_end = drain_start + src[drain_start..].find("\n                    }").unwrap();
        let drain_body = &src[drain_start..drain_end];
        let dispatch_pos = drain_body
            .find("self.dispatch(Msg::DataRemoved(r))")
            .expect("dispatches DataRemoved");
        let drop_pos = drain_body
            .find("drop(held)")
            .expect("holds lease through dispatch completion");
        assert!(dispatch_pos < drop_pos);
    }

    #[test]
    fn superseded_update_startup_exits_before_appkit_delegate_and_recovery() {
        use crate::backend::UpdateStartup;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Superseded exits without invoking recovery.
        let recover_calls = AtomicUsize::new(0);
        assert_eq!(
            route_update_startup(UpdateStartup::Superseded, || {
                recover_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            StartupRoute::Exit
        );
        assert_eq!(recover_calls.load(Ordering::SeqCst), 0);

        // Recover invokes recovery; Ok exits, Err continues with Recover.
        assert_eq!(
            route_update_startup(UpdateStartup::Recover, || {
                recover_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            StartupRoute::Exit
        );
        assert_eq!(recover_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            route_update_startup(UpdateStartup::Recover, || {
                recover_calls.fetch_add(1, Ordering::SeqCst);
                Err("postponed".into())
            }),
            StartupRoute::Continue(UpdateStartup::Recover)
        );
        assert_eq!(recover_calls.load(Ordering::SeqCst), 2);

        // Other startup outcomes continue without invoking recovery.
        let rb = UpdateStartup::RolledBack {
            version: "0.1.0".into(),
            reason: "did not start".into(),
        };
        assert_eq!(
            route_update_startup(rb.clone(), || {
                recover_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            StartupRoute::Continue(rb)
        );
        assert_eq!(
            route_update_startup(UpdateStartup::Nothing, || {
                recover_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            StartupRoute::Continue(UpdateStartup::Nothing)
        );
        assert_eq!(recover_calls.load(Ordering::SeqCst), 2);

        // Source-order check: app::run exits on StartupRoute::Exit before NSApplication/Delegate/UI.
        let src = include_str!("mod.rs");
        let run_start = src
            .find("pub fn run(dev: Option<String>)")
            .expect("app::run present");
        let run_end = run_start + src[run_start..].find("\n}").expect("app::run end");
        let run_body = &src[run_start..run_end];
        let route_pos = run_body
            .find("route_update_startup(backend.update_startup(), || backend.update_recover())")
            .expect("calls route_update_startup");
        let exit_pos = run_body
            .find("StartupRoute::Exit => return")
            .expect("returns early on StartupRoute::Exit");
        let nsapp_pos = run_body
            .find("NSApplication::sharedApplication(mtm)")
            .expect("NSApplication setup present");
        let delegate_pos = run_body
            .find("Delegate::new(")
            .expect("Delegate creation present");
        let app_run_pos = run_body.find("app.run()").expect("app.run present");
        assert!(route_pos < exit_pos);
        assert!(exit_pos < nsapp_pos);
        assert!(nsapp_pos < delegate_pos);
        assert!(delegate_pos < app_run_pos);
    }

    #[test]
    fn drive_mode_never_confirms_agent_internet_or_requests_on_real_backend() {
        assert!(drive_confirm_agent_internet(false).is_empty());
        assert_eq!(
            drive_confirm_agent_internet(true),
            vec![Msg::AgentInternetOnConfirmed]
        );

        let src = include_str!("mod.rs");
        let confirm_start = src
            .find("Effect::ConfirmAgentInternetOn =>")
            .expect("ConfirmAgentInternetOn arm present");
        let confirm_end = confirm_start
            + src[confirm_start..]
                .find("Effect::SetAgentInternet(on) =>")
                .expect("SetAgentInternet arm present");
        let confirm_body = &src[confirm_start..confirm_end];
        assert!(confirm_body.contains("drive_confirm_agent_internet(self.ivars().dev)"));

        let ask_start = src
            .find("Effect::AskAgentRequest(req) =>")
            .expect("AskAgentRequest arm present");
        let ask_end = ask_start
            + src[ask_start..]
                .find("Effect::AnswerAgentRequest {")
                .expect("AnswerAgentRequest arm present");
        let ask_body = &src[ask_start..ask_end];
        let drive_pos = ask_body
            .find("if self.drive_mode()")
            .expect("drive_mode check in AskAgentRequest");
        let closed_pos = ask_body[drive_pos..]
            .find("Decision::Closed")
            .expect("drive_mode answers Closed in AskAgentRequest");
        assert!(closed_pos < 400);
    }
}
