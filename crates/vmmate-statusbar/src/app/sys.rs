//! Small AppKit/Foundation services: clipboard, Finder, VoiceOver announcements, the ready
//! notification, the login item, alerts, the file panel, preferences, locale.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, msg_send};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityAnnouncementKey,
    NSAccessibilityAnnouncementRequestedNotification, NSAccessibilityPostNotificationWithUserInfo,
    NSAccessibilityPriorityKey, NSAccessibilityPriorityLevel, NSAlert, NSAlertStyle, NSApplication,
    NSEvent, NSEventMask, NSOpenPanel, NSPasteboard, NSPasteboardTypeString, NSView, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSBundle, NSDictionary, NSLocale, NSNumber, NSString, NSURL, NSUserDefaults,
};

use crate::prefs::Prefs;

#[link(name = "ServiceManagement", kind = "framework")]
unsafe extern "C" {}
#[link(name = "UserNotifications", kind = "framework")]
unsafe extern "C" {}

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

pub fn copy_text(s: &str) {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    // SAFETY: the static is a valid pasteboard type.
    pb.setString_forType(&ns(s), unsafe { NSPasteboardTypeString });
}

/// Encode an `NSBitmapImageRep` as PNG bytes.
pub fn bitmap_png(rep: &objc2_app_kit::NSBitmapImageRep) -> Option<Vec<u8>> {
    use objc2_app_kit::NSBitmapImageFileType;
    let props: Retained<NSDictionary<objc2_app_kit::NSBitmapImageRepPropertyKey, AnyObject>> =
        NSDictionary::new();
    // SAFETY: an empty property dictionary is valid for PNG.
    let data =
        unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props) }?;
    Some(data.to_vec())
}

/// The window as a PNG, drawn by the app itself (its frame view: title bar and content),
/// for drive mode's per-state screenshots. No screen-recording permission involved.
pub fn window_png(w: &objc2_app_kit::NSWindow) -> Option<Vec<u8>> {
    let content = w.contentView()?;
    // SAFETY: superview of a window's content view is its frame view (or None).
    let view = unsafe { content.superview() }.unwrap_or(content);
    let rect = view.bounds();
    let rep = view.bitmapImageRepForCachingDisplayInRect(rect)?;
    view.cacheDisplayInRect_toBitmapImageRep(rect, &rep);
    bitmap_png(&rep)
}

/// Like [`window_png`], drawn at an explicit backing `scale` (e.g. `2.0` for 2x) under the
/// window's effective appearance, even when off-screen or on a 1x display.
pub fn window_png_scale(w: &objc2_app_kit::NSWindow, scale: f64) -> Option<Vec<u8>> {
    use objc2_app_kit::{NSAppearanceCustomization, NSBitmapImageRep, NSCalibratedRGBColorSpace};
    let content = w.contentView()?;
    // SAFETY: superview of a window's content view is its frame view (or None).
    let view = unsafe { content.superview() }.unwrap_or(content);
    view.layoutSubtreeIfNeeded();
    let rect = view.bounds();
    let pw = (rect.size.width * scale).round() as isize;
    let ph = (rect.size.height * scale).round() as isize;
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
    rep.setSize(rect.size);
    let eff = w.effectiveAppearance();
    {
        let draw = block2::StackBlock::new(|| {
            view.cacheDisplayInRect_toBitmapImageRep(rect, &rep);
        });
        eff.performAsCurrentDrawingAppearance(&draw);
    }
    bitmap_png(&rep)
}

pub fn show_in_finder(p: &Path) {
    let url = NSURL::fileURLWithPath(&ns(&p.to_string_lossy()));
    NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_slice(&[&*url]));
}

pub fn reduce_motion() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

/// The user's decimal separator (1D: locale decimal separator).
pub fn decimal_separator() -> char {
    NSLocale::autoupdatingCurrentLocale()
        .decimalSeparator()
        .to_string()
        .chars()
        .next()
        .unwrap_or('.')
}

