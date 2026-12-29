//! Direct3D 9 fullscreen: the display mode and the device window are docs/specs/d3d9-tables.md
//! section B. Device states and the focus window are docs/specs/d3d9-tables-n.md sections N.5
//! and N.6, written from that specification (the plan is
//! docs/designs/d3d9-section-n-clean.md).
//!
//! States (NL-1). A device is operational, lost or not reset, and starts operational. While its
//! implicit swap chain is fullscreen, a WM_ACTIVATEAPP with wParam FALSE at the watched focus
//! window puts the display back in the registry mode (NL-2b), makes an operational device lost
//! and minimizes the device window as ShowWindow with SW_MINIMIZE does (NL-2, NL-2a); one with
//! TRUE sets the device window's fullscreen style again, restores and places it, switches a
//! Direct3D 9Ex display to the fullscreen mode again and makes a lost Direct3D 9 device not reset
//! and a lost Direct3D 9Ex device operational (NL-3); a TRUE at a minimized focus window is
//! neither acted on nor passed on (NL-3 (5)). A Direct3D 9Ex device with a separate device window
//! and no Reset since it went fullscreen puts the fullscreen mode back once a FALSE has been
//! passed on and is operational again, its device window minimized and occluded (NL-2,
//! NL-5 (b)). The two window
//! steps are the waiting requests, made inside the message's handling whichever thread owns the
//! device window, with no lock held (NL-2c). A device that is not operational presents nothing
//! (NL-4, com.rs).
//! D3DCREATE_NOWINDOWCHANGES skips the two window steps and nothing else (NL-7).
//! `VMMATE_D3D9_FOCUS_LOSS=0` turns the watch off (NL-8).
//!
//! The watch (NF-1 to NF-6). From the moment the implicit swap chain goes fullscreen until it
//! goes windowed or the device is released, the focus window's procedure is [`focus_proc`], which
//! hands every message on to the procedure from before, except those that arrive for the device
//! window while Direct3D itself changes it ([`Filter`], NF-3); a WM_ACTIVATEAPP among those is
//! withheld too and not acted on (NF-3a). [`WATCHES`] is the table of
//! watched windows and [`CHANGES`] the device windows being changed; neither lock is held
//! across a window call, because a window call runs application procedures that may come back
//! into Direct3D.

use super::*;
use crate::com::sysmodes;
use crate::modes::Mode;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcA, CallWindowProcW, DefWindowProcA, DefWindowProcW, GWL_EXSTYLE, GWL_STYLE,
    GWLP_WNDPROC, GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId, HWND_NOTOPMOST,
    HWND_TOPMOST, IsIconic, IsWindow, IsWindowUnicode, IsWindowVisible, SIZE_MINIMIZED, SW_RESTORE,
    SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_HIDEWINDOW, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowLongW,
    SetWindowPos, ShowWindow, WM_ACTIVATEAPP, WM_DISPLAYCHANGE, WM_NCDESTROY, WM_SIZE, WNDPROC,
};

#[path = "fullscreen9_style.rs"]
mod style;
use style::{Entry, fullscreen_exstyle, fullscreen_style};

/// Device states (d3d9-tables-n.md NL-1): operational, lost, not reset. A device starts
/// operational; only NL-2, NL-3 ([`Focus::activate`]) and Reset (com.rs, N.7) change the state.
pub(super) const STATE_OK: u32 = 0;
pub(super) const STATE_LOST: u32 = 1;
pub(super) const STATE_NOT_RESET: u32 = 2;
/// Not reset by a Direct3D 9 Reset that failed (d3d9-tables-n.md NR-1c, NR-5; WIN):
/// TestCooperativeLevel answers as for [`STATE_NOT_RESET`], and Present, GetRenderTarget(0) and
/// GetDepthStencilSurface refuse with D3DERR_INVALIDCALL (NL-4, NR-5a; com.rs).
pub(super) const STATE_FAILED: u32 = 3;

/// The part of a device the watch works on (d3d9-tables-n.md NL-1 to NL-3, NL-7).
#[derive(Default)]
pub(super) struct Focus {
    /// d3d9-tables-n.md NL-1.
    pub(super) state: AtomicU32,
    pub(super) ex: bool,
    pub(super) no_window_changes: bool,
    pub(super) full: Mutex<Option<(usize, u32, u32, Mode)>>,
    /// The thread of `full`'s window when the swap chain went fullscreen on it: a handle that
    /// names another thread's window later, or none, is not the device window any more.
    window_thread: AtomicU32,
    /// A Direct3D 9 Reset is giving the fullscreen swap chain up ([`Fs9::give_up`]).
    in_reset: std::sync::atomic::AtomicBool,
    /// The deactivations NL-2 handled, and those that found the device not operational
    /// during a Reset; [`Fs9::give_up`] compares them (NR-1a (2)).
    deactivations: AtomicU32,
    /// A fullscreen entry that began a watch, from its restyling to its mode switch: a
    /// WM_ACTIVATEAPP FALSE at the focus window is neither acted on nor passed on (NR-1a (1)).
    entering: std::sync::atomic::AtomicBool,
    /// d3d9-tables-n.md NL-5 (b) (WIN): NL-2 handled a deactivation, and no Reset or ResetEx has
    /// succeeded and NL-3 has not acted since; CheckDeviceState on the device window answers
    /// occluded meanwhile.
    pub(super) occluded: std::sync::atomic::AtomicBool,
    /// A Reset or ResetEx applied fullscreen parameters while the swap chain was fullscreen
    /// already, since it last went fullscreen (NL-2's Direct3D 9Ex exception does not hold then).
    refit: std::sync::atomic::AtomicBool,
    /// The device window NL-2 minimized, until something restores it (a WM_SIZE that is not
    /// SIZE_MINIMIZED at the watched window, [`focus_proc`]) or fullscreen ends; 0: none.
    /// d3d9-tables-n.md NF-4 (5) as amended 13 Nov 2026: a Direct3D 9Ex device window that is the
    /// watched focus window stays minimized at every fullscreen Reset or ResetEx meanwhile.
    nl_2_minimized: std::sync::atomic::AtomicUsize,
    /// A fullscreen to fullscreen call of a Direct3D 9Ex device whose device window is the
    /// watched focus window, from its window step to its mode step: a WM_ACTIVATEAPP FALSE is
    /// NL-2's then and is passed on (d3d9-tables-n.md NF-4a as amended 13 Nov 2026,
    /// NEEDS-SOURCE, retained), not withheld as NF-3a says for other changes.
    refitting: std::sync::atomic::AtomicBool,
}

/// What [`Focus::activate`] returns: the NF-3 change, which ends once the message has been
/// passed on, and the fullscreen swap chain whose mode NL-2's Direct3D 9Ex exception puts back
/// after that ([`Focus::put_back`]).
type Activated = (Option<Filter>, Option<(usize, u32, u32, Mode)>);

