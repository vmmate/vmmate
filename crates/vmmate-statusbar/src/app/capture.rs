//! Dev-only capture mode (`vmmate-statusbar --dev=capture --capture-dir=<DIR>`):
//! renders every fixture task window (light & dark at 2x), its menu and screen text,
//! every confirmation/info alert (light & dark at 2x), every menu-bar template icon
//! (1x, 2x, 3x), and menus (light & dark) into `<DIR>`, then exits.
//!
//! Environment filters:
//! - `VMMATE_CAPTURE_ONLY=<substring>` limits steps 1–3 by slug
//! - `VMMATE_CAPTURE_NO_MENU=1` skips step 5 (menu popup screenshots)

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use block2::StackBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, Imp, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{
    AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    sel,
};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSBitmapImageRep,
    NSCalibratedRGBColorSpace, NSColor, NSCompositingOperation, NSControl,
    NSControlTextEditingDelegate, NSEventTrackingRunLoopMode, NSGraphicsContext, NSImage, NSMenu,
    NSMenuItem, NSPopUpButton, NSRectFill, NSScreen, NSSearchField, NSSearchFieldDelegate,
    NSSwitch, NSTextFieldDelegate, NSToolbarItem, NSWindow,
};
use objc2_foundation::{NSNotification, NSPoint, NSRect, NSRunLoop, NSSize, NSTimer};

use crate::backend::{AppRecord, Backend};
use crate::copy;
use crate::fake::{FakeBackend, Scenario};
use crate::model::{App, Setup};
use crate::prefs::Prefs;
use crate::view::{self, Icon, MenuEntry, MenuId};

use super::{icon, render, settings, sys};

/// Fixed timestamp (ms) so running clocks and flash windows are identical on every run.
const FIXED_NOW_MS: u64 = 1_000_000;
/// Backing scale for off-screen window and alert PNGs.
const CAPTURE_SCALE: f64 = 2.0;

struct PendingMenu {
    menu: Retained<NSMenu>,
    out_path: PathBuf,
    label: String,
}

struct CaptureIvars {
    dir: PathBuf,
    home: PathBuf,
    icons_dir: Option<PathBuf>,
    pending_menu: RefCell<Option<PendingMenu>>,
    menu_err: RefCell<Option<String>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; CaptureDelegate has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMCaptureDelegate"]
    #[ivars = CaptureIvars]
    struct CaptureDelegate;

    unsafe impl NSObjectProtocol for CaptureDelegate {}

    unsafe impl NSApplicationDelegate for CaptureDelegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _n: &NSNotification) {
            // Defer to the first tick of the running loop so finishLaunching completes before
            // menu tracking (step 5) enters NSEventTrackingRunLoopMode.
            // SAFETY: `onCaptureStart:` exists on CaptureDelegate, which outlives the timer.
            let _ = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    0.0,
                    self.as_ref(),
                    sel!(onCaptureStart:),
                    None,
                    false,
                )
            };
        }
    }

    unsafe impl NSControlTextEditingDelegate for CaptureDelegate {}
    unsafe impl NSTextFieldDelegate for CaptureDelegate {}
    unsafe impl NSSearchFieldDelegate for CaptureDelegate {}

    impl CaptureDelegate {
        #[unsafe(method(onCaptureStart:))]
        fn on_capture_start(&self, _t: &NSTimer) {
            let res = self.run_all();
            let _ = std::fs::remove_dir_all(&self.ivars().home);
            match res {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("vmmate-statusbar: capture: {e}");
                    std::process::exit(1);
                }
            }
        }

        #[unsafe(method(onMenuTimer:))]
        fn on_menu_timer(&self, _t: &NSTimer) {
            let Some(p) = self.ivars().pending_menu.borrow_mut().take() else {
                return;
            };
            let mtm = self.mtm();
            let app = NSApplication::sharedApplication(mtm);
            let wins = app.windows();
            let mut found: Option<Retained<NSWindow>> = None;
            let mut seen = Vec::new();
            for w in wins.iter() {
                let obj: &AnyObject = &w;
                let cls = obj.class().name().to_string_lossy().into_owned();
                let visible = w.isVisible();
                seen.push(format!("{cls}(visible={visible})"));
                if cls.contains("Menu") {
                    if visible {
                        found = Some(w);
                        break;
                    }
                    if found.is_none() {
                        found = Some(w);
                    }
                }
            }
            match found {
                Some(w) => {
                    match sys::window_png_scale(&w, CAPTURE_SCALE).or_else(|| sys::window_png(&w)) {
                        Some(png) => {
                            if let Err(e) = write_file(&p.out_path, &png) {
                                *self.ivars().menu_err.borrow_mut() = Some(e);
                            }
                        }
                        None => {
                            eprintln!(
                                "vmmate-statusbar: capture: menu window found for {} but window_png returned None",
                                p.label
                            );
                        }
                    }
                }
                None => {
                    eprintln!(
                        "vmmate-statusbar: capture: menu window not found for {} (windows: [{}])",
                        p.label,
                        seen.join(", ")
                    );
                }
            }
            p.menu.cancelTracking();
        }

        #[unsafe(method(onAction:))]
        fn on_action(&self, _sender: &NSControl) {}

        #[unsafe(method(onToolbar:))]
        fn on_toolbar(&self, _sender: &NSToolbarItem) {}

        #[unsafe(method(onMenuAction:))]
        fn on_menu_action(&self, _sender: &NSMenuItem) {}

        #[unsafe(method(onSearch:))]
        fn on_search(&self, _sender: &NSSearchField) {}

        #[unsafe(method(onSettingsSwitch:))]
        fn on_settings_switch(&self, _sender: &NSSwitch) {}

        #[unsafe(method(onSettingsPopUp:))]
        fn on_settings_popup(&self, _sender: &NSPopUpButton) {}

        #[unsafe(method(onMenu:))]
        fn on_menu(&self, _sender: &NSMenuItem) {}
    }
);