/// VoiceOver announcement (6A: setup finished, run started, verified, failed).
pub fn announce(mtm: MainThreadMarker, text: &str) {
    let app = NSApplication::sharedApplication(mtm);
    let msg = ns(text);
    let prio = NSNumber::numberWithInteger(NSAccessibilityPriorityLevel::High.0);
    // SAFETY: the statics are valid keys/notification names; values are NSString/NSNumber.
    unsafe {
        let info: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_slices(
            &[NSAccessibilityAnnouncementKey, NSAccessibilityPriorityKey],
            &[&*msg as &AnyObject, &*prio as &AnyObject],
        );
        NSAccessibilityPostNotificationWithUserInfo(
            &app,
            NSAccessibilityAnnouncementRequestedNotification,
            Some(&info),
        );
    }
}

pub fn bundled() -> bool {
    NSBundle::mainBundle().bundleIdentifier().is_some()
}

/// A user notification (1A: "vmmate is ready …"). Needs an app bundle; an unbundled dev
/// build prints it instead.
pub fn notify(text: &str) {
    notify_as("vmmate.ready", text)
}

/// [`notify`] under its own identifier: a notification with the same one replaces the earlier
/// (a launch's crash notice has one per run, so it never replaces another's).
pub fn notify_as(id: &str, text: &str) {
    if !bundled() {
        eprintln!("vmmate-statusbar: notification: {text}");
        return;
    }
    ask_to_notify(|_| {});
    post(id, text, |_| {});
}

/// The reminder of the trial's last days, only where the person allows notifications. It counts as
/// shown (`vmmate_key::claim_notice`) once macOS has taken it; until then the next read of the
/// trial tries again, or a launcher shows its alert.
pub fn remind_of_trial(home: std::path::PathBuf, text: String) {
    if !bundled() || home.join(vmmate_key::NOTICE_FILE).exists() {
        return;
    }
    ask_to_notify(move |granted| {
        if granted && vmmate_key::claim_notice(&home) {
            let home = home.clone();
            post("vmmate.trial", &text, move |taken| {
                if !taken {
                    vmmate_key::release_notice(&home);
                }
            });
        }
    });
}

fn notification_center() -> Option<*mut AnyObject> {
    let cls = AnyClass::get(c"UNUserNotificationCenter")?;
    // SAFETY: documented UserNotifications API; the app is bundled (every caller checks).
    let center: *mut AnyObject = unsafe { msg_send![cls, currentNotificationCenter] };
    (!center.is_null()).then_some(center)
}

/// Ask macOS whether notifications are allowed (it asks the person the first time only).
fn ask_to_notify(answer: impl Fn(bool) + Send + 'static) {
    let Some(center) = notification_center() else {
        return;
    };
    let done =
        block2::RcBlock::new(move |granted: Bool, _err: *mut AnyObject| answer(granted.as_bool()));
    // SAFETY: documented UserNotifications API; the center copies the block. alert | sound = 4 | 2
    unsafe {
        let _: () =
            msg_send![center, requestAuthorizationWithOptions: 6usize, completionHandler: &*done];
    }
}

/// Hand a notification to macOS; `taken` hears whether it was accepted.
fn post(id: &str, text: &str, taken: impl Fn(bool) + Send + 'static) {
    let (Some(center), Some(content_cls), Some(req_cls)) = (
        notification_center(),
        AnyClass::get(c"UNMutableNotificationContent"),
        AnyClass::get(c"UNNotificationRequest"),
    ) else {
        taken(false);
        return;
    };
    let done = block2::RcBlock::new(move |err: *mut AnyObject| taken(err.is_null()));
    // SAFETY: documented UserNotifications API, called with objects of the right classes.
    unsafe {
        let content: *mut AnyObject = msg_send![content_cls, new];
        let _: () = msg_send![content, setTitle: &*ns(crate::copy::APP)];
        let _: () = msg_send![content, setBody: &*ns(text)];
        let req: *mut AnyObject = msg_send![req_cls, requestWithIdentifier: &*ns(id), content: content, trigger: std::ptr::null::<AnyObject>()];
        let _: () = msg_send![center, addNotificationRequest: req, withCompletionHandler: &*done];
        let _: () = msg_send![content, release];
    }
}

