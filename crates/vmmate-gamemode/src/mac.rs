//! The AppKit and GameController side, in the game's own process (main thread only): applies
//! [`crate::space`]'s decisions to winemac windows and hands the controller Home button to the game.
//!
//! Reached from winemac's lane glue through libvmmate_display (vmmate-display `vmm_gm_*`), which
//! winemac dlopens only with [`crate::SWITCH`] on. Every Objective-C class is looked up at run time:
//! GameController is dlopen'ed here (winemac does not link it), and macOS 27's Home button settings
//! manager is used only where the class exists.

use crate::Start;
use crate::space::{Action, ENTER_WAIT, Event, Policy, Report};
use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{msg_send, sel};
use std::cell::RefCell;
use std::ffi::{CStr, c_char, c_void};
use std::time::Instant;

/// NSWindowCollectionBehaviorFullScreenPrimary / FullScreenAuxiliary.
const PRIMARY: usize = 1 << 7;
const AUXILIARY: usize = 1 << 8;
/// NSWindowStyleMaskFullScreen.
const STYLE_FULLSCREEN: usize = 1 << 14;
/// GCSystemGestureStateDisabled: the press goes to the app, no system gesture runs.
const GESTURE_DISABLED: isize = 2;

/// One line on stderr (the run log), never a panic: `eprintln!` panics when stderr is gone (EPIPE),
/// which would abort the game (panic=abort) from inside an AppKit callback.
macro_rules! log {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($t)*);
    }};
}

thread_local! {
    static POLICY: RefCell<Policy> = RefCell::new(Policy::default());
    static STARTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn on_main() -> bool {
    // SAFETY: plain query.
    unsafe { libc::pthread_main_np() == 1 }
}

fn class(name: &CStr) -> Option<&'static AnyClass> {
    AnyClass::get(name)
}

fn responds(obj: &AnyObject, s: Sel) -> bool {
    // SAFETY: -[NSObject respondsToSelector:].
    let r: Bool = unsafe { msg_send![obj, respondsToSelector: s] };
    r.as_bool()
}