impl CaptureDelegate {
    fn new(
        mtm: MainThreadMarker,
        dir: PathBuf,
        home: PathBuf,
        icons_dir: Option<PathBuf>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(CaptureIvars {
            dir,
            home,
            icons_dir,
            pending_menu: RefCell::new(None),
            menu_err: RefCell::new(None),
        });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }

    fn run_all(&self) -> Result<(), String> {
        let only = std::env::var("VMMATE_CAPTURE_ONLY")
            .ok()
            .filter(|s| !s.is_empty());
        let no_menu = std::env::var("VMMATE_CAPTURE_NO_MENU").is_ok_and(|v| v == "1");

        // SAFETY: NSAppearanceNameAqua is an immutable AppKit constant.
        let aqua = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua })
            .ok_or_else(|| "could not resolve NSAppearanceNameAqua".to_string())?;
        // SAFETY: NSAppearanceNameDarkAqua is an immutable AppKit constant.
        let dark = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua })
            .ok_or_else(|| "could not resolve NSAppearanceNameDarkAqua".to_string())?;
        let appearances: [(&str, &NSAppearance); 2] = [("light", &aqua), ("dark", &dark)];

        draw_windows_active();
        self.capture_states(&appearances, only.as_deref())?;
        self.capture_settings(&appearances, only.as_deref())?;
        self.capture_about(&appearances, only.as_deref())?;
        self.capture_alerts(&appearances, only.as_deref())?;
        self.capture_icons(&aqua)?;
        if !no_menu {
            self.capture_menus(&appearances)?;
        }
        Ok(())
    }

    fn stage_icons(&self, apps: &mut [AppRecord]) {
        if let Some(icons_dir) = &self.ivars().icons_dir {
            stage_capture_icons(&self.ivars().home, icons_dir, apps);
        }
    }

    /// Steps 1 & 2: every fixture window in light & dark at 2x scale (never ordered on screen),
    /// plus `<slug>.menu.txt` and `<slug>.txt`.
    fn capture_states(
        &self,
        appearances: &[(&str, &NSAppearance); 2],
        only: Option<&str>,
    ) -> Result<(), String> {
        let mtm = self.mtm();
        let dir = &self.ivars().dir;
        let target: &AnyObject = self.as_ref();
        let search_delegate = ProtocolObject::from_ref(self);
        let text_delegate = ProtocolObject::from_ref(self);

        for (name, mut state) in crate::fixtures::states() {
            let sl = slug(name);
            if let Some(sub) = only
                && !sl.contains(sub)
            {
                continue;
            }
            normalize_state(&mut state);
            self.stage_icons(&mut state.apps);
            let screen = view::screen(&state);

            let mut mtxt = String::new();
            super::menu_text(&view::menu(&state), 0, &mut mtxt);
            write_file(&dir.join(format!("{sl}.menu.txt")), mtxt.as_bytes())?;
            write_file(&dir.join(format!("{sl}.txt")), screen.texts().as_bytes())?;

            for &(suffix, appearance) in appearances {
                let png = objc2::rc::autoreleasepool(|_| {
                    let (w, ui) = super::create_task_window(mtm);
                    w.setAppearance(Some(appearance));
                    let ui = RefCell::new(ui);
                    let t = render::Targets {
                        mtm,
                        target,
                        search_delegate,
                        text_delegate,
                        reduce_motion: true,
                    };
                    {
                        let block = StackBlock::new(|| {
                            let mut ui = ui.borrow_mut();
                            ui.render(&w, &screen, &t);
                            super::fit_height(&w, ui.fitting_height());
                            w.layoutIfNeeded();
                        });
                        appearance.performAsCurrentDrawingAppearance(&block);
                    }
                    sys::window_png_scale(&w, CAPTURE_SCALE)
                })
                .ok_or_else(|| format!("window_png_scale returned None for {sl}--{suffix}"))?;
                write_file(&dir.join(format!("{sl}--{suffix}.png")), &png)?;
            }
        }
        Ok(())
    }

    /// Capture the "VMMate Settings" window in light & dark at 2x scale.
    fn capture_settings(
        &self,
        appearances: &[(&str, &NSAppearance); 2],
        only: Option<&str>,
    ) -> Result<(), String> {
        const DAY: u64 = 86_400;
        let now = 20_900 * DAY;
        let order = [0x39, 0x7d, 0x7b, 0x95, 0x94, 0xff, 0x50, 0x13, 0x5a, 0xea];
        let variants = [
            ("settings", None),
            (
                "settings-licence-trial",
                Some(vmmate_key::Licence {
                    key: vmmate_key::SavedKey::None,
                    trial_started: Some(now - (vmmate_key::TRIAL_DAYS - 12) * DAY),
                }),
            ),
            (
                "settings-licence-lifetime",
                Some(vmmate_key::Licence {
                    key: vmmate_key::SavedKey::Good(vmmate_key::Key {
                        order,
                        bought: 20_891,
                        versions: vmmate_key::Versions::Lifetime,
                    }),
                    trial_started: None,
                }),
            ),
            (
                "settings-licence-dated",
                Some(vmmate_key::Licence {
                    key: vmmate_key::SavedKey::Good(vmmate_key::Key {
                        order,
                        bought: 20_891,
                        versions: vmmate_key::Versions::Until(21_257),
                    }),
                    trial_started: None,
                }),
            ),
        ];
        let mtm = self.mtm();
        let dir = &self.ivars().dir;
        let target: &AnyObject = self.as_ref();

        for (name, licence) in variants {
            if let Some(sub) = only
                && !name.contains(sub)
            {
                continue;
            }
            let mut state = App::new(
                Prefs {
                    launched: true,
                    setup_done: true,
                    ..Prefs::default()
                },
                Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
                '.',
                FIXED_NOW_MS,
            );
            state.setup = Setup::Ready;
            state.wall_s = now;
            state.licence = licence;
            let groups = view::settings(&state, false);

            for &(suffix, appearance) in appearances {
                let png = objc2::rc::autoreleasepool(|_| {
                    let (w, ui) = settings::create_settings_window(mtm, target, &groups);
                    w.setAppearance(Some(appearance));
                    {
                        let block = StackBlock::new(|| {
                            settings::fit_height(&w, ui.fitting_height());
                            w.layoutIfNeeded();
                        });
                        appearance.performAsCurrentDrawingAppearance(&block);
                    }
                    sys::window_png_scale(&w, CAPTURE_SCALE)
                })
                .ok_or_else(|| format!("window_png_scale returned None for {name}--{suffix}"))?;
                write_file(&dir.join(format!("{name}--{suffix}.png")), &png)?;
            }
        }
        Ok(())
    }

    /// Capture the standard macOS About panel in light & dark at 2x scale.
    fn capture_about(
        &self,
        appearances: &[(&str, &NSAppearance); 2],
        only: Option<&str>,
    ) -> Result<(), String> {
        if let Some(sub) = only
            && !"about".contains(sub)
        {
            return Ok(());
        }
        let mtm = self.mtm();
        let dir = &self.ivars().dir;
        let app = NSApplication::sharedApplication(mtm);
        let before: HashSet<usize> = app
            .windows()
            .iter()
            .map(|w| Retained::as_ptr(&w) as usize)
            .collect();
        let opts = super::about_options();
        // SAFETY: `about_options()` populates documented NSAboutPanelOptionKey keys with objects
        // of their documented AppKit/Foundation types.
        unsafe { app.orderFrontStandardAboutPanelWithOptions(&opts) };

        let panel = app
            .windows()
            .iter()
            .find(|w| !before.contains(&(Retained::as_ptr(w) as usize)))
            .or_else(|| {
                app.windows().iter().find(|w| {
                    let obj: &AnyObject = w;
                    let cls = obj.class().name().to_string_lossy();
                    w.isVisible() && !cls.starts_with("VMM") && !cls.contains("StatusBar")
                })
            });
        let Some(panel) = panel else {
            eprintln!("vmmate-statusbar: capture: standard About panel window not found");
            return Ok(());
        };

        for &(suffix, appearance) in appearances {
            let png = objc2::rc::autoreleasepool(|_| {
                app.setAppearance(Some(appearance));
                panel.setAppearance(Some(appearance));
                {
                    let block = StackBlock::new(|| {
                        panel.layoutIfNeeded();
                    });
                    appearance.performAsCurrentDrawingAppearance(&block);
                }
                sys::window_png_scale(&panel, CAPTURE_SCALE)
            })
            .ok_or_else(|| format!("window_png_scale returned None for about--{suffix}"))?;
            write_file(&dir.join(format!("about--{suffix}.png")), &png)?;
        }
        panel.orderOut(None);
        app.setAppearance(None);
        Ok(())
    }

    /// Step 3: every real alert in light & dark at 2x scale, via `alert.layout()` without running.
    fn capture_alerts(
        &self,
        appearances: &[(&str, &NSAppearance); 2],
        only: Option<&str>,
    ) -> Result<(), String> {
        let mtm = self.mtm();
        let dir = &self.ivars().dir;
        let specs = build_alert_specs(&self.ivars().home)?;

        for spec in &specs {
            let full_slug = format!("alert-{}", spec.slug());
            if let Some(sub) = only
                && !full_slug.contains(sub)
            {
                continue;
            }
            for &(suffix, appearance) in appearances {
                let png = objc2::rc::autoreleasepool(|_| {
                    let (alert, open_details) = match spec {
                        AlertSpec::Plain {
                            title,
                            text,
                            buttons,
                            warning,
                            destructive,
                            ..
                        } => (
                            sys::build_alert(
                                mtm,
                                title,
                                text,
                                buttons,
                                *warning,
                                *destructive,
                                None,
                            ),
                            None,
                        ),
                        AlertSpec::Details {
                            title,
                            text,
                            details,
                            buttons,
                            open,
                            ..
                        } => {
                            let built = sys::build_alert_details_buttons(
                                mtm, title, text, details, buttons, None,
                            );
                            let a = built.alert.clone();
                            (a, open.then_some(built))
                        }
                    };
                    let win = alert.window();
                    win.setAppearance(Some(appearance));
                    {
                        let block = StackBlock::new(|| {
                            alert.layout();
                            if let Some(built) = &open_details {
                                built.set_open(true);
                            }
                            win.layoutIfNeeded();
                        });
                        appearance.performAsCurrentDrawingAppearance(&block);
                    }
                    sys::window_png_scale(&win, CAPTURE_SCALE)
                })
                .ok_or_else(|| {
                    format!("window_png_scale returned None for {full_slug}--{suffix}")
                })?;
                write_file(&dir.join(format!("{full_slug}--{suffix}.png")), &png)?;
            }
        }
        Ok(())
    }

    /// Step 4: every `view::Icon` variant at 1x, 2x, and 3x as black-on-transparent template PNGs.
    fn capture_icons(&self, aqua: &NSAppearance) -> Result<(), String> {
        let dir = &self.ivars().dir;
        let icons: [(&str, Icon); 7] = [
            ("idle", Icon::Idle),
            ("progress-indeterminate", Icon::Progress(None)),
            ("progress-30", Icon::Progress(Some(0.3))),
            ("progress-70", Icon::Progress(Some(0.7))),
            ("attention", Icon::Attention),
            ("error", Icon::Error),
            ("update", Icon::Update),
        ];
        for (variant, ic) in icons {
            for scale in [1usize, 2, 3] {
                let png = objc2::rc::autoreleasepool(|_| {
                    let img = icon::image(ic);
                    render_icon_png(&img, scale, aqua)
                })
                .ok_or_else(|| format!("icon render failed for {variant}@{scale}x"))?;
                write_file(&dir.join(format!("icon-{variant}@{scale}x.png")), &png)?;
            }
        }
        Ok(())
    }

    /// Step 5: popup menus (states with an app list, first run, plus representative submenus)
    /// in light and dark via `popUpMenuPositioningItem:atLocation:inView:`.
    fn capture_menus(&self, appearances: &[(&str, &NSAppearance); 2]) -> Result<(), String> {
        let mtm = self.mtm();
        let dir = &self.ivars().dir;
        let target: &AnyObject = self.as_ref();

        let mut specs: Vec<(String, Vec<MenuEntry>)> = Vec::new();

        // First run (initial setup in progress, no apps yet).
        let first_run = App::new(
            Prefs::default(),
            Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
            '.',
            FIXED_NOW_MS,
        );
        specs.push(("first-run".into(), view::menu(&first_run)));

        // The app list with an app running, plus "Apps: none yet" (first run once ready).
        let mut two_running_menu: Option<Vec<MenuEntry>> = None;
        for (name, mut state) in crate::fixtures::states() {
            // Popping a menu shows it for a moment: only the two states worth it.
            if !["Apps: none yet", "Apps: two, one running"].contains(&name) {
                continue;
            }
            normalize_state(&mut state);
            self.stage_icons(&mut state.apps);
            let entries = view::menu(&state);
            if name == "Apps: two, one running" {
                two_running_menu = Some(entries.clone());
            }
            specs.push((slug(name), entries));
        }

        // Representative submenus popped directly so their layout is captured too.
        if let Some(entries) = two_running_menu
            && let Some(app_entry) = entries
                .iter()
                .find(|e| matches!(e.id, MenuId::App(_)) && e.checked && !e.children.is_empty())
                .or_else(|| {
                    entries
                        .iter()
                        .find(|e| matches!(e.id, MenuId::App(_)) && !e.children.is_empty())
                })
        {
            specs.push(("submenu-app".into(), app_entry.children.clone()));
        }

        for (menu_slug, entries) in &specs {
            for &(suffix, appearance) in appearances {
                let menu = NSMenu::new(mtm);
                menu.setAutoenablesItems(false);
                for e in entries {
                    menu.addItem(&super::menu_item(mtm, target, e));
                }
                let label = format!("menu-{menu_slug}--{suffix}");
                let out_path = dir.join(format!("{label}.png"));
                self.capture_one_menu(&menu, out_path, label, appearance)?;
            }
        }

        NSApplication::sharedApplication(mtm).setAppearance(None);
        Ok(())
    }

    fn capture_one_menu(
        &self,
        menu: &Retained<NSMenu>,
        out_path: PathBuf,
        label: String,
        appearance: &NSAppearance,
    ) -> Result<(), String> {
        let mtm = self.mtm();
        let app = NSApplication::sharedApplication(mtm);
        app.setAppearance(Some(appearance));
        menu.setAppearance(Some(appearance));

        let loc = menu_corner(mtm);
        *self.ivars().menu_err.borrow_mut() = None;
        *self.ivars().pending_menu.borrow_mut() = Some(PendingMenu {
            menu: menu.clone(),
            out_path,
            label,
        });

        // SAFETY: `onMenuTimer:` exists on CaptureDelegate, which outlives the timer;
        // mainRunLoop and NSEventTrackingRunLoopMode are valid on the main thread.
        let timer = unsafe {
            let t = NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
                0.25,
                self.as_ref(),
                sel!(onMenuTimer:),
                None,
                false,
            );
            NSRunLoop::mainRunLoop().addTimer_forMode(&t, NSEventTrackingRunLoopMode);
            t
        };

        let _ = menu.popUpMenuPositioningItem_atLocation_inView(None, loc, None);
        timer.invalidate();
        let _ = self.ivars().pending_menu.borrow_mut().take();
        if let Some(err) = self.ivars().menu_err.borrow_mut().take() {
            return Err(err);
        }
        Ok(())
    }
}