/// `SMAppService.mainApp` (7B "Open at login", off by default). Needs an app bundle.
fn main_app_service() -> Option<*mut AnyObject> {
    if !bundled() {
        return None;
    }
    let cls = AnyClass::get(c"SMAppService")?;
    // SAFETY: class method returning an autoreleased SMAppService.
    let s: *mut AnyObject = unsafe { msg_send![cls, mainAppService] };
    (!s.is_null()).then_some(s)
}

pub fn login_item_enabled() -> bool {
    // SMAppServiceStatusEnabled = 1
    // SAFETY: s| unsafe {|s is the non-null SMAppService main_app_service returned; `status` takes no
    // arguments and returns an NSInteger (SMAppServiceStatus).
    main_app_service().is_some_and(|s| unsafe {
        let st: isize = msg_send![s, status];
        st == 1
    })
}

pub fn set_login_item(on: bool) -> Result<(), String> {
    let s = main_app_service().ok_or("Open at login needs the installed VMMate app")?;
    let mut err: *mut AnyObject = std::ptr::null_mut();
    // SAFETY: documented SMAppService API with an NSError out-pointer.
    let ok: bool = unsafe {
        if on {
            msg_send![s, registerAndReturnError: &mut err]
        } else {
            msg_send![s, unregisterAndReturnError: &mut err]
        }
    };
    if ok {
        Ok(())
    } else {
        Err("macOS refused the login item change".into())
    }
}

#[link(name = "UniformTypeIdentifiers", kind = "framework")]
unsafe extern "C" {}

/// The home folder of this macOS account, from the user database (`HOME` can be anything).
fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0 as libc::c_char; 16 << 10];
    // SAFETY: passwd is plain data, for which all-zero is a valid value.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: pw, buf (with its length) and out are valid for the call; the strings in pw point
    // into buf, which outlives their use below.
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut pw,
            buf.as_mut_ptr(),
            buf.len(),
            &mut out,
        )
    };
    if rc != 0 || out.is_null() || pw.pw_dir.is_null() {
        return None;
    }
    // SAFETY: pw_dir is a NUL-terminated string inside buf.
    let dir = unsafe { std::ffi::CStr::from_ptr(pw.pw_dir) };
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
}

/// macOS's side of [`crate::open_with`], for the running app.
pub struct OpenWith {
    app: Option<PathBuf>,
    allowed: bool,
}

impl OpenWith {
    pub fn new(home: &Path) -> OpenWith {
        let app = bundled().then(|| PathBuf::from(NSBundle::mainBundle().bundlePath().to_string()));
        let allowed = !cfg!(test)
            && crate::open_with::is_installed(
                app.as_deref(),
                home,
                vmmate_brand::home_override().is_some(),
                account_home().as_deref(),
            );
        OpenWith { app, allowed }
    }

    /// The type macOS gives files with this extension (a `UTType`).
    fn content_type(extension: &str) -> Option<Retained<AnyObject>> {
        let cls = AnyClass::get(c"UTType")?;
        // SAFETY: documented UniformTypeIdentifiers API: a string in, a UTType or nil out.
        unsafe { msg_send![cls, typeWithFilenameExtension: &*ns(extension)] }
    }
}

impl crate::open_with::System for OpenWith {
    fn allowed(&self) -> bool {
        self.allowed
    }

    fn asked(&self) -> bool {
        NSUserDefaults::standardUserDefaults().boolForKey(&ns(OPEN_WITH_ASKED))
    }

    fn set_asked(&self) -> bool {
        let d = NSUserDefaults::standardUserDefaults();
        d.setBool_forKey(true, &ns(OPEN_WITH_ASKED));
        // SAFETY: documented NSUserDefaults API without arguments: written before macOS is asked.
        unsafe { msg_send![&*d, synchronize] }
    }

    fn is_ours(&self, extension: &str) -> bool {
        let (Some(app), Some(t)) = (&self.app, Self::content_type(extension)) else {
            return false;
        };
        let ws = NSWorkspace::sharedWorkspace();
        // SAFETY: documented NSWorkspace API: a UTType in, an NSURL or nil out.
        let url: Option<Retained<NSURL>> =
            unsafe { msg_send![&*ws, URLForApplicationToOpenContentType: &*t] };
        url.and_then(|u| u.path())
            .is_some_and(|p| Path::new(&p.to_string()) == app)
    }