impl Focus {
    /// WM_ACTIVATEAPP at the watched focus window (d3d9-tables-n.md NL-2 for `active` false,
    /// NL-3 for true; NEEDS-SOURCE, retained: the message as the trigger, the mode and window
    /// steps and their order). Nothing unless the implicit swap chain is fullscreen. The
    /// caller passes the message on afterwards (step 4 of both rules).
    ///
    /// A Reset or the release may run on another thread while this one handles the message
    /// (reviews of 97df9e2b and 4bb4856c). The mode step and the state step are one unit under
    /// the mode lock, which [`Fs9::apply`] holds for its own mode step, so the two cannot
    /// interleave; the state changes only while the swap chain is still fullscreen, under
    /// `full`'s lock; and when the swap chain changed during the unit (going windowed and the
    /// release do not take the mode lock for that), the display gets the mode that change
    /// asked for.
    ///
    /// The two window steps are the waiting requests also for a device window of another
    /// thread (NL-2c; NEEDS-SOURCE, retained), with the window and the size the swap chain had
    /// when the message arrived, and they lie outside the mode lock: while this thread waits
    /// for the window's thread it holds no lock that a device call needs. A minimizing whose
    /// fullscreen state has ended meanwhile is dropped, which NL-2c allows.
    ///
    /// The change of the device window that NF-3 withholds messages for is returned: it ends
    /// when the caller has passed the message on (NF-3, WIN). So is the fullscreen swap chain
    /// whose mode NL-2's Direct3D 9Ex exception puts back after that ([`Focus::put_back`], a
    /// second unit under the mode lock that checks the swap chain again).
    fn activate(&self, active: bool, focus: HWND) -> Activated {
        let first = *self.full.lock().unwrap_or_else(|e| e.into_inner());
        let Some((window, width, height, _)) = first else {
            return (None, None);
        };
        let window = HWND(window as *mut c_void);
        // NF-3: the mode switch and the window step of NL-2 and NL-3 are one change of the
        // device window, also with D3DCREATE_NOWINDOWCHANGES, when only the mode switch is
        // left in it (NL-7, NF-3a; NEEDS-SOURCE, retained)
        let change = Filter::on(window);
        // NL-3 (1) and (6) (WIN, run 17): first the device window's fullscreen style is set
        // again, then the window is restored, which activates it (WM_ACTIVATE), and placed;
        // z-order kept (NEEDS-SOURCE, retained). NL-2c (NEEDS-SOURCE, retained): ShowWindow and
        // SetWindowPos, not their asynchronous forms
        if active && self.changes_window(window) {
            // SAFETY: plain calls on the application's window.
            unsafe {
                let (style, exstyle) = (
                    GetWindowLongW(window, GWL_STYLE),
                    GetWindowLongW(window, GWL_EXSTYLE),
                );
                SetWindowLongW(window, GWL_STYLE, fullscreen_style(style));
                SetWindowLongW(window, GWL_EXSTYLE, fullscreen_exstyle(exstyle));
                if IsIconic(window).as_bool() {
                    let _ = ShowWindow(window, SW_RESTORE);
                }
                let _ = SetWindowPos(
                    window,
                    None,
                    0,
                    0,
                    width as i32,
                    height as i32,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
        }
        let mut became_lost = false;
        let now = {
            let _modes = sysmodes::hold();
            let seen = *self.full.lock().unwrap_or_else(|e| e.into_inner());
            // NR-1a (2) (WIN): during a Direct3D 9 Reset from fullscreen a deactivation of a
            // device that is not operational takes no step, and the call fails (`Fs9::give_up`)
            if !active
                && seen.is_some()
                && self.in_reset.load(Ordering::SeqCst)
                && self.state.load(Ordering::SeqCst) != STATE_OK
            {
                self.deactivations.fetch_add(1, Ordering::SeqCst);
                return (Some(change), None);
            }
            match seen {
                // NL-3 (2): the fullscreen mode again for a Direct3D 9Ex device (NEEDS-SOURCE,
                // retained); a Direct3D 9 display stays in the desktop's mode until the next
                // Reset that succeeds (WIN by inference, NF-4 (4))
                Some((.., mode)) if active => {
                    if self.ex {
                        mode_set(mode)
                    }
                }
                // NL-2 (1), NL-2b (NEEDS-SOURCE, retained): the registry mode, the desktop's,
                // when the current mode differs from it; going windowed and release end
                // alike (`leave`)
                Some(_) => mode_restore(),
                // windowed or released since the message arrived
                None => {}
            }
            #[cfg(test)]
            if let Some(meanwhile) = AFTER_MODE.with(|a| a.borrow_mut().take()) {
                meanwhile();
            }
            let now = {
                let full = self.full.lock().unwrap_or_else(|e| e.into_inner());
                if full.is_some() {
                    if !active {
                        self.deactivations.fetch_add(1, Ordering::SeqCst);
                    }
                    let (from, to) = match (active, self.ex) {
                        // NL-2 (2): an operational device becomes lost; one that is not
                        // reset stays so
                        (false, _) => (STATE_OK, STATE_LOST),
                        // NL-3 (3): a lost Direct3D 9 device becomes not reset, a lost
                        // Direct3D 9Ex device operational; a device in another state keeps it
                        (true, false) => (STATE_LOST, STATE_NOT_RESET),
                        (true, true) => (STATE_LOST, STATE_OK),
                    };
                    became_lost = self
                        .state
                        .compare_exchange(from, to, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                        && !active;
                    // NL-5 (b) (WIN): from NL-2 until NL-3 or a Reset that succeeds
                    self.occluded.store(!active, Ordering::SeqCst);
                }
                *full
            };
            if now != seen && (self.ex || !active) {
                // the swap chain went windowed, was released or was reset during the mode
                // step, which may have undone that change's own mode (a Direct3D 9 TRUE takes
                // no mode step)
                match now {
                    Some((.., mode)) if active => mode_set(mode),
                    _ => mode_restore(),
                }
            }
            now
        };
        // NL-2 (3), NL-2a (WIN): minimized and still the thread's active window, with no
        // activation handed on; SW_SHOWMINNOACTIVE ("similar to SW_SHOWMINIMIZED, except the
        // window is not activated", Microsoft's ShowWindow page). Asked whenever the device
        // window is visible, also when it is minimized already (NEEDS-SOURCE, retained); not
        // with D3DCREATE_NOWINDOWCHANGES (NL-7); not when the swap chain left that window
        // meanwhile. NL-2c (NEEDS-SOURCE, retained): ShowWindow, not ShowWindowAsync
        if !active && now.is_some_and(|f| f.0 == window.0 as usize) && self.changes_window(window) {
            // SAFETY: plain calls on the application's window.
            unsafe {
                if IsWindowVisible(window).as_bool() {
                    self.nl_2_minimized
                        .store(window.0 as usize, Ordering::SeqCst);
                    let _ = ShowWindow(window, SW_SHOWMINNOACTIVE);
                }
            }
        }
        // NL-2 (WIN, run 17): a Direct3D 9Ex device with a separate device window that has had
        // no Reset or ResetEx since it went fullscreen puts the display back in the fullscreen
        // mode after (4) and is operational again; after one, all four steps only (NEEDS-SOURCE,
        // retained). What ends the exception: [`ends_nl_2_exception`]
        let back = (became_lost
            && self.ex
            && !std::ptr::eq(focus.0, window.0)
            && !self.refit.load(Ordering::SeqCst))
        .then_some(now)
        .flatten();
        (Some(change), back)
    }

    /// NL-2's Direct3D 9Ex exception, after the message has been passed on: the fullscreen mode
    /// again and the device operational, while the swap chain is still the one NL-2 handled. The
    /// same unit under the mode lock as [`Focus::activate`]'s, with its correction.
    fn put_back(&self, seen: (usize, u32, u32, Mode)) {
        let _modes = sysmodes::hold();
        if *self.full.lock().unwrap_or_else(|e| e.into_inner()) != Some(seen) {
            return;
        }
        #[cfg(test)]
        if let Some(meanwhile) = AFTER_PUT_BACK.with(|a| a.borrow_mut().take()) {
            meanwhile();
        }
        mode_set(seen.3);
        let now = {
            let full = self.full.lock().unwrap_or_else(|e| e.into_inner());
            if *full == Some(seen) {
                let _ = self.state.compare_exchange(
                    STATE_LOST,
                    STATE_OK,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
            }
            *full
        };
        if now != Some(seen) {
            match now {
                Some((.., mode)) => mode_set(mode),
                None => mode_restore(),
            }
        }
    }

    /// Whether NL-2 and NL-3 take their window step on `window`: not with
    /// D3DCREATE_NOWINDOWCHANGES (NL-7), and not when the handle no longer names the window the
    /// swap chain went fullscreen on (it is gone, or names another thread's window now).
    fn changes_window(&self, window: HWND) -> bool {
        !self.no_window_changes
            && owner(window).0 != 0
            && owner(window).0 == self.window_thread.load(Ordering::SeqCst)
    }
}

/// The display to mode `m` ([`sysmodes::set`]).
fn mode_set(m: Mode) {
    #[cfg(test)]
    MODE_STEPS.with(|s| s.borrow_mut().push(Some(m)));
    sysmodes::set(m);
}

/// The display back to the registry mode ([`sysmodes::restore`]).
fn mode_restore() {
    #[cfg(test)]
    MODE_STEPS.with(|s| s.borrow_mut().push(None));
    sysmodes::restore();
}

#[cfg(test)]
thread_local! {
    /// Test seam: run once inside [`Focus::activate`] after its mode step, the point where a
    /// Reset or a release on another thread can land.
    static AFTER_MODE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Test seam: the process [`foreground_is_ours`] takes the foreground window to belong to
    /// (None: the system's answer), for a test that needs a foreground window of another process;
    /// the comparison itself runs as without it.
    pub(super) static FOREGROUND_PROCESS: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
    /// Test seam: run once inside [`Focus::put_back`] between its first check of the swap chain
    /// and its mode step, where going windowed or the release (which take no mode lock for their
    /// own mode step) can land.
    static AFTER_PUT_BACK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Test seam: run once inside [`Fs9::apply`] between publishing the fullscreen swap chain
    /// and its mode step, the point where a deactivation can land.
    static BEFORE_MODE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Every mode step this thread asked for, in order (None: back to the registry mode), so
    /// that a test can read the mode the display ends in where no mode can be changed.
    static MODE_STEPS: std::cell::RefCell<Vec<Option<Mode>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// One watched window (d3d9-tables-n.md NF-1).
struct Watch {
    window: usize,
    /// The window's thread when the watch began: a handle that names no window later, or
    /// another thread's window (a reused handle), has a stale entry, which [`prune`] drops.
    thread: u32,
    /// Whether the window was a Unicode window when the watch began: the kind of every call
    /// made for it while it is watched (NF-1, NF-3).
    unicode: bool,
    /// The window's procedure value from before the watch (NF-1, NF-5).
    earlier: isize,
    /// The devices watching the window, in the order they began to; NL-2 and NL-3 act on the
    /// last one (NF-6).
    devices: Vec<Arc<Focus>>,
    /// The watch ended while the application's own procedure sat on top of ours: the entry
    /// only passes messages on (NF-5).
    passing: bool,
}

/// The watched windows (d3d9-tables-n.md NF-1, NF-6): one entry per window.
static WATCHES: Mutex<Vec<Watch>> = Mutex::new(Vec::new());
/// Serialises [`hook`] and [`unhook`] (two devices on two threads with one focus window). The
/// window procedure never takes it.
static WATCH_EDIT: Mutex<()> = Mutex::new(());
/// The device windows Direct3D is changing right now, each with the number of changes in
/// progress (d3d9-tables-n.md NF-3), and how many there are in all (so that a message outside
/// every change costs one load).
static CHANGES: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());
static CHANGING: AtomicU32 = AtomicU32::new(0);

fn watches() -> MutexGuard<'static, Vec<Watch>> {
    WATCHES.lock().unwrap_or_else(|e| e.into_inner())
}

fn changes() -> MutexGuard<'static, Vec<(usize, u32)>> {
    CHANGES.lock().unwrap_or_else(|e| e.into_inner())
}

/// The value of [`focus_proc`] as GWLP_WNDPROC holds it.
fn watch_proc() -> isize {
    focus_proc as *const () as isize
}

/// A change Direct3D itself makes to a device window (d3d9-tables-n.md NF-3): section B's
/// restyling, placing and showing, its restore, and NL-2's and NL-3's steps. While one is
/// alive, [`focus_proc`] withholds the window's messages from the application. That needs the
/// window to be watched, which on going windowed and on release it no longer is when the
/// restore is made (NF-4): the application receives the restore's messages then, and they are
/// withheld only in NF-3b's three cases, where the window is still watched (NEEDS-SOURCE,
/// retained).
struct Filter(usize);

impl Filter {
    /// d3d9-tables-n.md NF-3: the change of `window` begins; it ends when the value is dropped.
    fn on(window: HWND) -> Filter {
        let w = window.0 as usize;
        let mut c = changes();
        match c.iter_mut().find(|e| e.0 == w) {
            Some(e) => e.1 += 1,
            None => c.push((w, 1)),
        }
        CHANGING.fetch_add(1, Ordering::SeqCst);
        Filter(w)
    }
}

impl Drop for Filter {
    fn drop(&mut self) {
        let mut c = changes();
        if let Some(e) = c.iter_mut().find(|e| e.0 == self.0) {
            e.1 = e.1.saturating_sub(1);
        }
        c.retain(|e| e.1 != 0);
        CHANGING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// d3d9-tables-n.md NF-3: whether Direct3D is changing `window` right now.
fn filtered(window: usize) -> bool {
    CHANGING.load(Ordering::SeqCst) != 0 && changes().iter().any(|e| e.0 == window)
}

#[cfg(target_pointer_width = "64")]
unsafe fn set_proc(hwnd: HWND, unicode: bool, proc_: isize) -> isize {
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrA, SetWindowLongPtrW};
    // SAFETY: caller's contract (the app's window, a window procedure).
    unsafe {
        if unicode {
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, proc_)
        } else {
            SetWindowLongPtrA(hwnd, GWLP_WNDPROC, proc_)
        }
    }
}

#[cfg(target_pointer_width = "32")]
unsafe fn set_proc(hwnd: HWND, unicode: bool, proc_: isize) -> isize {
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowLongA, SetWindowLongW};
    // SAFETY: caller's contract (the app's window, a window procedure).
    unsafe {
        if unicode {
            SetWindowLongW(hwnd, GWLP_WNDPROC, proc_ as i32) as isize
        } else {
            SetWindowLongA(hwnd, GWLP_WNDPROC, proc_ as i32) as isize
        }
    }
}

/// The window's procedure as the A or W call returns it.
fn current_proc(hwnd: HWND, unicode: bool) -> isize {
    #[cfg(target_pointer_width = "64")]
    // SAFETY: plain calls.
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrA, GetWindowLongPtrW};
        if unicode {
            GetWindowLongPtrW(hwnd, GWLP_WNDPROC)
        } else {
            GetWindowLongPtrA(hwnd, GWLP_WNDPROC)
        }
    }
    #[cfg(target_pointer_width = "32")]
    // SAFETY: plain calls.
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongA, GetWindowLongW};
        if unicode {
            GetWindowLongW(hwnd, GWLP_WNDPROC) as isize
        } else {
            GetWindowLongA(hwnd, GWLP_WNDPROC) as isize
        }
    }
}

