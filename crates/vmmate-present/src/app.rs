//! The AppKit side: one Mac window per visible frame, showing its pixels; mouse and keyboard
//! events of those windows become `inputwire` records on stdout.
//!
//! **Windows as Mac windows** (`docs/designs/present-desktop.md`, gaps G1, G3-G5, G9, G10):
//! winemagic writes each top-level window's title, styles, owner, state, activations and icon
//! into a side file next to its frame (`vmmate_display::winmeta`). From those:
//! - the kind of Mac window ([`map::kind`], as winemac decides it): a Mac title bar and frame
//!   for a window with a caption, whose caption Wine then leaves out of the frame (in a
//!   presented environment); borderless and activatable for apps that draw their own frame
//!   (Chromium/CEF, Steam, VSCodium); borderless, never key, above their owner for menus,
//!   tooltips and drop-downs;
//! - its title, its level (topmost windows float, topmost popups at menu level) and owner
//!   (owned windows are Mac child windows, above their owner);
//! - the window order: the newest Windows activation is ordered front and made key; a Mac
//!   window the person makes key (a click) is activated in Windows first ([`Input::Activate`]),
//!   so Windows' window order, which decides where clicks land, follows the Mac's;
//! - moving and resizing from the Mac title bar and frame ([`Input::Place`]), the close,
//!   minimize and zoom buttons and the Dock ([`Input::SysCommand`]);
//! - the Dock icon: vmmate's own icon from the start (never the generic "exec" icon of a bare
//!   binary), then the program's (`--icon`) or else the foreground window's icon; the Dock name
//!   is the bundle's (the controller starts the presenter from a per-app bundle).
//!
//! **Retina:** the Windows screen is the Mac's main screen at `--scale` pixels per point (2 on a
//! Retina screen: per-monitor aware apps draw at 2x, Wine scales DPI-unaware windows); each
//! layer shows its surface at that scale, so one frame pixel is one screen pixel.
//!
//! Refresh is event-driven: a watcher thread sleeps in `kevent` on the frames directory
//! (frames created, replaced, removed) and on its doorbell FIFO, which winemagic rings at
//! every publication and metadata change (`vmmate_display::doorbell`), and asks the main
//! thread for one refresh at a time, at most one display refresh apart ([`min_gap`]). An idle app costs nothing but a
//! 1 s safety refresh. With an engine whose winemagic does not ring yet, it polls at 30 Hz.
//!
//! Present path: each window's view is layer-backed and shows an IOSurface (`surface.rs`) as
//! its layer's contents. A refresh writes a surface the window server no longer uses (up to
//! [`SURFACES`] per window): it `pread`s only the rows that changed since that surface was
//! written (the dirty rects of the publications in between, when none was missed; else the
//! window, and the whole window at most once a second anyway) straight into it, sets its
//! alpha, and shows it. Borderless windows without a caption whose pixels show a premultiplied
//! shadow ramp (`surface::shadow_box`) keep that band and their rounded corners transparent on
//! a clear Mac window without a Mac shadow; every other window stays opaque. The window server
//! composites the surface itself.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{
    DefinedClass, Encoding, MainThreadMarker, MainThreadOnly, RefEncode, define_class, msg_send,
    sel,
};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSBackingStoreType, NSColor, NSEvent, NSEventModifierFlags, NSEventType,
    NSMenu, NSMenuItem, NSScreen, NSView, NSWindow, NSWindowButton, NSWindowCollectionBehavior,
    NSWindowDelegate, NSWindowOrderingMode, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSNotification, NSPoint, NSRect, NSSize, NSString};
use vmmate_display::winmeta::{self, WinInfo};
use vmmate_dockicon::{monogram_colour, monogram_letter};

use crate::inputwire::{Input, SysCmd};
use crate::map::{self, Kind};
use crate::surface::{self, Surface};

/// Poll period with an engine that does not ring the doorbell (and the first moments before
/// the first ring).
const POLL: Duration = Duration::from_millis(33);
/// How long after a drag [`sync_back`] leaves the windows to Windows.
const DRAG_SETTLE: Duration = Duration::from_millis(500);
/// How long a resized window with a transparent shadow may take to draw one at its new size.
const SHADOW_WAIT: Duration = Duration::from_millis(300);
/// Safety refresh once the doorbell rings (a ring lost to a guest that removed the FIFO), and
/// the most often a changing window is copied whole (a dirty rect lost to a lock take-over).
const SAFETY: Duration = Duration::from_secs(1);
/// Shortest gap between two refreshes before the main screen's rate is known (120 Hz): a burst
/// of publications is one refresh.
const MIN_GAP: Duration = Duration::from_micros(8_333);
/// The shortest gap between two refreshes, ns, set once at start from the main screen's top rate
/// ([`gap_for_hz`]; VS1 gap G-5: a fixed 8.33 ms held a 144 Hz display at 120); [`MIN_GAP`]
/// until then.
static MIN_GAP_NS: AtomicU64 = AtomicU64::new(8_333_333);

/// The shortest gap between two refreshes now.
fn min_gap() -> Duration {
    Duration::from_nanos(MIN_GAP_NS.load(Ordering::Relaxed))
}

/// The refresh gap for a screen whose top rate is `hz` (NSScreen.maximumFramesPerSecond): one
/// refresh on a screen faster than 120 Hz (up to 240), else [`MIN_GAP`] as before (a 60 Hz
/// screen keeps the 8.33 ms gap: a refresh never waits a whole vblank for the previous one).
fn gap_for_hz(hz: isize) -> Duration {
    match u64::try_from(hz) {
        Ok(hz @ 121..=240) => Duration::from_nanos(1_000_000_000 / hz),
        _ => MIN_GAP,
    }
}

/// The main screen's top refresh rate (macOS 12+; ProMotion panels say 120), 0 where the
/// selector is missing. Main thread.
fn screen_hz(s: &NSScreen) -> isize {
    if s.respondsToSelector(sel!(maximumFramesPerSecond)) {
        // SAFETY: NSScreen answers it (checked), returning an NSInteger.
        unsafe { msg_send![s, maximumFramesPerSecond] }
    } else {
        0
    }
}
/// Re-read the frame list at least this often while polling.
const LIST_POLL: Duration = Duration::from_millis(500);
/// A ring re-reads the frame list (placement, shown state and window metadata) at most this
/// often; directory changes re-read it at once.
const LIST_RING: Duration = Duration::from_millis(100);
/// The all-zero liveness record's period (a closed pump ends the presenter).
const LIVENESS: Duration = Duration::from_secs(2);
/// Surfaces per window: the shown one, the one the window server may still be compositing,
/// and one to write.
const SURFACES: usize = 3;
/// How long a refresh waits for a surface the window server still uses before writing the
/// oldest one anyway.
const IN_USE_MAX: Duration = Duration::from_millis(50);
/// At most this many windows (frames are guest-written files: each costs surfaces).
const MAX_WINDOWS: usize = 64;
/// A move or resize sent to Windows: the frame's own placement is not applied to the Mac
/// window until it reports the new one, or this long.
const PLACE_WAIT: Duration = Duration::from_millis(1000);
/// How long the person's minimize or restore, sent to Windows, outranks Windows' older state.
const MINI_WAIT: Duration = Duration::from_millis(2000);
const LEGACY_TITLE: &str = "Windows app (VMMate)";
/// At most one fullscreen Space change per window this often (a guest flipping its rect must
/// not make the Mac swipe between Spaces).
const FS_GAP: Duration = Duration::from_millis(1500);
/// A window's visible rect while the next relist has yet to style and place it: nothing is read
/// back from its Mac window meanwhile.
const UNPLACED: [i32; 4] = [0; 4];
/// How long a window may take to come out of its fullscreen Space (about 0.6 s) before it is
/// placed without AppKit's word that it is out.
const FS_LEAVE: Duration = Duration::from_millis(3000);
/// The presenter's exit status after a Force Quit: the controller then stops the environment.
const QUIT_EXIT: i32 = 75;

struct Win {
    window: Retained<VmmWindow>,
    view: Retained<FrameView>,
    visible: [i32; 4],
    /// The frame's window rect (the visible rect plus what the Mac draws: title bar, frame).
    window_rect: [i32; 4],
    /// The shown size (surface pixels).
    size: (u32, u32),
    surfaces: Vec<Rc<Surface>>,
    /// The publication each surface holds (None: must be rewritten whole).
    held: Vec<Option<u64>>,
    /// The surface the layer shows.
    front: Option<usize>,
    /// Dirty rects of the recent publications this presenter saw (publication, rect).
    history: VecDeque<(u64, [i32; 4])>,
    /// The frame file the surfaces were filled from (a resize replaces it).
    file: Option<(u64, u64)>,
    last_full: Option<Instant>,
    /// Since when every free surface is still in use by the window server.
    waiting: Option<Instant>,
    shown: bool,
    /// The window's metadata (None: an engine that writes none; a titled legacy window).
    meta: Option<WinInfo>,
    kind: Kind,
    /// The owner window this Mac window is a child of.
    parent: Option<u64>,
    /// A visible rect sent to Windows from the Mac side, and when.
    pending: Option<([i32; 4], Instant)>,
    /// Hidden on the Mac because Windows minimized a borderless window (no Mac miniaturize).
    tucked: bool,
    /// The person minimized (true) or restored (false) the window on the Mac and Windows has
    /// not caught up yet: follow_minimize leaves the Mac window alone meanwhile.
    mini_pending: Option<(bool, Instant)>,
    /// A miniaturize (true) or deminiaturize (false) the presenter itself did to follow
    /// Windows, and when: its notification is not the person's and is not sent back.
    mini_echo: Option<(bool, Instant)>,
    /// When the presenter last entered or left a fullscreen Space for this window.
    fs_toggled: Option<Instant>,
    /// In a Mac fullscreen Space because the window covers the whole Windows screen (a game's
    /// fullscreen, windowed or exclusive; an app's F11).
    fullscreen: bool,
    /// The person left that Space (the green button, Ctrl-Cmd-F): never entered again for this
    /// window.
    fs_left: bool,
    /// The presenter is taking the window out of its Space, since when: until AppKit says it is
    /// out, its style and place are AppKit's.
    fs_leaving: Option<Instant>,
    /// The corrections [`sync_back`] sent for this window.
    syncs: map::Syncs,
    /// The game's in-process layer over the view (PR1, host.rs).
    host: crate::host::Host,
    /// The solid part of a window that draws its own transparent shadow (None: opaque).
    solid: Option<[usize; 4]>,
    /// A partial copy was shown opaque without a look at the whole picture: look once more when
    /// the next whole copy is due, also if the window stays idle.
    unjudged: bool,
    /// Resized while it had a transparent shadow: until then a picture without one is not shown
    /// (the program draws the new size a moment after the resize).
    shadow_until: Option<Instant>,
}

struct State {
    frames: PathBuf,
    wins: HashMap<u64, Win>,
    /// The Windows virtual screen on the Mac (scale, letterbox offset, screen height).
    map: map::ScreenMap,
    desktop: [i32; 4],
    tested: bool,
    last_list: Option<Instant>,
    /// The Windows foreground window as this presenter last knew it, and the activation time
    /// it applied last.
    foreground: u64,
    fg_stamp: u64,
    /// The window and icon serial the Dock shows.
    dock_icon: Option<(u64, u32)>,
    /// Dock images made, by (window, icon serial), oldest first.
    dock_cache: Vec<((u64, u32), Retained<AnyObject>)>,
    /// When the last Dock image was made.
    dock_rendered: Option<Instant>,
    /// Whether the window levels were last set for an active app.
    levels_active: Option<bool>,
    /// Quit and Force Quit (`quit.rs`).
    quit: crate::quit::Quit,
    /// The app's name (menus, the Force Quit confirm).
    name: String,
    /// The last fullscreen Space change of any window (one per FS_GAP for the whole app).
    fs_app_toggled: Option<Instant>,
    /// The Dock shows the program's icon from `--icon` (every size): the windows' small icons
    /// do not replace it.
    icon_fixed: bool,
    /// The program's own Dock icons (light, dark): `--icon` / `--icon-dark`, or its monogram.
    own_icons: Option<(Retained<AnyObject>, Option<Retained<AnyObject>>)>,
    /// Which of [`State::own_icons`] the Dock shows (None: neither, a window's icon or vmmate's).
    own_dark: Option<bool>,
    /// The app shows in the dark appearance (cached; see [`APPEARANCE_DIRTY`]).
    dark: bool,
    /// The program's icon the controller finds after the launch (`--icon-later`,
    /// `--icon-dark-later`), looked for until [`LATER_FOR`] has passed.
    later: Option<(PathBuf, PathBuf, Instant)>,
    /// Menu bar status items for Windows tray icons (`tray.rs`).
    tray: crate::tray::Tray,
    /// Windows hidden although their frame says shown (`hidden.rs`).
    hidden: crate::hidden::Hidden,
}

/// How long the presenter looks for a later icon.
const LATER_FOR: Duration = Duration::from_secs(120);

/// The later icon, once the controller has put it in place: it becomes the program's own icon
/// (it is the exe's, larger than any window's), replacing the monogram or a window's icon.
fn follow_later(mtm: MainThreadMarker, s: &mut State) {
    let Some((l, d, since)) = &s.later else {
        return;
    };
    if since.elapsed() > LATER_FOR {
        s.later = None;
        return;
    }
    let Some(light) = image_file(l) else {
        return;
    };
    let dark = image_file(d);
    s.later = None;
    s.own_icons = Some((light, dark));
    s.icon_fixed = true;
    s.dock_icon = None;
    s.own_dark = None;
    follow_appearance(mtm, s);
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static DELEGATE: RefCell<Option<Retained<Delegate>>> = const { RefCell::new(None) };
    static LAST_RESTORE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Run `f` with the presenter's AppKit delegate as an `AnyObject` target.
pub(crate) fn with_delegate<R>(f: impl FnOnce(&AnyObject) -> R) -> Option<R> {
    DELEGATE.with(|d| d.borrow().as_deref().map(|d| f(d)))
}

/// A refresh is queued on the main thread (cleared when it starts).
static PENDING: AtomicBool = AtomicBool::new(false);
thread_local! {
    /// When the earliest queued delayed refresh is due (see [`kick_after`]).
    static DEFERRED_AT: Cell<Option<Instant>> = const { Cell::new(None) };
}
/// The frames directory changed: the next refresh re-reads the frame list.
static RELIST_DIR: AtomicBool = AtomicBool::new(true);
/// The appearance may have changed (at start and on AppleInterfaceThemeChangedNotification):
/// [`follow_appearance`] asks AppKit only then.
static APPEARANCE_DIRTY: AtomicBool = AtomicBool::new(true);
/// The doorbell rang: the frame list is re-read within [`LIST_RING`].
static RELIST_RING: AtomicBool = AtomicBool::new(false);

/// One diagnostics line (the controller's present-<env>.err): milliseconds since the presenter
/// started, and what happened to which window. Never input or pixels.
pub(crate) fn diag(what: &str) {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let ms = T0.get_or_init(Instant::now).elapsed().as_millis();
    eprintln!("vmmate-present: {ms} ms {what}");
}

/// Send one record to the pump; a closed pump ends the presenter.
fn send(i: Input) {
    send_bytes(&i.encode());
    if vmmate_bstats::enabled() {
        count_input();
    }
}

thread_local! {
    /// The timestamp of the NSEvent being handled (seconds since boot, 0: none), for the
    /// boundary counters' input latency ([`EventScope`]).
    static EVENT_T: Cell<f64> = const { Cell::new(0.0) };
}

/// Marks the NSEvent a handler is turning into records, until dropped.
struct EventScope;

impl EventScope {
    fn new(e: &NSEvent) -> EventScope {
        if vmmate_bstats::enabled() {
            EVENT_T.with(|t| t.set(e.timestamp()));
        }
        EventScope
    }
}

impl Drop for EventScope {
    fn drop(&mut self) {
        EVENT_T.with(|t| t.set(0.0));
    }
}

/// One record written: `input_events`, and with an NSEvent being handled the time from its
/// timestamp (the uptime clock, mach_absolute_time) to now in `input_lat_ns`. A synthetic event
/// (timestamp 0) or one older than 10 s counts no time.
fn count_input() {
    use vmmate_bstats::{col, unix};
    unix::add(col::INPUT_EVENTS, 1);
    let at = EVENT_T.with(Cell::get);
    if at <= 0.0 {
        return;
    }
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain libc call into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut ts) };
    let now = ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64;
    let lat = now.saturating_sub((at * 1e9) as u64);
    if lat < 10_000_000_000 {
        unix::add(col::INPUT_LAT_NS, lat);
    }
}

fn send_bytes(b: &[u8]) {
    let mut out = std::io::stdout().lock();
    if out.write_all(b).and_then(|_| out.flush()).is_err() {
        std::process::exit(0);
    }
}

/// Run `f` on the state unless a refresh holds it: AppKit calls back into the delegate and the
/// views synchronously while a refresh moves, orders or makes windows key, and those
/// callbacks are the presenter's own doing, not the person's (dropped, never a panic).
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

pub struct FrameIvars {
    hwnd: Cell<u64>,
    /// The surface the layer shows (kept for `updateLayer`).
    shown: RefCell<Option<Rc<Surface>>>,
    /// An in-process layer covers the view and `VMMATE_PRESENT_INPROC_HIDE=1`: the surface is not
    /// set as contents meanwhile (PR1, host.rs).
    hidden: Cell<bool>,
    /// The surface has a transparent shadow band (the view is not opaque).
    clear: Cell<bool>,
}

define_class!(
    // SAFETY: NSView may be subclassed; FrameView adds plain ivars (dropped with the view).
    #[unsafe(super(NSView, objc2_app_kit::NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMFrameView"]
    #[ivars = FrameIvars]
    pub struct FrameView;

    impl FrameView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _e: Option<&NSEvent>) -> bool {
            true
        }
        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            !self.ivars().clear.get()
        }
        // The layer's contents are ours: AppKit asks the view to update its layer (a backing
        // scale change, a redisplay) instead of drawing into it.
        #[unsafe(method(wantsUpdateLayer))]
        fn wants_update_layer(&self) -> bool {
            true
        }
        #[unsafe(method(updateLayer))]
        fn update_layer(&self) {
            if let Some(s) = self.ivars().shown.borrow().as_ref() {
                self.set_contents(s);
            }
        }
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            self.button(e, 0, true);
        }
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, e: &NSEvent) {
            self.button(e, 0, false);
        }
        #[unsafe(method(rightMouseDown:))]
        fn right_down(&self, e: &NSEvent) {
            self.button(e, 1, true);
        }
        #[unsafe(method(rightMouseUp:))]
        fn right_up(&self, e: &NSEvent) {
            self.button(e, 1, false);
        }
        #[unsafe(method(otherMouseDown:))]
        fn other_down(&self, e: &NSEvent) {
            self.button(e, 2, true);
        }
        #[unsafe(method(otherMouseUp:))]
        fn other_up(&self, e: &NSEvent) {
            self.button(e, 2, false);
        }
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, e: &NSEvent) {
            self.moved(e);
        }
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, e: &NSEvent) {
            self.moved(e);
        }
        #[unsafe(method(rightMouseDragged:))]
        fn right_dragged(&self, e: &NSEvent) {
            self.moved(e);
        }
        #[unsafe(method(otherMouseDragged:))]
        fn other_dragged(&self, e: &NSEvent) {
            self.moved(e);
        }
        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, e: &NSEvent) {
            let _ev = EventScope::new(e);
            let Some((x, y)) = self.held_point(e) else { return };
            let notch = |d: f64, precise: bool| {
                let n = if precise { d / 10.0 } else { d };
                (n * 120.0).round() as i32
            };
            let precise = e.hasPreciseScrollingDeltas();
            let dy = notch(e.scrollingDeltaY(), precise);
            let dx = notch(e.scrollingDeltaX(), precise);
            if dy != 0 {
                send(Input::Wheel { x, y, delta: dy, horizontal: false });
            }
            if dx != 0 {
                send(Input::Wheel { x, y, delta: -dx, horizontal: true });
            }
        }
        #[unsafe(method(keyDown:))]
        fn key_down(&self, e: &NSEvent) {
            key(e, true);
        }
        #[unsafe(method(keyUp:))]
        fn key_up(&self, e: &NSEvent) {
            key(e, false);
        }
        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, e: &NSEvent) {
            let _ev = EventScope::new(e);
            sync_modifiers(e.modifierFlags());
        }
        #[unsafe(method(paste:))]
        fn paste(&self, _sender: Option<&AnyObject>) {
            let ev = NSApplication::sharedApplication(self.mtm())
                .currentEvent()
                .filter(|e| {
                    e.r#type() == NSEventType::KeyDown
                        && e.modifierFlags().contains(NSEventModifierFlags::Command)
                        && !crate::paste::MENU_KEYS.contains(&e.keyCode())
                });
            let act = crate::paste::action(paste_on(), ev.as_ref().map(|e| e.isARepeat()));
            if act.read {
                paste_clipboard();
            }
            match (act.key, ev) {
                (false, _) => {}
                (true, Some(e)) => key(&e, true),
                (true, None) => {
                    release_modifiers();
                    for (vk, down) in [
                        (map::VK_CONTROL, true),
                        (0x56, true),
                        (0x56, false),
                        (map::VK_CONTROL, false),
                    ] {
                        send(Input::Key {
                            vk,
                            down,
                            extended: false,
                        });
                    }
                }
            }
        }
    }
);