    fn ask(&self, extension: &str) {
        let (true, Some(app), Some(t)) = (self.allowed, &self.app, Self::content_type(extension))
        else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let ext = extension.to_string();
        let done = block2::RcBlock::new(move |err: *mut AnyObject| {
            if !err.is_null() {
                eprintln!("vmmate-statusbar: macOS keeps another app for .{ext} files");
            }
            let _ = tx.send(());
        });
        let url = NSURL::fileURLWithPath(&ns(&app.to_string_lossy()));
        // SAFETY: documented NSWorkspace API; macOS copies the block and calls it once, after it
        // asked the person where it needs to.
        unsafe {
            let _: () = msg_send![&*NSWorkspace::sharedWorkspace(),
                setDefaultApplicationAtURL: &*url,
                toOpenContentType: &*t,
                completionHandler: &*done];
        }
        // the block's sender goes with macOS's copy, so this ends too if it is never called
        drop(done);
        let _ = rx.recv();
    }
}

/// Bring another process's window to the front.
pub fn activate_pid(pid: i32) {
    let Some(cls) = AnyClass::get(c"NSRunningApplication") else {
        return;
    };
    // SAFETY: documented NSRunningApplication API.
    unsafe {
        let app: *mut AnyObject = msg_send![cls, runningApplicationWithProcessIdentifier: pid];
        if !app.is_null() {
            // NSApplicationActivateAllWindows = 1
            let _: Bool = msg_send![app, activateWithOptions: 1usize];
        }
    }
}

/// Configure an `NSAlert`'s buttons: Escape presses the last one (when there are two or more).
/// When the first destroys something, Return presses that button instead, and [`escape_presses`]
/// adds Escape.
fn configure_alert_buttons(a: &NSAlert, count: usize, destructive: bool) {
    let btns = a.buttons();
    if destructive && let Some(first) = btns.firstObject() {
        first.setHasDestructiveAction(true);
        // Return must not confirm it.
        first.setKeyEquivalent(&ns(""));
    }
    if count >= 2
        && let Some(cancel) = btns.iter().nth(count - 1)
    {
        cancel.setKeyEquivalent(&ns("\u{1b}"));
        if destructive && let Some(cell) = cancel.cell() {
            a.layout();
            // SAFETY: an NSButton's cell is an NSButtonCell.
            let _: () = unsafe { msg_send![&*a.window(), setDefaultButtonCell: &*cell] };
        }
    }
}

/// Escape presses button `index` of `a` while it is the front modal window: a button has one key, and
/// the default's is Return. The caller removes the monitor.
fn escape_presses(a: &NSAlert, index: usize) -> Option<Retained<AnyObject>> {
    const ESCAPE: u16 = 53;
    let cancel = a.buttons().iter().nth(index)?;
    let window = a.window();
    let app = NSApplication::sharedApplication(window.mtm());
    let block = block2::RcBlock::new(move |e: std::ptr::NonNull<NSEvent>| {
        // SAFETY: AppKit passes a valid event.
        let ev = unsafe { e.as_ref() };
        if ev.keyCode() == ESCAPE && app.modalWindow().is_some_and(|w| w == window) {
            // SAFETY: a plain action message on a live button.
            unsafe { cancel.performClick(None) };
            return std::ptr::null_mut();
        }
        e.as_ptr()
    });
    // SAFETY: the block returns the event it was given, or null.
    unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block) }
}

/// Build an `NSAlert` without showing or running it.
pub fn build_alert(
    mtm: MainThreadMarker,
    title: &str,
    text: &str,
    buttons: &[&str],
    warning: bool,
    destructive: bool,
    accessory: Option<&NSView>,
) -> Retained<NSAlert> {
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns(title));
    a.setInformativeText(&ns(text));
    if warning {
        a.setAlertStyle(NSAlertStyle::Warning);
    }
    for b in buttons {
        a.addButtonWithTitle(&ns(b));
    }
    configure_alert_buttons(&a, buttons.len(), destructive);
    a.setAccessoryView(accessory);
    a
}

/// The button an alert ended with (`NSAlertFirstButtonReturn` = 1000), or `usize::MAX` when it ended
/// without one, so that is never taken for the first button.
fn pressed(response: isize) -> usize {
    usize::try_from(response - 1000).unwrap_or(usize::MAX)
}