/// The system's default processing of a message, by the window's kind (d3d9-tables-n.md NF-3,
/// NF-5).
///
/// # Safety
/// The arguments of a window procedure call.
unsafe fn default_proc(unicode: bool, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: the caller's contract.
    unsafe {
        if unicode {
            DefWindowProcW(hwnd, msg, wp, lp)
        } else {
            DefWindowProcA(hwnd, msg, wp, lp)
        }
    }
}

/// A message on to the procedure value `earlier` (d3d9-tables-n.md NF-1: CallWindowProcW for a
/// Unicode window and CallWindowProcA otherwise). A value that is none, or our own procedure
/// (it could only call itself), gets default processing: no message is dropped (NF-5).
///
/// # Safety
/// `earlier` is a GWLP_WNDPROC value of `hwnd`; the rest are a window procedure's arguments.
unsafe fn pass_on(
    earlier: isize,
    unicode: bool,
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    // SAFETY: the caller's contract; a GWLP_WNDPROC value is what CallWindowProc takes ("the
    // address of a window procedure, or a handle representing" one, Microsoft's
    // GetWindowLongPtr page).
    unsafe {
        if earlier == 0 || earlier == watch_proc() {
            return default_proc(unicode, hwnd, msg, wp, lp);
        }
        let earlier = std::mem::transmute::<isize, WNDPROC>(earlier);
        if unicode {
            CallWindowProcW(earlier, hwnd, msg, wp, lp)
        } else {
            CallWindowProcA(earlier, hwnd, msg, wp, lp)
        }
    }
}