impl FrameView {
    fn new(mtm: MainThreadMarker, hwnd: u64, rect: NSRect, scale: f64) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(FrameIvars {
            hwnd: Cell::new(hwnd),
            shown: RefCell::new(None),
            hidden: Cell::new(false),
            clear: Cell::new(false),
        });
        // SAFETY: NSView's designated initializer.
        let v: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: rect] };
        // Layer-backed: AppKit makes the layer and disables its implicit animations.
        v.setWantsLayer(true);
        // SAFETY: the view's own CALayer (main thread); one surface pixel per screen pixel.
        unsafe {
            let layer: *mut AnyObject = msg_send![&*v, layer];
            if !layer.is_null() {
                let _: () = msg_send![layer, setContentsScale: scale];
            }
        }
        v
    }

    /// Show `s` as the view's layer contents (the window server composites the IOSurface).
    fn show(&self, s: &Rc<Surface>) {
        self.set_contents(s);
        *self.ivars().shown.borrow_mut() = Some(s.clone());
        dump_shown(self.ivars().hwnd.get(), s);
    }

    fn set_contents(&self, s: &Surface) {
        if self.ivars().hidden.get() {
            return;
        }
        // SAFETY: `layer` of a layer-backed view is its CALayer (main thread); an
        // IOSurfaceRef is toll-free bridged to IOSurface, which `contents` accepts. The layer
        // retains it, so dropping our Surface later is safe. CATransaction is QuartzCore's.
        unsafe {
            let layer: *mut AnyObject = msg_send![self, layer];
            if layer.is_null() {
                return;
            }
            let tx = AnyClass::get(c"CATransaction");
            if let Some(tx) = tx {
                let _: () = msg_send![tx, begin];
                let _: () = msg_send![tx, setDisableActions: true];
            }
            let contents = s.raw().cast::<AnyObject>();
            let _: () = msg_send![layer, setContents: contents];
            if let Some(tx) = tx {
                let _: () = msg_send![tx, commit];
            }
        }
    }

    /// PR1 (`VMMATE_PRESENT_INPROC_HIDE=1`): no surface under a hosted in-process layer, and the
    /// shown one back once it is gone.
    fn hide_under_host(&self, hide: bool) {
        if self.ivars().hidden.replace(hide) == hide {
            return;
        }
        if hide {
            // SAFETY: the view's own CALayer on the main thread; nil contents shows nothing.
            unsafe {
                let layer: *mut AnyObject = msg_send![self, layer];
                if !layer.is_null() {
                    let none: *mut AnyObject = std::ptr::null_mut();
                    let _: () = msg_send![layer, setContents: none];
                }
            }
        } else if let Some(s) = self.ivars().shown.borrow().clone() {
            self.set_contents(&s);
        }
    }

    fn point_scale(&self, e: &NSEvent) -> Option<((i32, i32), (f64, f64))> {
        let hwnd = self.ivars().hwnd.get();
        let vis = STATE.with(|s| {
            s.try_borrow()
                .ok()?
                .as_ref()?
                .wins
                .get(&hwnd)
                .map(|w| w.visible)
        })?;
        let p = self.convertPoint_fromView(e.locationInWindow(), None);
        let b = self.bounds();
        let fw = (i64::from(vis[2]) - i64::from(vis[0])).max(1) as f64;
        let fh = (i64::from(vis[3]) - i64::from(vis[1])).max(1) as f64;
        let sx = if b.size.width > 0.0 {
            fw / b.size.width
        } else {
            1.0
        };
        let sy = if b.size.height > 0.0 {
            fh / b.size.height
        } else {
            1.0
        };
        let win = map::to_windows(p.x, p.y, b.size.width, b.size.height, vis);
        Some((win, (sx, sy)))
    }

    fn point(&self, e: &NSEvent) -> Option<(i32, i32)> {
        self.point_scale(e).map(|(win, _)| win)
    }

    /// Event position in Mac screen points (y down), invariant to window movement after the event.
    fn screen_point(&self, e: &NSEvent) -> (f64, f64) {
        // SAFETY: `-[NSEvent CGEvent]` returns a nullable borrowed CGEventRef (`^{__CGEvent=}`).
        let cg: *const CgEvent = unsafe { msg_send![e, CGEvent] };
        if !cg.is_null() {
            // SAFETY: `cg` is a non-null CGEventRef borrowed from `e`.
            let p = unsafe { CGEventGetLocation(cg.cast()) };
            return (p.x, p.y);
        }
        let p = match self.window() {
            Some(w) => w.convertPointToScreen(e.locationInWindow()),
            None => e.locationInWindow(),
        };
        let h = NSScreen::screens(self.mtm())
            .firstObject()
            .map_or(0.0, |s| s.frame().size.height);
        (p.x, h - p.y)
    }

    /// The event's Windows position: from the press while a button is held in this window.
    fn held_point(&self, e: &NSEvent) -> Option<(i32, i32)> {
        let hwnd = self.ivars().hwnd.get();
        match PRESS.with(Cell::get).filter(|p| p.hwnd() == hwnd) {
            Some(press) => Some(press.at(self.screen_point(e))),
            None => self.point(e),
        }
    }

    fn moved(&self, e: &NSEvent) {
        let _ev = EventScope::new(e);
        let pos = if e.r#type() == NSEventType::MouseMoved {
            PRESS.with(|p| p.set(None));
            self.point(e)
        } else {
            self.held_point(e)
        };
        if let Some((x, y)) = pos {
            send(Input::Move { x, y });
        }
    }

    fn button(&self, e: &NSEvent, button: u8, down: bool) {
        let _ev = EventScope::new(e);
        let hwnd = self.ivars().hwnd.get();
        if down {
            KEYBOARD.with(|k| k.borrow_mut().forget_accent());
            // a click into a window Windows does not have in front: activate it first, so
            // the click lands in it and not in whatever Windows has on top at that point
            activate_if_needed(hwnd);
            if let Some((win, scale)) = self.point_scale(e) {
                let mac = self.screen_point(e);
                let press = map::Press::down(PRESS.with(Cell::get), hwnd, button, mac, win, scale);
                PRESS.with(|p| p.set(Some(press)));
                let (x, y) = press.at(mac);
                send(Input::Button { x, y, button, down });
            } else {
                PRESS.with(|p| p.set(None));
            }
            return;
        }
        let pos = self.held_point(e);
        if let Some(p) = PRESS.with(Cell::get).filter(|p| p.hwnd() == hwnd) {
            PRESS.with(|cell| cell.set(p.up(button)));
            HELD_AT.with(|t| t.set(Some(Instant::now())));
        }
        if let Some((x, y)) = pos {
            send(Input::Button {
                x,
                y,
                button,
                down: false,
            });
        }
    }
}

#[repr(C)]
struct CgEvent {
    _priv: [u8; 0],
}

// SAFETY: CoreGraphics defines `CGEventRef` as `struct __CGEvent *` (`^{__CGEvent=}`).
unsafe impl RefEncode for CgEvent {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__CGEvent", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventGetLocation(event: *const c_void) -> NSPoint;
}

thread_local! {
    /// The keyboard as Windows sees it.
    static KEYBOARD: RefCell<map::Keyboard> = RefCell::new(map::Keyboard::new(
        on("VMMATE_PRESENT_OPTION_SIGNS"),
        on("VMMATE_PRESENT_ACCENTS"),
        on("VMMATE_PRESENT_KEY_LAYOUT"),
        on("VMMATE_PRESENT_REAL_KEYS"),
    ));
    /// Active mouse press anchor while a button is held.
    static PRESS: Cell<Option<map::Press>> = const { Cell::new(None) };
    /// When a mouse button was last seen held.
    static HELD_AT: Cell<Option<Instant>> = const { Cell::new(None) };
    /// The Mac pasteboard `changeCount` last marked with [`Input::ClipMark`].
    static CLIP_SEEN: RefCell<crate::paste::Seen> = RefCell::new(crate::paste::Seen::default());
}

/// Whether a switch that is on by default is on: `VMMATE_PRESENT_OPTION_SIGNS=0` (Option and a key
/// is always Alt and the key), `VMMATE_PRESENT_ACCENTS=0` (accent keys do nothing),
/// `VMMATE_PRESENT_KEY_LAYOUT=0` (a shortcut's letter goes by the key's US position),
/// `VMMATE_PRESENT_REAL_KEYS=0` (every plain character as text, with no key behind it),
/// `VMMATE_PRESENT_PASTE=0` (no Edit menu and no Mac clipboard access).
fn on(name: &str) -> bool {
    std::env::var_os(name).is_none_or(|v| v != "0")
}

/// Whether Mac-to-Windows paste (`VMMATE_PRESENT_PASTE`, on by default) is enabled.
fn paste_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| on("VMMATE_PRESENT_PASTE"))
}

/// Note a changed Mac clipboard when a window takes the keyboard: only `changeCount` is read,
/// never the contents.
fn mark_clipboard() {
    if !paste_on() {
        return;
    }
    let Some(cls) = AnyClass::get(c"NSPasteboard") else {
        return;
    };
    // SAFETY: NSPasteboard's generalPasteboard is documented on the main thread.
    let pb: Option<Retained<AnyObject>> = unsafe { msg_send![cls, generalPasteboard] };
    let Some(pb) = pb else {
        return;
    };
    // SAFETY: `changeCount` is a documented NSInteger property on NSPasteboard and does not read
    // the pasteboard's contents.
    let count: isize = unsafe { msg_send![&*pb, changeCount] };
    if CLIP_SEEN.with(|s| s.borrow_mut().changed(count)) {
        send(Input::ClipMark);
    }
}

/// Read plain text from the Mac clipboard and send it to the pump in one write.
/// Called only inside [`FrameView::paste`] (Edit > Paste). Never logs or counts anything.
fn paste_clipboard() {
    let bytes = objc2::rc::autoreleasepool(|_| {
        let cls = AnyClass::get(c"NSPasteboard")?;
        // SAFETY: NSPasteboard's generalPasteboard is documented on the main thread.
        let pb: Option<Retained<AnyObject>> = unsafe { msg_send![cls, generalPasteboard] };
        let pb = pb?;
        // SAFETY: `types` returns a nullable NSArray of pasteboard type NSStrings.
        let types: Option<Retained<AnyObject>> = unsafe { msg_send![&*pb, types] };
        let types = types?;
        let file_url = NSString::from_str("public.file-url");
        // SAFETY: `types` is an NSArray; `containsObject:` returns BOOL.
        let is_file: bool = unsafe { msg_send![&*types, containsObject: &*file_url] };
        if is_file {
            return None;
        }
        let plain = NSString::from_str("public.utf8-plain-text");
        // SAFETY: documented NSPasteboard method on the main thread; returns NSString or nil.
        let s: Option<Retained<NSString>> = unsafe { msg_send![&*pb, stringForType: &*plain] };
        let s = s?;
        // SAFETY: documented NSString property returning the UTF-16 code-unit count (NSUInteger).
        let len: usize = unsafe { msg_send![&*s, length] };
        if len == 0 || len > crate::inputwire::PASTE_MAX {
            return None;
        }
        let mut units = vec![0u16; len];
        // SAFETY: an NSString is a CFString; the range is all of it and the buffer has its length.
        unsafe {
            CFStringGetCharacters(
                (&raw const *s).cast(),
                CFRange {
                    location: 0,
                    length: len as isize,
                },
                units.as_mut_ptr(),
            )
        };
        let text = crate::paste::text(&units)?;
        Some(crate::paste::records(&text))
    });
    if let Some(bytes) = bytes
        && !bytes.is_empty()
    {
        send_bytes(&bytes);
    }
}

// The keyboard layout and what its keys type (HIToolbox, Carbon's keyboard part).
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;
    static kTISPropertyInputSourceID: *const c_void;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> *const c_void;
    fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
    fn LMGetKbdType() -> u8;
    #[allow(clippy::too_many_arguments, reason = "Apple's function")]
    fn UCKeyTranslate(
        layout: *const c_void,
        key: u16,
        action: u16,
        modifiers: u32,
        keyboard: u32,
        options: u32,
        dead: *mut u32,
        max: usize,
        len: *mut usize,
        text: *mut u16,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataGetBytePtr(data: *const c_void) -> *const c_void;
    fn CFHash(cf: *const c_void) -> usize;
    fn CFRelease(cf: *const c_void);
    fn CFStringGetCharacters(s: *const c_void, range: CFRange, buffer: *mut u16);
}

#[repr(C)]
struct CFRange {
    location: isize,
    length: isize,
}

/// The Mac's keyboard layout at the first question about it, until dropped. Main thread only.
#[derive(Default)]
struct MacLayout(std::cell::OnceCell<*const c_void>);

impl MacLayout {
    /// A property of the layout, null when it has none.
    fn property(&self, key: *const c_void) -> *const c_void {
        let source = *self
            .0
            // SAFETY: no arguments; the reference is ours until `drop`.
            .get_or_init(|| unsafe { TISCopyCurrentKeyboardLayoutInputSource() });
        if source.is_null() {
            return source;
        }
        // SAFETY: a live input source and one of its property names; the value lives with it.
        unsafe { TISGetInputSourceProperty(source, key) }
    }
}

impl Drop for MacLayout {
    fn drop(&mut self) {
        if let Some(source) = self.0.get().filter(|s| !s.is_null()) {
            // SAFETY: the reference `property` copied, released once.
            unsafe { CFRelease(*source) }
        }
    }
}

impl map::Layout for MacLayout {
    fn id(&self) -> usize {
        // SAFETY: the name is a constant of the framework.
        let id = self.property(unsafe { kTISPropertyInputSourceID });
        if id.is_null() {
            return 0;
        }
        // SAFETY: a live CFString.
        unsafe { CFHash(id) }
    }

    fn press(&self, mac: u16, mods: map::Mods, accent: u32) -> (String, u32) {
        // SAFETY: the name is a constant of the framework.
        let data = self.property(unsafe { kTISPropertyUnicodeKeyLayoutData });
        if data.is_null() {
            return (String::new(), 0);
        }
        let modifiers = u32::from(mods.command)
            | u32::from(mods.shift) << 1
            | u32::from(mods.caps) << 2
            | u32::from(mods.option) << 3;
        let (mut dead, mut len, mut text) = (accent, 0usize, [0u16; 8]);
        // SAFETY: `data` is a live CFData with a 'uchr' layout; the lengths match the buffers.
        let status = unsafe {
            UCKeyTranslate(
                CFDataGetBytePtr(data),
                mac,
                0,
                modifiers,
                u32::from(LMGetKbdType()),
                0,
                &mut dead,
                text.len(),
                &mut len,
                text.as_mut_ptr(),
            )
        };
        if status != 0 {
            return (String::new(), 0);
        }
        let typed = String::from_utf16_lossy(&text[..len.min(text.len())]);
        // the upper half says what an accent was, the lower one that it still waits
        (typed, if dead & 0xffff == 0 { 0 } else { dead })
    }
}

fn mods(flags: NSEventModifierFlags) -> map::Mods {
    map::Mods {
        shift: flags.contains(NSEventModifierFlags::Shift),
        control: flags.contains(NSEventModifierFlags::Control),
        command: flags.contains(NSEventModifierFlags::Command),
        option: flags.contains(NSEventModifierFlags::Option),
        caps: flags.contains(NSEventModifierFlags::CapsLock),
    }
}

/// Send the records `f` makes.
fn keyboard(f: impl FnOnce(&mut map::Keyboard, &mut Vec<Input>)) {
    let mut out = vec![];
    KEYBOARD.with(|k| f(&mut k.borrow_mut(), &mut out));
    for i in out {
        send(i);
    }
}

fn sync_modifiers(flags: NSEventModifierFlags) {
    keyboard(|k, out| k.modifiers(mods(flags), out));
}

fn release_modifiers() {
    keyboard(|k, out| k.leave(out));
}

/// A key ([`map::Keyboard::key`]).
fn key(e: &NSEvent, down: bool) {
    let _ev = EventScope::new(e);
    let text = if down {
        e.characters().map(|s| s.to_string()).unwrap_or_default()
    } else {
        String::new()
    };
    let event = map::KeyEvent {
        mac: e.keyCode(),
        down,
        repeat: down && e.isARepeat(),
        mods: mods(e.modifierFlags()),
        text: &text,
    };
    keyboard(|k, out| k.key(&event, &MacLayout::default(), out));
}

// ---------------- Mac windows: kinds, the person's moves, buttons and focus ----------------

pub struct WinIvars {
    /// Whether the window may become key (titled and app windows; never popups).
    key_ok: Cell<bool>,
    /// The program draws its own title area in a window the Mac's edges size
    /// ([`Kind::App`] with `resize`).
    own_title: Cell<bool>,
    /// The left button went down in a corner of that title area ([`map::own_corner`]) and is
    /// still down: its events go straight to the view.
    corner: Cell<bool>,
}

define_class!(
    // SAFETY: NSWindow may be subclassed; VmmWindow adds plain ivars and no Drop.
    #[unsafe(super(NSWindow, objc2_app_kit::NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMPresentWindow"]
    #[ivars = WinIvars]
    pub struct VmmWindow;

    impl VmmWindow {
        // Borderless windows cannot become key by default; an app that draws its own frame
        // (Steam, VSCodium) must, or it never gets the keyboard.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool {
            self.ivars().key_ok.get()
        }
        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main(&self) -> bool {
            self.ivars().key_ok.get()
        }
        // AppKit keeps clicks near a sizable window's corner for sizing it, where these
        // programs have their close and maximize buttons.
        #[unsafe(method(sendEvent:))]
        fn send_event(&self, e: &NSEvent) {
            let iv = self.ivars();
            let t = e.r#type();
            if t == NSEventType::LeftMouseDown {
                let at = e.locationInWindow();
                let size = self.frame().size;
                iv.corner.set(
                    iv.own_title.get() && map::own_corner(at.x, size.height - at.y, size.width),
                );
            }
            if iv.corner.get()
                && iv.own_title.get()
                && let Some(v) = self.contentView()
            {
                match t {
                    NSEventType::LeftMouseDown => {
                        let app = NSApplication::sharedApplication(self.mtm());
                        if !app.isActive() {
                            app.activate();
                        }
                        if !self.isKeyWindow() {
                            self.makeKeyAndOrderFront(None);
                        }
                        return v.mouseDown(e);
                    }
                    NSEventType::LeftMouseDragged => return v.mouseDragged(e),
                    NSEventType::LeftMouseUp => {
                        iv.corner.set(false);
                        return v.mouseUp(e);
                    }
                    _ => {}
                }
            }
            // SAFETY: NSWindow's own sendEvent:, on the main thread.
            let _: () = unsafe { msg_send![super(self), sendEvent: e] };
        }
    }
);