/// A modal alert; returns the index of the button pressed (0 = first).
pub fn alert(
    mtm: MainThreadMarker,
    title: &str,
    text: &str,
    buttons: &[&str],
    warning: bool,
    destructive: bool,
    accessory: Option<&NSView>,
) -> usize {
    let a = build_alert(mtm, title, text, buttons, warning, destructive, accessory);
    activate(mtm);
    let escape = (destructive && buttons.len() >= 2)
        .then(|| escape_presses(&a, buttons.len() - 1))
        .flatten();
    let r = a.runModal();
    if let Some(m) = escape {
        // SAFETY: `m` is the monitor AppKit returned.
        unsafe { NSEvent::removeMonitor(&m) };
    }
    pressed(r)
}

/// A modal alert that distinguishes an explicit button click from closing or aborting
/// the modal (such as quitting). Returns `Some(index)` only when a button was clicked;
/// returns `None` otherwise so callers never treat dismissal as an answer. When
/// `escape_first` is true, button 0 stays the default (Return) and plain Escape also
/// clicks button 0 on this alert's window.
pub fn alert_choice(
    mtm: MainThreadMarker,
    title: &str,
    text: &str,
    buttons: &[&str],
    warning: bool,
    escape_first: bool,
) -> Option<usize> {
    use objc2_app_kit::{NSEvent, NSEventMask, NSEventModifierFlags};
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns(title));
    a.setInformativeText(&ns(text));
    if warning {
        a.setAlertStyle(NSAlertStyle::Warning);
    }
    let mut first_btn = None;
    for b in buttons {
        let btn = a.addButtonWithTitle(&ns(b));
        if first_btn.is_none() {
            first_btn = Some(btn);
        }
    }
    let monitor = if escape_first && let Some(btn) = first_btn {
        // Keep button 0 as the default button (Return) even when its title is "Cancel",
        // while letting plain Escape also click it on this alert's window.
        btn.setKeyEquivalent(&ns("\r"));
        let alert_win = a.window();
        let handler: block2::RcBlock<dyn Fn(std::ptr::NonNull<NSEvent>) -> *mut NSEvent> =
            block2::RcBlock::new(move |ev: std::ptr::NonNull<NSEvent>| -> *mut NSEvent {
                // SAFETY: AppKit passes a valid NSEvent pointer to local monitors on the main
                // thread, valid for the duration of this callback.
                let e = unsafe { ev.as_ref() };
                let has_mod = e.modifierFlags().intersects(
                    NSEventModifierFlags::Command
                        | NSEventModifierFlags::Control
                        | NSEventModifierFlags::Option
                        | NSEventModifierFlags::Shift,
                );
                let same_win = e
                    .window(mtm)
                    .is_some_and(|w| std::ptr::eq(&*w, &*alert_win));
                // macOS virtual key code 53 is Escape.
                if e.keyCode() == 53 && !has_mod && same_win {
                    // SAFETY: `btn` is the alert's retained first button on the main thread;
                    // passing `None` as sender is standard for `performClick:`.
                    unsafe { btn.performClick(None) };
                    return std::ptr::null_mut();
                }
                ev.as_ptr()
            });
        // SAFETY: `handler` returns either null (consumed) or the original valid `NSEvent`
        // pointer; the returned monitor token is removed unconditionally after `runModal`.
        unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &handler)
        }
    } else {
        None
    };
    activate(mtm);
    let r = a.runModal();
    if let Some(m) = monitor {
        // SAFETY: `m` is the token returned by `addLocalMonitorForEventsMatchingMask_handler`.
        unsafe { NSEvent::removeMonitor(&m) };
    }
    r.checked_sub(1000)
        .and_then(|d| usize::try_from(d).ok())
        .filter(|&i| i < buttons.len())
}