/// The procedure of a watched window (d3d9-tables-n.md NF-1): every message goes on to the
/// procedure from before the watch, except those NF-3 withholds; WM_ACTIVATEAPP is NL-2's and
/// NL-3's event unless it is withheld (NF-3a); WM_NCDESTROY ends the watch (NF-5).
unsafe extern "system" fn focus_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let w = hwnd.0 as usize;
    let seen = watches().iter().find(|e| e.window == w).map(|e| {
        // NF-6: the device that began to watch last
        let device = (msg == WM_ACTIVATEAPP && !e.passing)
            .then(|| e.devices.last().cloned())
            .flatten();
        // NF-4 (5): a restore of the window ends NL-2's minimizing for every Reset after it
        if msg == WM_SIZE && wp.0 != SIZE_MINIMIZED as usize {
            for d in &e.devices {
                let _ = d
                    .nl_2_minimized
                    .compare_exchange(w, 0, Ordering::SeqCst, Ordering::SeqCst);
            }
        }
        (e.unicode, e.earlier, e.passing, device)
    });
    let Some((unicode, earlier, passing, device)) = seen else {
        // NF-5: the watch has just ended: the window's current procedure, or default
        // processing when there is none to go to, which includes a current procedure that
        // hands the message back to this one (an application procedure left on top)
        // SAFETY: plain call; then this procedure's own arguments.
        return unsafe {
            let unicode = IsWindowUnicode(hwnd).as_bool();
            if ORPHAN.try_with(|o| o.replace(w)).unwrap_or(w) == w {
                return default_proc(unicode, hwnd, msg, wp, lp);
            }
            let r = pass_on(current_proc(hwnd, unicode), unicode, hwnd, msg, wp, lp);
            let _ = ORPHAN.try_with(|o| o.set(0));
            r
        };
    };
    if msg == WM_NCDESTROY {
        // NF-5: the watch ends as on release, before the message is passed on; no entry
        // outlives the window
        end_watch(hwnd, true);
        // SAFETY: this procedure's own arguments.
        return unsafe { pass_on(earlier, unicode, hwnd, msg, wp, lp) };
    }
    // NF-4a as amended: a FALSE during a fullscreen to fullscreen call's window step is NL-2's
    let refit_deactivation = device
        .as_ref()
        .is_some_and(|d| wp.0 == 0 && d.refitting.load(Ordering::SeqCst));
    if msg != WM_DISPLAYCHANGE && filtered(w) && !refit_deactivation {
        // NF-3 (NEEDS-SOURCE, retained): withheld from the application, default processing.
        // NF-3a (NEEDS-SOURCE, retained): a WM_ACTIVATEAPP among them too; NL-2 and NL-3 do
        // not act on it. NF-3b (3) (NEEDS-SOURCE, retained): also from the procedure below
        // a watch that ended under an application's procedure, which itself received them
        // SAFETY: this procedure's own arguments.
        return unsafe { default_proc(unicode, hwnd, msg, wp, lp) };
    }
    if passing {
        // NF-5: only passes messages on
        // SAFETY: this procedure's own arguments.
        return unsafe { pass_on(earlier, unicode, hwnd, msg, wp, lp) };
    }
    // SAFETY: plain call on the watched window.
    if device.is_some() && wp.0 != 0 && unsafe { IsIconic(hwnd) }.as_bool() {
        // NL-3 (5) (WIN, runs 17 and 20; NEEDS-SOURCE for other minimized focus windows,
        // retained: the same): a TRUE at a minimized focus window is neither acted on nor passed
        // on, also without the foreground (NL-3 (7))
        // SAFETY: this procedure's own arguments.
        return unsafe { default_proc(unicode, hwnd, msg, wp, lp) };
    }
    // NL-3 (7) (WIN, runs 17 and 20): while the foreground window is none of the application's
    // windows a TRUE is handled as FALSE and goes on as FALSE (NEEDS-SOURCE for 9Ex whether NL-2
    // then acts, retained: it does)
    let wp = if device.is_some() && wp.0 != 0 && !foreground_is_ours() {
        WPARAM(0)
    } else {
        wp
    };
    if device
        .as_ref()
        .is_some_and(|d| wp.0 == 0 && d.entering.load(Ordering::SeqCst))
    {
        // NR-1a (1) (WIN): while a fullscreen entry that began this watch restyles the device
        // window and switches the mode, a WM_ACTIVATEAPP FALSE is neither acted on nor passed on
        // SAFETY: this procedure's own arguments.
        return unsafe { default_proc(unicode, hwnd, msg, wp, lp) };
    }
    // NL-2, NL-3 (NEEDS-SOURCE, retained: this message is the trigger); the message goes on to
    // the application afterwards (step 4 of both), and the change ends after that (NF-3)
    let (change, back) = device
        .as_ref()
        .map_or((None, None), |d| d.activate(wp.0 != 0, hwnd));
    // SAFETY: this procedure's own arguments.
    let r = unsafe { pass_on(earlier, unicode, hwnd, msg, wp, lp) };
    drop(change);
    if let (Some(d), Some(seen)) = (device, back) {
        d.put_back(seen);
    }
    r
}

thread_local! {
    /// The window whose message [`focus_proc`] is handing to the window's current procedure
    /// because no watch is listed for it (0: none).
    static ORPHAN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// d3d9-tables-n.md NL-8: false with `VMMATE_D3D9_FOCUS_LOSS=0` in the environment, read once
/// per process: the focus window is never watched, and NL-2, NL-3 and NF-1 to NF-6 do nothing.
/// d3d9-tables-n.md NL-3 (7): whether the foreground window is one of the application's windows,
/// a window of this process (NEEDS-SOURCE what the runtime compares; the rule takes the
/// application's windows).
fn foreground_is_ours() -> bool {
    // SAFETY: plain calls.
    let (fg, me) = unsafe { (GetForegroundWindow(), GetCurrentProcessId()) };
    if fg.0.is_null() {
        return false;
    }
    let process = owner(fg).1;
    #[cfg(test)]
    let process = FOREGROUND_PROCESS
        .with(std::cell::Cell::get)
        .unwrap_or(process);
    process == me
}

fn focus_hook_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D9_FOCUS_LOSS").map_or(true, |v| v != "0"))
}

/// Whether `focus`'s device is watching `window` (d3d9-tables-n.md NF-1).
fn watching(window: usize, focus: &Arc<Focus>) -> bool {
    // an entry whose window is gone, or is another thread's now, is no watch ([`prune`])
    let thread = owner(HWND(window as *mut c_void)).0;
    watches().iter().any(|e| {
        e.window == window
            && e.thread == thread
            && !e.passing
            && e.devices.iter().any(|d| Arc::ptr_eq(d, focus))
    })
}

/// Drops the entries whose window is gone or belongs to another thread now: the window was
/// destroyed without a WM_NCDESTROY reaching [`focus_proc`] (an application procedure on top
/// of ours that does not pass the message on; review of 4bb4856c, LOW-2), and the handle may
/// have been reused. Called with WATCH_EDIT held, whenever a watch begins, moves or ends, so
/// such an entry lasts until the next of those calls by any device. What stays open: a handle
/// that a new window of the same thread got before that call still finds the old entry.
fn prune() {
    let listed: Vec<(usize, u32)> = watches().iter().map(|e| (e.window, e.thread)).collect();
    let stale: Vec<usize> = listed
        .into_iter()
        .filter(|&(win, t)| owner(HWND(win as *mut c_void)).0 != t)
        .map(|(win, _)| win)
        .collect();
    if stale.is_empty() {
        return;
    }
    // dropped after the lock
    let dropped: Vec<Watch> = watches()
        .extract_if(.., |e| stale.contains(&e.window))
        .collect();
    drop(dropped);
}

/// The device of `focus` begins to watch `window` (d3d9-tables-n.md NF-1; NEEDS-SOURCE,
/// retained: the watch shows in GWLP_WNDPROC). A window that is watched already gets the device
/// as its latest and its procedure is not replaced again (NF-6, NF-5a). Nothing for a handle
/// that names no window.
fn hook(window: HWND, focus: &Arc<Focus>) {
    let _edit = WATCH_EDIT.lock().unwrap_or_else(|e| e.into_inner());
    let w = window.0 as usize;
    let thread = owner(window).0;
    if thread == 0 {
        return;
    }
    prune();
    // SAFETY: plain call.
    let unicode = unsafe { IsWindowUnicode(window) }.as_bool();
    let now = current_proc(window, unicode);
    {
        let mut t = watches();
        if let Some(e) = t.iter_mut().find(|e| e.window == w) {
            // NF-6: one procedure for every device on the window. NF-5a (NEEDS-SOURCE,
            // retained): an entry that only passed messages on (the application's procedure
            // sits on top of ours, NF-5) becomes the watch again where it is, and
            // GWLP_WNDPROC is not changed.
            e.devices.retain(|d| !Arc::ptr_eq(d, focus));
            e.devices.push(focus.clone());
            e.passing = false;
            return;
        }
        if now == watch_proc() {
            // our procedure without an entry: nothing to pass on to, so no watch
            return;
        }
        // listed before the procedure changes: a message that arrives in between finds it
        t.push(Watch {
            window: w,
            thread,
            unicode,
            earlier: now,
            devices: vec![focus.clone()],
            passing: false,
        });
    }
    pin_module();
    // SAFETY: the application's window; a window procedure of the kind the window has.
    let earlier = unsafe { set_proc(window, unicode, watch_proc()) };
    let failed = {
        let mut t = watches();
        match t.iter().position(|e| e.window == w) {
            // the procedure could not be replaced: no watch
            Some(i) if earlier == 0 => Some(t.swap_remove(i)),
            Some(i) => {
                if let Some(e) = t.get_mut(i) {
                    e.earlier = earlier;
                }
                None
            }
            None => None,
        }
    };
    drop(failed);
}