define_class!(
    // SAFETY: NSObject has no subclassing requirements; Delegate has no ivars and no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMPresentDelegate"]
    pub struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSWindowDelegate for Delegate {
        #[unsafe(method(windowDidMove:))]
        fn did_move(&self, n: &NSNotification) {
            placed(n);
        }
        #[unsafe(method(windowDidResize:))]
        fn did_resize(&self, n: &NSNotification) {
            placed(n);
        }
        #[unsafe(method(windowShouldClose:))]
        fn should_close(&self, w: &NSWindow) -> bool {
            if let Some(h) = hwnd_of(w) {
                send(Input::SysCommand { hwnd: h as u32, cmd: SysCmd::Close });
            }
            false
        }
        // The zoom button maximizes in Windows (the work area is the Mac's visible frame);
        // Windows' own state decides, and the frame brings the new placement back.
        #[unsafe(method(windowShouldZoom:toFrame:))]
        fn should_zoom(&self, w: &NSWindow, _frame: NSRect) -> bool {
            if let Some(h) = hwnd_of(w) {
                let maximized = with_state(|s| {
                    s.wins.get(&h).and_then(|w| w.meta.as_ref()).is_some_and(|m| m.state & winmeta::STATE_MAXIMIZED != 0)
                })
                .unwrap_or(false);
                let cmd = if maximized { SysCmd::Restore } else { SysCmd::Maximize };
                send(Input::SysCommand { hwnd: h as u32, cmd });
            }
            false
        }
        #[unsafe(method(windowDidMiniaturize:))]
        fn did_miniaturize(&self, n: &NSNotification) {
            minimized(n, true);
        }
        #[unsafe(method(windowDidDeminiaturize:))]
        fn did_deminiaturize(&self, n: &NSNotification) {
            minimized(n, false);
        }
        // Left the fullscreen Space: by the person unless the presenter took the window out.
        #[unsafe(method(windowDidExitFullScreen:))]
        fn did_exit_full_screen(&self, n: &NSNotification) {
            if let Some(h) = notified(n) {
                with_state(|s| {
                    if let Some(w) = s.wins.get_mut(&h)
                        && w.fullscreen
                    {
                        w.fullscreen = false;
                        w.fs_left = true;
                        // a kind it took on in the Space still needs its style
                        let now = w.window.styleMask() & !NSWindowStyleMask::FullScreen;
                        if now != style_mask(w.kind) {
                            w.visible = UNPLACED;
                            RELIST_DIR.store(true, Ordering::Release);
                        }
                    } else if let Some(w) = s.wins.get_mut(&h) {
                        // taken out by the presenter: styled and placed by the next relist
                        w.fs_leaving = None;
                        w.visible = UNPLACED;
                        RELIST_DIR.store(true, Ordering::Release);
                    }
                });
                kick();
            }
        }
        #[unsafe(method(windowDidResignKey:))]
        fn did_resign_key(&self, _n: &NSNotification) {
            release_modifiers();
        }
        #[unsafe(method(windowDidBecomeKey:))]
        fn did_become_key(&self, n: &NSNotification) {
            mark_clipboard();
            if with_state(|s| s.tray.busy(Instant::now())) == Some(true) {
                return; // the tray's click comes first; `Tray::refocus` follows it
            }
            if let Some(h) = notified(n) {
                activate_if_needed(h);
            }
        }
    }

    unsafe impl NSApplicationDelegate for Delegate {
        // A click on the Dock icon: bring back what Windows minimized, or click the first tray
        // item when no presented window is left.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn reopen(&self, app: &NSApplication, _visible: bool) -> bool {
            // not the Dock's: the person opened VMMate, whose bundle this program is in
            if let Some(dir) = vmmate_dir()
                && reopened_from_elsewhere(event_sender().as_deref())
            {
                to_vmmate(dir, Vec::new());
                return false.into();
            }
            let active = app.isActive();
            let now = Instant::now();
            let (tucked, reopen) = with_state(|s| {
                let tucked: Vec<u64> = s
                    .wins
                    .iter()
                    .filter(|(_, w)| w.tucked || w.window.isMiniaturized())
                    .map(|(h, _)| *h)
                    .collect();
                let reopen = if tucked.is_empty() && !s.wins.values().any(|w| w.shown) {
                    s.tray.reopen(active, now)
                } else {
                    None
                };
                (tucked, reopen)
            })
            .unwrap_or_default();
            for h in tucked {
                send(Input::SysCommand { hwnd: h as u32, cmd: SysCmd::Restore });
            }
            if reopen == Some(true) {
                crate::tray::activate_app(self.mtm());
            }
            if reopen.is_some() {
                kick();
            }
            true
        }
        // Files the person opened with VMMate: only VMMate itself asks about them and opens them.
        #[unsafe(method(application:openURLs:))]
        fn open_urls(&self, _app: &NSApplication, urls: &NSArray<AnyObject>) {
            let Some(dir) = vmmate_dir() else { return };
            let files: Vec<String> = (0..urls.count())
                .filter_map(|i| {
                    let url = urls.objectAtIndex(i);
                    // SAFETY: AppKit passes NSURLs; `isFileURL` and `path` are NSURL's.
                    unsafe {
                        let file: bool = msg_send![&*url, isFileURL];
                        let path: Option<Retained<NSString>> = msg_send![&*url, path];
                        path.filter(|_| file).map(|p| p.to_string())
                    }
                })
                .filter(|p| p.starts_with('/'))
                .collect();
            for some in files.chunks(MAX_OPEN_FILES) {
                to_vmmate(dir, some.to_vec());
            }
        }
    }

    impl Delegate {
        // Without VMMate beside this program, or with VMMATE_PRESENT_OPEN=0, macOS says itself
        // that this app opens no files.
        #[unsafe(method(respondsToSelector:))]
        fn responds_to(&self, s: Sel) -> bool {
            if s == sel!(application:openURLs:) && vmmate_dir().is_none() {
                return false.into();
            }
            // SAFETY: NSObject's own answer.
            unsafe { msg_send![super(self), respondsToSelector: s] }
        }
        #[unsafe(method(vmmateDidNotOpen:))]
        fn vmmate_did_not_open(&self, _: Option<&AnyObject>) {
            let mtm = self.mtm();
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str("VMMate didn’t open"));
            alert.setInformativeText(&NSString::from_str(
                "It may still be closing. Wait a moment, then try again.",
            ));
            alert.addButtonWithTitle(&NSString::from_str("OK"));
            NSApplication::sharedApplication(mtm).activate();
            alert.runModal();
        }
        // VMMate has an event `to_vmmate` handed over: let it come forward.
        #[unsafe(method(openTaken:))]
        fn open_taken(&self, n: &NSNotification) {
            let token = n
                .object()
                .and_then(|o| o.downcast::<NSString>().ok())
                .map(|t| t.to_string())
                .unwrap_or_default();
            if !open_receipt(&token) {
                return;
            }
            if let Some(pid) = vmmate_dir().and_then(menu_bar_app) {
                activate_from_here(pid);
            }
        }
        // A click on one of the environment's Mac menu bar tray items (`tray.rs`).
        #[unsafe(method(trayClicked:))]
        fn tray_clicked(&self, sender: Option<&AnyObject>) {
            let Some(sender) = sender else { return };
            let mtm = self.mtm();
            let app = NSApplication::sharedApplication(mtm);
            let right = app.currentEvent().is_some_and(|e| {
                e.r#type() == objc2_app_kit::NSEventType::RightMouseDown
                    || e.modifierFlags().contains(NSEventModifierFlags::Control)
            });
            let ptr = std::ptr::from_ref(sender).cast::<c_void>();
            let active = app.isActive();
            let activate = with_state(|s| {
                let hwnd = s.tray.hwnd_for_button(mtm, ptr)?;
                Some(s.tray.press(hwnd, right, active, Instant::now()))
            })
            .flatten();
            if activate == Some(true) {
                crate::tray::activate_app(mtm);
            }
            if activate.is_some() {
                RELIST_DIR.store(true, Ordering::Release); // where the button is now
                kick();
            }
        }
        // The system's light/dark setting changed: look at the appearance again.
        #[unsafe(method(themeChanged:))]
        fn theme_changed(&self, _n: Option<&AnyObject>) {
            APPEARANCE_DIRTY.store(true, Ordering::Release);
        }
        /// [`RESTORE_WINDOWS`]: restore minimized windows when none of ours is on screen.
        #[unsafe(method(restoreWindows:))]
        fn restore_windows(&self, n: &NSNotification) {
            let mine = n
                .object()
                .and_then(|o| o.downcast::<NSString>().ok())
                .is_some_and(|s| s.to_string() == std::process::id().to_string());
            if !mine {
                return;
            }
            let now = Instant::now();
            if LAST_RESTORE.with(|t| {
                t.get()
                    .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(2))
            }) {
                return;
            }
            let hwnds = with_state(|s| {
                to_restore(
                    s.wins
                        .iter()
                        // a menu or a tip is no window to come back to
                        .filter(|(_, w)| w.kind != Kind::Popup)
                        .map(|(h, w)| (*h, w.shown, w.tucked || w.window.isMiniaturized())),
                )
            })
            .unwrap_or_default();
            if hwnds.is_empty() {
                return;
            }
            LAST_RESTORE.with(|t| t.set(Some(now)));
            for h in hwnds {
                send(Input::SysCommand {
                    hwnd: h as u32,
                    cmd: SysCmd::Restore,
                });
            }
        }
        // Quit in the app menu (Cmd-Q): close the app's windows the way Windows would (Alt-F4
        // on each); the app decides (it may ask to save, the person may cancel). Nothing ever
        // ends it on a timer. Option-Cmd-Q goes to the Force Quit confirm (`quit.rs`).
        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _sender: Option<&AnyObject>) {
            let option = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Option);
            quit_chosen(option);
        }
        // "Force Quit <App>…" (app menu, Dock menu, Option-Cmd-Q): the confirm, then the end.
        #[unsafe(method(forceQuitApp:))]
        fn force_quit_app(&self, _sender: Option<&AnyObject>) {
            confirm_force_quit();
        }
        // The Dock menu: Force Quit while a Quit is unanswered.
        #[unsafe(method_id(applicationDockMenu:))]
        fn dock_menu(&self, _app: &NSApplication) -> Option<Retained<NSMenu>> {
            dock_menu_for(self)
        }
        // Topmost windows float only while the app is active (`map::level`); coming back to
        // the app ends an unanswered Quit (`quit.rs`).
        #[unsafe(method(applicationDidBecomeActive:))]
        fn did_become_active(&self, _n: &NSNotification) {
            let _ = with_state(|s| {
                s.quit.activated();
                s.tray.activated(Instant::now());
            });
            RELIST_DIR.store(true, Ordering::Release);
            kick();
        }
        #[unsafe(method(applicationDidResignActive:))]
        fn did_resign_active(&self, _n: &NSNotification) {
            if !tray_resigned() {
                // posted inside a refresh, which holds the state: a moment later
                // SAFETY: the main queue is a static object; no context.
                unsafe {
                    dispatch_after_f(
                        dispatch_time(0, 20_000_000),
                        &_dispatch_main_q,
                        std::ptr::null_mut(),
                        late_tray_resigned,
                    )
                };
            }
            RELIST_DIR.store(true, Ordering::Release);
            kick();
        }
    }
);

/// Another Mac app came to the front: close the menu a tray click opened. False when the state
/// is busy.
fn tray_resigned() -> bool {
    let recs = STATE.with(|cell| {
        let mut b = cell.try_borrow_mut().ok()?;
        let Some(s) = b.as_mut() else {
            return Some(Vec::new());
        };
        let popup = s
            .wins
            .values()
            .find(|w| w.shown && w.kind == Kind::Popup)
            .map(|w| w.visible);
        let recs = s.tray.resigned(popup);
        if !recs.is_empty() {
            diag("tray menu closed: another app is in front");
            s.foreground = 0;
            s.tray.took_focus(Instant::now());
        }
        Some(recs)
    });
    let done = recs.is_some();
    for r in recs.unwrap_or_default() {
        send(r);
    }
    done
}

extern "C" fn late_tray_resigned(_ctx: *mut c_void) {
    let front =
        MainThreadMarker::new().is_some_and(|mtm| NSApplication::sharedApplication(mtm).isActive());
    if !front {
        tray_resigned();
    }
}

/// The Dock menu: "Force Quit <App>…" while a Quit is unanswered, else none.
fn dock_menu_for(delegate: &Delegate) -> Option<Retained<NSMenu>> {
    let offered = with_state(|s| s.quit.force_offered(&quit_windows(s))).unwrap_or(false);
    if !offered {
        return None;
    }
    let mtm = delegate.mtm();
    let name = with_state(|s| s.name.clone()).unwrap_or_default();
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));
    // SAFETY: NSMenuItem's initializer with a selector this delegate implements.
    let it = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(&crate::quit::force_item(&name)),
            Some(sel!(forceQuitApp:)),
            &NSString::from_str(""),
        )
    };
    // SAFETY: the delegate lives as long as the app (DELEGATE).
    unsafe { it.setTarget(Some(delegate)) };
    menu.addItem(&it);
    Some(menu)
}

/// The app's windows as the Quit sees them: its own top-level windows (not owned, not popups)
/// and the owned ones (dialogs, message boxes).
fn quit_windows(s: &State) -> crate::quit::Windows {
    let mut w = crate::quit::Windows::default();
    for (h, x) in &s.wins {
        if !x.shown || x.kind == Kind::Popup {
            continue;
        }
        if x.meta.as_ref().is_some_and(|m| m.owner != 0) {
            w.owned.insert(*h);
        } else {
            w.own.insert(*h);
        }
    }
    w
}

/// Cmd-Q (`option`: Option-Cmd-Q).
fn quit_chosen(option: bool) {
    let todo = with_state(|s| {
        let w = quit_windows(s);
        let d = s.quit.quit(&w, option);
        if d == crate::quit::Do::Nothing && !s.tray.is_empty() {
            crate::quit::Do::Confirm
        } else {
            d
        }
    });
    match todo {
        Some(crate::quit::Do::Close(all)) => {
            for h in all {
                send(Input::SysCommand {
                    hwnd: h as u32,
                    cmd: SysCmd::Close,
                });
            }
            RELIST_DIR.store(true, Ordering::Release);
            kick(); // the menus offer Force Quit from now
        }
        Some(crate::quit::Do::Confirm) => confirm_force_quit(),
        _ => {}
    }
}

thread_local! {
    /// Test hook: the answer the Force Quit confirm gets without showing (test-hooks builds).
    static CONFIRM_ANSWER: Cell<Option<bool>> = const { Cell::new(None) };
    /// The app menu's "Force Quit <App>…" (shown while a Quit is unanswered).
    static FORCE_ITEM: RefCell<Option<Retained<NSMenuItem>>> = const { RefCell::new(None) };
}

/// "Force Quit <App>?" — "Unsaved changes will be lost." — Force Quit / Cancel; then the end.
fn confirm_force_quit() {
    let name = with_state(|s| s.name.clone()).unwrap_or_default();
    let (title, text, ok, cancel) = crate::quit::confirm(&name);
    let yes = match CONFIRM_ANSWER.with(Cell::take) {
        Some(a) if cfg!(feature = "test-hooks") => a,
        _ => {
            // SAFETY: on the main thread (menu actions run there).
            let mtm = unsafe { MainThreadMarker::new_unchecked() };
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str(&title));
            alert.setInformativeText(&NSString::from_str(text));
            alert.setAlertStyle(NSAlertStyle::Critical);
            alert.addButtonWithTitle(&NSString::from_str(ok));
            alert.addButtonWithTitle(&NSString::from_str(cancel));
            NSApplication::sharedApplication(mtm).activate();
            alert.runModal() == NSAlertFirstButtonReturn
        }
    };
    diag(&format!("force quit confirm: {yes}"));
    if yes {
        force_quit();
    }
}

/// Show the app menu's Force Quit item while a Quit is unanswered (each refresh).
fn follow_quit(s: &mut State) {
    let w = quit_windows(s);
    s.quit.windows(&w);
    let offered = s.quit.force_offered(&w);
    FORCE_ITEM.with(|f| {
        if let Some(it) = f.borrow().as_ref()
            && it.isHidden() == offered
        {
            diag(&format!("force quit offered: {offered}"));
            it.setHidden(!offered);
        }
    });
}

/// Force Quit, confirmed: the pump ends the processes of the app's windows (never the
/// shell's), and the presenter exits with QUIT_EXIT so the controller stops the environment.
fn force_quit() {
    let all: Vec<u64> = with_state(|s| s.wins.keys().copied().collect()).unwrap_or_default();
    diag(&format!("quit: forced ({} windows)", all.len()));
    for h in all {
        send(Input::SysCommand {
            hwnd: h as u32,
            cmd: SysCmd::Terminate,
        });
    }
    std::process::exit(QUIT_EXIT);
}

/// Topmost windows float only while the app is active (`map::level`).
fn follow_active(mtm: MainThreadMarker, s: &mut State) {
    let active = NSApplication::sharedApplication(mtm).isActive();
    if s.levels_active == Some(active) {
        return;
    }
    s.levels_active = Some(active);
    diag(&format!("app active: {active}"));
    for w in s.wins.values() {
        let exstyle = w.meta.as_ref().map_or(0, |m| m.exstyle);
        w.window.setLevel(map::level(exstyle, active));
    }
}

/// CLOCK_MONOTONIC now, in nanoseconds (the clock of the metadata's activation stamps).
fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid out pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

/// The window handle of one of our Mac windows.
fn hwnd_of(w: &NSWindow) -> Option<u64> {
    let p = std::ptr::from_ref(w).cast::<c_void>();
    STATE.with(|s| {
        let b = s.try_borrow().ok()?;
        b.as_ref()?
            .wins
            .iter()
            .find(|(_, x)| Retained::as_ptr(&x.window).cast::<c_void>() == p)
            .map(|(h, _)| *h)
    })
}

/// The window handle of a window notification's window.
fn notified(n: &NSNotification) -> Option<u64> {
    let obj = n.object()?;
    let p = Retained::as_ptr(&obj).cast::<c_void>();
    STATE.with(|s| {
        let b = s.try_borrow().ok()?;
        b.as_ref()?
            .wins
            .iter()
            .find(|(_, x)| Retained::as_ptr(&x.window).cast::<c_void>() == p)
            .map(|(h, _)| *h)
    })
}

/// The person made `hwnd` key (or clicked into it): unless Windows already has it in front,
/// make it the foreground window there too.
fn activate_if_needed(hwnd: u64) {
    let send_it = with_state(|s| {
        let Some(w) = s.wins.get(&hwnd) else {
            return false;
        };
        if w.kind == Kind::Popup || s.foreground == hwnd {
            return false;
        }
        s.foreground = hwnd;
        true
    })
    .unwrap_or(false);
    if send_it {
        send(Input::Activate { hwnd: hwnd as u32 });
    }
}

/// Where a window covering the Windows screen goes on `scr`: all of it, or with a camera housing
/// (AppKit keeps a fullscreen window below it) the full width under it, edges included.
fn fullscreen_rect(scr: &NSScreen) -> NSRect {
    let f = scr.frame();
    // macOS 12+, as the first Macs with a housing
    let top = if scr.respondsToSelector(sel!(safeAreaInsets)) {
        scr.safeAreaInsets().top
    } else {
        0.0
    };
    let h = map::below_housing(f.size.height, top);
    NSRect::new(f.origin, NSSize::new(f.size.width, h))
}

/// Whether the window is in a Mac fullscreen Space or on its way out of one.
fn in_space(w: &Win) -> bool {
    w.fullscreen
        || w.fs_leaving.is_some()
        || w.window.styleMask().contains(NSWindowStyleMask::FullScreen)
}

/// The window's content rect, or None while AppKit's two answers about its title bar disagree: a
/// window given a title bar inside a fullscreen Space has none, but [`placed_rect`]'s frame has
/// room for one, and each place read back from it is a title bar higher than the one asked for.
fn content_of(w: &NSWindow) -> Option<NSRect> {
    let f = w.frame();
    let c = w.contentRectForFrameRect(f);
    let back = w.frameRectForContentRect(c);
    ((back.size.height - f.size.height).abs() < 1.0 && (back.size.width - f.size.width).abs() < 1.0)
        .then_some(c)
}

/// The person moved or resized a Mac window: move or resize the Windows window to match.
fn placed(n: &NSNotification) {
    let Some(hwnd) = notified(n) else { return };
    let rec = with_state(|s| {
        let smap = s.map;
        let w = s.wins.get_mut(&hwnd)?;
        // a fullscreen Space (and its animations in or out) is the presenter's doing
        if !w.shown
            || w.tucked
            || in_space(w)
            || w.visible == UNPLACED
            || w.window.isMiniaturized()
            || w.meta
                .as_ref()
                .is_some_and(|m| m.state & winmeta::STATE_MINIMIZED != 0)
        {
            return None;
        }
        let c = content_of(&w.window)?;
        let vis = map::windows_rect(c.origin.x, c.origin.y, c.size.width, c.size.height, &smap);
        if vis == w.visible || w.pending.is_some_and(|(p, _)| p == vis) {
            return None;
        }
        let r = map::window_for(vis, w.window_rect, w.visible);
        let resized = vis[2] - vis[0] != w.visible[2] - w.visible[0]
            || vis[3] - vis[1] != w.visible[3] - w.visible[1];
        w.pending = Some((vis, Instant::now()));
        Some(Input::Place {
            hwnd: hwnd as u32,
            x: r[0].clamp(-32768, 32767) as i16,
            y: r[1].clamp(-32768, 32767) as i16,
            w: (r[2] - r[0]).clamp(1, 65535) as u16,
            h: (r[3] - r[1]).clamp(1, 65535) as u16,
            size: resized,
        })
    })
    .flatten();
    if let Some(r) = rec {
        send(r);
    }
}

/// The person miniaturized a titled window (its button, Cmd-M) or brought it back from the
/// Dock: tell Windows, unless Windows did it. AppKit can post this while a refresh holds the
/// state (an animation ending inside an AppKit call): then it is retried from the main queue,
/// never dropped (a lost restore left the guest minimized behind a deminiaturized Mac window).
fn minimized(n: &NSNotification, mini: bool) {
    let Some(obj) = n.object() else { return };
    let p = Retained::as_ptr(&obj).cast::<c_void>() as usize;
    if !mini_sync(p, Some(mini)) {
        defer_mini(p);
    }
}

/// `minimized` for the Mac window at `p` (compared, never dereferenced); `mini` None: its
/// current state. False when the state is busy.
fn mini_sync(p: usize, mini: Option<bool>) -> bool {
    let found = STATE.with(|s| {
        let mut b = s.try_borrow_mut().ok()?;
        Some(b.as_mut().and_then(|st| {
            st.wins
                .iter_mut()
                .find(|(_, w)| Retained::as_ptr(&w.window).cast::<c_void>() as usize == p)
                .map(|(h, w)| {
                    let mini = mini.unwrap_or_else(|| w.window.isMiniaturized());
                    // our own (de)miniaturize following Windows: nothing to tell it
                    if let Some((m, at)) = w.mini_echo.take()
                        && m == mini
                        && at.elapsed() < MINI_WAIT
                    {
                        return (*h, mini, None);
                    }
                    let win_min = w
                        .meta
                        .as_ref()
                        .map(|m| m.state & winmeta::STATE_MINIMIZED != 0);
                    if win_min.is_some_and(|wm| wm != mini) {
                        w.mini_pending = Some((mini, Instant::now()));
                    }
                    (*h, mini, win_min)
                })
        }))
    });
    let Some(found) = found else { return false };
    let Some((hwnd, mini, win_min)) = found else {
        return true; // not one of ours (any more)
    };
    diag(&format!(
        "{hwnd:x} {} on the Mac; Windows minimized: {win_min:?}",
        if mini {
            "miniaturized"
        } else {
            "deminiaturized"
        }
    ));
    if let Some(wm) = win_min
        && wm != mini
    {
        let cmd = if mini {
            SysCmd::Minimize
        } else {
            SysCmd::Restore
        };
        send(Input::SysCommand {
            hwnd: hwnd as u32,
            cmd,
        });
    }
    true
}

thread_local! {
    static DEFERRED_MINI: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

fn defer_mini(p: usize) {
    let first = DEFERRED_MINI.with(|d| {
        let mut d = d.borrow_mut();
        if !d.contains(&p) && d.len() < MAX_WINDOWS {
            d.push(p);
        }
        d.len() == 1
    });
    if first {
        // SAFETY: the main queue is a static object; no context.
        unsafe {
            dispatch_after_f(
                dispatch_time(0, 20_000_000),
                &_dispatch_main_q,
                std::ptr::null_mut(),
                drain_mini,
            )
        };
    }
}

extern "C" fn drain_mini(_ctx: *mut c_void) {
    let all = DEFERRED_MINI.with(|d| std::mem::take(&mut *d.borrow_mut()));
    for p in all {
        if !mini_sync(p, None) {
            defer_mini(p);
        }
    }
}

/// Test hook (`VMMATE_PRESENT_SELFTEST="x,y,text"`, never set in normal use): once the
/// first window shows pixels, click at view point (x, y) from its top-left and type `text`
/// through AppKit's own event path (`sendEvent:` on the window, so no Accessibility
/// permission), exercising event -> record -> pump -> app end to end.
fn selftest(window: &NSWindow, view: &FrameView) {
    let Some(spec) = test_hook("VMMATE_PRESENT_SELFTEST") else {
        return;
    };
    let mut it = spec.splitn(3, ',');
    let (Some(x), Some(y), Some(text)) = (it.next(), it.next(), it.next()) else {
        return;
    };
    let (Ok(x), Ok(y)) = (x.parse::<f64>(), y.parse::<f64>()) else {
        return;
    };
    let h = view.bounds().size.height;
    let at = NSPoint::new(x, h - y);
    let num = window.windowNumber();
    let none = NSEventModifierFlags::empty();
    for t in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
        if let Some(e) = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            t, at, none, 0.0, num, None, 0, 1, 1.0,
        ) {
            window.sendEvent(&e);
        }
    }
    for c in text.chars() {
        let s = NSString::from_str(&c.to_string());
        for t in [NSEventType::KeyDown, NSEventType::KeyUp] {
            if let Some(e) = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                t, at, none, 0.0, num, None, &s, &s, false, 0,
            ) {
                window.sendEvent(&e);
            }
        }
    }
}

/// Test hook (`VMMATE_PRESENT_ACTIONS="<ms>:<action>;..."`, never set in normal use): what a
/// person does with the Mac windows, done through AppKit outside any refresh (so the presenter
/// takes it as the person's), `ms` after the first window shows. Actions, on the key window
/// (else the first app or titled window):
/// `move:dx,dy` and `resize:dw,dh` (points; the frame, as a title-bar drag or a corner drag
/// would), `zoom` (the zoom button), `mini` (the minimize button), `close` (the close button),
/// `focus:<n>` (make the n-th app or titled window, in handle order, key: a click on it),
/// `click:x,y` (a left click at view point x,y from the key window's top-left), `drag:x,y,dx,dy`
/// (the same with a drag by dx,dy points before the button goes up), `demini` (a
/// click on each miniaturized window's Dock thumbnail), `reopen` (a click on the app's Dock icon),
/// `quit` (the app menu's Quit, Cmd-Q), `optquit` (Option-Cmd-Q), `force:yes` / `force:no`
/// (Force Quit with its confirm answered).
/// A test hook's variable: only in a presenter built with the `test-hooks` feature (lane and
/// e2e builds), never in the shipped one, so nothing in the environment can drive its windows.
fn test_hook(name: &str) -> Option<String> {
    if cfg!(feature = "test-hooks") {
        std::env::var(name).ok()
    } else {
        None
    }
}