/// A question another app can bring up while the person is typing (a file opened from the
/// Finder): only a click presses the first button. Return and Escape press the second, Cancel,
/// which has the keyboard focus too, so that Space does not press the first either. None: the
/// alert ended without a button.
pub fn alert_click(
    mtm: MainThreadMarker,
    title: &str,
    text: &str,
    buttons: &[&str],
) -> Option<usize> {
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns(title));
    a.setInformativeText(&ns(text));
    for b in buttons {
        a.addButtonWithTitle(&ns(b));
    }
    if let Some(first) = a.buttons().firstObject() {
        first.setKeyEquivalent(&ns(""));
    }
    if let Some(cancel) = a.buttons().iter().nth(1) {
        a.layout();
        if let Some(cell) = cancel.cell() {
            // SAFETY: an NSButton's cell is an NSButtonCell.
            let _: () = unsafe { msg_send![&*a.window(), setDefaultButtonCell: &*cell] };
        }
        a.window().setInitialFirstResponder(Some(&cancel));
    }
    let escape = escape_presses(&a, 1);
    activate(mtm);
    let i = pressed(a.runModal());
    if let Some(m) = escape {
        // SAFETY: `m` is the monitor AppKit returned.
        unsafe { NSEvent::removeMonitor(&m) };
    }
    (i < buttons.len()).then_some(i)
}

/// A modal alert whose default (Return) button is `default` and whose Escape button is `cancel`.
/// None: the alert ended without a button.
pub fn alert_default(
    mtm: MainThreadMarker,
    title: &str,
    text: &str,
    buttons: &[&str],
    default: usize,
    cancel: usize,
) -> Option<usize> {
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns(title));
    a.setInformativeText(&ns(text));
    for b in buttons {
        a.addButtonWithTitle(&ns(b));
    }
    for (idx, btn) in a.buttons().iter().enumerate() {
        if idx != default {
            btn.setKeyEquivalent(&ns(""));
        }
    }
    if let Some(def) = a.buttons().iter().nth(default) {
        a.layout();
        def.setKeyEquivalent(&ns("\r"));
        if let Some(cell) = def.cell() {
            // SAFETY: an NSButton's cell is an NSButtonCell.
            let _: () = unsafe { msg_send![&*a.window(), setDefaultButtonCell: &*cell] };
        }
        a.window().setInitialFirstResponder(Some(&def));
    }
    let escape = escape_presses(&a, cancel);
    activate(mtm);
    let i = pressed(a.runModal());
    if let Some(m) = escape {
        // SAFETY: `m` is the monitor AppKit returned.
        unsafe { NSEvent::removeMonitor(&m) };
    }
    (i < buttons.len()).then_some(i)
}

/// An alert with a "Details" disclosure, plus the views needed to open or close it.
pub struct BuiltDetailsAlert {
    pub alert: Retained<NSAlert>,
    view: Retained<NSView>,
    toggle: Retained<objc2_app_kit::NSButton>,
    field: Retained<objc2_app_kit::NSTextField>,
    closed_height: f64,
}

impl BuiltDetailsAlert {
    /// Open or close the "Details" disclosure and lay out the alert.
    pub fn set_open(&self, open: bool) {
        use objc2_foundation::{NSPoint, NSSize};
        let fh = if open {
            self.field.frame().size.height + 6.0
        } else {
            0.0
        };
        let w = self.view.frame().size.width;
        self.view
            .setFrameSize(NSSize::new(w, self.closed_height + fh));
        // the disclosure row stays on top, the text under it
        let field_view: &NSView = &self.field;
        for sub in self.view.subviews().iter() {
            if !std::ptr::eq(&*sub, field_view) {
                let o = sub.frame().origin;
                sub.setFrameOrigin(NSPoint::new(o.x, fh));
            }
        }
        self.toggle.setState(if open { 1 } else { 0 });
        self.toggle.setAccessibilityLabel(Some(&ns(&format!(
            "{}, {}",
            crate::copy::TECH_DETAILS,
            if open { "expanded" } else { "collapsed" }
        ))));
        self.field.setHidden(!open);
        self.alert.layout();
    }
}

thread_local! {
    static DETAILS: std::cell::RefCell<Option<BuiltDetailsAlert>> = const { std::cell::RefCell::new(None) };
}