enum AlertSpec {
    Plain {
        slug: &'static str,
        title: String,
        text: String,
        buttons: Vec<&'static str>,
        warning: bool,
        destructive: bool,
    },
    Details {
        slug: &'static str,
        title: String,
        text: String,
        details: String,
        buttons: Vec<&'static str>,
        open: bool,
    },
}

impl AlertSpec {
    fn slug(&self) -> &'static str {
        match self {
            AlertSpec::Plain { slug, .. } | AlertSpec::Details { slug, .. } => slug,
        }
    }
}

fn build_alert_specs(home: &Path) -> Result<Vec<AlertSpec>, String> {
    let fake = FakeBackend::new(
        home.to_path_buf(),
        Scenario {
            fast: true,
            ..Scenario::default()
        },
    );
    let prev = fake
        .diag_preview()
        .map_err(|e| format!("fake diag_preview failed: {e}"))?;
    let diag_text = copy::diag_preview(&prev.listing);
    let diag_details = super::diag_details(&prev.text);
    let offer = crate::fixtures::offer();
    let avail = copy::update_available(&offer);
    let (avail_t, avail_b) = copy::split_alert(&avail);
    let renewal = copy::update_renewal(&offer, 20_900);
    let (ren_t, ren_b) = copy::split_alert(&renewal);
    let (up_t, up_b) = copy::split_alert(copy::UP_TO_DATE);
    let failed = copy::update_failed(
        "The new version failed its check (the new controller did not answer); VMMate was put back",
    );
    let (failed_t, failed_b) = copy::split_alert(&failed);
    let open_failed = copy::app_open_failed("Inkscape");
    let (open_t, open_b) = copy::split_alert(&open_failed);
    let mcp =
        crate::model::mcp_command(Path::new("/Applications/VMMate.app/Contents/MacOS/vmmate"));

    Ok(vec![
        AlertSpec::Plain {
            slug: "remove-data",
            title: copy::REMOVE_DATA_TITLE.to_string(),
            text: copy::remove_confirm(2_400_000_000, "/Users/you/.vmmate"),
            buttons: vec![copy::REMOVE_OK, copy::CANCEL],
            warning: true,
            destructive: true,
        },
        AlertSpec::Plain {
            slug: "update-available",
            title: avail_t.to_string(),
            text: avail_b.to_string(),
            buttons: vec![copy::UPDATE_INSTALL, copy::UPDATE_LATER],
            warning: false,
            destructive: false,
        },
        AlertSpec::Plain {
            slug: "update-renewal",
            title: ren_t.to_string(),
            text: ren_b.to_string(),
            buttons: vec![copy::UPDATE_RENEW, copy::LICENCE_ENTER, copy::UPDATE_LATER],
            warning: false,
            destructive: false,
        },
        AlertSpec::Plain {
            slug: "update-up-to-date",
            title: up_t.to_string(),
            text: up_b.to_string(),
            buttons: vec!["OK"],
            warning: false,
            destructive: false,
        },
        AlertSpec::Plain {
            slug: "update-failed",
            title: failed_t.to_string(),
            text: failed_b.to_string(),
            buttons: vec!["OK"],
            warning: false,
            destructive: false,
        },
        AlertSpec::Plain {
            slug: "update-apps-open",
            title: copy::UPDATE_APPS_OPEN_TITLE.to_string(),
            text: copy::UPDATE_APPS_OPEN_BODY.to_string(),
            buttons: vec![copy::UPDATE_APPS_OPEN_OK, copy::CANCEL],
            warning: true,
            destructive: false,
        },
        AlertSpec::Plain {
            slug: "quit",
            title: copy::QUIT_INSTALL.to_string(),
            text: copy::QUIT_INSTALL_BODY.to_string(),
            buttons: vec![copy::QUIT_INSTALL_OK, copy::CANCEL],
            warning: true,
            destructive: true,
        },
        AlertSpec::Details {
            slug: "diag-preview-closed",
            title: copy::DIAG_TITLE.to_string(),
            text: diag_text.clone(),
            details: diag_details.clone(),
            buttons: vec![copy::DIAG_SAVE, copy::CANCEL],
            open: false,
        },
        AlertSpec::Details {
            slug: "diag-preview-open",
            title: copy::DIAG_TITLE.to_string(),
            text: diag_text,
            details: diag_details,
            buttons: vec![copy::DIAG_SAVE, copy::CANCEL],
            open: true,
        },
        AlertSpec::Plain {
            slug: "connect-agent",
            title: copy::AGENT_TITLE.to_string(),
            text: copy::agent_text(&mcp),
            buttons: vec![copy::AGENT_COPY, copy::CANCEL],
            warning: false,
            destructive: false,
        },
        AlertSpec::Plain {
            slug: "rosetta",
            title: copy::ROSETTA_CONFIRM_TITLE.to_string(),
            text: copy::ROSETTA_CONFIRM_BODY.to_string(),
            buttons: vec![copy::ROSETTA_CONFIRM_OK, copy::CANCEL],
            warning: false,
            destructive: false,
        },
        AlertSpec::Plain {
            slug: "remove-app",
            title: copy::remove_app_title("Inkscape"),
            text: copy::remove_app_body("Inkscape", &[]),
            buttons: vec![copy::REMOVE_APP_OK, copy::CANCEL],
            warning: true,
            destructive: true,
        },
        AlertSpec::Details {
            slug: "launch-failed",
            title: open_t.to_string(),
            text: open_b.to_string(),
            details: copy::plain_details(
                "launch failed: process exited with status 101 (access violation at 0x00000000)",
            ),
            buttons: vec!["OK", copy::MENU_REPORT],
            open: false,
        },
        AlertSpec::Plain {
            slug: "report-problem",
            title: copy::report_title(None),
            text: copy::report_body(None),
            buttons: vec![copy::REPORT_OPEN, copy::CANCEL],
            warning: false,
            destructive: false,
        },
        AlertSpec::Plain {
            slug: "report-problem-with-an-app",
            title: copy::report_title(Some("Inkscape")),
            text: copy::report_body(Some("Inkscape")),
            buttons: vec![copy::REPORT_OPEN, copy::CANCEL],
            warning: false,
            destructive: false,
        },
    ])
}