/// Test hook `VMMATE_PRESENT_DUMP=<dir>`: the surface each window's layer was last given
/// (what the window server composites, no screen capture) goes to `<dir>/<hwnd hex>.bgra`
/// (width, height, bytes per row as u32 LE, then the rows), at most twice a second per window.
fn dump_shown(hwnd: u64, s: &Surface) {
    thread_local! {
        static DIR: Option<PathBuf> = test_hook("VMMATE_PRESENT_DUMP").map(PathBuf::from);
        static LAST: RefCell<HashMap<u64, Instant>> = RefCell::new(HashMap::new());
    }
    let Some(dir) = DIR.with(Clone::clone) else {
        return;
    };
    let due = LAST.with(|l| {
        let mut l = l.borrow_mut();
        let now = Instant::now();
        let due = l
            .get(&hwnd)
            .is_none_or(|t| now.duration_since(*t) >= Duration::from_millis(500));
        if due {
            l.insert(hwnd, now);
        }
        due
    });
    if !due {
        return;
    }
    let Some((w, h, row, px)) = s.read() else {
        return;
    };
    let mut out = Vec::with_capacity(12 + px.len());
    for v in [w, h, row as u32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&px);
    let tmp = dir.join(format!("{hwnd:x}.bgra.tmp"));
    if std::fs::write(&tmp, &out).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(format!("{hwnd:x}.bgra")));
    }
}

fn schedule_actions() {
    static SCHEDULED: AtomicBool = AtomicBool::new(false);
    if SCHEDULED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(spec) = test_hook("VMMATE_PRESENT_ACTIONS") else {
        return;
    };
    let acts: Vec<(u64, String)> = spec
        .split(';')
        .filter_map(|a| {
            let (ms, what) = a.split_once(':')?;
            Some((ms.trim().parse().ok()?, what.trim().to_string()))
        })
        .take(64)
        .collect();
    ACTIONS.with(|a| *a.borrow_mut() = acts.iter().map(|(_, w)| w.clone()).collect());
    for (i, (ms, _)) in acts.iter().enumerate() {
        let ns = (*ms as i64).saturating_mul(1_000_000);
        // SAFETY: the main queue is a static object; the context is an index, not a pointer.
        unsafe {
            dispatch_after_f(
                dispatch_time(0, ns),
                &_dispatch_main_q,
                i as *mut c_void,
                on_action,
            )
        };
    }
}

thread_local! {
    static ACTIONS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

extern "C" fn on_action(ctx: *mut c_void) {
    let Some(act) = ACTIONS.with(|a| a.borrow().get(ctx as usize).cloned()) else {
        return;
    };
    // SAFETY: the main dispatch queue runs on the main thread.
    let mtm = unsafe { MainThreadMarker::new_unchecked() };
    // the windows, in handle order (clones: AppKit calls back into the state below)
    let wins: Vec<(Retained<VmmWindow>, Retained<FrameView>, Kind)> = STATE.with(|s| {
        let b = s.borrow();
        let Some(st) = b.as_ref() else {
            return Vec::new();
        };
        let mut v: Vec<_> = st.wins.iter().filter(|(_, w)| w.shown).collect();
        v.sort_by_key(|(h, _)| **h);
        v.into_iter()
            .map(|(_, w)| (w.window.clone(), w.view.clone(), w.kind))
            .collect()
    });
    if act == "demini" {
        // shown is false while miniaturized: look at every window
        let mini: Vec<Retained<VmmWindow>> = STATE.with(|s| {
            s.borrow().as_ref().map_or_else(Vec::new, |st| {
                st.wins
                    .values()
                    .filter(|w| w.window.isMiniaturized())
                    .map(|w| w.window.clone())
                    .collect()
            })
        });
        eprintln!("vmmate-present: action demini ({} windows)", mini.len());
        for w in mini {
            w.deminiaturize(None);
        }
        return;
    }
    if let Some(answer) = act.strip_prefix("force:") {
        eprintln!("vmmate-present: action {act}");
        CONFIRM_ANSWER.with(|c| c.set(Some(answer == "yes")));
        confirm_force_quit();
        return;
    }
    if act == "optquit" {
        eprintln!("vmmate-present: action optquit");
        quit_chosen(true);
        return;
    }
    if act == "quit" {
        eprintln!("vmmate-present: action quit");
        let app = NSApplication::sharedApplication(mtm);
        if let Some(d) = app.delegate() {
            // SAFETY: the presenter's own delegate implements quitApp: (the app menu's Quit).
            let _: () = unsafe { msg_send![&*d, quitApp: std::ptr::null::<AnyObject>()] };
        }
        return;
    }
    if act == "reopen" {
        eprintln!("vmmate-present: action reopen");
        let app = NSApplication::sharedApplication(mtm);
        if let Some(d) = app.delegate() {
            // SAFETY: the presenter's own delegate implements this NSApplicationDelegate method.
            let _: bool = unsafe {
                msg_send![&*d, applicationShouldHandleReopen: &*app, hasVisibleWindows: false]
            };
        }
        return;
    }
    if act == "tray:list" {
        let lines = with_state(|s| s.tray.list_lines()).unwrap_or_default();
        eprintln!("vmmate-present: action tray:list ({} items)", lines.len());
        for line in lines {
            eprintln!("vmmate-present: tray {line}");
        }
        return;
    }
    if matches!(act.as_str(), "tray:left" | "tray:right" | "tray:double") {
        eprintln!("vmmate-present: action {act}");
        // mouse events to the menu bar button itself, as the window server delivers a click
        // (the button is a clone: its action borrows the state)
        let Some(button) = with_state(|s| s.tray.first_button(mtm)).flatten() else {
            return;
        };
        let clicks = if act == "tray:double" { 2 } else { 1 };
        for _ in 0..clicks {
            crate::tray::click_button(mtm, &button, act == "tray:right");
        }
        return;
    }
    let main: Vec<_> = wins.iter().filter(|(_, _, k)| *k != Kind::Popup).collect();
    let key = wins
        .iter()
        .find(|(w, _, _)| w.isKeyWindow())
        .or_else(|| main.first().copied());
    let (verb, rest) = act.split_once(':').unwrap_or((act.as_str(), ""));
    let nums: Vec<f64> = rest
        .split(',')
        .filter_map(|n| n.trim().parse().ok())
        .collect();
    eprintln!("vmmate-present: action {act}");
    // a negative x counts from the view's right edge (a program's own window buttons)
    let from_left = |v: &FrameView, x: f64| {
        if x < 0.0 {
            v.bounds().size.width + x
        } else {
            x
        }
    };
    match (verb, key) {
        ("move" | "resize", Some((w, _, _))) if nums.len() == 2 => {
            let mut f = w.frame();
            if verb == "move" {
                f.origin.x += nums[0];
                f.origin.y -= nums[1];
            } else {
                f.size.width += nums[0];
                f.size.height += nums[1];
                f.origin.y -= nums[1];
            }
            w.setFrame_display(f, true);
        }
        ("zoom", Some((w, _, _))) => w.performZoom(None),
        ("mini", Some((w, _, _))) => w.performMiniaturize(None),
        ("close", Some((w, _, _))) => w.performClose(None),
        ("focus", _) => {
            if let Some((w, _, _)) = nums.first().and_then(|n| main.get(*n as usize)) {
                // as a click on the window does (cooperative `activate` is refused to an app
                // started in the background, as the test runs are)
                let app = NSApplication::sharedApplication(mtm);
                // SAFETY: NSApplication's activateIgnoringOtherApps: on the main thread.
                let _: () = unsafe { msg_send![&*app, activateIgnoringOtherApps: true] };
                w.makeKeyAndOrderFront(None);
            }
        }
        ("click", Some((w, v, _))) if nums.len() == 2 => {
            let at = NSPoint::new(from_left(v, nums[0]), v.bounds().size.height - nums[1]);
            for t in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
                if let Some(e) = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                    t, at, NSEventModifierFlags::empty(), 0.0, w.windowNumber(), None, 0, 1, 1.0,
                ) {
                    w.sendEvent(&e);
                }
            }
        }
        ("drag", Some((w, v, _))) if nums.len() == 4 => {
            let h = v.bounds().size.height;
            let x = from_left(v, nums[0]);
            let step = |t, i: f64| {
                let at = NSPoint::new(x + nums[2] * i / 8.0, h - nums[1] - nums[3] * i / 8.0);
                if let Some(e) = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                    t, at, NSEventModifierFlags::empty(), 0.0, w.windowNumber(), None, 0, 1, 1.0,
                ) {
                    w.sendEvent(&e);
                }
            };
            step(NSEventType::LeftMouseDown, 0.0);
            for i in 1..=8 {
                step(NSEventType::LeftMouseDragged, f64::from(i));
            }
            step(NSEventType::LeftMouseUp, 8.0);
        }
        _ => eprintln!("vmmate-present: action {act}: nothing to do it on"),
    }
}

/// Where a window of `kind` goes on the Mac: titled windows where Windows put them (AppKit
/// keeps those below the menu bar), borderless app windows where Windows put them while below
/// the menu bar and reachable on screen (`map::clamp_app`), and popups inside their screen's
/// visible frame (`map::clamp_into`), so a guest window never covers the menu bar (a fullscreen
/// Space is entered apart).
fn placed_rect(mtm: MainThreadMarker, kind: Kind, vis: [i32; 4], m: &map::ScreenMap) -> NSRect {
    let r = content_rect(vis, m);
    if matches!(kind, Kind::Titled { .. }) {
        return r;
    }
    // the screen holding most of the window (its own screen on a Mac with several)
    let overlap = |f: NSRect| {
        let w =
            (r.origin.x + r.size.width).min(f.origin.x + f.size.width) - r.origin.x.max(f.origin.x);
        let h = (r.origin.y + r.size.height).min(f.origin.y + f.size.height)
            - r.origin.y.max(f.origin.y);
        w.max(0.0) * h.max(0.0)
    };
    let screens = NSScreen::screens(mtm);
    let own = (0..screens.count())
        .map(|i| screens.objectAtIndex(i))
        .max_by(|a, b| overlap(a.frame()).total_cmp(&overlap(b.frame())))
        .filter(|s| overlap(s.frame()) > 0.0)
        .or_else(|| NSScreen::mainScreen(mtm));
    let Some(area) = own.map(|s| s.visibleFrame()) else {
        return r;
    };
    let rect = (r.origin.x, r.origin.y, r.size.width, r.size.height);
    let visible = (
        area.origin.x,
        area.origin.y,
        area.size.width,
        area.size.height,
    );
    let (x, y, w, h) = match kind {
        Kind::App { resize: true } => map::clamp_top(rect, visible),
        Kind::App { resize: false } => map::clamp_app(rect, visible),
        Kind::Popup => map::clamp_into(rect, visible),
        Kind::Titled { .. } => return r,
    };
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

fn content_rect(vis: [i32; 4], m: &map::ScreenMap) -> NSRect {
    let (x, y, w, h) = map::mac_rect(vis, m);
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

/// The window's size in surface pixels: its visible rect, clipped to the frame's surface
/// (Wine allocates the surface larger; the window is its top-left part) and to the virtual
/// screen (header values are the guest's; surfaces are allocated from them).
fn shown_size(visible: [i32; 4], surface: (u32, u32), desktop: [i32; 4]) -> (u32, u32) {
    let side = |a: i32, b: i32, max: u32, screen: i32| {
        (i64::from(b) - i64::from(a))
            .clamp(0, i64::from(max))
            .min(i64::from(screen.max(1))) as u32
    };
    (
        side(visible[0], visible[2], surface.0, desktop[2]),
        side(visible[1], visible[3], surface.1, desktop[3]),
    )
}

/// The Mac style mask of a window kind.
fn style_mask(kind: Kind) -> NSWindowStyleMask {
    match kind {
        Kind::Titled {
            close,
            minimize,
            resize,
            ..
        } => {
            let mut m = NSWindowStyleMask::Titled;
            if close {
                m |= NSWindowStyleMask::Closable;
            }
            if minimize {
                m |= NSWindowStyleMask::Miniaturizable;
            }
            if resize {
                m |= NSWindowStyleMask::Resizable;
            }
            m
        }
        Kind::App { resize: true } => NSWindowStyleMask::Borderless | NSWindowStyleMask::Resizable,
        Kind::App { resize: false } | Kind::Popup => NSWindowStyleMask::Borderless,
    }
}

/// The kind of a frame's window: from its metadata, or a titled window (an engine that writes
/// no metadata: the presenter as before).
fn kind_of(meta: Option<&WinInfo>, f: &vmmate_display::FrameInfo) -> Kind {
    match meta {
        Some(m) => map::kind(m.style, m.exstyle, m.owner != 0, f.window, f.visible),
        None => Kind::Titled {
            close: false,
            minimize: true,
            zoom: false,
            resize: false,
        },
    }
}

/// Give `window` the look and behaviour of `kind` (and its level, title). `restyle` false: it is
/// [`in_space`] and keeps the style it went in with (AppKit gives a borderless window that gets a
/// title bar there none, for good); [`relist`] styles it once it is out.
fn configure(window: &VmmWindow, kind: Kind, meta: Option<&WinInfo>, clear: bool, restyle: bool) {
    let mask = style_mask(kind);
    if restyle && window.styleMask() != mask {
        window.setStyleMask(mask);
        // a new frame view can drop the keyboard's place
        window.makeFirstResponder(window.contentView().as_deref().map(|v| &**v));
    }
    window.ivars().corner.set(false);
    window.ivars().key_ok.set(kind != Kind::Popup);
    window
        .ivars()
        .own_title
        .set(kind == Kind::App { resize: true });
    let exstyle = meta.map_or(0, |m| m.exstyle);
    let active = NSApplication::sharedApplication(window.mtm()).isActive();
    window.setLevel(map::level(exstyle, active));
    window.setHasShadow(!clear && kind != Kind::Popup);
    if let Kind::Titled { zoom, .. } = kind
        && let Some(b) = window.standardWindowButton(NSWindowButton::ZoomButton)
    {
        b.setEnabled(zoom);
    }
    let title = match meta {
        Some(m) => m.title.as_str(),
        None => LEGACY_TITLE,
    };
    window.setTitle(&NSString::from_str(title));
}

/// Re-read the frame list: open windows for new frames, move or hide changed ones, close
/// those that went away; keep each window's kind, title and owner in step with its metadata.
fn relist(mtm: MainThreadMarker, s: &mut State) -> bool {
    if !s.frames.is_dir() {
        return false;
    }
    // The desktop window is never presented: marked in its metadata (a fullscreen game's window
    // has exactly its rect); by its rect only with an engine that writes no metadata.
    let all = vmmate_display::list(&s.frames);
    let total = all.len();
    let mut cand: Vec<_> = all
        .into_iter()
        // A resize replaces the frame file, whose rects are empty until the window's placement
        // is written a moment later: a window already shown keeps its Mac window meanwhile.
        .filter(|f| {
            let placed = f.visible[2] > f.visible[0] && f.visible[3] > f.visible[1];
            !f.hidden
                && f.owner_alive()
                && (placed || s.wins.contains_key(&f.hwnd) || s.tray.contains(f.hwnd))
        })
        .collect();
    // At most MAX_WINDOWS (plus the desktop's frame) get their metadata read: the windows
    // already presented first, most recently active first, then new ones, newest handle first;
    // a flood of guest-made frames cannot push real windows out.
    let now_ns = monotonic_ns();
    cand.sort_by_key(|f| match s.wins.get(&f.hwnd) {
        Some(w) => (
            0,
            std::cmp::Reverse(
                w.meta
                    .as_ref()
                    .map_or(0, |m| map::sane_stamp(m.activated, now_ns)),
            ),
            std::cmp::Reverse(f.hwnd),
        ),
        None if s.tray.contains(f.hwnd) => {
            (0, std::cmp::Reverse(u64::MAX), std::cmp::Reverse(f.hwnd))
        }
        None => (1, std::cmp::Reverse(0), std::cmp::Reverse(f.hwnd)),
    });
    cand.truncate(MAX_WINDOWS + 1);
    let listed_at = Instant::now();
    s.hidden.keep(|h| cand.iter().any(|f| f.hwnd == h));
    let mut infos: Vec<_> = cand
        .into_iter()
        .map(|f| (f, winmeta::read(&s.frames, f.hwnd)))
        .filter(|(f, m)| !winmeta::is_desktop(m.as_ref(), f.owner, f.window, s.desktop))
        .filter(|(f, m)| {
            let seq = || vmmate_display::frame_seq(&s.frames, f.hwnd);
            !s.hidden.is(f, m.as_ref(), seq, listed_at)
        })
        .collect();
    if s.hidden.settling(listed_at) {
        RELIST_RING.store(true, Ordering::Release);
        kick_after(crate::hidden::SETTLE);
    }
    let mut unread = Vec::new();
    infos.retain(|(f, m)| {
        let wait = m.is_none() && s.tray.contains(f.hwnd);
        if wait {
            unread.push(f.hwnd);
        }
        !wait
    });
    let tray = crate::tray::Seen {
        items: crate::tray::take(&mut infos),
        unread,
    };
    infos.truncate(MAX_WINDOWS);
    infos.sort_by_key(|(f, _)| f.hwnd);
    for r in s
        .tray
        .follow(mtm, &tray, &s.frames, &s.map, s.desktop, &s.name)
    {
        send(r);
    }
    {
        static LAST: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(usize::MAX);
        let key = total * 1000 + infos.len();
        if LAST.swap(key, Ordering::Relaxed) != key {
            diag(&format!("frames {total}, presented {}", infos.len()));
        }
    }
    let keep: std::collections::HashSet<u64> = infos.iter().map(|(f, _)| f.hwnd).collect();
    s.wins.retain(|h, w| {
        let k = keep.contains(h);
        if !k {
            if let Some(p) = w.window.parentWindow() {
                p.removeChildWindow(&w.window);
            }
            w.window.orderOut(None);
        }
        k
    });
    // the frames' in-process layer offers (PR1), followed once the windows are placed
    let offers: HashMap<u64, (Option<u32>, (u32, u32))> = infos
        .iter()
        .map(|(f, _)| (f.hwnd, (f.offer, (f.width, f.height))))
        .collect();
    let now = Instant::now();
    let active = NSApplication::sharedApplication(mtm).isActive();
    let mut fs_app = s.fs_app_toggled;
    for (f, meta) in infos {
        let f = &f;
        if f.visible[2] <= f.visible[0]
            || f.visible[3] <= f.visible[1]
            || (parked(f.visible) && !s.wins.contains_key(&f.hwnd))
        {
            continue; // not placed yet (above), or created minimized: shown once restored
        }
        let kind = kind_of(meta.as_ref(), f);
        let size = shown_size(f.visible, (f.width, f.height), s.desktop);
        if let Some(w) = s.wins.get_mut(&f.hwnd) {
            let could = may_have_shadow(w);
            // Windows parks a minimized window far off screen (-32000, -32000); a restore can
            // clear the minimized state a moment before the frame's rect leaves the parking spot
            let minimized = parked(f.visible)
                || meta
                    .as_ref()
                    .is_some_and(|m| m.state & winmeta::STATE_MINIMIZED != 0);
            // a parked window's rects are an icon's: they say nothing about its title bar
            let kind = if minimized { w.kind } else { kind };
            if w.kind != kind {
                w.kind = kind;
                configure(
                    &w.window,
                    kind,
                    meta.as_ref(),
                    w.view.ivars().clear.get(),
                    !in_space(w),
                );
                w.visible = UNPLACED; // re-place for the new frame (title bar)
                w.pending = None;
            } else if w.meta.as_ref().map(|m| (&m.title, m.exstyle))
                != meta.as_ref().map(|m| (&m.title, m.exstyle))
            {
                configure(
                    &w.window,
                    kind,
                    meta.as_ref(),
                    w.view.ivars().clear.get(),
                    !in_space(w),
                );
            }
            w.meta = meta;
            if may_have_shadow(w) != could {
                // judged again on a whole copy, also when idle
                w.front = None;
                w.held.iter_mut().for_each(|h| *h = None);
            }
            if let Some((p, t)) = w.pending
                && (p == f.visible
                    || now.duration_since(t) >= PLACE_WAIT
                    || map::resized_by_windows(p, w.visible, f.visible))
            {
                w.pending = None;
            }
            if minimized {
                continue; // Windows parks minimized windows off screen: keep the Mac one
            }
            w.window_rect = f.window;
            // A window covering the whole Windows screen goes into a Mac fullscreen Space
            // (G11), and comes back when it stops covering it.
            // Only while the app is active (never pulling the person into a Space from another
            // app), at most once per FS_GAP, and never again once the person left the Space.
            let covers = kind != Kind::Popup && f.visible == s.desktop;
            let may_toggle = w.fs_toggled.is_none_or(|t| now.duration_since(t) >= FS_GAP)
                && fs_app.is_none_or(|t| now.duration_since(t) >= FS_GAP);
            if w.fs_leaving
                .is_some_and(|t| now.duration_since(t) >= FS_LEAVE)
            {
                w.fs_leaving = None;
                w.visible = UNPLACED;
            }
            let enter = covers && w.shown && !in_space(w) && !w.fs_left && active;
            let wants = enter || (!covers && w.fullscreen);
            if wants && !may_toggle {
                kick_after(FS_GAP); // decided again once the gap has passed
            } else if enter {
                w.fullscreen = true;
                w.fs_toggled = Some(now);
                fs_app = Some(now);
                // the whole screen first: a borderless window was kept inside the visible
                // frame, and AppKit's fullscreen keeps a borderless window's size
                if let Some(scr) = NSScreen::mainScreen(mtm) {
                    w.window.setFrame_display(fullscreen_rect(&scr), true);
                }
                w.window
                    .setCollectionBehavior(NSWindowCollectionBehavior::FullScreenPrimary);
                w.window.toggleFullScreen(None);
            } else if !covers && w.fullscreen {
                w.fullscreen = false;
                w.fs_toggled = Some(now);
                fs_app = Some(now);
                if w.window.styleMask().contains(NSWindowStyleMask::FullScreen) {
                    w.window.toggleFullScreen(None);
                    w.fs_leaving = Some(now);
                    kick_after(FS_LEAVE);
                }
                w.visible = UNPLACED; // placed below once out of the Space
            }
            if in_space(w) {
                w.visible = f.visible;
            } else if w.visible != f.visible {
                if w.visible == UNPLACED {
                    // a new kind, or out of its Space: the title bar comes before the place
                    let meta = w.meta.as_ref();
                    configure(&w.window, kind, meta, w.view.ivars().clear.get(), true);
                    w.window
                        .setCollectionBehavior(NSWindowCollectionBehavior::FullScreenNone);
                }
                w.visible = f.visible;
                if w.pending.is_none() && !w.window.inLiveResize() {
                    let r = placed_rect(mtm, kind, f.visible, &s.map);
                    w.window
                        .setFrame_display(w.window.frameRectForContentRect(r), true);
                }
            }
            if w.size != size {
                w.size = size;
                w.surfaces.clear();
                w.held.clear();
                w.front = None;
                w.history.clear();
                let maximized = w
                    .meta
                    .as_ref()
                    .is_some_and(|m| m.state & winmeta::STATE_MAXIMIZED != 0);
                if w.solid.take().is_some() && !maximized {
                    w.shadow_until = Some(now + SHADOW_WAIT);
                }
            }
            continue;
        }
        let rect = placed_rect(mtm, kind, f.visible, &s.map);
        diag(&format!("window {:x} {kind:?} {:?}", f.hwnd, f.visible));
        let this = VmmWindow::alloc(mtm).set_ivars(WinIvars {
            key_ok: Cell::new(kind != Kind::Popup),
            own_title: Cell::new(kind == Kind::App { resize: true }),
            corner: Cell::new(false),
        });
        // SAFETY: NSWindow's designated initializer on the main thread.
        let window: Retained<VmmWindow> = unsafe {
            msg_send![super(this), initWithContentRect: rect, styleMask: style_mask(kind), backing: NSBackingStoreType::Buffered, defer: false]
        };
        // SAFETY: the window is owned by `wins` (not released on close).
        unsafe { window.setReleasedWhenClosed(false) };
        configure(&window, kind, meta.as_ref(), false, true);
        // the zoom button maximizes in Windows; fullscreen Spaces are entered by the presenter
        window.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenNone);
        window.setAcceptsMouseMovedEvents(true);
        window.setBackgroundColor(Some(&NSColor::blackColor()));
        let view = FrameView::new(
            mtm,
            f.hwnd,
            NSRect::new(NSPoint::new(0.0, 0.0), rect.size),
            s.map.scale,
        );
        window.setContentView(Some(&view));
        window.makeFirstResponder(Some(&view));
        DELEGATE.with(|d| {
            if let Some(d) = d.borrow().as_ref() {
                window.setDelegate(Some(ProtocolObject::from_ref(&**d)));
            }
        });
        s.wins.insert(
            f.hwnd,
            Win {
                window,
                view,
                visible: f.visible,
                window_rect: f.window,
                size,
                surfaces: Vec::new(),
                held: Vec::new(),
                front: None,
                history: VecDeque::new(),
                file: None,
                last_full: None,
                waiting: None,
                shown: false,
                meta,
                kind,
                parent: None,
                pending: None,
                tucked: false,
                mini_pending: None,
                mini_echo: None,
                fs_toggled: None,
                fullscreen: false,
                fs_left: false,
                fs_leaving: None,
                syncs: map::Syncs::default(),
                host: crate::host::Host::default(),
                solid: None,
                unjudged: false,
                shadow_until: None,
            },
        );
    }
    s.fs_app_toggled = fs_app;
    follow_hosts(s, &offers);
    true
}

/// PR1: each window's in-process layer follows its frame's offer, and what is hosted is published
/// for the game processes (host.rs).
fn follow_hosts(s: &mut State, offers: &HashMap<u64, (Option<u32>, (u32, u32))>) {
    static ON: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    // The controller's own switch (the presenter inherits its environment): with it off, an offer a
    // guest writes into its header is never hosted. VMMATE_PRESENT_INPROC_HIDE=0 keeps the surface
    // under a host (an A/B arm: whether the compositor culls a covered surface).
    let (on, hide) = *ON.get_or_init(|| {
        let on = vmmate_switches::PRESENT_INPROC.on();
        let keep = std::env::var_os("VMMATE_PRESENT_INPROC_HIDE").is_some_and(|v| v == "0");
        (on, !keep)
    });
    for (hwnd, (offer, _)) in offers {
        if offer.is_some() && (!on || !s.wins.contains_key(hwnd)) {
            crate::host::log_why(
                *hwnd,
                Some(if on {
                    "window not shown by the presenter (not placed yet, or minimised)"
                } else {
                    "hosting off (VMMATE_PRESENT_INPROC=0 in the presenter's environment)"
                }),
            );
        }
    }
    if !on {
        return;
    }
    let mut hosted = Vec::new();
    for (hwnd, w) in s.wins.iter_mut() {
        let Some(&(offer, size)) = offers.get(hwnd) else {
            continue;
        };
        if offer.is_none() && w.host.link.hosted.is_none() {
            continue;
        }
        // SAFETY: the view's own CALayer (main thread).
        let layer: *mut AnyObject = unsafe { msg_send![&*w.view, layer] };
        let view = w.view.frame().size;
        // a picture covering the Windows screen fills its view, as its surface would: under a
        // camera housing that is less than its pixels ask for
        let scale = if w.visible == s.desktop {
            map::fill(w.size, (view.width, view.height), s.map.scale)
        } else {
            (s.map.scale, s.map.scale)
        };
        let id = w
            .host
            .follow(layer, &s.frames, *hwnd, offer, size, scale, view.height);
        if let Some(o) = offer {
            crate::host::log_why(*hwnd, w.host.why(o, id));
        }
        if hide {
            w.view.hide_under_host(id.is_some());
        }
        if let Some(id) = id {
            hosted.push((*hwnd, id));
        }
    }
    crate::host::publish(&s.frames, hosted);
}

/// Owned windows are Mac child windows of their owner (above it, moved with it on the Mac
/// side), once both are on screen.
fn attach_children(s: &mut State) {
    // the owners the metadata names (a guest's: no self-ownership, no cycles reach AppKit)
    let named: HashMap<u64, u64> = s
        .wins
        .iter()
        .filter_map(|(h, w)| {
            let o = w.meta.as_ref()?.owner;
            (o != 0 && s.wins.get(&o).is_some_and(|p| p.shown)).then_some((*h, o))
        })
        .collect();
    let owners = map::acyclic_owners(&named);
    let changed: Vec<(u64, Option<u64>)> = s
        .wins
        .iter()
        .filter(|(_, w)| w.shown)
        .map(|(h, _)| (*h, owners.get(h).copied()))
        .filter(|(h, o)| s.wins.get(h).is_some_and(|w| w.parent != *o))
        .collect();
    // every changed link is cut first, then the new ones made: never a transient cycle
    for (h, _) in &changed {
        if let Some(w) = s.wins.get_mut(h) {
            if let Some(old) = w.window.parentWindow() {
                old.removeChildWindow(&w.window);
            }
            w.parent = None;
        }
    }
    for (h, owner) in changed {
        let Some(o) = owner else { continue };
        let (Some(w), Some(p)) = (s.wins.get(&h), s.wins.get(&o)) else {
            continue;
        };
        // SAFETY: both windows are ours, alive and on screen; the links form no cycle.
        unsafe {
            p.window
                .addChildWindow_ordered(&w.window, NSWindowOrderingMode::Above)
        };
        if let Some(w) = s.wins.get_mut(&h) {
            w.parent = Some(o);
        }
    }
}

/// Windows minimized or restored a window: miniaturize a titled one (its Dock tile), hide a
/// borderless one (a click on the Dock icon brings it back).
fn follow_minimize(s: &mut State) {
    for (h, w) in s.wins.iter_mut() {
        let min = w
            .meta
            .as_ref()
            .is_some_and(|m| m.state & winmeta::STATE_MINIMIZED != 0);
        if !w.shown {
            continue;
        }
        if let Some((want, at)) = w.mini_pending {
            if min == want || at.elapsed() >= MINI_WAIT {
                w.mini_pending = None;
            } else {
                continue; // the person's minimize or restore is on its way to Windows
            }
        }
        let titled_min = matches!(w.kind, Kind::Titled { minimize: true, .. });
        if min && titled_min && !w.window.isMiniaturized() {
            diag(&format!("{:x} minimized in Windows: miniaturize", h));
            w.mini_echo = Some((true, Instant::now()));
            w.window.miniaturize(None);
        } else if min && !titled_min && !w.tucked {
            w.tucked = true;
            w.window.orderOut(None);
        } else if !min && w.window.isMiniaturized() {
            diag(&format!("{:x} restored in Windows: deminiaturize", h));
            w.mini_echo = Some((false, Instant::now()));
            w.window.deminiaturize(None);
        } else if !min && w.tucked {
            w.tucked = false;
            w.window.orderFront(None);
        }
    }
}

/// Where Windows parks a minimized top-level window ((-32000, -32000), whatever the DPI scale),
/// and where programs put one nobody is to see (Firefox's start window at (32767, 32767)): never
/// a place for a Mac window.
fn parked(v: [i32; 4]) -> bool {
    (v[0] <= -16000 && v[1] <= -16000) || (v[0] >= 16000 && v[1] >= 16000)
}

/// AppKit keeps titled windows below the menu bar (it moves one that Windows placed higher when
/// it orders it in), and [`map::clamp_top`] those that draw their own title area: a Mac window
/// that is not where its frame says, with nothing of ours in flight, moves its Windows window
/// there, so both agree on where the window is (Windows places menus and tooltips from it).
/// [`map::Syncs`] bounds it: whatever AppKit answers, the two never push a window on and on.
fn sync_back(s: &mut State) {
    let now = Instant::now();
    if NSEvent::pressedMouseButtons() != 0 || PRESS.with(Cell::get).is_some() {
        HELD_AT.with(|t| t.set(Some(now)));
    }
    if HELD_AT
        .with(Cell::get)
        .is_some_and(|t| now.duration_since(t) < DRAG_SETTLE)
    {
        // a drag is moving windows, and Windows may still be working through its last moves:
        // the place in the frame is an old one
        kick_after(Duration::from_millis(200));
        return;
    }
    for (hwnd, w) in s.wins.iter_mut() {
        let minimized = w
            .meta
            .as_ref()
            .is_some_and(|m| m.state & winmeta::STATE_MINIMIZED != 0);
        if !w.shown
            || w.tucked
            || minimized
            || parked(w.visible)
            || w.pending.is_some()
            || w.window.isMiniaturized()
            || w.window.inLiveResize()
            || in_space(w)
            || w.visible == UNPLACED
            || !matches!(w.kind, Kind::Titled { .. } | Kind::App { resize: true })
        {
            continue;
        }
        let Some(c) = content_of(&w.window) else {
            continue;
        };
        let vis = map::windows_rect(c.origin.x, c.origin.y, c.size.width, c.size.height, &s.map);
        // a moved window only (a size AppKit gave it is the app's to accept or not)
        if !w.syncs.send(
            map::apart(vis, w.visible, &s.map),
            vis[1],
            w.visible[1],
            now,
        ) {
            continue;
        }
        let r = map::window_for(vis, w.window_rect, w.visible);
        w.pending = Some((
            [
                vis[0],
                vis[1],
                vis[0] + w.visible[2] - w.visible[0],
                vis[1] + w.visible[3] - w.visible[1],
            ],
            now,
        ));
        send(Input::Place {
            hwnd: *hwnd as u32,
            x: r[0].clamp(-32768, 32767) as i16,
            y: r[1].clamp(-32768, 32767) as i16,
            w: (w.window_rect[2] - w.window_rect[0]).clamp(1, 65535) as u16,
            h: (w.window_rect[3] - w.window_rect[1]).clamp(1, 65535) as u16,
            size: false,
        });
    }
}

/// Follow Windows' foreground window: the newest activation is ordered front and made key
/// (while this app is active; else it waits for the person to come back).
fn follow_foreground(mtm: MainThreadMarker, s: &mut State) {
    let now = monotonic_ns();
    let newest = s
        .wins
        .iter()
        .filter(|(_, w)| w.shown && w.kind != Kind::Popup)
        .filter_map(|(h, w)| {
            w.meta
                .as_ref()
                .map(|m| (map::sane_stamp(m.activated, now), *h))
        })
        .max();
    let Some((stamp, hwnd)) = newest else { return };
    if stamp == 0 || stamp <= s.fg_stamp {
        return;
    }
    s.fg_stamp = stamp;
    s.foreground = hwnd;
    let Some(w) = s.wins.get(&hwnd) else { return };
    if w.tucked || w.window.isMiniaturized() {
        return;
    }
    if NSApplication::sharedApplication(mtm).isActive() {
        w.window.makeKeyAndOrderFront(None);
    } else {
        w.window.orderFront(None);
    }
}

/// Whether this presenter runs as a program's own app whose bundle carries the program's icon
/// (`VMMateProgramIcon` in its Info.plist, the controller's `present::signed_bundle`): the
/// Dock then keeps that icon (every size, from the program's own images) instead of following
/// the windows' small icons.
fn bundle_has_program_icon() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(|| {
        let Some(plist) = std::env::current_exe()
            .ok()
            .and_then(|e| Some(e.parent()?.parent()?.join("Info.plist")))
        else {
            return false;
        };
        std::fs::read_to_string(plist)
            .is_ok_and(|t| t.contains("<key>VMMateProgramIcon</key><true/>"))
    })
}