/// A modal alert with plain text and, under it, a closed "Details" disclosure holding
/// `details` (the raw message, selectable). `target` gets `onAlertDetails:` from the
/// disclosure (it calls [`toggle_details`]). With `report` there is a "Report a Problem…" button too;
/// true when it was pressed. Return and Escape both press OK.
pub fn alert_details(
    mtm: MainThreadMarker,
    title: &str,
    text: &str,
    details: &str,
    report: bool,
    target: &AnyObject,
) -> bool {
    let buttons = ["OK", crate::copy::MENU_REPORT];
    let shown = if report { &buttons[..] } else { &buttons[..1] };
    let built = build_alert_details_buttons(mtm, title, text, details, shown, Some(target));
    if let Some(b) = built.alert.buttons().iter().nth(1) {
        b.setKeyEquivalent(&ns(""));
    }
    let escape = report.then(|| escape_presses(&built.alert, 0)).flatten();
    let i = run_details(mtm, built);
    if let Some(m) = escape {
        // SAFETY: `m` is the monitor AppKit returned.
        unsafe { NSEvent::removeMonitor(&m) };
    }
    i == 1
}

/// Build an alert with a closed "Details" disclosure without running it.
pub fn build_alert_details_buttons(
    mtm: MainThreadMarker,
    title: &str,
    text: &str,
    details: &str,
    buttons: &[&str],
    target: Option<&AnyObject>,
) -> BuiltDetailsAlert {
    use objc2_app_kit::{
        NSAccessibility, NSBezelStyle, NSButton, NSButtonType, NSFont, NSTextField,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns(title));
    a.setInformativeText(&ns(text));
    for b in buttons {
        a.addButtonWithTitle(&ns(b));
    }
    configure_alert_buttons(&a, buttons.len(), false);
    let w = 300.0;
    // SAFETY: when `target` is Some, it is alive for the alert and responds to `onAlertDetails:`.
    let toggle = unsafe {
        NSButton::buttonWithTitle_target_action(
            &ns(crate::copy::TECH_DETAILS),
            target,
            target.map(|_| objc2::sel!(onAlertDetails:)),
            mtm,
        )
    };
    toggle.setButtonType(NSButtonType::PushOnPushOff);
    toggle.setBezelStyle(NSBezelStyle::Disclosure);
    toggle.setTitle(&ns(""));
    toggle.setAccessibilityLabel(Some(&ns(&format!(
        "{}, collapsed",
        crate::copy::TECH_DETAILS
    ))));
    toggle.sizeToFit();
    let label = NSTextField::labelWithString(&ns(crate::copy::TECH_DETAILS), mtm);
    label.setAccessibilityElement(false);
    label.sizeToFit();
    let th = toggle.frame().size.height.max(label.frame().size.height);
    let field = NSTextField::wrappingLabelWithString(&ns(details), mtm);
    field.setSelectable(true);
    field.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(
        10.0,
        // SAFETY: reads AppKit's NSFontWeightRegular constant (an immutable CGFloat static).
        unsafe { objc2_app_kit::NSFontWeightRegular },
    )));
    field.setPreferredMaxLayoutWidth(w);
    let fh = field.fittingSize().height.min(200.0);
    field.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, fh)));
    field.setHidden(true);
    let view = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, th)),
    );
    toggle.setFrameOrigin(NSPoint::new(0.0, 0.0));
    label.setFrameOrigin(NSPoint::new(toggle.frame().size.width + 2.0, 0.0));
    view.addSubview(&toggle);
    view.addSubview(&label);
    view.addSubview(&field);
    a.setAccessoryView(Some(&view));
    BuiltDetailsAlert {
        alert: a,
        view,
        toggle,
        field,
        closed_height: th,
    }
}

/// [`alert_details`] with these buttons; returns the index of the one pressed (0 = first).
pub fn alert_details_buttons(
    mtm: MainThreadMarker,
    title: &str,
    text: &str,
    details: &str,
    buttons: &[&str],
    target: &AnyObject,
) -> usize {
    let built = build_alert_details_buttons(mtm, title, text, details, buttons, Some(target));
    run_details(mtm, built)
}

fn run_details(mtm: MainThreadMarker, built: BuiltDetailsAlert) -> usize {
    let alert = built.alert.clone();
    let outer = DETAILS.replace(Some(built));
    activate(mtm);
    let r = alert.runModal();
    DETAILS.set(outer);
    pressed(r)
}