/// Copy or scale `<icons_dir>/<slug>.png` into `<home>/apps/icons/<slug>.png` (256x256 PNG so
/// `apps::icon_png` accepts it) and point each matching app's `icon` to it.
fn stage_capture_icons(home: &Path, icons_dir: &Path, apps: &mut [AppRecord]) {
    let dest_dir = home.join("apps").join("icons");
    if std::fs::create_dir_all(&dest_dir).is_err() {
        return;
    }
    for app in apps {
        let sl = slug(&app.name);
        let src = icons_dir.join(format!("{sl}.png"));
        if !src.is_file() {
            continue;
        }
        let dst = dest_dir.join(format!("{sl}.png"));
        if !dst.is_file()
            && let Ok(bytes) = std::fs::read(&src)
        {
            let side = crate::apps::ICON_SIDE.to_be_bytes();
            let already_ok = bytes.starts_with(b"\x89PNG\r\n\x1a\n")
                && bytes.get(12..16) == Some(b"IHDR")
                && bytes.get(16..20) == Some(&side[..])
                && bytes.get(20..24) == Some(&side[..]);
            if already_ok {
                let _ = std::fs::write(&dst, &bytes);
            } else if let Some(resized) = resize_png_256(&bytes) {
                let _ = std::fs::write(&dst, &resized);
            }
        }
        if dst.is_file() {
            app.icon = Some(dst);
        }
    }
}