/// The Dock icon: the foreground window's icon (else any app window's), when it changed.
fn follow_icon(mtm: MainThreadMarker, s: &mut State) {
    if bundle_has_program_icon() {
        return;
    }
    let pick = |h: &u64| {
        s.wins
            .get(h)
            .and_then(|w| w.meta.as_ref())
            .filter(|m| m.icon_size.0 > 0)
            .map(|m| (*h, m.icon_serial))
    };
    let choice = pick(&s.foreground).or_else(|| {
        let mut hs: Vec<&u64> = s
            .wins
            .iter()
            .filter(|(_, w)| w.kind != Kind::Popup)
            .map(|(h, _)| h)
            .collect();
        hs.sort();
        hs.into_iter().find_map(pick)
    });
    if choice.is_none() || choice == s.dock_icon {
        return;
    }
    let Some(key @ (h, _)) = choice else { return };
    // Rendering is main-thread work (three tiles): an image made for this window and icon
    // serial is reused (foreground switches), and a new one is made at most once per
    // DOCK_ICON_GAP (an animating icon; the 0.5 s relist retries) (review of dock-names L3).
    let img = if let Some((_, img)) = s.dock_cache.iter().find(|(k, _)| *k == key) {
        img.clone()
    } else {
        if s.dock_rendered.is_some_and(|t| t.elapsed() < DOCK_ICON_GAP) {
            return;
        }
        let Some(m) = s.wins.get(&h).and_then(|w| w.meta.clone()) else {
            return;
        };
        let Some(px) = winmeta::read_icon(&s.frames, &m) else {
            return;
        };
        s.dock_rendered = Some(Instant::now());
        // art mode: Wine's own icon for a window that names none (IDI_WINLOGO, or the
        // IDI_APPLICATION of its class) is no icon of the program's: its monogram stays
        if DOCK_ART.load(Ordering::Relaxed)
            && vmmate_dockicon::Image::from_bgra(m.icon_size.0, m.icon_size.1, &px)
                .is_some_and(|i| vmmate_dockicon::wine_stock_icon(&i))
        {
            s.dock_icon = choice;
            return;
        }
        let Some(img) = dock_image(&px, m.icon_size.0, m.icon_size.1) else {
            return;
        };
        if s.dock_cache.len() >= DOCK_ICON_CACHE {
            s.dock_cache.remove(0);
        }
        s.dock_cache.push((key, img.clone()));
        img
    };
    set_app_icon(mtm, &img);
    s.dock_icon = choice;
    s.own_dark = None;
}

/// Dock images kept (window, icon serial).
const DOCK_ICON_CACHE: usize = 8;
/// Least time between two Dock image renders.
const DOCK_ICON_GAP: Duration = Duration::from_secs(1);

/// `bgra` (straight alpha), a window's icon, as the Dock's image: on vmmate's
/// tile (`vmmate_dockicon::render_tile`, the same renderer as the program bundles' .icns), at
/// 128, 256 and 512 px for a 128 pt image.
fn dock_image(bgra: &[u8], w: u32, h: u32) -> Option<Retained<AnyObject>> {
    let src = vmmate_dockicon::Image::from_bgra(w, h, bgra)?;
    tile_image(&[src], vmmate_dockicon::Tile::Auto)
}

/// Make `img` (an NSImage) the application's Dock icon.
fn set_app_icon(mtm: MainThreadMarker, img: &AnyObject) {
    let app = NSApplication::sharedApplication(mtm);
    // SAFETY: NSApplication's documented setter with a valid NSImage.
    unsafe {
        let _: () = msg_send![&*app, setApplicationIconImage: img];
    }
}

/// An NSBitmapImageRep holding `img` (RGBA, straight alpha).
pub(crate) fn bitmap_rep(img: &vmmate_dockicon::Image) -> Option<Retained<AnyObject>> {
    let (w, h) = (img.w(), img.h());
    let n = w as usize * h as usize * 4;
    if w == 0 || h == 0 || img.rgba().len() < n {
        return None;
    }
    let cls = AnyClass::get(c"NSBitmapImageRep")?;
    let space = NSString::from_str("NSDeviceRGBColorSpace");
    // SAFETY: NSBitmapImageRep's documented initializer with planes NULL (it allocates its
    // own w x h RGBA buffer, non-premultiplied: NSBitmapFormatAlphaNonpremultiplied = 2);
    // `bitmapData` is that buffer of bytesPerRow x h bytes, filled from `img` (n bytes).
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![cls, alloc];
        let rep: Option<Retained<AnyObject>> = msg_send![alloc,
            initWithBitmapDataPlanes: std::ptr::null_mut::<*mut u8>(),
            pixelsWide: w as isize,
            pixelsHigh: h as isize,
            bitsPerSample: 8isize,
            samplesPerPixel: 4isize,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: &*space,
            bitmapFormat: 2usize,
            bytesPerRow: (w * 4) as isize,
            bitsPerPixel: 32isize];
        let rep = rep?;
        let data: *mut u8 = msg_send![&*rep, bitmapData];
        if data.is_null() {
            return None;
        }
        std::slice::from_raw_parts_mut(data, n).copy_from_slice(&img.rgba()[..n]);
        Some(rep)
    }
}