/// Keeps this module loaded for the rest of the process, once: after a watch [`focus_proc`] can
/// stay in an application's chain of procedures (NF-5), and a FreeLibrary must not unmap it
/// ("the module stays loaded until the process is terminated", Microsoft's GetModuleHandleEx
/// page).
fn pin_module() {
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
    };
    static PINNED: OnceLock<()> = OnceLock::new();
    PINNED.get_or_init(|| {
        let mut module = HMODULE::default();
        // SAFETY: plain call; with FROM_ADDRESS the name is an address inside the module.
        let _ = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                windows::core::PCWSTR(watch_proc() as *const u16),
                &mut module,
            )
        };
    });
}

/// The end of `window`'s watch once no device watches it, or when it is destroyed
/// (d3d9-tables-n.md NF-5): the window gets its earlier procedure value back, unless the
/// application has put its own procedure on top meanwhile; then the value is left alone and
/// the entry only passes messages on from now. A `destroyed` window keeps no entry either way.
fn end_watch(window: HWND, destroyed: bool) {
    let w = window.0 as usize;
    let seen = watches()
        .iter()
        .find(|e| e.window == w)
        .map(|e| (e.unicode, e.earlier));
    let Some((unicode, earlier)) = seen else {
        return;
    };
    let ours = current_proc(window, unicode) == watch_proc();
    if ours {
        // the procedure first, the entry second: a message on its way finds one of them
        // SAFETY: the application's window and its own earlier procedure value.
        unsafe { set_proc(window, unicode, earlier) };
    }
    if ours || destroyed {
        let gone = {
            let mut t = watches();
            t.iter()
                .position(|e| e.window == w)
                .map(|i| t.swap_remove(i))
        };
        drop(gone);
    } else {
        let devices = watches().iter_mut().find(|e| e.window == w).map(|e| {
            e.passing = true;
            std::mem::take(&mut e.devices)
        });
        drop(devices);
    }
}

/// The device of `focus` stops watching `window` (d3d9-tables-n.md NF-5; NF-6: the end of one
/// device's watch does not end another's).
fn unhook(window: usize, focus: &Arc<Focus>) {
    let _edit = WATCH_EDIT.lock().unwrap_or_else(|e| e.into_inner());
    prune();
    let last = {
        let mut t = watches();
        let Some(e) = t.iter_mut().find(|e| e.window == window) else {
            return;
        };
        let before = e.devices.len();
        e.devices.retain(|d| !Arc::ptr_eq(d, focus));
        before != e.devices.len() && e.devices.is_empty() && !e.passing
    };
    if last {
        end_watch(HWND(window as *mut c_void), false);
    }
}

/// The fullscreen state of a device's implicit swap chain.
pub(super) struct Fs9 {
    /// d3d9-tables-n.md NL-1 to NL-4, NL-7, NL-8, NF-1 to NF-6.
    pub(super) focus: Arc<Focus>,
    /// What going fullscreen recorded for the device window (FS-2a; None: windowed, or
    /// D3DCREATE_NOWINDOWCHANGES).
    saved: Mutex<Option<Entry>>,
    /// d3d9-tables-n.md NF-1 to NF-6.
    hooked: AtomicUsize,
    /// The fullscreen swap chain a Direct3D 9 Reset gave up ([`Fs9::give_up`]) and the focus
    /// window it watched, until the call goes fullscreen again, leaves or the device is released.
    given: Mutex<Option<(usize, u32, u32, Mode)>>,
    given_focus: AtomicUsize,
    /// d3d9-tables-n.md NL-5a: a Direct3D 9Ex Reset took the swap chain from fullscreen to
    /// windowed, and no Reset has succeeded since.
    pub(super) mode_changed: std::sync::atomic::AtomicBool,
}

/// d3d9-tables-n.md NL-2: whether [`Fs9::apply`] ends NL-2's Direct3D 9Ex exception
/// (`Focus::refit`): fullscreen parameters applied to a swap chain that is fullscreen already
/// (`was_fullscreen`) by a ResetEx (`reset_ex`: the call named a display mode, which a fullscreen
/// ResetEx always does, NR-7a) or, by [`PLAIN_RESET_ENDS_NL_2_EXCEPTION`], by a plain Reset.
fn ends_nl_2_exception(was_fullscreen: bool, reset_ex: bool) -> bool {
    was_fullscreen && (reset_ex || PLAIN_RESET_ENDS_NL_2_EXCEPTION)
}

/// NL-2 at 7e981e9f: a plain Reset on a Direct3D 9Ex device takes the path of a ResetEx given no
/// display mode (NEEDS-SOURCE, retained; a Windows probe, WP-42 step 17, is planned), so it ends
/// the exception as well. The one place that answer lives.
const PLAIN_RESET_ENDS_NL_2_EXCEPTION: bool = true;

impl Fs9 {
    /// `behavior`: the device's D3DCREATE_* flags.
    pub(super) fn new(ex: bool, behavior: u32) -> Self {
        Fs9 {
            focus: Arc::new(Focus {
                ex,
                no_window_changes: behavior & D3DCREATE_NOWINDOWCHANGES as u32 != 0,
                ..Default::default()
            }),
            saved: Mutex::new(None),
            hooked: AtomicUsize::new(0),
            given: Mutex::new(None),
            given_focus: AtomicUsize::new(0),
            mode_changed: Default::default(),
        }
    }

    pub(super) fn state(&self) -> u32 {
        self.focus.state.load(Ordering::SeqCst)
    }

    /// Sets the state unconditionally (d3d9-tables-n.md NR-8).
    pub(super) fn set_state(&self, s: u32) {
        self.focus.state.store(s, Ordering::SeqCst);
    }

    /// Sets the state a Reset that succeeded ends in (d3d9-tables-n.md NR-1 step 8) unless the
    /// device became lost meanwhile: NL-2 acts on a deactivation that arrives after the call's
    /// mode switch (NF-4).
    pub(super) fn settle(&self, s: u32) {
        let st = &self.focus.state;
        let mut cur = st.load(Ordering::SeqCst);
        while cur != STATE_LOST {
            match st.compare_exchange(cur, s, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(now) => cur = now,
            }
        }
    }

    /// NR-1 step 5 of a Direct3D 9 Reset, its fullscreen part (d3d9-tables-n.md NR-1c; WIN):
    /// the fullscreen swap chain is given up before anything is checked. The device window's
    /// style comes back first, while the watch still acts, so that a deactivation the call's
    /// first message brings is NL-2's (NR-1b, NF-1; WIN); the window of a lost device is left
    /// as NL-2 left it (NR-1c (e)), and a window of another thread waits for [`Fs9::leave`]'s
    /// helper. Then the watch ends. True when NL-2 handled a deactivation meanwhile, or one
    /// found the device not operational (NR-1a (2)): the call then fails with
    /// D3DERR_DEVICELOST (NR-1b, NF-4a).
    ///
    /// NF-4 as amended for LIC-N-11 (WIN for a separate focus window; OWN where the device window
    /// is the focus window): the watch still acts while the style comes back, ends before the
    /// display mode comes back, and withholds nothing in this call, so the style messages reach
    /// the application's procedure (NF-3b). A Direct3D 9Ex ResetEx to windowed and the release
    /// of either kind end the watch first ([`Fs9::leave`]; NR-1b).
    pub(super) fn give_up(&self) -> bool {
        let full = *self.focus.full.lock().unwrap_or_else(|e| e.into_inner());
        let Some((window, ..)) = full else {
            return false;
        };
        let before = self.focus.deactivations.load(Ordering::SeqCst);
        self.focus.in_reset.store(true, Ordering::SeqCst);
        let saved = *self.saved.lock().unwrap_or_else(|e| e.into_inner());
        if self.state() != STATE_LOST
            && let Some(e) = saved
            && on_window_thread(HWND(window as *mut c_void))
        {
            // NF-4, NF-3b (LIC-N-11 answered at 56908b97): nothing of it is withheld
            restore_entry(e, self.focus.ex, true, false, false);
        }
        let hooked = self.hooked.swap(0, Ordering::SeqCst);
        if hooked != 0 {
            unhook(hooked, &self.focus);
        }
        // under the mode lock, which the activation handler holds from its mode step to its
        // state step: a handler that saw the swap chain fullscreen has counted by now, and one
        // that comes later finds it given up
        let acted = {
            let _modes = sysmodes::hold();
            let taken = self
                .focus
                .full
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            *self.given.lock().unwrap_or_else(|e| e.into_inner()) = taken;
            self.focus.deactivations.load(Ordering::SeqCst) != before
        };
        self.given_focus.store(hooked, Ordering::SeqCst);
        self.focus.in_reset.store(false, Ordering::SeqCst);
        acted
    }