/// Re-encode an image as a 256x256 RGBA PNG for capture icon staging.
fn resize_png_256(bytes: &[u8]) -> Option<Vec<u8>> {
    let data = objc2_foundation::NSData::with_bytes(bytes);
    let img = NSImage::initWithData(NSImage::alloc(), &data)?;
    let side = crate::apps::ICON_SIDE as isize;
    let size = NSSize::new(side as f64, side as f64);
    // SAFETY: null planes asks AppKit to allocate the RGBA backing buffer;
    // NSCalibratedRGBColorSpace is an immutable AppKit constant.
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            side,
            side,
            8,
            4,
            true,
            false,
            NSCalibratedRGBColorSpace,
            0,
            0,
        )
    }?;
    rep.setSize(size);
    let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    let dst = NSRect::new(NSPoint::new(0.0, 0.0), size);
    let zero = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0));
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&ctx));
    NSColor::clearColor().set();
    NSRectFill(dst);
    img.drawInRect_fromRect_operation_fraction(dst, zero, NSCompositingOperation::SourceOver, 1.0);
    ctx.flushGraphics();
    NSGraphicsContext::restoreGraphicsState_class();
    sys::bitmap_png(&rep)
}

/// Draw a template `NSImage` into a transparent RGBA bitmap at `scale`x resolution under Aqua
/// (black-on-transparent) and encode it as PNG.
fn render_icon_png(img: &NSImage, scale: usize, aqua: &NSAppearance) -> Option<Vec<u8>> {
    let size = img.size();
    let pw = (size.width * scale as f64).round() as isize;
    let ph = (size.height * scale as f64).round() as isize;
    if pw <= 0 || ph <= 0 {
        return None;
    }
    // SAFETY: null planes asks AppKit to allocate the RGBA backing buffer;
    // NSCalibratedRGBColorSpace is an immutable AppKit constant.
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            pw,
            ph,
            8,
            4,
            true,
            false,
            NSCalibratedRGBColorSpace,
            0,
            0,
        )
    }?;
    rep.setSize(size);
    let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    let dst = NSRect::new(NSPoint::new(0.0, 0.0), size);
    let zero = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0));
    {
        let draw = StackBlock::new(|| {
            NSGraphicsContext::saveGraphicsState_class();
            NSGraphicsContext::setCurrentContext(Some(&ctx));
            NSColor::clearColor().set();
            NSRectFill(dst);
            img.drawInRect_fromRect_operation_fraction(
                dst,
                zero,
                NSCompositingOperation::SourceOver,
                1.0,
            );
            ctx.flushGraphics();
            NSGraphicsContext::restoreGraphicsState_class();
        });
        aqua.performAsCurrentDrawingAppearance(&draw);
    }
    sys::bitmap_png(&rep)
}