fn union(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    if a[0] >= a[2] || a[1] >= a[3] {
        return b;
    }
    if b[0] >= b[2] || b[1] >= b[3] {
        return a;
    }
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

const WHOLE: [i32; 4] = [0, 0, i32::MAX, i32::MAX];
const NOTHING: [i32; 4] = [0, 0, 0, 0];
/// Publications whose dirty rects are remembered.
const HISTORY: usize = 16;

/// What a surface holding publication `held` must re-read to show publication `seq` (dirty
/// rect `dirty`): the dirty rects of every publication in between, when this presenter saw
/// them all; else the whole window.
fn region(
    held: Option<u64>,
    history: &VecDeque<(u64, [i32; 4])>,
    seq: u64,
    dirty: [i32; 4],
) -> [i32; 4] {
    let Some(b) = held else { return WHOLE };
    if seq == b {
        return NOTHING;
    }
    if seq < b || seq - b > HISTORY as u64 {
        return WHOLE;
    }
    let mut r = dirty;
    for s in b + 1..seq {
        match history.iter().find(|(h, _)| *h == s) {
            Some((_, d)) => r = union(r, *d),
            None => return WHOLE,
        }
    }
    r
}

enum Presented {
    Nothing,
    Shown,
    /// Try again shortly (a writer holds the frame, or the window server still uses every
    /// surface).
    Later,
}

/// A surface of `size`, unless every live surface together would then exceed `budget`
/// bytes (header values are the guest's: many windows at the largest screen size).
fn new_surface(size: (u32, u32), budget: usize) -> Option<Surface> {
    let need = size.0 as usize * size.1 as usize * 4;
    (surface::live_bytes() + need <= budget)
        .then(|| Surface::new(size.0, size.1))
        .flatten()
}

/// Whether `w` may draw its own transparent shadow: borderless, with metadata whose style does
/// not have all of `WS_CAPTION`.
fn may_have_shadow(w: &Win) -> bool {
    !matches!(w.kind, Kind::Titled { .. })
        && w.meta
            .as_ref()
            .is_some_and(|m| m.style & map::WS_CAPTION != map::WS_CAPTION || layered(m))
}

/// Whether Windows blends the window by its pixels' alpha (`UpdateLayeredWindow`): Firefox's
/// tooltips, Qt's translucent windows and start pictures.
fn layered(m: &WinInfo) -> bool {
    m.exstyle & map::WS_EX_LAYERED != 0
}

/// Switch `w` between a clear window (its own transparent shadow) and an opaque one.
fn set_clear(w: &Win, clear: bool) {
    w.view.ivars().clear.set(clear);
    w.window.setOpaque(!clear);
    let bg = if clear {
        NSColor::clearColor()
    } else {
        NSColor::blackColor()
    };
    w.window.setBackgroundColor(Some(&bg));
    w.window.setHasShadow(!clear && w.kind != Kind::Popup);
    // SAFETY: the view's own CALayer on the main thread; `opaque` is a plain BOOL property.
    unsafe {
        let layer: *mut AnyObject = msg_send![&*w.view, layer];
        if !layer.is_null() {
            let _: () = msg_send![layer, setOpaque: !clear];
        }
    }
}

/// Bring one window up to its frame's current publication: write a surface the window server
/// no longer uses and show it.
fn present(
    frames: &Path,
    hwnd: u64,
    w: &mut Win,
    now: Instant,
    budget: usize,
    desktop: [i32; 4],
) -> Presented {
    let Some((raw, id)) = vmmate_display::frame_seq_id(frames, hwnd) else {
        return Presented::Nothing;
    };
    let seq = raw / 2;
    if w.file != Some(id) {
        // a new file (resized surface, or a new window of the same handle): counts from 0
        w.file = Some(id);
        w.held.iter_mut().for_each(|h| *h = None);
        w.history.clear();
    }
    let full = w.last_full.is_none_or(|t| now.duration_since(t) >= SAFETY);
    if (w.front.is_some_and(|f| w.held[f] == Some(seq)) && !(w.unjudged && full))
        || w.size.0 == 0
        || w.size.1 == 0
    {
        return Presented::Nothing;
    }
    while w.surfaces.len() < 2 {
        let Some(s) = new_surface(w.size, budget) else {
            return Presented::Nothing;
        };
        w.surfaces.push(Rc::new(s));
        w.held.push(None);
    }
    let others = || (0..w.surfaces.len()).filter(|i| Some(*i) != w.front);
    // the free surface that needs the least copying (the most recent publication)
    let free = others()
        .filter(|i| !w.surfaces[*i].in_use())
        .max_by_key(|i| w.held[*i].map_or(0, |h| h + 1));
    let i = match free {
        Some(i) => i,
        None if w.surfaces.len() < SURFACES => {
            let Some(s) = new_surface(w.size, budget) else {
                return Presented::Nothing;
            };
            w.surfaces.push(Rc::new(s));
            w.held.push(None);
            w.surfaces.len() - 1
        }
        None => {
            let since = *w.waiting.get_or_insert(now);
            if now.duration_since(since) < IN_USE_MAX {
                return Presented::Later;
            }
            // the window server holds on to them: write the oldest rather than stall
            match others().min_by_key(|i| w.held[*i].map_or(0, |h| h + 1)) {
                Some(i) => i,
                None => return Presented::Nothing,
            }
        }
    };
    w.waiting = None;
    let shadow_ok = may_have_shadow(w);
    // a menu or tooltip shows its own alpha also without WS_EX_LAYERED (GTK 4's have an arrow,
    // which is no box with a shadow)
    let popup = w.kind == Kind::Popup;
    let layered = w.meta.as_ref().is_some_and(layered);
    let blended = shadow_ok && (layered || popup);
    let old_solid = w.solid;
    let held = if full { None } else { w.held[i] };
    let surf = w.surfaces[i].clone();
    let size = w.size;
    let history = &w.history;
    let r = surf.write(|px, row| {
        let copied = vmmate_display::read_into(frames, hwnd, px, row, size, |s, d| {
            region(held, history, s, d)
        });
        let rect = copied
            .as_ref()
            .map_or(WHOLE, |c| region(held, history, c.seq, c.dirty));
        let clip = |v: i32, hi: u32| v.clamp(0, hi as i32) as usize;
        let (l, t) = (clip(rect[0], size.0), clip(rect[1], size.1));
        let (r, b) = (clip(rect[2], size.0).max(l), clip(rect[3], size.1).max(t));
        let covers = [l, t, r, b] == [0, 0, size.0 as usize, size.1 as usize];
        let mut new_solid = old_solid;
        if copied.is_ok() {
            new_solid = if shadow_ok && (covers || old_solid.is_some()) {
                let size = (size.0 as usize, size.1 as usize);
                if blended && surface::own_alpha(px, row, size, popup && layered) {
                    Some([0; 4])
                } else {
                    surface::shadow_box(px, row, size)
                }
            } else {
                None
            };
            if let Some(solid) = new_solid {
                surface::opaque_inside(px, row, [l, t, r, b], solid);
            } else if old_solid.is_some() && !covers {
                surface::opaque(px, row, [0, 0, size.0 as usize, size.1 as usize]);
            } else {
                surface::opaque(px, row, [l, t, r, b]);
            }
        }
        (copied, rect, covers, new_solid)
    });
    let Some((copied, rect, covers, new_solid)) = r else {
        return Presented::Nothing;
    };
    let c = match copied {
        Ok(c) => c,
        Err(e) => {
            // WouldBlock: a writer held the frame and nothing was copied; anything else may
            // have left part of a copy: rewrite the surface whole next time
            let busy = e.kind() == std::io::ErrorKind::WouldBlock;
            if !busy {
                w.held[i] = None;
            }
            return if busy || e.kind() == std::io::ErrorKind::Interrupted {
                Presented::Later
            } else {
                Presented::Nothing
            };
        }
    };
    if c.file != id {
        // replaced between the two opens: start over on the new file
        w.held.iter_mut().for_each(|h| *h = None);
        w.history.clear();
        w.file = Some(c.file);
        return Presented::Later;
    }
    if old_solid.is_some() {
        if shown_size(c.visible, (c.width, c.height), desktop) != size {
            // resized meanwhile: this copy is a crop without its shadow; the relist makes
            // surfaces of the new size
            w.held[i] = None;
            kick_after(LIST_RING);
            return Presented::Nothing;
        }
        if new_solid.is_some() && new_solid != old_solid && !covers {
            // pixels outside the copied part have the old box's alpha: copy whole
            w.held.iter_mut().for_each(|h| *h = None);
            return Presented::Later;
        }
    }
    if new_solid.is_some() {
        w.shadow_until = None;
    } else if shadow_ok && w.shadow_until.is_some_and(|t| now < t) {
        w.held[i] = None;
        return Presented::Later;
    }
    if rect == WHOLE {
        w.last_full = Some(now);
    }
    if !w.history.iter().any(|(s, _)| *s == c.seq) {
        w.history.push_back((c.seq, c.dirty));
        while w.history.len() > HISTORY {
            w.history.pop_front();
        }
    }
    if new_solid != old_solid {
        for (j, h) in w.held.iter_mut().enumerate() {
            if j != i {
                *h = None;
            }
        }
    }
    w.solid = new_solid;
    w.unjudged = shadow_ok && new_solid.is_none() && !covers;
    let clear = w.solid.is_some();
    let changed = w.view.ivars().clear.get() != clear;
    if changed {
        set_clear(w, clear);
    }
    w.held[i] = Some(c.seq);
    w.front = Some(i);
    w.view.show(&w.surfaces[i]);
    if changed {
        w.window.invalidateShadow();
    }
    check(frames, hwnd, &w.surfaces[i], size, c.seq);
    Presented::Shown
}

/// Test hook (`VMMATE_PRESENT_CHECK=1`, never set in normal use): compare a shown surface
/// with a fresh whole read of its frame when the frame has not moved on meanwhile, and print
/// the number of differing pixels to stderr (the partial copies must add up to the frame).
/// Nothing of the pixels is kept or written anywhere.
fn check(frames: &Path, hwnd: u64, s: &Surface, (w, h): (u32, u32), seq: u64) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VMMATE_PRESENT_CHECK").is_some_and(|v| v == "1")) {
        return;
    }
    let Ok(snap) = vmmate_display::read(frames, hwnd) else {
        return;
    };
    if snap.seq != seq {
        return;
    }
    let diff = s.write(|px, row| {
        let mut n = 0u64;
        for y in 0..(h.min(snap.height) as usize) {
            for x in 0..(w.min(snap.width) as usize) {
                let a = &px[y * row + x * 4..y * row + x * 4 + 3];
                let b = &snap.rgb[(y * snap.width as usize + x) * 3..][..3];
                if a[0] != b[2] || a[1] != b[1] || a[2] != b[0] {
                    n += 1;
                }
            }
        }
        n
    });
    eprintln!("vmmate-present: check {hwnd:x} seq {seq}: {diff:?} pixels differ");
}

fn refresh(mtm: MainThreadMarker) {
    let mut gone = false;
    let mut test = None;
    let mut tray_actions = false;
    let mut again: Option<Duration> = None;
    STATE.with(|cell| {
        let Ok(mut b) = cell.try_borrow_mut() else {
            // re-entered from an event inside a refresh: try again shortly
            again = Some(min_gap());
            return;
        };
        let Some(s) = b.as_mut() else { return };
        let now = Instant::now();
        let since = s.last_list.map(|t| now.duration_since(t));
        let ring = RELIST_RING.load(Ordering::Acquire);
        let mut listed = false;
        if RELIST_DIR.swap(false, Ordering::AcqRel)
            || since.is_none_or(|d| d >= LIST_POLL || (ring && d >= LIST_RING))
        {
            RELIST_RING.store(false, Ordering::Release);
            s.last_list = Some(now);
            if !relist(mtm, s) {
                gone = true;
                return;
            }
            listed = true;
        } else if ring {
            again = since.map(|d| LIST_RING.saturating_sub(d));
        }
        let frames = s.frames.clone();
        // every window's surfaces together: 12 virtual screens' worth (a screen-sized window
        // needs 3), so a guest's frames cannot make the presenter allocate without bound
        let budget = s.desktop[2].max(1) as usize * s.desktop[3].max(1) as usize * 4 * 12;
        let desktop = s.desktop;
        let fg = s.foreground;
        for (hwnd, w) in s.wins.iter_mut() {
            match present(&frames, *hwnd, w, now, budget, desktop) {
                Presented::Shown if !w.shown => {
                    diag(&format!("shown {hwnd:x}"));
                    w.shown = true;
                    let min = w
                        .meta
                        .as_ref()
                        .is_some_and(|m| m.state & winmeta::STATE_MINIMIZED != 0);
                    if min {
                        // shown by follow_minimize (a Dock tile or tucked away)
                    } else if w.kind == Kind::Popup {
                        w.window.orderFront(None);
                    } else if w.meta.is_none()
                        || *hwnd == fg
                        || w.meta.as_ref().is_some_and(|m| m.activated > 0)
                    {
                        w.window.makeKeyAndOrderFront(None);
                    } else {
                        w.window.orderFront(None);
                    }
                    if !s.tested {
                        s.tested = true;
                        test = Some((w.window.clone(), w.view.clone()));
                    }
                }
                Presented::Later => {
                    again = Some(again.map_or(min_gap(), |a| a.min(min_gap())));
                }
                _ => {}
            }
        }
        if listed {
            attach_children(s);
            follow_minimize(s);
            follow_foreground(mtm, s);
            if !s.icon_fixed {
                follow_icon(mtm, s);
            }
            follow_later(mtm, s);
            follow_appearance(mtm, s);
            sync_back(s);
            follow_active(mtm, s);
            follow_quit(s);
            if s.wins.is_empty() && !s.tray.is_empty() {
                tray_actions = true;
            }
        }
        let active = NSApplication::sharedApplication(mtm).isActive();
        let has_window = s.wins.values().any(|w| w.shown);
        let (recs, tray_again) = s.tray.deliver(active, has_window, now);
        if !recs.is_empty() {
            s.foreground = 0;
            s.tray.took_focus(now);
        }
        for r in recs {
            send(r);
        }
        let popup_open = s.wins.values().any(|w| w.shown && w.kind == Kind::Popup);
        if s.tray.refocus(active, s.foreground, popup_open, now)
            && let Some((h, _)) = s
                .wins
                .iter()
                .find(|(_, w)| w.shown && w.window.isKeyWindow())
        {
            s.foreground = *h;
            send(Input::Activate { hwnd: *h as u32 });
        }
        s.tray.note_popup(popup_open, now);
        if let Some(d) = s.tray.refocus_in(active, popup_open, now) {
            again = Some(again.map_or(d, |a| a.min(d)));
        }
        if tray_again {
            let d = Duration::from_millis(20);
            again = Some(again.map_or(d, |a| a.min(d)));
        }
    });
    if gone {
        std::process::exit(0);
    }
    if let Some(d) = again {
        kick_after(d);
    }
    // Outside the state borrow: sendEvent: delivers synchronously into FrameView.
    if let Some((window, view)) = test {
        selftest(&window, &view);
        schedule_actions();
    } else if tray_actions {
        schedule_actions();
    }
}

// ---------------- the watcher thread ----------------

unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(queue: *const c_void, ctx: *mut c_void, work: extern "C" fn(*mut c_void));
    fn dispatch_after_f(
        when: u64,
        queue: *const c_void,
        ctx: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
    fn dispatch_time(when: u64, delta: i64) -> u64;
}

extern "C" fn on_main(_ctx: *mut c_void) {
    PENDING.store(false, Ordering::Release);
    // SAFETY: the main dispatch queue runs on the main thread.
    let mtm = unsafe { MainThreadMarker::new_unchecked() };
    refresh(mtm);
}

extern "C" fn on_deferred(_ctx: *mut c_void) {
    // the earliest pending deadline has passed (a later callback of an earlier-superseded
    // one only costs a refresh)
    DEFERRED_AT.with(|p| {
        if p.get()
            .is_some_and(|t| t <= Instant::now() + Duration::from_millis(1))
        {
            p.set(None);
        }
    });
    kick();
}

/// Queue one refresh on the main thread unless one is queued already.
fn kick() {
    if !PENDING.swap(true, Ordering::AcqRel) {
        // SAFETY: the main queue is a static object; on_main takes no context.
        unsafe { dispatch_async_f(&_dispatch_main_q, std::ptr::null_mut(), on_main) };
    }
}

/// Queue one refresh `d` from now, unless one is queued already for that time or earlier
/// (main thread only).
fn kick_after(d: Duration) {
    let due = Instant::now() + d;
    if DEFERRED_AT.with(|p| {
        let earlier = p.get().is_none_or(|t| t <= Instant::now() || due < t);
        if earlier {
            p.set(Some(due));
        }
        earlier
    }) {
        let ns = d.as_nanos().min(i64::MAX as u128) as i64;
        // SAFETY: DISPATCH_TIME_NOW (0) plus `ns`; the main queue is a static object;
        // on_deferred takes no context.
        unsafe {
            dispatch_after_f(
                dispatch_time(0, ns),
                &_dispatch_main_q,
                std::ptr::null_mut(),
                on_deferred,
            )
        };
    }
}

/// The frames directory, opened once without following a link: the doorbell is made and
/// opened relative to it, and it is watched for changes and for going away.
fn open_dir(frames: &Path) -> Option<OwnedFd> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(frames.as_os_str().as_bytes()).ok()?;
    // SAFETY: valid path; result checked and owned.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    // SAFETY: just opened, owned.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The doorbell, made in the frames directory `dir` and opened read-write (so this side never
/// sees end of file when the guest's writers come and go), or None: then the presenter polls.
fn doorbell(dir: &OwnedFd) -> Option<OwnedFd> {
    let name = std::ffi::CString::new(vmmate_display::doorbell::NAME).ok()?;
    // SAFETY: an open directory and a valid name. EEXIST: an earlier presenter's (or the
    // guest's: whatever is there is checked below).
    unsafe { libc::mkfifoat(dir.as_raw_fd(), name.as_ptr(), 0o600) };
    // SAFETY: as above; the result is checked and owned.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: just opened.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: fstat into a zeroed struct on our own descriptor.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is the descriptor opened above and `st` a live stat buffer.
    let fifo = unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } == 0
        && (st.st_mode & libc::S_IFMT) == libc::S_IFIFO;
    fifo.then_some(fd)
}

fn kevent_add(kq: i32, ident: usize, filter: i16, fflags: u32) -> bool {
    // SAFETY: registering one event on our own kqueue.
    unsafe {
        let mut ev: libc::kevent = std::mem::zeroed();
        ev.ident = ident;
        ev.filter = filter;
        ev.flags = libc::EV_ADD | libc::EV_CLEAR;
        ev.fflags = fflags;
        libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0
    }
}

/// Sleep in kevent until the frames change, queue refreshes (at most one per [`min_gap`]), and
/// send the pump's liveness record. Never returns; exits the process when the frames
/// directory goes or the pump closes.
fn watch(frames: PathBuf) {
    let Some(dir) = open_dir(&frames) else {
        std::process::exit(0);
    };
    // SAFETY: a fresh kqueue, owned here.
    let kq = unsafe { libc::kqueue() };
    let bell = doorbell(&dir);
    let watching = kq >= 0;
    if watching {
        if let Some(r) = &bell {
            kevent_add(kq, r.as_raw_fd() as usize, libc::EVFILT_READ, 0);
        }
        kevent_add(
            kq,
            dir.as_raw_fd() as usize,
            libc::EVFILT_VNODE,
            libc::NOTE_WRITE | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE,
        );
    }
    let mut rung = false;
    let mut last_live = Instant::now();
    let mut last_kick: Option<Instant> = None;
    kick();
    loop {
        let wait = if rung { SAFETY } else { POLL }.min(LIVENESS);
        let mut ready = false;
        // SAFETY: kevent structs are plain data; zero is a valid (empty) value.
        let mut evs: [libc::kevent; 4] = unsafe { std::mem::zeroed() };
        let n = if watching {
            let ts = libc::timespec {
                tv_sec: wait.as_secs() as libc::time_t,
                tv_nsec: wait.subsec_nanos() as libc::c_long,
            };
            // SAFETY: waiting on our own kqueue into a stack array.
            unsafe { libc::kevent(kq, std::ptr::null(), 0, evs.as_mut_ptr(), 4, &ts) }
        } else {
            std::thread::sleep(wait);
            0
        };
        for ev in evs.iter().take(n.max(0) as usize) {
            if ev.filter == libc::EVFILT_VNODE {
                if ev.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE) != 0 {
                    std::process::exit(0);
                }
                RELIST_DIR.store(true, Ordering::Release);
                ready = true;
            } else if let Some(r) = &bell {
                // drain what is there now, bounded: a guest that keeps writing must not keep
                // this thread from refreshing and from noticing a closed pump
                let mut buf = [0u8; 4096];
                for _ in 0..16 {
                    // SAFETY: a non-blocking read into a stack buffer from our own descriptor.
                    let got =
                        unsafe { libc::read(r.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                    if got < buf.len() as isize {
                        break;
                    }
                }
                if !rung {
                    // diagnostics only (the controller's present-<env>.err)
                    eprintln!("vmmate-present: the doorbell rings: event-driven refresh");
                }
                rung = true;
                RELIST_RING.store(true, Ordering::Release);
                ready = true;
            }
        }
        let now = Instant::now();
        if n == 0 {
            ready = true; // the poll period or the safety refresh
            if let Some(r) = &bell {
                // a pipe a guest left full raises no new edge: empty it here
                let mut buf = [0u8; 4096];
                for _ in 0..16 {
                    // SAFETY: a non-blocking read into a stack buffer from our own descriptor.
                    let got =
                        unsafe { libc::read(r.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                    if got < buf.len() as isize {
                        break;
                    }
                }
            }
        }
        if now.duration_since(last_live) >= LIVENESS {
            last_live = now;
            // An all-zero record (the pump skips it): a closed pump (environment stopped)
            // ends the presenter even while nobody types.
            send_bytes(&[0u8; crate::inputwire::RECORD]);
        }
        if ready {
            if let Some(t) = last_kick {
                let since = now.duration_since(t);
                let gap = min_gap();
                if since < gap {
                    std::thread::sleep(gap - since);
                }
            }
            last_kick = Some(Instant::now());
            kick();
        }
    }
}

// ---------------- the app ----------------

/// Keep AppKit from adding Dictation and Emoji items to the Edit menu (in-memory registration
/// domain only, never written to disk).
fn disable_edit_extras() {
    let (Some(defaults_cls), Some(dict_cls), Some(num_cls)) = (
        AnyClass::get(c"NSUserDefaults"),
        AnyClass::get(c"NSMutableDictionary"),
        AnyClass::get(c"NSNumber"),
    ) else {
        return;
    };
    // SAFETY: documented Foundation calls on the main thread; registerDefaults: populates only
    // the in-memory registration domain and never writes to disk.
    unsafe {
        let yes: Retained<AnyObject> = msg_send![num_cls, numberWithBool: true];
        let dict: Retained<AnyObject> = msg_send![dict_cls, dictionary];
        let _: () = msg_send![
            &*dict,
            setObject: &*yes,
            forKey: &*NSString::from_str("NSDisabledDictationMenuItem")
        ];
        let _: () = msg_send![
            &*dict,
            setObject: &*yes,
            forKey: &*NSString::from_str("NSDisabledCharacterPaletteMenuItem")
        ];
        let defaults: Retained<AnyObject> = msg_send![defaults_cls, standardUserDefaults];
        let _: () = msg_send![&*defaults, registerDefaults: &*dict];
    }
}

/// The application's menu bar: the app menu (Hide, Hide Others, Show All, Quit closes the
/// app's windows), an Edit menu with Paste (unless `VMMATE_PRESENT_PASTE=0`), and a Window
/// menu (Minimize, Bring All to Front). macOS 15.4 and later ask the person before a program
/// reads the clipboard unless the access comes from the person through a paste element (Apple
/// names Edit > Paste), so the Mac clipboard is read only inside `paste:`, before anything
/// else waits. Other Command-key combinations are not menu items, so they reach the app as its
/// Ctrl shortcuts.
fn main_menu(mtm: MainThreadMarker, name: &str, delegate: &Delegate) {
    if paste_on() {
        disable_edit_extras();
    }
    let item = |title: &str, action: Option<Sel>, key: &str| {
        // SAFETY: NSMenuItem's initializer with a selector AppKit (or our delegate) implements.
        unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                action,
                &NSString::from_str(key),
            )
        }
    };
    let bar = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));
    let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(name));
    app_menu.addItem(&item(&format!("Hide {name}"), Some(sel!(hide:)), "h"));
    let others = item("Hide Others", Some(sel!(hideOtherApplications:)), "h");
    others
        .setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Option);
    app_menu.addItem(&others);
    app_menu.addItem(&item("Show All", Some(sel!(unhideAllApplications:)), ""));
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    let quit = item(
        &format!("{} {name}", crate::quit::QUIT),
        Some(sel!(quitApp:)),
        "q",
    );
    // SAFETY: the delegate lives as long as the app (DELEGATE).
    unsafe { quit.setTarget(Some(delegate)) };
    app_menu.addItem(&quit);
    // Option shows (and Option-Cmd-Q chooses) Force Quit in Quit's place, as in Mac apps
    let force_alt = item(
        &crate::quit::force_item(name),
        Some(sel!(forceQuitApp:)),
        "q",
    );
    force_alt
        .setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Option);
    force_alt.setAlternate(true);
    // SAFETY: as above.
    unsafe { force_alt.setTarget(Some(delegate)) };
    app_menu.addItem(&force_alt);
    // and on its own while a Quit is unanswered (`follow_quit`)
    let force = item(
        &crate::quit::force_item(name),
        Some(sel!(forceQuitApp:)),
        "",
    );
    // SAFETY: as above.
    unsafe { force.setTarget(Some(delegate)) };
    force.setHidden(true);
    app_menu.addItem(&force);
    FORCE_ITEM.with(|f| *f.borrow_mut() = Some(force));
    let app_item = item(name, None, "");
    app_item.setSubmenu(Some(&app_menu));
    bar.addItem(&app_item);
    if paste_on() {
        let edit_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Edit"));
        edit_menu.addItem(&item("Paste", Some(sel!(paste:)), "v"));
        let edit_item = item("Edit", None, "");
        edit_item.setSubmenu(Some(&edit_menu));
        bar.addItem(&edit_item);
    }
    let win_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Window"));
    win_menu.addItem(&item("Minimize", Some(sel!(performMiniaturize:)), "m"));
    win_menu.addItem(&NSMenuItem::separatorItem(mtm));
    win_menu.addItem(&item("Bring All to Front", Some(sel!(arrangeInFront:)), ""));
    let win_item = item("Window", None, "");
    win_item.setSubmenu(Some(&win_menu));
    bar.addItem(&win_item);
    let app = NSApplication::sharedApplication(mtm);
    app.setMainMenu(Some(&bar));
    app.setWindowsMenu(Some(&win_menu));
}

/// What the presenter is started with (`main.rs`).
pub struct Options {
    pub frames: PathBuf,
    /// Windows pixels per Mac point (2: Retina at the screen's pixel size).
    pub scale: f64,
    /// The app's name for its menu (the Dock name comes from the bundle).
    pub name: String,
    /// The Dock icon: an image file with every size (`--icon`, the controller's `.icns` of the
    /// program's icon on vmmate's tile).
    pub icon: Option<PathBuf>,
    /// The same for the dark appearance (`--icon-dark`).
    pub icon_dark: Option<PathBuf>,
    /// No `--icon`: the Dock shows the name's initial on vmmate's tile (`--monogram`) until a
    /// window brings its own icon.
    pub monogram: bool,
    /// The program's icon (and its dark variant) the controller may find after the launch
    /// (`--icon-later`, `--icon-dark-later`): files that appear when it does.
    pub icon_later: Option<PathBuf>,
    pub icon_dark_later: Option<PathBuf>,
    /// The icons this presenter renders (a window's icon, the monogram) in art mode
    /// (`vmmate_dockicon::render_art`, `--dock-art`).
    pub dock_art: bool,
}