fn utf8(s: &AnyObject) -> Option<String> {
    // SAFETY: -[NSString UTF8String] (the receiver is checked to be a string first).
    unsafe {
        let ns = class(c"NSString")?;
        let ok: Bool = msg_send![s, isKindOfClass: ns];
        if !ok.as_bool() {
            return None;
        }
        let p: *const c_char = msg_send![s, UTF8String];
        (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
    }
}

fn nsstring(s: &CStr) -> Option<Retained<AnyObject>> {
    let ns = class(c"NSString")?;
    // SAFETY: +[NSString stringWithUTF8String:] with a NUL-terminated string.
    unsafe { msg_send![ns, stringWithUTF8String: s.as_ptr()] }
}

/// The main bundle's path and its `LSApplicationCategoryType`.
fn main_bundle() -> (String, Option<String>) {
    let Some(cls) = class(c"NSBundle") else {
        return (String::new(), None);
    };
    // SAFETY: NSBundle getters (nullable results checked).
    unsafe {
        let b: Option<Retained<AnyObject>> = msg_send![cls, mainBundle];
        let Some(b) = b else {
            return (String::new(), None);
        };
        let path: Option<Retained<AnyObject>> = msg_send![&*b, bundlePath];
        let path = path.and_then(|p| utf8(&p)).unwrap_or_default();
        let info: Option<Retained<AnyObject>> = msg_send![&*b, infoDictionary];
        let cat = info
            .zip(nsstring(c"LSApplicationCategoryType"))
            .and_then(|(i, k)| {
                let v: Option<Retained<AnyObject>> = msg_send![&*i, objectForKey: &*k];
                v.and_then(|v| utf8(&v))
            });
        (path, cat)
    }
}

/// GameController, loaded once; `None` when it cannot be.
fn game_controller() -> Option<*mut c_void> {
    static H: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let h = *H.get_or_init(|| {
        // SAFETY: dlopen of a system framework by its absolute path.
        unsafe {
            libc::dlopen(
                c"/System/Library/Frameworks/GameController.framework/GameController".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            ) as usize
        }
    });
    (h != 0).then_some(h as *mut c_void)
}

/// Hands `controller`'s Home button to the front-most app (this game): whether it had one.
fn hand_home(controller: &AnyObject) -> bool {
    if !responds(controller, sel!(extendedGamepad)) {
        return false;
    }
    // SAFETY: GCController.extendedGamepad (nullable), GCExtendedGamepad.buttonHome (macOS 11,
    // nullable), GCControllerElement.preferredSystemGestureState (macOS 11, NSInteger).
    unsafe {
        let gp: Option<Retained<AnyObject>> = msg_send![controller, extendedGamepad];
        let Some(gp) = gp.filter(|g| responds(g, sel!(buttonHome))) else {
            return false;
        };
        let home: Option<Retained<AnyObject>> = msg_send![&*gp, buttonHome];
        let Some(home) = home.filter(|h| responds(h, sel!(setPreferredSystemGestureState:))) else {
            return false;
        };
        let _: () = msg_send![&*home, setPreferredSystemGestureState: GESTURE_DISABLED];
    }
    true
}

/// Every connected controller's Home button to the game, and each one that connects later.
fn home_start() -> usize {
    let Some(h) = game_controller() else {
        return 0;
    };
    let Some(gc) = class(c"GCController") else {
        return 0;
    };
    let mut n = 0;
    // SAFETY: +[GCController controllers] (NSArray), NSArray access.
    unsafe {
        let list: Option<Retained<AnyObject>> = msg_send![gc, controllers];
        if let Some(list) = list {
            let count: usize = msg_send![&*list, count];
            for i in 0..count {
                let c: Option<Retained<AnyObject>> = msg_send![&*list, objectAtIndex: i];
                n += usize::from(c.is_some_and(|c| hand_home(&c)));
            }
        }
    }
    // SAFETY: dlsym of GameController's exported notification name (an NSString * variable).
    let name = unsafe { libc::dlsym(h, c"GCControllerDidConnectNotification".as_ptr()) }
        .cast::<*mut AnyObject>();
    let (Some(center), Some(queue)) = (class(c"NSNotificationCenter"), class(c"NSOperationQueue"))
    else {
        return n;
    };
    if name.is_null() {
        return n;
    }
    let block = RcBlock::new(|note: *mut AnyObject| {
        // SAFETY: the notification (or nil); its object is the GCController that connected.
        let Some(note) = (unsafe { note.as_ref() }) else {
            return;
        };
        autoreleasepool(|_| {
            // SAFETY: -[NSNotification object].
            let c: Option<Retained<AnyObject>> = unsafe { msg_send![note, object] };
            if c.is_some_and(|c| hand_home(&c)) {
                log!("gamemode: home handed to the game (controller connected)");
            }
        });
    });
    // SAFETY: -[NSNotificationCenter addObserverForName:object:queue:usingBlock:] (the centre copies
    // the block and keeps the observer for the process's life; the token is never removed).
    unsafe {
        let center: Option<Retained<AnyObject>> = msg_send![center, defaultCenter];
        let queue: Option<Retained<AnyObject>> = msg_send![queue, mainQueue];
        if let (Some(center), Some(queue)) = (center, queue) {
            let token: Option<Retained<AnyObject>> = msg_send![
                &*center,
                addObserverForName: *name,
                object: core::ptr::null::<AnyObject>(),
                queue: &*queue,
                usingBlock: &*block
            ];
            std::mem::forget(token);
        }
    }
    n
}

/// macOS 27's Home button settings (system action, in-app action); `None` before 27.
fn home_settings() -> Option<(i64, i64)> {
    game_controller()?;
    let cls = class(c"GCControllerHomeButtonSettingsManager")?;
    // SAFETY: +new and the two read methods of GCControllerHomeButtonSettingsManager (macOS 27;
    // NSInteger results, a null error pointer).
    unsafe {
        let m: Option<Retained<AnyObject>> = msg_send![cls, new];
        let m = m?;
        let none = core::ptr::null_mut::<*mut AnyObject>();
        let s: isize = msg_send![&*m, readControllerHomeButtonSystemActionWithError: none];
        let a: isize = msg_send![&*m, readControllerHomeButtonInAppActionWithError: none];
        Some((s as i64, a as i64))
    }
}

/// Once per process: the Home button and the start line.
pub fn start() {
    if !on_main() || STARTED.with(|s| s.replace(true)) {
        return;
    }
    autoreleasepool(|_| {
        observe_activation();
        let (bundle, category) = main_bundle();
        let s = Start {
            pid: std::process::id(),
            bundle,
            category,
            home: home_start(),
            settings: home_settings(),
        };
        log!("{}", s.line());
    });
}

/// Window `win` (a winemac NSWindow) reported its state; applies the policy's answer.
///
/// # Safety
/// `win` is null or a live NSWindow; call on the main thread.
pub unsafe fn report(win: *mut AnyObject, r: Report) {
    if !on_main() {
        return;
    }
    // SAFETY: caller contract.
    let Some(w) = (unsafe { win.as_ref() }) else {
        return;
    };
    start();
    let action = POLICY.with(|p| p.borrow_mut().report(win as usize, r, Instant::now()));
    // SAFETY: NSWindow and NSObject messages on the main thread.
    unsafe {
        match action {
            Action::Nothing => {}
            Action::Enter => {
                let style: usize = msg_send![w, styleMask];
                if style & STYLE_FULLSCREEN != 0 {
                    // still in its Space (AppKit's answer to an exit given up never came): a
                    // toggle would take it out, so it is in
                    POLICY.with(|p| p.borrow_mut().event(win as usize, Event::Entered));
                    return;
                }
                let b: usize = msg_send![w, collectionBehavior];
                let want = (b | PRIMARY) & !AUXILIARY;
                if want != b {
                    let _: () = msg_send![w, setCollectionBehavior: want];
                }
                // on the next turn of the run loop: never inside winemac's frame handling
                let _: () = msg_send![w, performSelector: sel!(toggleFullScreen:), withObject: core::ptr::null::<AnyObject>(), afterDelay: 0.0f64];
                // a check once the entry should have been confirmed (Action::Refused otherwise)
                recheck(w, ENTER_WAIT.as_secs_f64() + 0.1);
                log!("gamemode: space enter window={win:p}");
            }
            Action::Exit => {
                let style: usize = msg_send![w, styleMask];
                if style & STYLE_FULLSCREEN != 0 {
                    let _: () = msg_send![w, performSelector: sel!(toggleFullScreen:), withObject: core::ptr::null::<AnyObject>(), afterDelay: 0.0f64];
                    log!("gamemode: space exit window={win:p}");
                } else {
                    // never entered (winemac refused the toggle): nothing for AppKit to answer
                    POLICY.with(|p| p.borrow_mut().event(win as usize, Event::Exited));
                    restore(w);
                }
            }
            Action::Later(d) => recheck(w, d.as_secs_f64()),
            Action::Refused => {
                restore(w);
                log!("gamemode: space entry not confirmed, given up window={win:p}");
            }
            Action::Overdue => {
                restore(w);
                recheck(w, crate::space::GAP.as_secs_f64());
                log!("gamemode: space exit not confirmed window={win:p}");
            }
        }
    }
}

/// The window back to winemac's own collection behaviour (`adjustFullScreenBehavior:`, which no
/// longer finds it held): FullScreenPrimary from an entry is dropped where winemac would not set it.
fn restore(w: &AnyObject) {
    if responds(w, sel!(adjustFullScreenBehavior:)) {
        // SAFETY: WineWindow's -adjustFullScreenBehavior:(NSWindowCollectionBehavior) on the main thread.
        unsafe {
            let b: usize = msg_send![w, collectionBehavior];
            let _: () = msg_send![w, adjustFullScreenBehavior: b];
        }
    }
}

/// winemac's own recomputation (`updateFullscreen`, which reports again: the glue's contract) after
/// `secs`, on the main run loop.
fn recheck(w: &AnyObject, secs: f64) {
    if responds(w, sel!(updateFullscreen)) {
        // SAFETY: -[NSObject performSelector:withObject:afterDelay:] (the window is retained until then).
        unsafe {
            let _: () = msg_send![w, performSelector: sel!(updateFullscreen), withObject: core::ptr::null::<AnyObject>(), afterDelay: secs];
        }
    }
}

/// Every winemac window reports again when the app becomes active (a covering window of an app that
/// was in the background enters its Space then) and when winemac captures or releases the displays
/// (its lane glue in cocoa_app.m posts [`CAPTURE_CHANGED`]): a captured display puts its shield over
/// the window's Space, so the window leaves it, and comes back once they are released.
fn observe_activation() {
    observe(c"NSApplicationDidBecomeActiveNotification");
    observe(CAPTURE_CHANGED);
}

/// The notification winemac's lane glue posts when `areDisplaysCaptured` changes.
const CAPTURE_CHANGED: &CStr = c"VMMateDisplayCaptureDidChange";

fn observe(name: &CStr) {
    let (Some(center), Some(queue), Some(name)) = (
        class(c"NSNotificationCenter"),
        class(c"NSOperationQueue"),
        nsstring(name),
    ) else {
        return;
    };
    let block = RcBlock::new(|_note: *mut AnyObject| {
        let Some(app_cls) = class(c"NSApplication") else {
            return;
        };
        autoreleasepool(|_| {
            // SAFETY: +[NSApplication sharedApplication], -windows (NSArray), NSArray access.
            unsafe {
                let app: Option<Retained<AnyObject>> = msg_send![app_cls, sharedApplication];
                let Some(app) = app else { return };
                let wins: Option<Retained<AnyObject>> = msg_send![&*app, windows];
                let Some(wins) = wins else { return };
                let n: usize = msg_send![&*wins, count];
                for i in 0..n {
                    let w: Option<Retained<AnyObject>> = msg_send![&*wins, objectAtIndex: i];
                    if let Some(w) = w {
                        recheck(&w, 0.0);
                    }
                }
            }
        });
    });
    // SAFETY: as in home_start (the centre copies the block; the observer lives as long as the process).
    unsafe {
        let center: Option<Retained<AnyObject>> = msg_send![center, defaultCenter];
        let queue: Option<Retained<AnyObject>> = msg_send![queue, mainQueue];
        if let (Some(center), Some(queue)) = (center, queue) {
            let token: Option<Retained<AnyObject>> = msg_send![
                &*center,
                addObserverForName: &*name,
                object: core::ptr::null::<AnyObject>(),
                queue: &*queue,
                usingBlock: &*block
            ];
            std::mem::forget(token);
        }
    }
}

/// AppKit's answer `code` (1 entered, 2 exited, 3 failed to enter, 4 closing) about `win`.
pub fn event(win: *mut AnyObject, code: i32) {
    if !on_main() || win.is_null() {
        return;
    }
    let Some(e) = Event::from_code(code) else {
        return;
    };
    let left = POLICY.with(|p| {
        let mut p = p.borrow_mut();
        p.event(win as usize, e);
        e == Event::Exited && p.left(win as usize)
    });
    match e {
        Event::Entered => log!("gamemode: space entered window={win:p}"),
        Event::Exited if left => log!("gamemode: space left by the person window={win:p}"),
        Event::Failed => log!("gamemode: space entry failed window={win:p}"),
        _ => {}
    }
}

/// Whether the policy holds `win` in a Space (winemac keeps it fullscreen-primary).
#[must_use]
pub fn holds(win: *mut AnyObject) -> bool {
    on_main() && !win.is_null() && POLICY.with(|p| p.borrow().holds(win as usize))
}