    /// The fullscreen part of a Direct3D 9 Reset that failed after [`Fs9::give_up`]
    /// (d3d9-tables-n.md NR-1c, NR-5; WIN): the device is not reset, whatever its state was,
    /// and no longer watched. A device that was operational and saw no deactivation leaves
    /// fullscreen as NF-4 says, style, mode, position (NR-1c (e); NEEDS-SOURCE, retained);
    /// with `as_left` (a lost device, or one NL-2 acted on during the call) the display and the
    /// device window stay as NL-2 left them, and the window's restore waits for the next Reset
    /// or the release.
    pub(super) fn failed(&self, as_left: bool) {
        self.set_state(STATE_FAILED);
        if !as_left {
            self.leave();
        }
    }

    /// d3d9-tables-n.md NL-3a (a) (WIN, run 17): the swap chain is fullscreen with no watch,
    /// because its focus window is gone, and its device window is minimized; a Direct3D 9Ex
    /// device's Present is occluded then while the device stays operational (NL-4, NL-5 (c);
    /// com.rs `present_refusal`). Cheap unless that is so: the window is asked last.
    pub(super) fn minimized_unwatched(&self) -> bool {
        self.unwatched()
            // SAFETY: plain call; any value may be passed.
            && self.window().is_some_and(|w| unsafe { IsIconic(w) }.as_bool())
    }

    /// The swap chain is fullscreen with no watch, because a Reset or ResetEx took it fullscreen
    /// again after its focus window was destroyed (NL-3a); CheckDeviceState then answers NL-5 (c)
    /// with S_OK.
    pub(super) fn unwatched(&self) -> bool {
        focus_hook_enabled() && self.hooked.load(Ordering::SeqCst) == 0 && self.window().is_some()
    }

    /// The device window of the fullscreen swap chain (None: windowed).
    pub(super) fn window(&self) -> Option<HWND> {
        self.focus
            .full
            .lock()
            .ok()
            .and_then(|f| f.map(|f| HWND(f.0 as *mut c_void)))
    }

    /// New presentation parameters for the implicit swap chain. Windowed: leaves fullscreen
    /// (d3d9-tables.md section B; d3d9-tables-n.md NF-4's last sentence, NF-5). Fullscreen: the
    /// order of d3d9-tables-n.md NF-4 (NEEDS-SOURCE, retained), with `window` the device window,
    /// `focus_window` the creation call's hFocusWindow and `mode` the display mode ResetEx named
    /// (NR-7a: CreateDeviceEx's is not used).
    pub(super) fn apply(
        &self,
        pp: &D3DPRESENT_PARAMETERS,
        window: HWND,
        focus_window: HWND,
        mode: Option<Mode>,
    ) {
        if pp.Windowed.as_bool() {
            self.leave();
            return;
        }
        let w = window.0 as usize;
        let reset_ex = mode.is_some();
        // NF-4 (4): the back buffer's size, or the mode ResetEx named (NR-7a)
        let mode = mode.unwrap_or(Mode {
            width: pp.BackBufferWidth,
            height: pp.BackBufferHeight,
            bpp: crate::modes::d3d9_depth(pp.BackBufferFormat.0).unwrap_or(32),
            hz: pp.FullScreen_RefreshRateInHz,
        });
        // NF-4 (1): fullscreen on another device window before: that window's restore first;
        // a swap chain a Direct3D 9 Reset gave up in this call counts (NR-1c)
        let given = self.given.lock().unwrap_or_else(|e| e.into_inner()).take();
        let was = (*self.focus.full.lock().unwrap_or_else(|e| e.into_inner())).or(given);
        if was.is_some_and(|(old, ..)| old != w) {
            self.restore_window();
        }
        self.focus.refit.store(
            ends_nl_2_exception(was.is_some(), reset_ex),
            Ordering::SeqCst,
        );
        // fullscreen on the new window from here on: a deactivation that arrives during
        // step 4 is NL-2's (NF-4)
        self.focus
            .window_thread
            .store(owner(window).0, Ordering::SeqCst);
        *self.focus.full.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((w, pp.BackBufferWidth, pp.BackBufferHeight, mode));
        // NL-8: with the switch off nothing is watched and NF-1 to NF-6 do nothing
        let mut new_watch = false;
        // NL-3a (a) (WIN, run 17): with the focus window gone no watch begins and a minimized
        // device window stays minimized
        // NF-1: the focus window is the device window when hFocusWindow was NULL
        let focus = if focus_window.0.is_null() {
            window
        } else {
            focus_window
        };
        let focus_gone = focus_hook_enabled() && owner(focus).0 == 0;
        if focus_gone {
            let old = self.hooked.swap(0, Ordering::SeqCst);
            if old != 0 {
                unhook(old, &self.focus);
            }
            self.given_focus.store(0, Ordering::SeqCst);
        } else if focus_hook_enabled() {
            let f = focus.0 as usize;
            // NF-4 (2): the watch begins, or moves when the focus window is another one now; a
            // Direct3D 9Ex Reset from fullscreen to fullscreen keeps it, and a Direct3D 9 one
            // takes back the watch it gave up (NF-1, NR-1c)
            let old = self.hooked.swap(f, Ordering::SeqCst);
            if old != 0 && old != f {
                unhook(old, &self.focus);
            }
            let retaken = self.given_focus.swap(0, Ordering::SeqCst) == f;
            if !watching(f, &self.focus) {
                self.focus.entering.store(true, Ordering::SeqCst);
                hook(focus, &self.focus);
                new_watch = true;
                // NF-4 (3), NF-2 (NEEDS-SOURCE, retained): a new watch asks for the
                // foreground, also with D3DCREATE_NOWINDOWCHANGES; a refusal by the system is
                // ignored. Not when a Direct3D 9 Reset from fullscreen takes back the watch of
                // the same focus window (NF-2's exception, retained)
                if !retaken {
                    // SAFETY: plain call on the application's window.
                    let _ = unsafe { SetForegroundWindow(focus) };
                }
            } else if self.focus.ex {
                // NF-2 (WIN, x64): a Direct3D 9Ex Reset that ends fullscreen on the focus window
                // it was fullscreen on brings that window to the foreground as well
                // SAFETY: plain call on the application's window.
                let _ = unsafe { SetForegroundWindow(focus) };
            }
        }
        // NR-1a (1) (WIN): from the beginning of a new watch to the mode switch, which takes in
        // the restyling, a WM_ACTIVATEAPP FALSE is neither acted on nor passed on ([`focus_proc`])
        self.focus.entering.store(new_watch, Ordering::SeqCst);
        // NF-4 (5) (WIN, runs 10 to 24; LIC-N-12 and the unit's verify): a Direct3D 9Ex device
        // window that is the watched focus window stays minimized where NL-2 minimized it, at
        // this and every later fullscreen call until something restores it, and also when NL-2
        // acts during this call before the mode step (NF-4a, NEEDS-SOURCE, retained). A separate
        // device window is restored, and so is a Direct3D 9 one (NEEDS-SOURCE, retained)
        let nl_2_focus = self.focus.ex && !focus_gone && focus_hook_enabled() && focus == window;
        self.focus
            .refitting
            .store(nl_2_focus && !new_watch, Ordering::SeqCst);
        // NF-4 (5) before (4) (WIN): section B's restyling and placing; it also restores a
        // device window NL-2 minimized, earlier in the call (NF-4a) or before it
        self.enter_window(pp, window, focus_gone, nl_2_focus);
        #[cfg(test)]
        if let Some(meanwhile) = BEFORE_MODE.with(|b| b.borrow_mut().take()) {
            meanwhile();
        }
        {
            // one unit with the activation handler's mode and state steps
            // ([`Focus::activate`]): either that handler is done, or it runs after this mode step
            let _modes = sysmodes::hold();
            // NF-4 (4); NF-4a (WIN, Direct3D 9Ex): also when NL-2 acted earlier in the call. A
            // Direct3D 9 Reset in which NL-2 acted does not get here (`Fs9::give_up`)
            mode_set(mode);
        }
        self.focus.entering.store(false, Ordering::SeqCst);
        self.focus.refitting.store(false, Ordering::SeqCst);
    }