fn menu_corner(mtm: MainThreadMarker) -> NSPoint {
    let screen = NSScreen::mainScreen(mtm).or_else(|| NSScreen::screens(mtm).firstObject());
    match screen {
        Some(s) => {
            let vf = s.visibleFrame();
            NSPoint::new(vf.origin.x + 16.0, vf.origin.y + vf.size.height - 16.0)
        }
        None => NSPoint::new(16.0, 400.0),
    }
}

/// Apply the same prefs/timing normalization as `Delegate::dev_state`, anchored to `FIXED_NOW_MS`.
fn normalize_state(a: &mut App) {
    a.prefs = Prefs {
        launched: true,
        setup_done: true,
        ..Prefs::default()
    };
    a.sep = '.';
    a.mcp_command =
        crate::model::mcp_command(Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"));
    if a.recheck_at_ms.is_none() && matches!(a.setup, crate::model::Setup::Blocked(_)) {
        a.recheck_at_ms = Some(FIXED_NOW_MS + crate::model::RECHECK_MS);
    }
    a.now_ms = FIXED_NOW_MS;
}

/// Lowercase, collapsing non-alphanumerics to `-` and trimming leading/trailing `-`.
fn slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = true;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    if out.ends_with('-') {
        out.pop();
    }
    out
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Off-screen windows are never key, so AppKit would draw them inactive (grey default buttons and
/// titles). In this short-lived capture process every window answers that it is active.
fn draw_windows_active() {
    unsafe extern "C-unwind" fn yes(_: &AnyObject, _: Sel) -> Bool {
        Bool::YES
    }
    // SAFETY: a method with the signature `BOOL (id, SEL)`, as its type encoding says.
    let imp: Imp =
        unsafe { std::mem::transmute(yes as unsafe extern "C-unwind" fn(&AnyObject, Sel) -> Bool) };
    let window = NSWindow::class();
    for (class, name) in [
        (NSApplication::class(), c"isActive"),
        (window, c"isKeyWindow"),
        (window, c"isMainWindow"),
        (window, c"hasKeyAppearance"),
        (window, c"hasMainAppearance"),
        (window, c"_hasKeyAppearance"),
        (window, c"_hasActiveAppearance"),
        (window, c"_hasActiveControls"),
    ] {
        // SAFETY: both classes are registered; the encoding matches `yes`.
        unsafe {
            objc2::ffi::class_replaceMethod(
                std::ptr::from_ref(class).cast_mut(),
                Sel::register(name),
                imp,
                c"B@:".as_ptr(),
            );
        }
    }
}

pub fn run(dir: PathBuf, icons_dir: Option<PathBuf>) -> Result<(), String> {
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mtm = MainThreadMarker::new().ok_or("capture mode must start on the main thread")?;
    let home =
        std::env::temp_dir().join(format!("vmmate-statusbar-capture-{}", std::process::id()));
    render::set_icon_home(&home);
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let delegate = CaptureDelegate::new(mtm, dir, home, icons_dir);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_slugs_are_non_empty_and_unique() {
        let mut seen = HashSet::new();
        for (name, _) in crate::fixtures::states() {
            let s = slug(name);
            assert!(!s.is_empty(), "empty slug for {name:?}");
            assert!(!s.starts_with('-') && !s.ends_with('-'), "edge dash: {s}");
            assert!(!s.contains("--"), "double dash in {s}");
            assert!(seen.insert(s.clone()), "duplicate slug {s:?} for {name:?}");
        }
    }

    #[test]
    fn normalize_state_pins_timings() {
        let (_, mut blocked) = crate::fixtures::states()
            .into_iter()
            .find(|(n, _)| *n == "Preflight blocked")
            .expect("Preflight blocked fixture");
        normalize_state(&mut blocked);
        assert_eq!(blocked.now_ms, FIXED_NOW_MS);
        assert_eq!(
            blocked.recheck_at_ms,
            Some(FIXED_NOW_MS + crate::model::RECHECK_MS)
        );
    }
}