/// Open or close the "Details" of the alert on screen.
pub fn toggle_details(open: bool) {
    DETAILS.with(|d| {
        if let Some(built) = d.borrow().as_ref() {
            built.set_open(open);
        }
    });
}

pub fn activate(mtm: MainThreadMarker) {
    #[allow(
        deprecated,
        reason = "a menu-bar app must force itself forward before a modal; the cooperative activate() replacement may not"
    )]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
}

/// "Install Windows App…": the standard open panel for one installer or program (.exe or
/// .msi). The person's pick is the only file vmmate reads.
pub fn pick_installer(mtm: MainThreadMarker) -> Option<PathBuf> {
    let p = NSOpenPanel::openPanel(mtm);
    p.setCanChooseDirectories(false);
    p.setCanChooseFiles(true);
    p.setAllowsMultipleSelection(false);
    #[allow(
        deprecated,
        reason = "allowedContentTypes takes UTType, which needs the uniform-type-identifiers binding this crate does not depend on"
    )]
    p.setAllowedFileTypes(Some(&NSArray::from_retained_slice(&[ns("exe"), ns("msi")])));
    p.setMessage(Some(&ns(crate::copy::PICK_INSTALLER)));
    p.setPrompt(Some(&ns("Install")));
    activate(mtm);
    // NSModalResponseOK = 1
    if p.runModal() != 1 {
        return None;
    }
    p.URLs().to_vec().first().and_then(|u| u.to_file_path())
}

/// The app's settings; `standard`: the app's own domain (not the drive or dev suite).
pub struct Defaults(Retained<NSUserDefaults>, bool);

/// The saved mark that VMMate asked macOS to open .exe and .msi files with it. No [`Prefs`] key:
/// removing VMMate's data keeps it, and so does an older version that doesn't know it.
const OPEN_WITH_ASKED: &str = "openWithAsked";

impl Defaults {
    pub fn open(dev: bool) -> Defaults {
        // Drive mode: its own suite, emptied at start (it shows first launch).
        if std::env::var_os("VMMATE_STATUSBAR_DRIVE").is_some() {
            let suite = ns("vmmate.statusbar.drive");
            NSUserDefaults::standardUserDefaults().removePersistentDomainForName(&suite);
            if let Some(d) =
                NSUserDefaults::initWithSuiteName(NSUserDefaults::alloc(), Some(&suite))
            {
                return Defaults(d, false);
            }
        }
        if dev {
            let d = NSUserDefaults::initWithSuiteName(
                NSUserDefaults::alloc(),
                Some(&ns("vmmate.statusbar.dev")),
            );
            if let Some(d) = d {
                return Defaults(d, false);
            }
        }
        Defaults(NSUserDefaults::standardUserDefaults(), true)
    }

    /// Remove every saved setting: vmmate's keys, and for the app's own domain the whole domain
    /// (`defaults delete <bundle id>`, also what AppKit keeps there).
    pub fn clear(&self) {
        let asked = self.0.boolForKey(&ns(OPEN_WITH_ASKED));
        for k in Prefs::keys() {
            self.0.removeObjectForKey(&ns(k));
        }
        if self.1
            && let Some(id) = NSBundle::mainBundle().bundleIdentifier()
        {
            self.0.removePersistentDomainForName(&id);
        }
        // once per macOS account, not per data folder
        if asked {
            self.0.setBool_forKey(true, &ns(OPEN_WITH_ASKED));
        }
    }

    pub fn load(&self) -> Prefs {
        let mut m = BTreeMap::new();
        for k in Prefs::keys() {
            if let Some(v) = self.0.stringForKey(&ns(k)) {
                m.insert(k.to_string(), v.to_string());
            }
        }
        Prefs::from_map(&m)
    }

    pub fn save(&self, p: &Prefs) {
        let m = p.to_map();
        for k in Prefs::keys() {
            match m.get(k) {
                // SAFETY: an NSString is a valid property-list value.
                Some(v) => unsafe { self.0.setObject_forKey(Some(&ns(v)), &ns(k)) },
                None => self.0.removeObjectForKey(&ns(k)),
            }
        }
    }
}