    /// The device window on going fullscreen (d3d9-tables.md FS-2a, FS-2c, FS-3, FS-5): the
    /// bits of FS-2's masks are recorded and cleared and no bit is added; the window is made
    /// topmost (FS-3, retained), shown (FS-5.2, retained) and placed at (0, 0) with the back
    /// buffer's size (FS-5.3, retained). With D3DCREATE_NOWINDOWCHANGES nothing changes.
    /// A minimized window stays so with `keep_minimized`, and with `nl_2_focus` when NL-2
    /// minimized it (read at the restore step, so a deactivation earlier in the call counts).
    fn enter_window(
        &self,
        pp: &D3DPRESENT_PARAMETERS,
        window: HWND,
        keep_minimized: bool,
        nl_2_focus: bool,
    ) {
        if self.focus.no_window_changes {
            return;
        }
        let w = window.0 as usize;
        let owner = owner(window);
        let _filter = Filter::on(window);
        let pending = take_over(w, owner);
        // SAFETY: plain calls on the app's window.
        unsafe {
            let (style, exstyle) = (
                GetWindowLongW(window, GWL_STYLE),
                GetWindowLongW(window, GWL_EXSTYLE),
            );
            // a restore of this window still with a helper thread counts as done: the words
            // are recorded as it leaves them (FS-2b, then FS-2a)
            let (style, exstyle) =
                pending.map_or((style, exstyle), |(p, _)| p.restored(style, exstyle));
            if let Ok(mut saved) = self.saved.lock() {
                let earlier = match pending {
                    Some((p, ex)) => ex.then_some(p),
                    None => (*saved).filter(|e| e.window == w && e.owner == owner),
                };
                *saved = Some(Entry::new(w, owner, style, exstyle, earlier.as_ref()));
            }
            SetWindowLongW(window, GWL_STYLE, fullscreen_style(style));
            SetWindowLongW(window, GWL_EXSTYLE, fullscreen_exstyle(exstyle));
            // NF-4a (WIN): a device window NL-2 minimized is restored before it is placed
            // (SW_SHOWNOACTIVATE: "Displays a window in its most recent size and position",
            // not activated, Microsoft's ShowWindow page)
            if IsIconic(window).as_bool() {
                if keep_minimized
                    || (nl_2_focus && self.focus.nl_2_minimized.load(Ordering::SeqCst) == w)
                {
                    return;
                }
                let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            }
            let _ = SetWindowPos(
                window,
                Some(HWND_TOPMOST),
                0,
                0,
                pp.BackBufferWidth as i32,
                pp.BackBufferHeight as i32,
                // FS-3a: the device window is not activated
                SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOACTIVATE,
            );
        }
    }

    /// Leaves fullscreen (windowed Reset, device released, a failed Direct3D 9 Reset): the
    /// watch ends, then the window's style, then the registry mode, then the window's position
    /// (d3d9-tables.md FS-2b; d3d9-tables-n.md NF-4's last sentence as amended, WIN; NF-3b: the
    /// application receives the messages of all three). On a thread other than the device
    /// window's, the mode and then the window are restored on a helper thread ([`defer`]).
    pub(super) fn leave(&self) {
        let was = self
            .focus
            .full
            .lock()
            .ok()
            .and_then(|mut f| f.take())
            .or_else(|| self.given.lock().ok().and_then(|mut g| g.take()));
        self.given_focus.store(0, Ordering::SeqCst);
        self.focus.nl_2_minimized.store(0, Ordering::SeqCst);
        let hooked = self.hooked.swap(0, Ordering::SeqCst);
        if hooked != 0 {
            unhook(hooked, &self.focus);
        }
        let Some((window, ..)) = was else {
            return;
        };
        let ex = self.focus.ex;
        let saved = self.saved.lock().ok().and_then(|mut s| s.take());
        let saved = saved.filter(|&e| !hand_over(e, ex));
        if on_window_thread(HWND(window as *mut c_void)) {
            if let Some(e) = saved {
                restore_entry(e, ex, true, false, true);
            }
            mode_restore();
            if let Some(e) = saved {
                restore_entry(e, ex, false, true, true);
            }
        } else {
            defer(true, saved, ex);
        }
    }

    /// The device window on leaving fullscreen ([`restore_entry`]), on a helper thread when
    /// this thread is not the window's ([`defer`]).
    fn restore_window(&self) {
        let Some(e) = self.saved.lock().ok().and_then(|mut s| s.take()) else {
            return;
        };
        if hand_over(e, self.focus.ex) {
            return;
        }
        if on_window_thread(HWND(e.window as *mut c_void)) {
            restore_entry(e, self.focus.ex, true, true, true);
        } else {
            defer(false, Some(e), self.focus.ex);
        }
    }
}