/// Largest `--icon` file read (a full .icns of a 1024 px tile is about 1-2 MB).
const ICON_FILE_MAX: u64 = 8 << 20;

/// vmmate's app icon, the Dock icon until the program's own replaces it: a presenter outside an
/// app bundle (dev builds, a bundle the controller could not make) would otherwise show the
/// generic "exec" icon of a bare binary. Only the 1024 px master (329 KB; the whole .icns is
/// 842 KB): NSImage draws it down with high-quality interpolation for the Dock's sizes.
const BRAND_PNG: &[u8] = include_bytes!("../../../assets/brand/vmmate.iconset/icon_512x512@2x.png");

/// The image file `p` (an .icns or PNG; every representation it holds, so the Dock picks the
/// sharp one for its size and the screen's scale) as an NSImage. The file is read here (no link
/// followed, bounded) and handed to NSImage as data.
fn image_file(p: &Path) -> Option<Retained<AnyObject>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .ok()?;
    if !f
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= ICON_FILE_MAX)
    {
        return None;
    }
    let mut bytes = Vec::new();
    if f.take(ICON_FILE_MAX + 1).read_to_end(&mut bytes).is_err()
        || bytes.is_empty()
        || bytes.len() as u64 > ICON_FILE_MAX
    {
        return None;
    }
    image_data(&bytes)
}

/// `bytes` (an .icns or PNG) as an NSImage; None when NSImage cannot read them.
fn image_data(bytes: &[u8]) -> Option<Retained<AnyObject>> {
    let data_cls = AnyClass::get(c"NSData")?;
    let img_cls = AnyClass::get(c"NSImage")?;
    // SAFETY: NSData's documented dataWithBytes:length: copies `bytes` (valid for its length).
    let data: Option<Retained<AnyObject>> = unsafe {
        msg_send![data_cls, dataWithBytes: bytes.as_ptr().cast::<c_void>(), length: bytes.len()]
    };
    let data = data?;
    // SAFETY: NSImage's documented initWithData: (nil for data it cannot read); the image keeps
    // what it needs of `data`.
    let img: Option<Retained<AnyObject>> = unsafe {
        let a: Allocated<AnyObject> = msg_send![img_cls, alloc];
        msg_send![a, initWithData: &*data]
    };
    let img = img?;
    // SAFETY: a valid NSImage; `isValid` is documented on NSImage.
    let valid: bool = unsafe { msg_send![&*img, isValid] };
    valid.then_some(img)
}

/// Whether the app shows in the dark appearance (NSApp.effectiveAppearance: Dark Aqua, its
/// vibrant and high-contrast forms).
fn dark_appearance(mtm: MainThreadMarker) -> bool {
    let app = NSApplication::sharedApplication(mtm);
    // SAFETY: NSApplication's effectiveAppearance (macOS 10.14+) and NSAppearance's name, both
    // documented, on the main thread.
    unsafe {
        let ap: Option<Retained<AnyObject>> = msg_send![&*app, effectiveAppearance];
        let Some(ap) = ap else { return false };
        let name: Option<Retained<NSString>> = msg_send![&*ap, name];
        name.is_some_and(|n| n.to_string().contains("Dark"))
    }
}

/// The program's own Dock icons (light, dark) when the Dock shows them and not a window's icon:
/// the variant for the current appearance, switched when it changes.
fn follow_appearance(mtm: MainThreadMarker, s: &mut State) {
    if APPEARANCE_DIRTY.swap(false, Ordering::AcqRel) {
        s.dark = dark_appearance(mtm);
    }
    let Some((light, dark)) = &s.own_icons else {
        return;
    };
    if !s.icon_fixed && s.dock_icon.is_some() {
        return;
    }
    let want = s.dark && dark.is_some();
    if s.own_dark == Some(want) {
        return;
    }
    set_app_icon(
        mtm,
        if want {
            dark.as_deref().unwrap_or(light)
        } else {
            light
        },
    );
    s.own_dark = Some(want);
}

/// Side of the canvas a monogram's letter is drawn on.
const MONOGRAM_SRC: u32 = 512;

/// The monogram's letter, drawn by AppKit (the system font, bold) in `colour` on a transparent
/// `MONOGRAM_SRC` canvas: the glyph a program without any icon gets on vmmate's tile.
fn monogram_glyph(letter: &str, colour: [u8; 3]) -> Option<vmmate_dockicon::Image> {
    let px = MONOGRAM_SRC;
    let rep_cls = AnyClass::get(c"NSBitmapImageRep")?;
    let ctx_cls = AnyClass::get(c"NSGraphicsContext")?;
    let font_cls = AnyClass::get(c"NSFont")?;
    let dict_cls = AnyClass::get(c"NSMutableDictionary")?;
    let space = NSString::from_str("NSDeviceRGBColorSpace");
    let text = NSString::from_str(letter);
    let n = (px * px * 4) as usize;
    // SAFETY: documented AppKit calls on the main thread (the presenter's only thread using
    // AppKit): a premultiplied RGBA bitmap of px x px that NSBitmapImageRep allocates itself, a
    // graphics context drawing into it made current between save and restore, and the string
    // drawn with a font and colour attribute; `bitmapData` is that bitmap's px x px x 4 bytes.
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![rep_cls, alloc];
        let rep: Option<Retained<AnyObject>> = msg_send![alloc,
            initWithBitmapDataPlanes: std::ptr::null_mut::<*mut u8>(),
            pixelsWide: px as isize,
            pixelsHigh: px as isize,
            bitsPerSample: 8isize,
            samplesPerPixel: 4isize,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: &*space,
            bitmapFormat: 0usize,
            bytesPerRow: (px * 4) as isize,
            bitsPerPixel: 32isize];
        let rep = rep?;
        let ctx: Option<Retained<AnyObject>> =
            msg_send![ctx_cls, graphicsContextWithBitmapImageRep: &*rep];
        let ctx = ctx?;
        let font: Option<Retained<AnyObject>> =
            msg_send![font_cls, systemFontOfSize: (px as f64 * 0.62), weight: 0.4f64];
        let font = font?;
        let c = NSColor::colorWithSRGBRed_green_blue_alpha(
            colour[0] as f64 / 255.0,
            colour[1] as f64 / 255.0,
            colour[2] as f64 / 255.0,
            1.0,
        );
        let attrs: Retained<AnyObject> = msg_send![dict_cls, dictionary];
        let _: () = msg_send![&*attrs, setObject: &*font, forKey: &*NSString::from_str("NSFont")];
        let _: () = msg_send![&*attrs, setObject: &*c, forKey: &*NSString::from_str("NSColor")];
        let size: NSSize = msg_send![&*text, sizeWithAttributes: &*attrs];
        let at = NSPoint::new(
            (px as f64 - size.width) / 2.0,
            (px as f64 - size.height) / 2.0,
        );
        let _: () = msg_send![ctx_cls, saveGraphicsState];
        let _: () = msg_send![ctx_cls, setCurrentContext: &*ctx];
        let _: () = msg_send![&*text, drawAtPoint: at, withAttributes: &*attrs];
        let _: () = msg_send![&*ctx, flushGraphics];
        let _: () = msg_send![ctx_cls, restoreGraphicsState];
        let data: *const u8 = msg_send![&*rep, bitmapData];
        if data.is_null() {
            return None;
        }
        let mut rgba = std::slice::from_raw_parts(data, n).to_vec();
        for p in rgba.as_chunks_mut::<4>().0.iter_mut() {
            let a = p[3] as u32;
            if a > 0 && a < 255 {
                for v in p.iter_mut().take(3) {
                    *v = ((*v as u32 * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        vmmate_dockicon::Image::from_rgba(px, px, rgba)
    }
}

/// Test hook (`--monogram-glyph <name> <out.png>`): the monogram's glyph as a PNG, the source
/// the contact sheet of the controller's golden icons draws its no-icon rows from.
#[cfg(feature = "test-hooks")]
pub fn write_monogram_glyph(name: &str, out: &Path) -> i32 {
    let Some(g) = monogram_glyph(&monogram_letter(name), monogram_colour(name)) else {
        return 1;
    };
    match vmmate_dockicon::png(&g).map(|b| std::fs::write(out, b)) {
        Some(Ok(())) => 0,
        _ => 1,
    }
}

/// A program without any icon: its initial on vmmate's tile (light: the tile tinted with the
/// letter's colour; dark: graphite), as NSImages ([`tile_image`]).
fn monogram_images(name: &str) -> Option<(Retained<AnyObject>, Retained<AnyObject>)> {
    let glyph = monogram_glyph(&monogram_letter(name), monogram_colour(name))?;
    let sources = [glyph];
    let light = tile_image(&sources, vmmate_dockicon::Tile::Auto)?;
    let dark = tile_image(&sources, vmmate_dockicon::auto_dark_tile(&sources))?;
    Some((light, dark))
}

/// The icons this presenter renders are in art mode (`--dock-art`): set once at start.
static DOCK_ART: AtomicBool = AtomicBool::new(false);

/// `sources` on a `tile` as a 128 pt NSImage with 128, 256 and 512 px representations (the
/// Dock's largest, magnified on a Retina screen, is 512 px). In art mode
/// (`vmmate_dockicon::render_art`) the graphite tile asks for the dark backplate, any other for
/// the light one (each swaps itself for the other where the art would not stand out).
fn tile_image(
    sources: &[vmmate_dockicon::Image],
    tile: vmmate_dockicon::Tile,
) -> Option<Retained<AnyObject>> {
    let img_cls = AnyClass::get(c"NSImage")?;
    // SAFETY: NSImage's documented initializer; the image retains each representation added.
    let img: Option<Retained<AnyObject>> = unsafe {
        let ialloc: Allocated<AnyObject> = msg_send![img_cls, alloc];
        msg_send![ialloc, initWithSize: NSSize::new(128.0, 128.0)]
    };
    let img = img?;
    let mut any = false;
    let art = DOCK_ART.load(Ordering::Relaxed);
    for px in [128u32, 256, 512] {
        let t = if art {
            vmmate_dockicon::render_art(sources, px, tile == vmmate_dockicon::Tile::Graphite)
        } else {
            vmmate_dockicon::render_tile(sources, px, tile)
        };
        let Some(t) = t else {
            continue;
        };
        if let Some(rep) = bitmap_rep(&t) {
            // SAFETY: a valid NSImageRep for a valid NSImage.
            unsafe {
                let _: () = msg_send![&*rep, setSize: NSSize::new(128.0, 128.0)];
                let _: () = msg_send![&*img, addRepresentation: &*rep];
            }
            any = true;
        }
    }
    any.then_some(img)
}

/// The most files in one message to VMMate (its menu bar app takes no more).
const MAX_OPEN_FILES: usize = 50;
/// What VMMate's menu bar app gets for "open again" and opened files (`app::OPEN_REQUEST` of
/// crates/vmmate-statusbar), [`open_message`] as its object.
const OPEN_REQUEST: &str = "app.vmmate.open";
/// Its receipt (`app::OPEN_TAKEN` there); the object is the message's token.
const OPEN_TAKEN_NAME: &str = "app.vmmate.open-taken";
/// Posted after activating this presenter (crates/vmmate `apps::RESTORE_WINDOWS`,
/// crates/vmmate-statusbar `app::RESTORE_WINDOWS`; object: this process's pid as decimal text).
pub const RESTORE_WINDOWS: &str = "app.vmmate.restore-windows";

/// Windows to restore on [`RESTORE_WINDOWS`]: none while any shown window is on screen, else the
/// shown minimized ones.
fn to_restore(wins: impl Iterator<Item = (u64, bool, bool)>) -> Vec<u64> {
    let mut out = Vec::new();
    for (hwnd, shown, minimized) in wins {
        if !shown {
            continue;
        }
        if !minimized {
            return Vec::new();
        }
        out.push(hwnd);
    }
    out
}
/// How long one event waits for VMMate, and how often it looks.
const OPEN_WAIT: Duration = Duration::from_secs(20);
const OPEN_LOOK: Duration = Duration::from_millis(250);
const DOCK: &str = "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock";

/// The token of the event [`hand_over`] is busy with, until VMMate has taken it.
static OPEN_NOW: Mutex<Option<String>> = Mutex::new(None);

/// Whether `token` is the event VMMate is waited for with; only the first receipt counts.
fn open_receipt(token: &str) -> bool {
    OPEN_NOW
        .lock()
        .is_ok_and(|mut now| now.take_if(|t| t == token).is_some())
}

/// The folder with VMMate's menu bar app when this program is in the same bundle: macOS then
/// takes this process for VMMate and may bring it the events meant for VMMate. None for a
/// presenter in a bundle of its own, and with `VMMATE_PRESENT_OPEN=0`.
fn vmmate_dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        if std::env::var_os("VMMATE_PRESENT_OPEN").is_some_and(|v| v == "0") {
            return None;
        }
        let exe = std::fs::canonicalize(std::env::current_exe().ok()?).ok()?;
        let dir = exe.parent()?;
        (bundle_of(dir).is_some() && dir.join(MENU_BAR_APP).is_file()).then(|| dir.to_path_buf())
    })
    .as_deref()
}

const MENU_BAR_APP: &str = "vmmate-statusbar";

/// `<name>.app` of its `Contents/MacOS`.
fn bundle_of(dir: &Path) -> Option<&Path> {
    let app = dir.parent()?.parent()?;
    (dir.ends_with("Contents/MacOS") && app.extension().is_some_and(|e| e == "app")).then_some(app)
}

fn program_of(pid: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut buf = vec![0u8; 4096];
    // SAFETY: buf is writable for its length.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let n = usize::try_from(n).ok().filter(|n| *n > 0)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(buf.get(..n)?)))
}

/// The pid of this account's running menu bar app of the bundle whose programs are in `dir`.
fn menu_bar_app(dir: &Path) -> Option<i32> {
    const PROC_UID_ONLY: u32 = 4;
    let exe = dir.join(MENU_BAR_APP);
    let mut pids = vec![0i32; 16_384];
    // SAFETY: the buffer holds that many bytes.
    let n = unsafe {
        libc::proc_listpids(
            PROC_UID_ONLY,
            libc::getuid(),
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(pids.as_slice()) as i32,
        )
    };
    pids.truncate(usize::try_from(n).unwrap_or(0) / std::mem::size_of::<i32>());
    pids.into_iter()
        .find(|&p| p > 0 && program_of(p).as_deref() == Some(&*exe))
}

/// The program that sent the Apple event being handled; None without an event or a sender. An
/// empty path: a sender that is gone.
fn event_sender() -> Option<PathBuf> {
    const SENDER_PID: u32 = u32::from_be_bytes(*b"spid");
    let cls = AnyClass::get(c"NSAppleEventManager")?;
    // SAFETY: documented NSAppleEventManager and NSAppleEventDescriptor calls on the main thread.
    let pid: i32 = unsafe {
        let mgr: Option<Retained<AnyObject>> = msg_send![cls, sharedAppleEventManager];
        let ev: Option<Retained<AnyObject>> = msg_send![&*mgr?, currentAppleEvent];
        let from: Option<Retained<AnyObject>> =
            msg_send![&*ev?, attributeDescriptorForKeyword: SENDER_PID];
        msg_send![&*from?, int32Value]
    };
    (pid > 0).then(|| program_of(pid).unwrap_or_default())
}

/// Whether "open again" from `sender` means VMMate. The Dock sends it for a click on this app's
/// own icon; without a sender nothing says it was not that.
fn reopened_from_elsewhere(sender: Option<&Path>) -> bool {
    sender.is_some_and(|s| s != Path::new(DOCK))
}

fn activate_from_here(pid: i32) {
    let Some(cls) = AnyClass::get(c"NSRunningApplication") else {
        return;
    };
    // SAFETY: documented NSRunningApplication calls (activateFromApplication: macOS 14+).
    unsafe {
        let app: Option<Retained<AnyObject>> =
            msg_send![cls, runningApplicationWithProcessIdentifier: pid];
        let me: Retained<AnyObject> = msg_send![cls, currentApplication];
        if let Some(app) = app {
            let _: bool = msg_send![&*app, activateFromApplication: &*me, options: 0usize];
        }
    }
}

/// One event for VMMate.
struct ForVmmate {
    token: String,
    files: Vec<String>,
}

/// The message to a running VMMate: the token, the folder of the bundle it is for (every VMMate
/// on the Mac hears it) and the files, one per line.
fn open_message(e: &ForVmmate, dir: &Path) -> String {
    let dir = dir.to_string_lossy();
    [e.token.as_str(), &*dir]
        .into_iter()
        .chain(e.files.iter().map(String::as_str))
        .map(|f| f.replace('%', "%25").replace('\n', "%0A"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Hand an event macOS brought here to VMMate, in order and off the main thread.
fn to_vmmate(dir: &'static Path, files: Vec<String>) {
    static QUEUE: OnceLock<Option<Mutex<mpsc::Sender<ForVmmate>>>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ForVmmate>();
        std::thread::Builder::new()
            .name("to-vmmate".into())
            .spawn(move || {
                for e in rx {
                    if let Ok(mut now) = OPEN_NOW.lock() {
                        *now = Some(e.token.clone());
                    }
                    let how = hand_over(
                        &e,
                        &Mac {
                            dir,
                            until: Instant::now() + OPEN_WAIT,
                        },
                    );
                    diag(&format!("open VMMate ({} files): {how:?}", e.files.len()));
                    if how == Handed::NoAnswer {
                        say_vmmate_did_not_open();
                    }
                }
            })
            .ok()?;
        Some(Mutex::new(tx))
    });
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    // the count: the clock can stand still between two events
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    let token = format!("{}-{ns}-{n}", std::process::id());
    if let Some(q) = queue
        && let Ok(q) = q.lock()
    {
        let _ = q.send(ForVmmate { token, files });
    }
}

/// An event that VMMate neither took nor was started with in [`OPEN_WAIT`]: say so, once.
fn say_vmmate_did_not_open() {
    // From a timer: the main queue, which brings every picture, waits for a block to return.
    extern "C" fn say(_: *mut c_void) {
        with_delegate(|d| {
            // SAFETY: NSObject's documented call on the main thread; the delegate implements
            // vmmateDidNotOpen: and lives as long as the app.
            unsafe {
                let _: () = msg_send![d, performSelector: sel!(vmmateDidNotOpen:), withObject: std::ptr::null::<AnyObject>(), afterDelay: 0.0f64];
            }
        });
    }
    // SAFETY: the main queue is a static object; `say` takes no context.
    unsafe { dispatch_async_f(&_dispatch_main_q, std::ptr::null_mut(), say) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handed {
    /// The running VMMate has it.
    Taken,
    /// VMMate was started with it.
    Started,
    /// VMMate did not start or answer in time.
    NoAnswer,
}

/// What [`hand_over`] does on the Mac.
trait Vmmate {
    type Lock;
    fn running(&self) -> bool;
    /// The lock of all window processes on starting VMMate; None while another holds it.
    fn lock(&self) -> Option<Self::Lock>;
    /// Start VMMate as a new process with `files`; false when macOS refuses.
    fn start(&self, files: &[String]) -> bool;
    fn send(&self, e: &ForVmmate);
    /// Whether VMMate said it has the message `token`.
    fn taken(&self, token: &str) -> bool;
    /// Wait a moment; false once the time is up.
    fn wait(&self) -> bool;
}

/// Give `e` to VMMate: by a message, repeated until VMMate says it has it (one that is just
/// starting does not listen yet), or by starting VMMate, once, when it does not run. Two copies
/// would overwrite each other's app list: the lock is held until the new one is there.
fn hand_over<V: Vmmate>(e: &ForVmmate, v: &V) -> Handed {
    let mut may_start = true;
    loop {
        if v.taken(&e.token) {
            return Handed::Taken;
        }
        if v.running() {
            v.send(e);
        } else if may_start
            && let Some(_lock) = v.lock()
            && !v.running()
        {
            may_start = false;
            let with_files = v.start(&e.files);
            // a file that is gone keeps macOS from starting it: VMMate says so itself
            if !with_files && !e.files.is_empty() && !v.running() {
                v.start(&[]);
            }
            while !v.running() {
                if !v.wait() {
                    return Handed::NoAnswer;
                }
            }
            if with_files {
                return Handed::Started;
            }
        }
        if !v.wait() {
            return Handed::NoAnswer;
        }
    }
}

struct Mac {
    dir: &'static Path,
    until: Instant,
}

impl Vmmate for Mac {
    type Lock = OwnedFd;
    fn running(&self) -> bool {
        menu_bar_app(self.dir).is_some()
    }
    fn lock(&self) -> Option<OwnedFd> {
        open_lock(&user_temp()?.join("app.vmmate.open.lock"))
    }
    fn start(&self, files: &[String]) -> bool {
        let Some(app) = bundle_of(self.dir) else {
            return false;
        };
        // -n: a plain `open` would come back to this process
        let mut c = std::process::Command::new("/usr/bin/open");
        c.env_clear();
        for k in ["HOME", "USER", "LOGNAME", "TMPDIR"] {
            if let Some(v) = std::env::var_os(k) {
                c.env(k, v);
            }
        }
        c.arg("-n");
        if let Some(h) = std::env::var_os("VMMATE_HOME") {
            let mut v = std::ffi::OsString::from("VMMATE_HOME=");
            v.push(h);
            c.arg("--env").arg(v);
        }
        c.arg("-a").arg(app).args(files);
        c.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        c.status().is_ok_and(|s| s.success())
    }
    fn send(&self, e: &ForVmmate) {
        let Some(cls) = AnyClass::get(c"NSDistributedNotificationCenter") else {
            return;
        };
        let name = NSString::from_str(OPEN_REQUEST);
        let object = NSString::from_str(&open_message(e, self.dir));
        objc2::rc::autoreleasepool(|_| {
            // SAFETY: NSDistributedNotificationCenter's documented calls; no user info. Delivered
            // at once: VMMate is in the background.
            unsafe {
                let c: Retained<AnyObject> = msg_send![cls, defaultCenter];
                let _: () = msg_send![&*c, postNotificationName: &*name, object: &*object, userInfo: std::ptr::null::<AnyObject>(), deliverImmediately: true];
            }
        });
    }
    fn taken(&self, _token: &str) -> bool {
        OPEN_NOW.lock().is_ok_and(|now| now.is_none())
    }
    fn wait(&self) -> bool {
        std::thread::sleep(OPEN_LOOK);
        Instant::now() < self.until
    }
}

/// This account's own temporary folder, whatever TMPDIR says: one lock for all window processes.
fn user_temp() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut buf = vec![0u8; 1024];
    // SAFETY: buf is writable for its length; confstr ends the text with a NUL.
    let n = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    let text = buf.get(..n.checked_sub(1)?)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(text)))
}

/// `path` locked for this process, until the result is dropped; None while another has it.
fn open_lock(path: &Path) -> Option<OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    // SAFETY: an open descriptor (std opens it close-on-exec, so `open` does not keep the lock).
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then(|| f.into())
}