impl Drop for Fs9 {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Whether this thread made `window` (window calls on it then wait for no other thread).
fn on_window_thread(window: HWND) -> bool {
    // SAFETY: plain calls.
    unsafe { GetWindowThreadProcessId(window, None) == GetCurrentThreadId() }
}

/// `window`'s thread and process ((0, 0) when it is gone).
fn owner(window: HWND) -> (u32, u32) {
    let mut process = 0;
    // SAFETY: plain call; out pointer.
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    (thread, process)
}

/// The device window on leaving fullscreen (d3d9-tables.md FS-2b, FS-3): the recorded bits
/// are added to the window's current words, every other change the application made stays,
/// and the window keeps its rectangle. A D3D9 device (`ex` false) leaves it topmost; a
/// D3D9Ex device puts back its topmost state and visibility from before fullscreen (FS-3,
/// retained). Nothing when the handle no longer names the recorded window. `style` makes the
/// first part (the words), `place` the second (frame, z-order, visibility; NF-4's position).
/// `withhold`: NF-3's withholding where the window is still watched (NF-3b); a Direct3D 9 Reset
/// from fullscreen withholds nothing ([`Fs9::give_up`]).
fn restore_entry(e: Entry, ex: bool, style: bool, place: bool, withhold: bool) {
    let window = HWND(e.window as *mut c_void);
    // SAFETY: plain calls on the app's window, which may be gone.
    unsafe {
        if !IsWindow(Some(window)).as_bool() || owner(window) != e.owner {
            return;
        }
        // NF-3b (NEEDS-SOURCE, retained): withheld only where the window is still watched;
        // nothing of a restore handed to another thread is
        let _filter = (withhold && on_window_thread(window)).then(|| Filter::on(window));
        if style {
            let (style, exstyle) = e.restored(
                GetWindowLongW(window, GWL_STYLE),
                GetWindowLongW(window, GWL_EXSTYLE),
            );
            SetWindowLongW(window, GWL_STYLE, style);
            SetWindowLongW(window, GWL_EXSTYLE, exstyle);
        }
        if !place {
            return;
        }
        // FS-3a: the device window is not activated
        let keep = SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let _ = if ex {
            let after = if e.topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            let shown = if e.visible {
                SWP_SHOWWINDOW
            } else {
                SWP_HIDEWINDOW
            };
            SetWindowPos(window, Some(after), 0, 0, 0, 0, keep | shown)
        } else {
            SetWindowPos(window, None, 0, 0, 0, 0, keep | SWP_NOZORDER)
        };
    }
}

/// A window restore handed to a helper thread ([`defer`]).
#[derive(Clone, Copy)]
struct Deferred {
    id: u64,
    /// The record the helper restores, and whether its device is a D3D9Ex one.
    entry: Entry,
    ex: bool,
    /// The helper thread has started the window calls.
    running: bool,
    /// A device went fullscreen on the window while they ran: the helper clears the bits
    /// again after them.
    taken: bool,
    /// That device's own restore, handed over when it left fullscreen while the calls still
    /// ran: the helper does it last.
    after: Option<(Entry, bool)>,
}

/// Window restores handed to helper threads and not finished. A device going fullscreen on
/// such a window takes its restore over ([`take_over`]) and, leaving again before the helper is
/// done, hands its own restore to it ([`hand_over`]), so the window ends as the synchronous
/// order (FS-2b, FS-2a, FS-2b) leaves it, whichever thread gets there first.
static DEFERRED: Mutex<Vec<Deferred>> = Mutex::new(Vec::new());
static DEFERRALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Leaving fullscreen from a thread the window's thread may be waiting for: ChangeDisplaySettings
/// broadcasts WM_DISPLAYCHANGE (2 s per blocked window) and the window calls wait for the
/// window's thread, so both go to a helper thread: the registry mode when `mode` (skipped when a
/// mode was set meanwhile), then `entry`'s window.
fn defer(mode: bool, entry: Option<Entry>, ex: bool) {
    let id = DEFERRALS.fetch_add(1, Ordering::SeqCst);
    if let Some(entry) = entry
        && let Ok(mut d) = DEFERRED.lock()
    {
        d.push(Deferred {
            id,
            entry,
            ex,
            running: false,
            taken: false,
            after: None,
        });
    }
    let mode_job = mode.then(sysmodes::deferred_restore);
    let job = Box::new(move || {
        if let Some(m) = mode_job {
            m();
        }
        run_deferred(id);
    });
    if !crate::com::spawn_pinned("vmmate-d3d9-restore", job) {
        // no thread: the mode here as before; the window stays as it is rather than wait
        if mode {
            sysmodes::restore();
        }
        if let Ok(mut d) = DEFERRED.lock() {
            d.retain(|e| e.id != id);
        }
    }
}

/// The helper thread's window part of [`defer`] for restore `id`: the restore; the bits cleared
/// again when a device took it over meanwhile; then, while such a device handed its own restore
/// back, that restore the same way.
fn run_deferred(id: u64) {
    let started = DEFERRED.lock().ok().and_then(|mut d| {
        d.iter_mut().find(|e| e.id == id).map(|e| {
            e.running = true;
            (e.entry, e.ex)
        })
    });
    // None: a fullscreen entry on the window took it over before it started
    let Some(mut cur) = started else {
        return;
    };
    loop {
        restore_entry(cur.0, cur.1, true, true, true);
        let taken = DEFERRED
            .lock()
            .ok()
            .is_some_and(|d| d.iter().any(|e| e.id == id && e.taken));
        if taken {
            clear_again(cur.0);
        }
        let Ok(mut d) = DEFERRED.lock() else {
            return;
        };
        let Some(i) = d.iter().position(|e| e.id == id) else {
            return;
        };
        let next = d.get_mut(i).and_then(|e| {
            let (entry, ex) = e.after.take()?;
            e.entry = entry;
            e.ex = ex;
            e.taken = false;
            Some((entry, ex))
        });
        match next {
            Some(n) => cur = n,
            None => {
                d.swap_remove(i);
                return;
            }
        }
    }
}

/// For a device going fullscreen on `window` (made by `owner`): a restore of it that a helper thread
/// has not finished, with its D3D9Ex flag. One not started is removed (the helper then skips
/// it); one running is marked, and its helper clears the bits again after its calls; a restore
/// handed back to a running helper ([`hand_over`]) is taken back from it.
fn take_over(window: usize, owner: (u32, u32)) -> Option<(Entry, bool)> {
    let mut d = DEFERRED.lock().ok()?;
    let i = d.iter().position(|e| {
        e.entry.window == window && e.entry.owner == owner && (!e.taken || e.after.is_some())
    })?;
    let e = d.get_mut(i)?;
    if !e.running {
        let e = d.swap_remove(i);
        return Some((e.entry, e.ex));
    }
    if let Some(after) = e.after.take() {
        return Some(after);
    }
    e.taken = true;
    Some((e.entry, e.ex))
}

/// A device that took a running restore over leaves fullscreen while its helper still runs:
/// the helper gets `entry` to restore after its own calls. False when no helper took it (the
/// caller restores).
fn hand_over(entry: Entry, ex: bool) -> bool {
    let Ok(mut d) = DEFERRED.lock() else {
        return false;
    };
    let Some(e) = d.iter_mut().find(|e| {
        e.taken
            && e.after.is_none()
            && e.entry.window == entry.window
            && e.entry.owner == entry.owner
    }) else {
        return false;
    };
    e.after = Some((entry, ex));
    true
}

/// A helper thread's restore ran while a device went fullscreen on the window: the words as
/// that entry leaves them (FS-2a: the mask's bits cleared; topmost and shown, FS-3, FS-5.2).
fn clear_again(e: Entry) {
    let window = HWND(e.window as *mut c_void);
    // SAFETY: plain calls on the app's window, which may be gone.
    unsafe {
        if !IsWindow(Some(window)).as_bool() || owner(window) != e.owner {
            return;
        }
        let _filter = Filter::on(window);
        SetWindowLongW(
            window,
            GWL_STYLE,
            fullscreen_style(GetWindowLongW(window, GWL_STYLE)),
        );
        SetWindowLongW(
            window,
            GWL_EXSTYLE,
            fullscreen_exstyle(GetWindowLongW(window, GWL_EXSTYLE)),
        );
        let _ = SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            // FS-3a: the device window is not activated
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_NOACTIVATE,
        );
    }
}

#[cfg(test)]
#[path = "fullscreen9_focus_tests.rs"]
mod focus_tests;

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "system" fn test_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        // SAFETY: default handling.
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    fn current() -> (u32, u32) {
        let m = sysmodes::current();
        (m.width, m.height)
    }

    /// A fullscreen D3D9Ex device: d3d9-tables.md section B and d3d9-tables-n.md NL-1 to NL-4,
    /// NL-7, NL-8, NF-1 to NF-6 (run under Wine: scripts/d3d-wine-tests.py).
    #[test]
    fn d3d9_fullscreen_device_mode_and_focus_window() {
        if !crate::com::executor_or_skip("d3d9_fullscreen_device_mode_and_focus_window") {
            return;
        }
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
            WNDCLASSW,
        };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(test_proc),
            lpszClassName: windows::core::w!("vmmate_d3d9_fs_test"),
            ..Default::default()
        };
        // SAFETY: a static class description; plain window creation.
        let h = unsafe {
            RegisterClassW(&wc);
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("vmmate_d3d9_fs_test"),
                windows::core::w!("fs9"),
                WINDOW_STYLE(0x00CF_0000 | 0x1000_0000),
                0,
                0,
                320,
                240,
                None,
                None,
                None,
                None,
            )
        }
        .expect("window");
        let before = current();
        let mut d3d = std::ptr::null_mut();
        // SAFETY: out pointer.
        let hr = unsafe { super::super::Direct3DCreate9Ex(32, &mut d3d) };
        assert!(hr.is_ok());
        // SAFETY: the reference Direct3DCreate9Ex returned.
        let d3d = unsafe { IDirect3D9Ex::from_raw(d3d) };
        let mut pp = D3DPRESENT_PARAMETERS {
            BackBufferWidth: 640,
            BackBufferHeight: 480,
            BackBufferFormat: D3DFORMAT(22),
            BackBufferCount: 1,
            SwapEffect: D3DSWAPEFFECT(1),
            hDeviceWindow: h,
            Windowed: false.into(),
            ..Default::default()
        };
        let mut mode = D3DDISPLAYMODEEX {
            Size: std::mem::size_of::<D3DDISPLAYMODEEX>() as u32,
            Width: 640,
            Height: 480,
            RefreshRate: 0,
            Format: D3DFORMAT(22),
            ScanLineOrdering: D3DSCANLINEORDERING(0),
        };
        let mut dev = None;
        // SAFETY: plain COM call.
        unsafe { d3d.CreateDeviceEx(0, D3DDEVTYPE(1), h, 0x40, &mut pp, &mut mode, &mut dev) }
            .unwrap();
        let dev = dev.unwrap();
        assert_eq!(current(), (640, 480), "fullscreen: the back buffer's mode");
        assert_ne!(
            current_proc(h, true),
            test_proc as *const () as isize,
            "focus window wrapped"
        );
        // SAFETY: plain COM call.
        let ex = unsafe { dev.CheckDeviceState(h) };
        assert!(ex.is_ok(), "{ex:?}");
        drop(dev);
        assert_eq!(current(), before, "released: the registry mode again");
        assert_eq!(
            current_proc(h, true),
            test_proc as *const () as isize,
            "focus window procedure restored"
        );
        // SAFETY: our window.
        unsafe { DestroyWindow(h) }.unwrap();
    }
}