pub fn run(o: Options) -> i32 {
    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("vmmate-present: not on the main thread");
        return 1;
    };
    diag("start");
    if let Some(s) = NSScreen::mainScreen(mtm) {
        let gap = gap_for_hz(screen_hz(&s));
        MIN_GAP_NS.store(gap.as_nanos() as u64, Ordering::Relaxed);
    }
    vmmate_bstats::unix::open_from_env(vmmate_bstats::module::PRESENT);
    DOCK_ART.store(o.dock_art, Ordering::Relaxed);
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    // test hook: this app alone in the dark appearance (the Dock then shows --icon-dark)
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("VMMATE_PRESENT_APPEARANCE").is_some_and(|v| v == "dark") {
        // SAFETY: NSAppearance's documented appearanceNamed: and NSApplication's appearance
        // setter (macOS 10.14+), on the main thread.
        unsafe {
            if let Some(cls) = AnyClass::get(c"NSAppearance") {
                let name = NSString::from_str("NSAppearanceNameDarkAqua");
                let ap: Option<Retained<AnyObject>> = msg_send![cls, appearanceNamed: &*name];
                let _: () = msg_send![&*app, setAppearance: ap.as_deref()];
            }
        }
    }
    match image_data(BRAND_PNG) {
        Some(img) => set_app_icon(mtm, &img),
        None => eprintln!("vmmate-present: vmmate's icon: not an image"),
    }
    let delegate: Retained<Delegate> = {
        let this = Delegate::alloc(mtm).set_ivars(());
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    };
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    main_menu(mtm, &o.name, &delegate);
    DELEGATE.with(|d| *d.borrow_mut() = Some(delegate));
    let screen_h = NSScreen::mainScreen(mtm)
        .map(|s| s.frame().size.height)
        .unwrap_or(1080.0);
    let (dw, dh) = vmmate_display::screen_size();
    let frames = o.frames;
    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            frames: frames.clone(),
            wins: HashMap::new(),
            map: map::ScreenMap::new(o.scale, screen_h),
            desktop: [0, 0, dw as i32, dh as i32],
            tested: false,
            last_list: None,
            foreground: 0,
            fg_stamp: 0,
            dock_icon: None,
            dock_cache: Vec::new(),
            dock_rendered: None,
            levels_active: None,
            quit: crate::quit::Quit::default(),
            name: o.name.clone(),
            fs_app_toggled: None,
            icon_fixed: false,
            own_icons: None,
            own_dark: None,
            dark: false,
            later: o
                .icon_later
                .clone()
                .zip(o.icon_dark_later.clone())
                .map(|(l, d)| (l, d, Instant::now())),
            tray: crate::tray::Tray::default(),
            hidden: crate::hidden::Hidden::default(),
        })
    });
    // the appearance is read again when the system's light/dark setting changes
    if let Some(cls) = AnyClass::get(c"NSDistributedNotificationCenter") {
        DELEGATE.with(|d| {
            if let Some(d) = d.borrow().as_ref() {
                let name = NSString::from_str("AppleInterfaceThemeChangedNotification");
                let restore = NSString::from_str(RESTORE_WINDOWS);
                // SAFETY: NSDistributedNotificationCenter's documented defaultCenter and
                // addObserver:selector:name:object: with the app's delegate (alive for the
                // process) and methods it implements.
                unsafe {
                    let c: Retained<AnyObject> = msg_send![cls, defaultCenter];
                    let _: () = msg_send![&*c, addObserver: &**d, selector: sel!(themeChanged:), name: &*name, object: std::ptr::null::<AnyObject>()];
                    let _: () = msg_send![&*c, addObserver: &**d, selector: sel!(restoreWindows:), name: &*restore, object: std::ptr::null::<AnyObject>()];
                }
            }
        });
    }
    if vmmate_dir().is_some()
        && let Some(cls) = AnyClass::get(c"NSDistributedNotificationCenter")
    {
        DELEGATE.with(|d| {
            if let Some(d) = d.borrow().as_ref() {
                let name = NSString::from_str(OPEN_TAKEN_NAME);
                // SAFETY: as above; the delegate implements openTaken:.
                unsafe {
                    let c: Retained<AnyObject> = msg_send![cls, defaultCenter];
                    let _: () = msg_send![&*c, addObserver: &**d, selector: sel!(openTaken:), name: &*name, object: std::ptr::null::<AnyObject>()];
                }
            }
        });
    }
    // The program's own icons (light and dark), else its monogram; vmmate's icon stays when
    // neither can be made. Set before the run loop: the Dock never shows a third icon between.
    let own = match &o.icon {
        Some(p) => {
            let light = image_file(p);
            if light.is_none() {
                eprintln!("vmmate-present: --icon {}: not an image", p.display());
            }
            let dark = o.icon_dark.as_deref().and_then(image_file);
            light.map(|l| (l, dark, true))
        }
        None => None,
    }
    .or_else(|| {
        o.monogram
            .then(|| monogram_images(&o.name))
            .flatten()
            .map(|(l, d)| (l, Some(d), false))
    });
    if let Some((light, dark, fixed)) = own {
        STATE.with(|s| {
            if let Some(s) = s.borrow_mut().as_mut() {
                s.icon_fixed = fixed;
                s.own_icons = Some((light, dark));
                follow_appearance(mtm, s);
            }
        });
    }
    std::thread::Builder::new()
        .name("watch".into())
        .spawn(move || watch(frames))
        .expect("watcher thread");
    #[allow(
        deprecated,
        reason = "activateIgnoringOtherApps is deprecated on macOS 14+ but still needed to take focus"
    )]
    app.activateIgnoringOtherApps(true);
    app.run();
    0
}

/// `--screen`: the main screen as the controller sizes a presented environment's Windows
/// screen from it, one JSON line: its size in points, its backing scale, and its visible frame
/// (less the menu bar and Dock) in points from its top-left. No window, no Dock icon.
pub fn screen() -> i32 {
    let Some(mtm) = MainThreadMarker::new() else {
        return 1;
    };
    let Some(s) = NSScreen::mainScreen(mtm) else {
        println!("{{\"error\":\"no screen\"}}");
        return 1;
    };
    let f = s.frame();
    let v = s.visibleFrame();
    let top = f.size.height - (v.origin.y - f.origin.y + v.size.height);
    // the top refresh rate (macOS 12+; ProMotion panels say 120): the controller's @hz under
    // VMMATE_VSYNC=real (VS1); 0 where the selector is missing
    let hz = screen_hz(&s);
    // HDR1: the potential EDR headroom (macOS 10.15+; 1 on a screen without EDR), the
    // controller's VMMATE_HDR_HEADROOM (docs/designs/hdr-edr.md)
    let edr: f64 = if s.respondsToSelector(sel!(
        maximumPotentialExtendedDynamicRangeColorComponentValue
    )) {
        // SAFETY: NSScreen answers it (checked), returning a CGFloat.
        unsafe { msg_send![&*s, maximumPotentialExtendedDynamicRangeColorComponentValue] }
    } else {
        1.0
    };
    println!(
        "{{\"w\":{},\"h\":{},\"scale\":{},\"visible\":[{},{},{},{}],\"hz\":{},\"edr\":{}}}",
        f.size.width,
        f.size.height,
        s.backingScaleFactor(),
        v.origin.x - f.origin.x,
        top,
        v.size.width,
        v.size.height,
        hz.max(0),
        if edr.is_finite() { edr } else { 1.0 }
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// VS1 G-5: one refresh of a screen faster than 120 Hz, 120 Hz's gap otherwise.
    #[test]
    fn refresh_gap_follows_the_screen_rate() {
        assert_eq!(gap_for_hz(144), Duration::from_nanos(6_944_444));
        assert_eq!(gap_for_hz(165), Duration::from_nanos(6_060_606));
        assert_eq!(gap_for_hz(240), Duration::from_nanos(4_166_666));
        for hz in [0, -1, 24, 60, 120, 241, 1000] {
            assert_eq!(gap_for_hz(hz), MIN_GAP, "{hz}");
        }
    }

    #[test]
    fn brand_icon_is_the_1024_master_png() {
        let b = BRAND_PNG;
        assert_eq!(&b[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&b[12..16], b"IHDR");
        let side = |o: usize| u32::from_be_bytes(b[o..o + 4].try_into().unwrap());
        assert_eq!((side(16), side(20)), (1024, 1024));
        assert!(b.len() < 400 << 10, "{} bytes", b.len());
    }

    #[test]
    fn monograms_take_the_first_letter_in_any_script_and_a_stable_colour() {
        assert_eq!(monogram_letter("notepad"), "N");
        assert_eq!(monogram_letter("  7-Zip"), "7");
        assert_eq!(monogram_letter("微信"), "微");
        assert_eq!(monogram_letter("ärger"), "Ä");
        assert_eq!(monogram_letter("ß"), "S");
        assert_eq!(monogram_letter("(+)"), "W");
        assert_eq!(monogram_colour("GOG GALAXY"), monogram_colour("GOG GALAXY"));
        let distinct: std::collections::HashSet<_> = ["a", "b", "c", "d", "e", "f", "g", "h"]
            .iter()
            .map(|n| monogram_colour(n))
            .collect();
        assert!(distinct.len() >= 4, "names spread over the colours");
    }

    #[test]
    fn surface_regions() {
        let d = |s: u64, r: [i32; 4]| (s, r);
        let hist: VecDeque<_> = [d(3, [1, 1, 2, 2]), d(4, [3, 3, 4, 4])]
            .into_iter()
            .collect();
        let now = [5, 5, 6, 6];
        // the surface holds the previous publication: only the new dirty rect
        assert_eq!(region(Some(4), &hist, 5, now), now);
        // it holds an older one: every rect in between, all seen
        assert_eq!(region(Some(3), &hist, 5, now), [3, 3, 6, 6]);
        assert_eq!(region(Some(2), &hist, 5, now), [1, 1, 6, 6]);
        // one in between was not seen, nothing held, or a far older one: the whole window
        assert_eq!(region(Some(1), &hist, 5, now), WHOLE);
        assert_eq!(region(None, &hist, 5, now), WHOLE);
        assert_eq!(region(Some(1), &hist, 100, now), WHOLE);
        // already there: nothing; newer than the frame (a new file): the whole window
        assert_eq!(region(Some(5), &hist, 5, now), NOTHING);
        assert_eq!(region(Some(9), &hist, 5, now), WHOLE);
        // an empty dirty rect is no area
        assert_eq!(union([0, 0, 0, 0], now), now);
    }

    #[test]
    fn shown_sizes_are_clipped_to_surface_and_screen() {
        let desk = [0, 0, 1920, 1080];
        assert_eq!(shown_size([10, 10, 710, 510], (800, 600), desk), (700, 500));
        assert_eq!(shown_size([0, 0, 900, 900], (800, 600), desk), (800, 600));
        assert_eq!(
            shown_size([0, 0, 16384, 16384], (16384, 16384), desk),
            (1920, 1080)
        );
        assert_eq!(shown_size([i32::MIN, 0, i32::MAX, 4], (8, 8), desk), (8, 4));
        // a window a few pixels larger than the screen (its shadow hangs over)
        assert_eq!(
            shown_size([-5, -5, 1925, 1085], (1984, 1152), desk),
            (1920, 1080)
        );
    }

    #[test]
    fn legacy_frames_stay_titled() {
        let f = vmmate_display::FrameInfo {
            hwnd: 1,
            width: 10,
            height: 10,
            window: [0, 0, 10, 10],
            visible: [0, 0, 10, 10],
            hidden: false,
            owner: 0,
            offer: None,
        };
        assert!(matches!(kind_of(None, &f), Kind::Titled { .. }));
    }

    #[test]
    fn windows_far_off_the_screen_get_no_mac_window() {
        assert!(parked([-32000, -32000, -31840, -31969]));
        assert!(parked([32767, 32767, 33087, 33235])); // Firefox's start window
        assert!(!parked([-1200, -40, 300, 900]));
        assert!(!parked([3400, 2100, 5000, 3000]));
    }

    /// A Mac with one VMMate at most, shared by several window processes. Time goes by rounds.
    #[derive(Default)]
    struct World {
        lock: std::sync::Arc<Mutex<()>>,
        /// Starts so far, each with its files.
        starts: Mutex<Vec<Vec<String>>>,
        running: AtomicBool,
        /// VMMate hears messages from this round on.
        listens_at: AtomicU64,
        round: AtomicU64,
        got: Mutex<Vec<(String, Vec<String>)>>,
        gone: Option<String>,
        never_starts: bool,
    }

    struct Seen<'a>(&'a World, Cell<u32>);

    impl<'a> Vmmate for Seen<'a> {
        type Lock = std::sync::MutexGuard<'a, ()>;
        fn running(&self) -> bool {
            self.0.running.load(Ordering::SeqCst)
        }
        fn lock(&self) -> Option<Self::Lock> {
            self.0.lock.try_lock().ok()
        }
        fn start(&self, files: &[String]) -> bool {
            if files.iter().any(|f| Some(f) == self.0.gone.as_ref()) {
                return false;
            }
            self.0.starts.lock().unwrap().push(files.to_vec());
            std::thread::sleep(Duration::from_millis(2));
            let now = self.0.round.load(Ordering::SeqCst);
            self.0.listens_at.store(now + 5, Ordering::SeqCst);
            self.0.running.store(!self.0.never_starts, Ordering::SeqCst);
            true
        }
        fn send(&self, e: &ForVmmate) {
            if self.0.round.load(Ordering::SeqCst) >= self.0.listens_at.load(Ordering::SeqCst) {
                let mut got = self.0.got.lock().unwrap();
                if !got.iter().any(|(t, _)| *t == e.token) {
                    got.push((e.token.clone(), e.files.clone()));
                }
            }
        }
        fn taken(&self, token: &str) -> bool {
            self.0.got.lock().unwrap().iter().any(|(t, _)| t == token)
        }
        fn wait(&self) -> bool {
            self.0.round.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_micros(200));
            self.1.set(self.1.get() + 1);
            self.1.get() < 2000
        }
    }

    fn event(token: &str, files: &[&str]) -> ForVmmate {
        ForVmmate {
            token: token.into(),
            files: files.iter().map(ToString::to_string).collect(),
        }
    }

    fn hand(w: &World, e: &ForVmmate) -> Handed {
        hand_over(e, &Seen(w, Cell::new(0)))
    }

    #[test]
    fn only_the_first_receipt_for_the_event_counts() {
        *OPEN_NOW.lock().unwrap() = Some("7-1".into());
        assert!(!open_receipt("7-2"));
        assert!(!open_receipt(""));
        assert!(open_receipt("7-1"));
        assert!(!open_receipt("7-1"));
    }

    #[test]
    fn only_the_docks_open_again_stays_here() {
        assert!(!reopened_from_elsewhere(Some(Path::new(DOCK))));
        assert!(!reopened_from_elsewhere(None));
        for p in [
            "",
            "/usr/bin/open",
            "/Applications/Dock.app/Contents/MacOS/Dock",
        ] {
            assert!(reopened_from_elsewhere(Some(Path::new(p))), "{p}");
        }
    }

    #[test]
    fn a_running_vmmate_gets_the_event_and_none_is_started() {
        let w = World::default();
        w.running.store(true, Ordering::SeqCst);
        assert_eq!(hand(&w, &event("1", &["/a.exe"])), Handed::Taken);
        assert_eq!(hand(&w, &event("2", &[])), Handed::Taken);
        assert!(w.starts.lock().unwrap().is_empty());
        let got = w.got.lock().unwrap();
        assert_eq!(
            *got,
            [("1".into(), vec!["/a.exe".into()]), ("2".into(), vec![])]
        );
    }

    #[test]
    fn a_vmmate_that_does_not_run_is_started_once_with_the_files() {
        let w = World::default();
        assert_eq!(hand(&w, &event("1", &["/a b.exe"])), Handed::Started);
        assert_eq!(*w.starts.lock().unwrap(), [vec!["/a b.exe".to_string()]]);
        // the next one waits until it listens
        assert_eq!(hand(&w, &event("2", &["/c.msi"])), Handed::Taken);
        assert_eq!(w.starts.lock().unwrap().len(), 1);
    }

    #[test]
    fn events_at_once_in_several_window_processes_start_one_vmmate() {
        for _ in 0..40 {
            let w = World::default();
            let ends: Vec<Handed> = std::thread::scope(|s| {
                let all: Vec<_> = (0..6)
                    .map(|i| {
                        let w = &w;
                        s.spawn(move || {
                            let f = format!("/{i}.exe");
                            hand(w, &event(&i.to_string(), &[f.as_str()]))
                        })
                    })
                    .collect();
                all.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert_eq!(w.starts.lock().unwrap().len(), 1);
            assert_eq!(ends.iter().filter(|e| **e == Handed::Started).count(), 1);
            assert_eq!(ends.iter().filter(|e| **e == Handed::Taken).count(), 5);
            assert_eq!(w.got.lock().unwrap().len(), 5);
        }
    }

    /// macOS keeps sending everything to the process of the bundle that came first, also once
    /// VMMate runs beside it.
    #[test]
    fn every_later_event_is_handed_on_too() {
        let w = World::default();
        assert_eq!(hand(&w, &event("first", &["/0.exe"])), Handed::Started);
        for i in 1..=20 {
            let f = format!("/{i}.exe");
            assert_eq!(hand(&w, &event(&f, &[f.as_str()])), Handed::Taken);
        }
        assert_eq!(hand(&w, &event("again", &[])), Handed::Taken);
        std::thread::scope(|s| {
            for i in 21..=40 {
                let w = &w;
                s.spawn(move || {
                    let f = format!("/{i}.exe");
                    assert_eq!(hand(w, &event(&f, &[f.as_str()])), Handed::Taken);
                });
            }
        });
        assert_eq!(w.starts.lock().unwrap().len(), 1);
        assert_eq!(w.got.lock().unwrap().len(), 41);
        // VMMate quits: the next event starts it again, once
        w.running.store(false, Ordering::SeqCst);
        assert_eq!(hand(&w, &event("after", &[])), Handed::Started);
        assert_eq!(w.starts.lock().unwrap().len(), 2);
    }

    /// A VMMate that is quitting hears nothing: when it is gone, the event starts a new one.
    #[test]
    fn an_event_during_quit_waits_and_starts_one_vmmate() {
        let w = World::default();
        w.running.store(true, Ordering::SeqCst);
        w.listens_at.store(u64::MAX, Ordering::SeqCst);
        let how = std::thread::scope(|s| {
            let t = s.spawn(|| hand(&w, &event("1", &["/a.exe"])));
            std::thread::sleep(Duration::from_millis(5));
            w.running.store(false, Ordering::SeqCst);
            t.join().unwrap()
        });
        assert_eq!(how, Handed::Started);
        assert_eq!(*w.starts.lock().unwrap(), [vec!["/a.exe".to_string()]]);
        assert!(w.got.lock().unwrap().is_empty());
        // one that stays and never answers: no start, and an end
        w.running.store(true, Ordering::SeqCst);
        w.listens_at.store(u64::MAX, Ordering::SeqCst);
        assert_eq!(hand(&w, &event("2", &[])), Handed::NoAnswer);
        assert_eq!(w.starts.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_file_that_is_gone_is_left_to_vmmate() {
        let w = World {
            gone: Some("/gone.exe".into()),
            ..World::default()
        };
        assert_eq!(hand(&w, &event("1", &["/gone.exe"])), Handed::Taken);
        assert_eq!(*w.starts.lock().unwrap(), [Vec::<String>::new()]);
        assert_eq!(w.got.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_vmmate_that_never_comes_is_not_started_again() {
        let w = World {
            never_starts: true,
            ..World::default()
        };
        assert_eq!(hand(&w, &event("1", &[])), Handed::NoAnswer);
        assert_eq!(w.starts.lock().unwrap().len(), 1);
        assert!(w.lock.try_lock().is_ok());
    }

    /// The same text is read in crates/vmmate-statusbar (`open_requests_are_read`).
    #[test]
    fn the_message_keeps_every_name() {
        let e = event(
            "7-1",
            &["/Users/me/Müller's \"50%\" 微信.exe", "/a\nb%0A.msi"],
        );
        assert_eq!(
            open_message(&e, Path::new("/Applications/VMMate.app/Contents/MacOS")),
            "7-1\n/Applications/VMMate.app/Contents/MacOS\n/Users/me/Müller's \"50%25\" 微信.exe\n/a%0Ab%250A.msi"
        );
    }

    #[test]
    fn the_lock_is_one_and_ends_with_its_owner() {
        let p = std::env::temp_dir().join(format!("vmmate-open-{}.lock", std::process::id()));
        let first = open_lock(&p);
        assert!(first.is_some());
        assert!(open_lock(&p).is_none());
        drop(first);
        assert!(open_lock(&p).is_some());
        let _ = std::fs::remove_file(&p);
        assert!(user_temp().is_some_and(|d| d.is_dir()));
    }

    #[test]
    fn processes_and_bundles_are_found_by_path() {
        let me = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(program_of(std::process::id() as i32), Some(me.clone()));
        assert_eq!(menu_bar_app(me.parent().unwrap()), None);
        let b = |p| bundle_of(Path::new(p));
        assert_eq!(
            b("/A/VMMate.app/Contents/MacOS"),
            Some(Path::new("/A/VMMate.app"))
        );
        assert_eq!(b("/A/target/release"), None);
        assert_eq!(b("/A/VMMate/Contents/MacOS"), None);
    }

    #[test]
    fn restore_picks_minimized_windows_only_when_none_is_on_screen() {
        assert_eq!(to_restore([(1, true, true)].into_iter()), vec![1]);
        assert_eq!(
            to_restore([(1, true, true), (2, true, false)].into_iter()),
            Vec::<u64>::new()
        );
        assert_eq!(
            to_restore([(1, false, false), (2, true, true)].into_iter()),
            vec![2]
        );
        assert_eq!(
            to_restore([(1, false, true)].into_iter()),
            Vec::<u64>::new()
        );
        assert_eq!(
            to_restore([(1, true, true), (2, true, true)].into_iter()),
            vec![1, 2]
        );
    }
}
