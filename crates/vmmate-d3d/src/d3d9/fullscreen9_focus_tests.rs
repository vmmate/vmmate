//! The watch on the focus window and the device states through `Fs9` alone, without a device
//! (docs/specs/d3d9-tables-n.md NF-T1 to NF-T9 and the state half of NL-T1 to NL-T8 and of
//! NR-T9; the halves that need TestCooperativeLevel, Present and Reset are in n_tests.rs). The window
//! tests need a display but no GPU executor: where no window can be made (Wine without a
//! display driver, the Linux pregate) they skip; the tests of the plain functions run
//! everywhere.

use super::*;
use std::cell::RefCell;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExA, CreateWindowExW, DestroyWindow, GUITHREADINFO, GetForegroundWindow,
    GetGUIThreadInfo, GetWindowRect, IsIconic, RegisterClassA, RegisterClassW, SW_MINIMIZE,
    SendMessageW, SetWindowTextA, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_SETTEXT,
    WM_SIZE, WM_STYLECHANGED, WM_WINDOWPOSCHANGED, WNDCLASSA, WNDCLASSW,
};

/// WS_OVERLAPPEDWINDOW | WS_VISIBLE.
const STYLE: u32 = 0x10CF_0000;
const NOWINDOWCHANGES: u32 = 0x800;
/// What the application's procedure answers for WM_APP + 1.
const ANSWER: isize = 0x5150;

thread_local! {
    /// Every message the application's procedures received: window, message, wParam, lParam.
    static SEEN: RefCell<Vec<(usize, u32, usize, isize)>> = const { RefCell::new(Vec::new()) };
    /// The same for the application's subclass of NF-T4.
    static SUB_SEEN: RefCell<Vec<(usize, u32, usize, isize)>> = const { RefCell::new(Vec::new()) };
    /// The procedure value the subclass passes on to.
    static SUB_NEXT: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    /// NL-T9's device window (0: none): what the application's procedure finds at each
    /// WM_ACTIVATEAPP it receives, as (wParam, IsIconic of that window, its rectangle).
    static PROBE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PROBED: RefCell<Vec<(usize, bool, [i32; 4])>> = const { RefCell::new(Vec::new()) };
    /// For each WM_ACTIVATEAPP the application's procedure received: whether Direct3D was
    /// changing that window then (NF-3).
    static CHANGING_AT: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
    /// The subclass keeps WM_NCDESTROY to itself (review of 4bb4856c, LOW-2).
    static SUB_KEEPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The text bytes of the last WM_SETTEXT the ANSI procedure received.
    static TEXT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// NR-T9's device window and focus window: the first message the device window receives
    /// sends WM_ACTIVATEAPP FALSE to the focus window, once ((0, 0): not armed).
    static TRIGGER: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    /// For each WM_ACTIVATEAPP the application's procedure received: how many mode steps had
    /// been taken then (NL-T13).
    static STEPS_AT: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    /// Run once by the application's procedure at the next WM_ACTIVATEAPP FALSE it receives.
    static ON_DEACTIVATE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn app_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    SEEN.with(|s| s.borrow_mut().push((h.0 as usize, m, w.0, l.0)));
    let (device, focus) = TRIGGER.with(std::cell::Cell::get);
    if device != 0 && device == h.0 as usize {
        TRIGGER.with(|t| t.set((0, 0)));
        activate_app(HWND(focus as *mut c_void), false);
    }
    if m == WM_ACTIVATEAPP {
        CHANGING_AT.with(|c| c.borrow_mut().push(filtered(h.0 as usize)));
        let steps = MODE_STEPS.with(|s| s.borrow().len());
        STEPS_AT.with(|s| s.borrow_mut().push(steps));
        if w.0 == 0
            && let Some(then) = ON_DEACTIVATE.with(|d| d.borrow_mut().take())
        {
            then();
        }
    }
    let probe = PROBE.with(std::cell::Cell::get);
    if m == WM_ACTIVATEAPP && probe != 0 {
        let device = HWND(probe as *mut c_void);
        PROBED.with(|p| p.borrow_mut().push((w.0, iconic(device), rect(device))));
    }
    if m == WM_APP + 1 {
        return LRESULT(ANSWER);
    }
    // SAFETY: default handling.
    unsafe { DefWindowProcW(h, m, w, l) }
}

unsafe extern "system" fn app_proc_a(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    SEEN.with(|s| s.borrow_mut().push((h.0 as usize, m, w.0, l.0)));
    if m == WM_SETTEXT && l.0 != 0 {
        // SAFETY: WM_SETTEXT's lParam is a NUL-terminated string; read as bytes, a UTF-16
        // string of ASCII text ends after its first character.
        let text = unsafe { std::ffi::CStr::from_ptr(l.0 as *const std::ffi::c_char) };
        TEXT.with(|t| *t.borrow_mut() = text.to_bytes().to_vec());
    }
    // SAFETY: default handling.
    unsafe { DefWindowProcA(h, m, w, l) }
}

unsafe extern "system" fn sub_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    SUB_SEEN.with(|s| s.borrow_mut().push((h.0 as usize, m, w.0, l.0)));
    // SAFETY: default handling; then the procedure value this subclass replaced.
    unsafe {
        if m == WM_NCDESTROY && SUB_KEEPS.with(std::cell::Cell::get) {
            return DefWindowProcW(h, m, w, l);
        }
        CallWindowProcW(
            std::mem::transmute::<isize, WNDPROC>(SUB_NEXT.with(std::cell::Cell::get)),
            h,
            m,
            w,
            l,
        )
    }
}

/// A visible top-level Unicode window with [`app_proc`]; None where windows cannot be made.
fn window() -> Option<HWND> {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(app_proc),
            lpszClassName: windows::core::w!("vmmate_d3d9_focus_w"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain window creation; the class is registered above.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows::core::w!("vmmate_d3d9_focus_w"),
            windows::core::w!("focus"),
            WINDOW_STYLE(STYLE),
            100,
            80,
            400,
            300,
            None,
            None,
            None,
            None,
        )
    }
    .ok()
}

/// The same as an ANSI window with [`app_proc_a`].
fn window_a() -> Option<HWND> {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSA {
            lpfnWndProc: Some(app_proc_a),
            lpszClassName: windows::core::s!("vmmate_d3d9_focus_a"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassA(&wc) };
    });
    // SAFETY: plain window creation; the class is registered above.
    unsafe {
        CreateWindowExA(
            WINDOW_EX_STYLE(0),
            windows::core::s!("vmmate_d3d9_focus_a"),
            windows::core::s!("focus"),
            WINDOW_STYLE(STYLE),
            100,
            80,
            400,
            300,
            None,
            None,
            None,
            None,
        )
    }
    .ok()
}

/// Whether this process can make windows; prints the skip line when it cannot.
fn windows_or_skip(test: &str) -> bool {
    let Some(h) = window() else {
        eprintln!("{test}: skipped: no display (CreateWindowExW failed)");
        return false;
    };
    destroy(h);
    true
}

fn destroy(h: HWND) {
    // SAFETY: our window.
    unsafe { DestroyWindow(h) }.unwrap();
}

fn fullscreen(width: u32, height: u32) -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        BackBufferWidth: width,
        BackBufferHeight: height,
        BackBufferFormat: D3DFORMAT(22),
        Windowed: false.into(),
        ..Default::default()
    }
}

fn windowed() -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        Windowed: true.into(),
        ..Default::default()
    }
}

const NONE: HWND = HWND(std::ptr::null_mut());

fn activate_app(h: HWND, active: bool) {
    // SAFETY: plain call on our window.
    unsafe {
        SendMessageW(
            h,
            WM_ACTIVATEAPP,
            Some(WPARAM(active as usize)),
            Some(LPARAM(0)),
        )
    };
}

fn iconic(h: HWND) -> bool {
    // SAFETY: plain call on our window.
    unsafe { IsIconic(h) }.as_bool()
}

/// This thread's active window.
fn active_window() -> HWND {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: plain call with a sized structure.
    unsafe { GetGUIThreadInfo(GetCurrentThreadId(), &mut info) }.unwrap();
    info.hwndActive
}

/// Whether ShowWindow with SW_MINIMIZE takes activation from a window in this session (it
/// "activates the next top-level window in the Z order", Microsoft's ShowWindow page; a
/// session without a window manager may leave the minimized window active). Tried on a
/// window of its own, so another top-level window must exist.
fn minimize_hands_activation_on() -> bool {
    let c = window().unwrap();
    // SAFETY: plain calls on our window.
    unsafe {
        let _ = SetForegroundWindow(c);
        let _ = ShowWindow(c, SW_MINIMIZE);
    }
    let handed = active_window() != c;
    destroy(c);
    handed
}

/// A mode's width, height and colour depth: what NL-2b compares (the registry's refresh rate
/// can be 0, the driver's default).
fn depth_mode(m: Mode) -> (u32, u32, u32) {
    (m.width, m.height, m.bpp)
}

fn rect(h: HWND) -> [i32; 4] {
    let mut r = RECT::default();
    // SAFETY: plain call on our window.
    unsafe { GetWindowRect(h, &mut r) }.unwrap();
    [r.left, r.top, r.right, r.bottom]
}

/// Answers the messages other threads send to this thread's windows until `done`, for at most
/// `secs` seconds; whether it was done.
fn pump_until(done: impl Fn() -> bool, secs: u64) -> bool {
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::{MSG, PM_NOREMOVE, PeekMessageW};
    let until = Instant::now() + Duration::from_secs(secs);
    while !done() {
        if Instant::now() > until {
            return false;
        }
        let mut msg = MSG::default();
        // SAFETY: plain call; with PM_NOREMOVE it only answers the messages sent to us.
        let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Whether no restore of a device window is left with a helper thread ([`defer`]).
fn restores_done() -> bool {
    DEFERRED.lock().is_ok_and(|d| d.is_empty())
}

fn seen() -> Vec<(usize, u32, usize, isize)> {
    SEEN.with(|s| s.borrow().clone())
}

fn forget() {
    SEEN.with(|s| s.borrow_mut().clear());
    SUB_SEEN.with(|s| s.borrow_mut().clear());
}

fn watched(h: HWND) -> bool {
    watches().iter().any(|e| e.window == h.0 as usize)
}

/// NF-3 on the count alone: a window is being changed while at least one change of it is
/// alive, and changes of one window nest.
#[test]
fn nf_3_changes_nest_per_window() {
    let (a, b) = (HWND(0x7001 as *mut c_void), 0x7002usize);
    assert!(!filtered(a.0 as usize));
    let one = Filter::on(a);
    let two = Filter::on(a);
    assert!(filtered(a.0 as usize) && !filtered(b));
    drop(one);
    assert!(
        filtered(a.0 as usize),
        "the second change is still in progress"
    );
    drop(two);
    assert!(!filtered(a.0 as usize));
}

/// NL-1, NR-1 step 8, NR-1c, NR-2, NR-5 and NR-8 on the state word: a device starts
/// operational; every failed Direct3D 9 Reset leaves it not reset, also a lost one; the state
/// a Reset that succeeded ends in leaves a device lost that NL-2 made so after the call's mode
/// switch (NF-4); a Direct3D 9Ex Reset sets it without condition; an activation change does
/// nothing to a device whose implicit swap chain is windowed (NL-6).
#[test]
fn nl_1_states_without_a_window() {
    let fs = Fs9::new(false, 0);
    assert_eq!(fs.state(), STATE_OK, "NL-1: starts operational");
    let _ = fs.focus.activate(false, NONE);
    let _ = fs.focus.activate(true, NONE);
    assert_eq!(
        fs.state(),
        STATE_OK,
        "NL-6: windowed, not lost by activation"
    );
    assert!(!fs.give_up(), "nothing to give up while windowed");
    fs.failed(false);
    assert_eq!(fs.state(), STATE_FAILED, "NR-1c, NR-5: a failed Reset");
    let _ = fs.focus.activate(false, NONE);
    assert_eq!(fs.state(), STATE_FAILED);
    fs.settle(STATE_OK);
    assert_eq!(fs.state(), STATE_OK, "NR-1 step 8 after a failed Reset");
    fs.set_state(STATE_LOST);
    fs.failed(true);
    assert_eq!(fs.state(), STATE_FAILED, "NR-2: not reset, not lost");
    fs.set_state(STATE_LOST);
    fs.settle(STATE_OK);
    assert_eq!(
        fs.state(),
        STATE_LOST,
        "lost after the call's mode switch (NF-4)"
    );
    fs.set_state(STATE_OK);
    assert_eq!(fs.state(), STATE_OK, "NR-8: without condition");
    assert!(fs.window().is_none());
}

/// NF-T1 (NF-1, NF-5): a fullscreen device's focus window has another GWLP_WNDPROC value than
/// before; a Reset from fullscreen to fullscreen keeps the watch; going windowed and the
/// release put the value from before back.
#[test]
fn nf_t1_watch_shows_in_wndproc_and_ends() {
    if !windows_or_skip("nf_t1_watch_shows_in_wndproc_and_ends") {
        return;
    }
    let h = window().unwrap();
    let app = current_proc(h, true);
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert_ne!(current_proc(h, true), app, "watched: not the application's");
    assert_eq!(fs.window(), Some(h));
    let ours = current_proc(h, true);
    fs.apply(&fullscreen(800, 600), h, NONE, None);
    assert_eq!(
        current_proc(h, true),
        ours,
        "fullscreen to fullscreen keeps it"
    );
    assert_eq!(
        watches()
            .iter()
            .filter(|e| e.window == h.0 as usize)
            .count(),
        1
    );
    fs.apply(&windowed(), h, NONE, None);
    assert_eq!(
        current_proc(h, true),
        app,
        "windowed: the value from before"
    );
    assert!(!watched(h) && fs.window().is_none());
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert_eq!(current_proc(h, true), ours);
    drop(fs);
    assert_eq!(
        current_proc(h, true),
        app,
        "released: the value from before"
    );
    assert!(!watched(h));
    destroy(h);
}

/// NF-T2 (NF-1): a user message sent while fullscreen reaches the application's procedure with
/// the same parameters, and its result comes back.
#[test]
fn nf_t2_messages_reach_the_application() {
    if !windows_or_skip("nf_t2_messages_reach_the_application") {
        return;
    }
    let h = window().unwrap();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    forget();
    // SAFETY: plain call on our window.
    let r = unsafe { SendMessageW(h, WM_APP + 1, Some(WPARAM(7)), Some(LPARAM(9))) };
    assert_eq!(r.0, ANSWER);
    assert_eq!(seen(), vec![(h.0 as usize, WM_APP + 1, 7, 9)]);
    drop(fs);
    destroy(h);
}

/// NF-T3 (NF-3, NL-2): with the device window as focus window, the application's procedure
/// sees the WM_ACTIVATEAPP but no WM_SIZE and no WM_WINDOWPOSCHANGED before that SendMessageW
/// returns, and no WM_STYLECHANGED while section B restyles the window; with a separate focus
/// window the device window's procedure sees the minimize.
#[test]
fn nf_t3_withheld_while_direct3d_changes_the_window() {
    if !windows_or_skip("nf_t3_withheld_while_direct3d_changes_the_window") {
        return;
    }
    let of = |h: HWND, m: u32| {
        seen()
            .iter()
            .filter(|s| s.0 == h.0 as usize && s.1 == m)
            .count()
    };
    let h = window().unwrap();
    let fs = Fs9::new(false, 0);
    forget();
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert_eq!(
        of(h, WM_STYLECHANGED),
        0,
        "section B's restyling is withheld"
    );
    forget();
    activate_app(h, false);
    assert_eq!(of(h, WM_ACTIVATEAPP), 1, "the message itself goes on");
    assert_eq!(
        of(h, WM_SIZE) + of(h, WM_WINDOWPOSCHANGED),
        0,
        "{:x?}",
        seen()
    );
    assert!(iconic(h), "NL-2 (3)");
    // NL-3 (5): a TRUE at the minimized focus window would be swallowed; one that arrives once
    // the application has restored it is NL-3's (retained)
    // SAFETY: plain call on our window.
    let _ = unsafe { ShowWindow(h, SW_SHOWNOACTIVATE) };
    forget();
    activate_app(h, true);
    assert_eq!(of(h, WM_ACTIVATEAPP), 1);
    assert_eq!(
        of(h, WM_SIZE) + of(h, WM_WINDOWPOSCHANGED),
        0,
        "{:x?}",
        seen()
    );
    drop(fs);
    destroy(h);

    let (focus, dev) = (window().unwrap(), window().unwrap());
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    assert!(watched(focus) && !watched(dev));
    forget();
    activate_app(focus, false);
    assert_eq!(of(focus, WM_ACTIVATEAPP), 1);
    assert!(iconic(dev));
    assert!(
        of(dev, WM_SIZE) + of(dev, WM_WINDOWPOSCHANGED) > 0,
        "nothing is withheld from a device window that is not the watched window: {:x?}",
        seen()
    );
    drop(fs);
    destroy(dev);
    destroy(focus);
}

/// NF-T4 (NF-5): an application subclass installed while fullscreen survives the release, and
/// messages still reach both the subclass and the original procedure. Then NF-5a for another
/// device: one that watches the window again uses the procedure still in the chain.
#[test]
fn nf_t4_application_subclass_survives_release() {
    if !windows_or_skip("nf_t4_application_subclass_survives_release") {
        return;
    }
    let h = window().unwrap();
    let app = current_proc(h, true);
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    let sub = sub_proc as *const () as isize;
    // SAFETY: our window and a window procedure.
    SUB_NEXT.with(|n| n.set(unsafe { set_proc(h, true, sub) }));
    assert_ne!(SUB_NEXT.with(std::cell::Cell::get), app);
    drop(fs);
    assert_eq!(
        current_proc(h, true),
        sub,
        "the application's value is left alone"
    );
    forget();
    // SAFETY: plain call on our window.
    let r = unsafe { SendMessageW(h, WM_APP + 1, Some(WPARAM(1)), Some(LPARAM(2))) };
    assert_eq!(r.0, ANSWER);
    let want = vec![(h.0 as usize, WM_APP + 1, 1, 2)];
    assert_eq!(SUB_SEEN.with(|s| s.borrow().clone()), want, "the subclass");
    assert_eq!(seen(), want, "the original procedure");
    // activation changes are only passed on now
    let fs = Fs9::new(false, 0);
    activate_app(h, false);
    assert!(!iconic(h));
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert_eq!(current_proc(h, true), sub, "not replaced a second time");
    activate_app(h, false);
    assert_eq!(fs.state(), STATE_LOST, "the watch works again underneath");
    drop(fs);
    assert_eq!(current_proc(h, true), sub);
    forget();
    destroy(h);
    assert!(
        seen().iter().any(|s| s.1 == WM_NCDESTROY),
        "passed on to the end"
    );
}

/// NF-T5 (NF-5): destroying the focus window while fullscreen leaves no watch; the old
/// procedure received WM_NCDESTROY, and a later device on a new window works.
#[test]
fn nf_t5_destroyed_focus_window_leaves_no_watch() {
    if !windows_or_skip("nf_t5_destroyed_focus_window_leaves_no_watch") {
        return;
    }
    let h = window().unwrap();
    let fs = Fs9::new(true, NOWINDOWCHANGES);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert!(watched(h));
    forget();
    destroy(h);
    assert!(seen().contains(&(h.0 as usize, WM_NCDESTROY, 0, 0)));
    assert!(!watched(h));
    let h2 = window().unwrap();
    let app = current_proc(h2, true);
    let fs2 = Fs9::new(false, 0);
    fs2.apply(&fullscreen(640, 480), h2, NONE, None);
    assert_ne!(current_proc(h2, true), app);
    activate_app(h2, false);
    assert_eq!(fs2.state(), STATE_LOST);
    drop(fs);
    assert!(
        watched(h2),
        "the first device's end leaves the second's watch"
    );
    drop(fs2);
    assert_eq!(current_proc(h2, true), app);
    destroy(h2);
}

/// NF-T6 (NF-1): an ANSI window stays one while watched, and its procedure receives ANSI text.
#[test]
fn nf_t6_ansi_window_keeps_ansi_text() {
    if !windows_or_skip("nf_t6_ansi_window_keeps_ansi_text") {
        return;
    }
    let h = window_a().unwrap();
    let app = current_proc(h, false);
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert_ne!(current_proc(h, false), app);
    // SAFETY: plain calls on our window.
    unsafe {
        assert!(!IsWindowUnicode(h).as_bool(), "still an ANSI window");
        SetWindowTextA(h, windows::core::s!("abc")).unwrap();
    }
    assert_eq!(TEXT.with(|t| t.borrow().clone()), b"abc");
    drop(fs);
    assert_eq!(current_proc(h, false), app);
    destroy(h);
}

/// NF-T7 (NF-2): after going fullscreen the foreground window is the focus window, also when
/// the device window is another one. Skipped when the session grants no foreground change.
#[test]
fn nf_t7_foreground_is_the_focus_window() {
    if !windows_or_skip("nf_t7_foreground_is_the_focus_window") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    // SAFETY: plain calls on our windows.
    let granted = unsafe {
        let _ = SetForegroundWindow(focus);
        let a = GetForegroundWindow() == focus;
        let _ = SetForegroundWindow(dev);
        a && GetForegroundWindow() == dev
    };
    if !granted {
        eprintln!("nf_t7_foreground_is_the_focus_window: skipped: no foreground change granted");
        destroy(dev);
        destroy(focus);
        return;
    }
    let fs = Fs9::new(false, NOWINDOWCHANGES);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    // SAFETY: plain call.
    assert_eq!(
        unsafe { GetForegroundWindow() },
        focus,
        "also with NOWINDOWCHANGES"
    );
    // a Reset from fullscreen to fullscreen on the same focus window asks for nothing
    // SAFETY: plain call on our window.
    let _ = unsafe { SetForegroundWindow(dev) };
    fs.apply(&fullscreen(800, 600), dev, focus, None);
    // SAFETY: plain call.
    assert_eq!(unsafe { GetForegroundWindow() }, dev);
    drop(fs);
    destroy(dev);
    destroy(focus);
}

/// NL-T1, NL-T3 and NL-T12 on the state (NL-2, NL-3 (1), (2) and (6) as amended at e3ded8a7):
/// a Direct3D 9 device with a separate device window is lost after WM_ACTIVATEAPP FALSE, with
/// its device window minimized and the display mode from before, and not reset after TRUE, with
/// the device window restored, activated and placed before the application receives the TRUE
/// and the display still in the mode from before; a second FALSE leaves it not reset.
#[test]
fn nl_t1_nl_t12_direct3d9_lost_then_not_reset() {
    if !windows_or_skip("nl_t1_nl_t12_direct3d9_lost_then_not_reset") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let before = sysmodes::current();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    if sysmodes::can_change() {
        assert_eq!(
            (sysmodes::current().width, sysmodes::current().height),
            (640, 480)
        );
    }
    assert_eq!(rect(dev), [0, 0, 640, 480]);
    activate_app(focus, false);
    assert_eq!(fs.state(), STATE_LOST);
    assert!(iconic(dev), "NL-2 (3)");
    assert!(!iconic(focus));
    assert_eq!(sysmodes::current(), before, "NL-2 (1)");
    mode_steps();
    // SAFETY: plain calls on our window.
    let granted = unsafe { SetForegroundWindow(focus).as_bool() && GetForegroundWindow() == focus };
    forget();
    activate_app(focus, true);
    assert_eq!(fs.state(), STATE_NOT_RESET);
    assert!(!iconic(dev), "NL-3 (1): restored");
    assert_eq!(rect(dev), [0, 0, 640, 480], "NL-3 (1): placed");
    assert_eq!(mode_steps(), Vec::new(), "NL-3 (2): no mode step");
    assert_eq!(
        sysmodes::current(),
        before,
        "NL-3 (2): the mode from before"
    );
    let seen = seen();
    let at = |w: HWND, m: u32| {
        seen.iter().position(|s| {
            s.0 == w.0 as usize && s.1 == m && (m != WM_ACTIVATE || s.2 & 0xffff != 0)
        })
    };
    let app = seen
        .iter()
        .position(|s| s.0 == focus.0 as usize && s.1 == WM_ACTIVATEAPP && s.2 == 1)
        .expect("NL-3 (4): passed on");
    let placed = at(dev, WM_WINDOWPOSCHANGED).expect("NL-3 (1): placed");
    assert!(placed < app, "NL-3 (6): (1) before (4)");
    if granted {
        let activated = at(dev, WM_ACTIVATE).expect("NL-3 (6): WM_ACTIVATE");
        assert!(activated < app, "NL-3 (6): WM_ACTIVATE before (4)");
        assert_eq!(
            active_window(),
            dev,
            "NL-3 (6): the device window is activated"
        );
    } else {
        eprintln!("nl_t1_nl_t12: the system did not grant the foreground; WM_ACTIVATE not checked");
    }
    activate_app(focus, false);
    assert_eq!(fs.state(), STATE_NOT_RESET, "NL-T3");
    activate_app(focus, true);
    assert_eq!(fs.state(), STATE_NOT_RESET);
    // what a successful Reset does (NR-1 step 8)
    fs.settle(STATE_OK);
    assert_eq!(fs.state(), STATE_OK);
    drop(fs);
    assert_eq!(sysmodes::current(), before);
    destroy(dev);
    destroy(focus);
}

/// NL-T2 on the state (NL-3, NL-5 (b), NR-8), with D3DCREATE_NOWINDOWCHANGES as amended at
/// e3ded8a7: a Direct3D 9Ex device is lost and its device window occluded after FALSE, and
/// operational, not occluded and in the fullscreen mode again after TRUE; a Reset while it is
/// lost makes it operational.
#[test]
fn nl_t2_direct3d9ex_lost_then_operational() {
    if !windows_or_skip("nl_t2_direct3d9ex_lost_then_operational") {
        return;
    }
    let h = window().unwrap();
    let occluded = |fs: &Fs9| fs.focus.occluded.load(Ordering::SeqCst);
    let fs = Fs9::new(true, NOWINDOWCHANGES);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert!(!occluded(&fs));
    activate_app(h, false);
    assert_eq!(fs.state(), STATE_LOST);
    assert!(occluded(&fs), "NL-5 (b)");
    assert!(!iconic(h));
    mode_steps();
    activate_app(h, true);
    assert_eq!(fs.state(), STATE_OK);
    assert!(!occluded(&fs), "NL-5 (b): ends with NL-3");
    assert_eq!(
        mode_steps(),
        vec![Some((640, 480))],
        "NL-3 (2): the fullscreen mode again (Direct3D 9Ex)"
    );
    activate_app(h, false);
    assert_eq!(fs.state(), STATE_LOST);
    fs.set_state(STATE_OK);
    assert_eq!(fs.state(), STATE_OK, "NR-8");
    drop(fs);
    destroy(h);
}

/// NL-T11 on the state (NL-3 (5)): where the device window is the focus window, NL-2 minimizes
/// it, and a TRUE at it is then neither acted on nor passed on: the device stays lost, the window
/// minimized and the display in the desktop's mode. Retained for Direct3D 9Ex: the same, and its
/// device window stays occluded.
#[test]
fn nl_t11_true_at_a_minimized_focus_window() {
    if !windows_or_skip("nl_t11_true_at_a_minimized_focus_window") {
        return;
    }
    for ex in [false, true] {
        let h = window().unwrap();
        let fs = Fs9::new(ex, 0);
        fs.apply(&fullscreen(640, 480), h, NONE, None);
        activate_app(h, false);
        assert_eq!(fs.state(), STATE_LOST);
        assert!(iconic(h));
        mode_steps();
        forget();
        activate_app(h, true);
        assert_eq!(fs.state(), STATE_LOST, "NL-3 (5): not acted on (ex {ex})");
        assert!(iconic(h), "NL-3 (5): still minimized");
        assert_eq!(mode_steps(), Vec::new(), "NL-3 (5): no mode step");
        assert!(
            !seen()
                .iter()
                .any(|s| s.0 == h.0 as usize && s.1 == WM_ACTIVATEAPP),
            "NL-3 (5): not passed on"
        );
        assert!(fs.focus.occluded.load(Ordering::SeqCst));
        drop(fs);
        destroy(h);
    }
}

/// NL-T13 on the state (NL-2's Direct3D 9Ex exception, NL-5 (b)): with a separate device window
/// and no Reset since the device went fullscreen, FALSE takes NL-2's four steps, and after the
/// application's procedure has received it the display is in the fullscreen mode again and the
/// device operational, with the device window minimized and occluded. A TRUE then is NL-3. After
/// a ResetEx from fullscreen to fullscreen the exception does not hold (retained).
#[test]
fn nl_t13_direct3d9ex_separate_device_window() {
    if !windows_or_skip("nl_t13_direct3d9ex_separate_device_window") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let occluded = |fs: &Fs9| fs.focus.occluded.load(Ordering::SeqCst);
    let fs = Fs9::new(true, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    mode_steps();
    STEPS_AT.with(|s| s.borrow_mut().clear());
    activate_app(focus, false);
    assert_eq!(fs.state(), STATE_OK, "NL-2: operational again");
    assert!(occluded(&fs), "NL-5 (b)");
    assert!(iconic(dev), "NL-2 (3)");
    assert_eq!(
        mode_steps(),
        vec![None, Some((640, 480))],
        "NL-2 (1), then the fullscreen mode"
    );
    assert_eq!(
        STEPS_AT.with(|s| s.borrow().clone()),
        vec![1],
        "the fullscreen mode comes back after (4)"
    );
    activate_app(focus, true);
    assert_eq!(fs.state(), STATE_OK);
    assert!(!occluded(&fs), "NL-5 (b): ends with NL-3");
    assert!(!iconic(dev), "NL-3 (1)");
    assert_eq!(rect(dev), [0, 0, 640, 480], "NL-3 (1)");
    drop(fs);
    // after a ResetEx from fullscreen to fullscreen NL-2 takes its four steps only (retained),
    // and after a plain Reset as well (our reading, PLAIN_RESET_ENDS_NL_2_EXCEPTION)
    let mode = Mode {
        width: 640,
        height: 480,
        bpp: 32,
        hz: 0,
    };
    for named in [Some(mode), None] {
        let fs = Fs9::new(true, 0);
        fs.apply(&fullscreen(640, 480), dev, focus, Some(mode));
        fs.apply(&fullscreen(640, 480), dev, focus, named);
        fs.set_state(STATE_OK);
        mode_steps();
        activate_app(focus, false);
        let call = if named.is_some() { "ResetEx" } else { "Reset" };
        assert_eq!(fs.state(), STATE_LOST, "after a {call}: all four");
        assert_eq!(
            mode_steps(),
            vec![None],
            "after a {call}: the desktop's mode only"
        );
        drop(fs);
    }
    destroy(dev);
    destroy(focus);
}

/// NL-T4 (NL-7): with D3DCREATE_NOWINDOWCHANGES the states follow NL-T1, the window is watched,
/// and it is neither minimized nor moved.
#[test]
fn nl_t4_no_window_changes() {
    if !windows_or_skip("nl_t4_no_window_changes") {
        return;
    }
    let h = window().unwrap();
    let (app, at) = (current_proc(h, true), rect(h));
    let fs = Fs9::new(false, NOWINDOWCHANGES);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert_ne!(current_proc(h, true), app, "watched as without the flag");
    activate_app(h, false);
    assert_eq!(fs.state(), STATE_LOST);
    assert!(!iconic(h));
    assert_eq!(rect(h), at);
    activate_app(h, true);
    assert_eq!(fs.state(), STATE_NOT_RESET);
    assert_eq!(rect(h), at);
    drop(fs);
    assert_eq!(current_proc(h, true), app);
    destroy(h);
}

/// NL-T5 on the state (NL-6): a device whose implicit swap chain is windowed is not watched
/// and ignores both messages.
#[test]
fn nl_t5_windowed_device_ignores_activation() {
    if !windows_or_skip("nl_t5_windowed_device_ignores_activation") {
        return;
    }
    let h = window().unwrap();
    let app = current_proc(h, true);
    let fs = Fs9::new(false, 0);
    fs.apply(&windowed(), h, NONE, None);
    assert_eq!(current_proc(h, true), app);
    activate_app(h, false);
    assert_eq!(fs.state(), STATE_OK);
    assert!(!iconic(h));
    activate_app(h, true);
    assert_eq!(fs.state(), STATE_OK);
    drop(fs);
    destroy(h);
}

/// NF-6: two devices with one focus window: the procedure is replaced once, the device that
/// began to watch last is the one acted on, and the end of the earlier device's watch does not
/// end the later one's.
#[test]
fn nf_6_two_devices_one_focus_window() {
    if !windows_or_skip("nf_6_two_devices_one_focus_window") {
        return;
    }
    let (focus, dev1, dev2) = (window().unwrap(), window().unwrap(), window().unwrap());
    let app = current_proc(focus, true);
    let (first, second) = (Fs9::new(false, 0), Fs9::new(false, 0));
    first.apply(&fullscreen(640, 480), dev1, focus, None);
    let ours = current_proc(focus, true);
    second.apply(&fullscreen(640, 480), dev2, focus, None);
    assert_eq!(current_proc(focus, true), ours, "replaced once");
    activate_app(focus, false);
    assert_eq!((first.state(), second.state()), (STATE_OK, STATE_LOST));
    assert!(iconic(dev2) && !iconic(dev1));
    drop(first);
    assert_eq!(current_proc(focus, true), ours, "the later watch goes on");
    activate_app(focus, true);
    assert_eq!(second.state(), STATE_NOT_RESET);
    drop(second);
    assert_eq!(current_proc(focus, true), app);
    for h in [dev2, dev1, focus] {
        destroy(h);
    }
}

/// NF-T8 (NF-5a): the application puts a procedure of its own on the focus window while
/// fullscreen; after going windowed and fullscreen again GWLP_WNDPROC is still that procedure,
/// a user message reaches it once and the original procedure once, a WM_ACTIVATEAPP FALSE makes
/// the device lost, the procedure on top also receives what NF-3 withholds below it, and after
/// release both procedures still receive a user message once.
#[test]
fn nf_t8_watching_again_under_an_application_procedure() {
    if !windows_or_skip("nf_t8_watching_again_under_an_application_procedure") {
        return;
    }
    let h = window().unwrap();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    let sub = sub_proc as *const () as isize;
    // SAFETY: our window and a window procedure.
    SUB_NEXT.with(|n| n.set(unsafe { set_proc(h, true, sub) }));
    forget();
    fs.apply(&windowed(), h, NONE, None);
    assert_eq!(current_proc(h, true), sub, "NF-5: left alone");
    let restyled = |v: &[(usize, u32, usize, isize)]| v.iter().any(|s| s.1 == WM_STYLECHANGED);
    assert!(
        SUB_SEEN.with(|s| restyled(&s.borrow())) && !restyled(&seen()),
        "NF-3b (3): the restore's messages reach the procedure on top, not the one below"
    );
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert_eq!(current_proc(h, true), sub, "NF-5a: not changed");
    let once = |wp: usize| {
        forget();
        // SAFETY: plain call on our window.
        let r = unsafe { SendMessageW(h, WM_APP + 1, Some(WPARAM(wp)), Some(LPARAM(4))) };
        assert_eq!(r.0, ANSWER);
        let want = vec![(h.0 as usize, WM_APP + 1, wp, 4)];
        assert_eq!(
            SUB_SEEN.with(|s| s.borrow().clone()),
            want,
            "the application's procedure, once"
        );
        assert_eq!(seen(), want, "the original procedure, once");
    };
    once(3);
    forget();
    activate_app(h, false);
    assert_eq!(fs.state(), STATE_LOST, "NF-5a: the watch works again");
    let moved = |v: &[(usize, u32, usize, isize)]| {
        v.iter()
            .filter(|s| s.1 == WM_SIZE || s.1 == WM_WINDOWPOSCHANGED)
            .count()
    };
    assert_eq!(moved(&seen()), 0, "withheld below the watch (NF-3)");
    assert!(
        SUB_SEEN.with(|s| moved(&s.borrow())) > 0,
        "the procedure on top receives every message first"
    );
    drop(fs);
    assert_eq!(current_proc(h, true), sub, "NF-5 again");
    once(5);
    destroy(h);
}

/// NF-T9 (NF-3b): with the device window as focus window, the application's procedure receives
/// WM_STYLECHANGED and WM_WINDOWPOSCHANGED while the swap chain goes windowed and while the
/// device is released: the watch ends before section B's restore (NF-4).
#[test]
fn nf_t9_restore_messages_reach_the_application() {
    if !windows_or_skip("nf_t9_restore_messages_reach_the_application") {
        return;
    }
    let both = || {
        let of = |m: u32| seen().iter().filter(|s| s.1 == m).count();
        of(WM_STYLECHANGED) > 0 && of(WM_WINDOWPOSCHANGED) > 0
    };
    let h = window().unwrap();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    forget();
    fs.apply(&windowed(), h, NONE, None);
    assert!(both(), "going windowed: {:x?}", seen());
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    forget();
    drop(fs);
    assert!(both(), "release: {:x?}", seen());
    destroy(h);
}

/// NL-T7 (NL-2a, WIN): after WM_ACTIVATEAPP FALSE the device window is minimized and is still
/// the thread's active window; a second FALSE leaves it minimized and the device lost.
#[test]
fn nl_t7_minimized_and_still_active() {
    if !windows_or_skip("nl_t7_minimized_and_still_active") {
        return;
    }
    // the next top-level window in the z-order, to which SW_MINIMIZE would hand activation
    let other = window().unwrap();
    if !minimize_hands_activation_on() {
        eprintln!(
            "nl_t7_minimized_and_still_active: this session's SW_MINIMIZE leaves the window active too"
        );
    }
    let h = window().unwrap();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    // SAFETY: plain call on our window.
    let _ = unsafe { SetForegroundWindow(h) };
    let active = active_window() == h;
    activate_app(h, false);
    assert!(iconic(h), "NL-2a: minimized");
    if active {
        assert_eq!(
            active_window(),
            h,
            "NL-2a: still the thread's active window"
        );
    } else {
        eprintln!("nl_t7_minimized_and_still_active: the window was not active, check skipped");
    }
    assert_eq!(fs.state(), STATE_LOST);
    activate_app(h, false);
    assert!(iconic(h), "asked again: still minimized");
    assert_eq!(fs.state(), STATE_LOST);
    drop(fs);
    destroy(h);
    destroy(other);
}

/// The 32 bpp sizes the display lists other than the desktop's, the largest first.
fn listed_sizes(desktop: (u32, u32, u32)) -> Vec<(u32, u32)> {
    let mut sizes: Vec<(u32, u32)> = sysmodes::all()
        .into_iter()
        .filter(|m| m.bpp == 32 && (m.width, m.height) != (desktop.0, desktop.1))
        .map(|m| (m.width, m.height))
        .collect();
    sizes.sort_by_key(|&(w, h)| std::cmp::Reverse(u64::from(w) * u64::from(h)));
    sizes.dedup();
    sizes
}

/// NL-T8 (NL-2b) on a Direct3D 9 device whose device window is the focus window: the mode
/// requests (the test seam) after WM_ACTIVATEAPP FALSE, after going windowed and after release
/// are the desktop's, and the TRUE asks for none (NL-3 (2), withheld by NL-3 (5) besides). Where
/// modes are changed here and the display lists a second 32 bpp size, that size is the
/// fullscreen one and the display itself is checked as well.
#[test]
fn nl_t8_desktop_mode_after_loss_windowed_and_release() {
    if !windows_or_skip("nl_t8_desktop_mode_after_loss_windowed_and_release") {
        return;
    }
    let desktop = depth_mode(sysmodes::registry());
    let (modes, second) = match (sysmodes::can_change(), listed_sizes(desktop).first()) {
        (true, Some(&s)) => (true, s),
        _ if (desktop.0, desktop.1) == (800, 600) => (false, (640, 480)),
        _ => (false, (800, 600)),
    };
    let now = || depth_mode(sysmodes::current());
    let h = window().unwrap();
    let fs = Fs9::new(false, 0);
    let full = fullscreen(second.0, second.1);
    mode_steps();
    fs.apply(&full, h, NONE, None);
    assert_eq!(mode_steps(), vec![Some(second)], "the fullscreen mode");
    if modes {
        assert_eq!((now().0, now().1), second, "the fullscreen mode");
    }
    activate_app(h, false);
    assert_eq!(mode_steps(), vec![None], "after WM_ACTIVATEAPP FALSE");
    if modes {
        assert_eq!(now(), desktop, "after WM_ACTIVATEAPP FALSE");
    }
    activate_app(h, true);
    assert_eq!(mode_steps(), vec![], "NL-3 (2): no mode for the TRUE");
    fs.apply(&windowed(), h, NONE, None);
    assert_eq!(mode_steps().last(), Some(&None), "after going windowed");
    if modes {
        assert_eq!(now(), desktop, "after going windowed");
    }
    fs.apply(&full, h, NONE, None);
    assert_eq!(mode_steps(), vec![Some(second)], "fullscreen again");
    if modes {
        assert_eq!((now().0, now().1), second, "fullscreen again");
    }
    drop(fs);
    assert_eq!(mode_steps().last(), Some(&None), "after release");
    if modes {
        assert_eq!(now(), desktop, "after release");
    }
    destroy(h);
}

/// NR-T9 on the state (NR-1a (1), WIN): the device window's procedure sends WM_ACTIVATEAPP
/// FALSE to the separate focus window from the first message it receives while the swap chain
/// goes fullscreen from windowed. The message is neither acted on nor passed on: the device
/// stays operational, the display gets the fullscreen mode and the application's focus
/// procedure receives no WM_ACTIVATEAPP FALSE; both kinds of device.
#[test]
fn nr_t9_deactivation_while_going_fullscreen() {
    if !windows_or_skip("nr_t9_deactivation_while_going_fullscreen") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let arm = || TRIGGER.with(|t| t.set((dev.0 as usize, focus.0 as usize)));
    let fired = || TRIGGER.with(std::cell::Cell::get) == (0, 0);
    for ex in [false, true] {
        let fs = Fs9::new(ex, 0);
        fs.apply(&windowed(), dev, focus, None);
        mode_steps();
        forget();
        arm();
        fs.apply(&fullscreen(640, 480), dev, focus, None);
        assert!(
            fired(),
            "the device window received a message during the call"
        );
        assert_eq!(fs.state(), STATE_OK, "not acted on (ex: {ex})");
        assert!(
            !seen()
                .iter()
                .any(|s| s.0 == focus.0 as usize && s.1 == WM_ACTIVATEAPP && s.2 == 0),
            "not passed on (ex: {ex})"
        );
        assert_eq!(mode_steps(), vec![Some((640, 480))]);
        assert!(!iconic(dev));
        activate_app(focus, false);
        assert!(iconic(dev), "after the call NL-2 acts (ex: {ex})");
        // a Direct3D 9Ex device with a separate device window and no Reset since it went
        // fullscreen is operational again after (4) (NL-2, run 17)
        assert_eq!(
            fs.state(),
            if ex { STATE_OK } else { STATE_LOST },
            "after the call NL-2 acts (ex: {ex})"
        );
        drop(fs);
    }
    destroy(dev);
    destroy(focus);
}

/// Review of 97df9e2b, finding 1 (NL-2, NL-3 against a Reset on another thread): the swap
/// chain goes windowed, or to another fullscreen mode, between the mode step and the state step
/// of the activation handler. A device that went windowed is not made lost and its window is
/// not minimized; the display ends in the mode the Reset asked for. Where modes are changed
/// here, the two fullscreen sizes come from the display's own list (two 32 bpp sizes other than
/// the desktop's, the larger first); elsewhere the test seam alone shows the requests.
#[test]
fn activation_interleaved_with_a_reset() {
    if !windows_or_skip("activation_interleaved_with_a_reset") {
        return;
    }
    let meanwhile = |f: Box<dyn FnOnce()>| AFTER_MODE.with(|a| *a.borrow_mut() = Some(f));
    let ran = || AFTER_MODE.with(|a| a.borrow().is_none());
    let desktop = depth_mode(sysmodes::registry());
    let (modes, a, b) = match (sysmodes::can_change(), &listed_sizes(desktop)[..]) {
        (true, [a, .., b]) => (true, *a, *b),
        _ => (false, (640, 480), (800, 600)),
    };
    let h = window().unwrap();
    // WM_ACTIVATEAPP FALSE against a Reset to windowed
    let fs = Arc::new(Fs9::new(false, 0));
    fs.apply(&fullscreen(a.0, a.1), h, NONE, None);
    let other = fs.clone();
    meanwhile(Box::new(move || {
        other.apply(&windowed(), h, NONE, None);
        other.settle(STATE_OK);
    }));
    mode_steps();
    activate_app(h, false);
    assert!(ran());
    assert_eq!(mode_steps().last(), Some(&None), "the desktop's mode");
    assert_eq!(fs.state(), STATE_OK, "windowed: not made lost (NL-6)");
    assert!(!iconic(h), "windowed: not minimized");
    assert!(fs.window().is_none() && !watched(h));
    assert_eq!(depth_mode(sysmodes::current()), desktop);
    drop(fs);
    // WM_ACTIVATEAPP TRUE against a Direct3D 9Ex Reset to windowed; D3DCREATE_NOWINDOWCHANGES,
    // since NL-3 (5) swallows a TRUE at a focus window NL-2 minimized
    let fs = Arc::new(Fs9::new(true, NOWINDOWCHANGES));
    fs.apply(&fullscreen(a.0, a.1), h, NONE, None);
    activate_app(h, false);
    assert_eq!(fs.state(), STATE_LOST);
    let other = fs.clone();
    meanwhile(Box::new(move || {
        other.apply(&windowed(), h, NONE, None);
        other.set_state(STATE_OK);
    }));
    activate_app(h, true);
    assert!(ran());
    assert_eq!(fs.state(), STATE_OK);
    assert_eq!(
        depth_mode(sysmodes::current()),
        desktop,
        "no fullscreen mode without a fullscreen device"
    );
    drop(fs);
    // WM_ACTIVATEAPP TRUE against a Direct3D 9Ex Reset to another fullscreen mode
    let fs = Arc::new(Fs9::new(true, NOWINDOWCHANGES));
    fs.apply(&fullscreen(a.0, a.1), h, NONE, None);
    activate_app(h, false);
    let other = fs.clone();
    meanwhile(Box::new(move || {
        other.apply(&fullscreen(b.0, b.1), h, NONE, None);
        other.set_state(STATE_OK);
    }));
    mode_steps();
    activate_app(h, true);
    assert!(ran());
    assert_eq!(fs.state(), STATE_OK);
    assert_eq!(
        mode_steps().last(),
        Some(&Some(b)),
        "the mode the Reset asked for"
    );
    if modes {
        assert_eq!(
            (sysmodes::current().width, sysmodes::current().height),
            b,
            "the mode the Reset asked for"
        );
    }
    drop(fs);
    assert_eq!(depth_mode(sysmodes::current()), desktop);
    destroy(h);
}

/// NF-1 and NF-4 (1), (2): on a device without a focus window of its own, a Reset that names
/// another device window moves the watch to it, and the earlier device window gets section B's
/// restore.
#[test]
fn nf_1_watch_moves_with_the_device_window() {
    if !windows_or_skip("nf_1_watch_moves_with_the_device_window") {
        return;
    }
    let (a, b) = (window().unwrap(), window().unwrap());
    let (app_a, app_b) = (current_proc(a, true), current_proc(b, true));
    // SAFETY: plain call on our window.
    let style = |h: HWND| unsafe { GetWindowLongW(h, GWL_STYLE) };
    let before = style(a);
    assert_ne!(fullscreen_style(before), before);
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), a, NONE, None);
    assert_ne!(style(a), before, "section B: restyled");
    fs.apply(&fullscreen(640, 480), b, NONE, None);
    assert!(watched(b) && !watched(a), "NF-1: the watch moved");
    assert_eq!(current_proc(a, true), app_a);
    assert_ne!(current_proc(b, true), app_b);
    assert_eq!(fs.window(), Some(b));
    // WS_VISIBLE aside
    assert_eq!(
        (style(a) ^ before) & !0x1000_0000,
        0,
        "NF-4 (1): section B's restore"
    );
    activate_app(a, false);
    assert_eq!(fs.state(), STATE_OK, "the earlier window is not watched");
    activate_app(b, false);
    assert_eq!(fs.state(), STATE_LOST);
    drop(fs);
    assert_eq!(current_proc(b, true), app_b);
    destroy(b);
    destroy(a);
}

/// NF-5 with the application's own procedure on top (review of 97df9e2b, finding 4): the
/// window's destruction leaves no entry, while the watch lasts and after it ended; both
/// procedures receive WM_NCDESTROY.
#[test]
fn nf_5_destroyed_under_an_application_procedure() {
    if !windows_or_skip("nf_5_destroyed_under_an_application_procedure") {
        return;
    }
    let sub = sub_proc as *const () as isize;
    let destroyed = |v: &[(usize, u32, usize, isize)]| v.iter().any(|s| s.1 == WM_NCDESTROY);
    for ended in [false, true] {
        let h = window().unwrap();
        let fs = Fs9::new(false, 0);
        fs.apply(&fullscreen(640, 480), h, NONE, None);
        // SAFETY: our window and a window procedure.
        SUB_NEXT.with(|n| n.set(unsafe { set_proc(h, true, sub) }));
        if ended {
            fs.apply(&windowed(), h, NONE, None);
            assert!(watched(h), "NF-5: the entry passes messages on");
        }
        forget();
        destroy(h);
        assert!(!watched(h), "no entry outlives the window (ended: {ended})");
        assert!(SUB_SEEN.with(|s| destroyed(&s.borrow())) && destroyed(&seen()));
        drop(fs);
    }
}

/// Review of 4bb4856c, LOW-2: an application procedure on top of the watch that keeps
/// WM_NCDESTROY to itself. The entry of the window that is gone is no watch, and it is dropped
/// when a watch next begins or ends: at the device's release while the watch lasted, and at
/// another device's first watch after the watch had ended.
#[test]
fn nf_5_destroyed_where_wm_ncdestroy_is_kept() {
    if !windows_or_skip("nf_5_destroyed_where_wm_ncdestroy_is_kept") {
        return;
    }
    let sub = sub_proc as *const () as isize;
    for ended in [false, true] {
        let h = window().unwrap();
        let fs = Fs9::new(false, 0);
        fs.apply(&fullscreen(640, 480), h, NONE, None);
        // SAFETY: our window and a window procedure.
        SUB_NEXT.with(|n| n.set(unsafe { set_proc(h, true, sub) }));
        if ended {
            fs.apply(&windowed(), h, NONE, None);
        }
        forget();
        SUB_KEEPS.with(|k| k.set(true));
        destroy(h);
        SUB_KEEPS.with(|k| k.set(false));
        assert!(
            !seen().iter().any(|s| s.1 == WM_NCDESTROY) && watched(h),
            "the message reached neither the watch nor the procedure below it"
        );
        assert!(
            !watching(h.0 as usize, &fs.focus),
            "no watch of a window that is gone"
        );
        if !ended {
            drop(fs);
            assert!(!watched(h), "dropped at the release");
            continue;
        }
        drop(fs);
        let next = window().unwrap();
        if next == h {
            eprintln!("nf_5_destroyed_where_wm_ncdestroy_is_kept: the handle was reused at once");
        } else {
            let other = Fs9::new(false, 0);
            other.apply(&fullscreen(640, 480), next, NONE, None);
            assert!(!watched(h), "dropped when a watch next begins");
            drop(other);
        }
        destroy(next);
        // whatever the reused handle left behind
        let _edit = WATCH_EDIT.lock().unwrap_or_else(|e| e.into_inner());
        watches().retain(|e| e.window != h.0 as usize);
    }
}

/// The mode steps this thread asked for since the last call, as (width, height), None for the
/// registry mode: the mode the display ends in also where no mode can be changed.
fn mode_steps() -> Vec<Option<(u32, u32)>> {
    MODE_STEPS.with(|s| {
        s.borrow_mut()
            .drain(..)
            .map(|m| m.map(|m| (m.width, m.height)))
            .collect()
    })
}

/// NF-4a (WIN, Direct3D 9Ex): NL-2 handled a deactivation after a ResetEx from fullscreen to
/// another fullscreen size began and before its restyling. The call goes on: the window is
/// restored and placed, the display gets the call's mode, and the device ends operational
/// (NR-8, at step 8). A separate device window, the record's arrangement: a 9Ex device window that
/// is the focus window stays minimized (NF-4 (5) as amended for LIC-N-12), and a ResetEx from
/// fullscreen to fullscreen first, so that NL-2 takes its four steps alone.
#[test]
fn nf_4a_deactivation_during_a_reset_ex() {
    if !windows_or_skip("nf_4a_deactivation_during_a_reset_ex") {
        return;
    }
    let (focus, h) = (window().unwrap(), window().unwrap());
    let fs = Fs9::new(true, 0);
    fs.apply(&fullscreen(640, 480), h, focus, None);
    fs.apply(&fullscreen(640, 480), h, focus, None);
    activate_app(focus, false);
    assert!(iconic(h));
    assert_eq!(fs.state(), STATE_LOST);
    mode_steps();
    fs.apply(&fullscreen(800, 600), h, focus, None);
    assert!(!iconic(h), "(5) restores the window");
    assert_eq!(rect(h), [0, 0, 800, 600], "and places it");
    assert_eq!(mode_steps(), vec![Some((800, 600))], "(4): the call's mode");
    assert!(watched(focus), "the watch is kept (NF-1)");
    fs.set_state(STATE_OK);
    drop(fs);
    destroy(h);
    destroy(focus);
}

/// NF-4 as amended (WIN): going fullscreen, the device window is restyled and placed (5)
/// before the display mode switches (4).
#[test]
fn nf_4_restyled_before_the_mode_switch() {
    if !windows_or_skip("nf_4_restyled_before_the_mode_switch") {
        return;
    }
    let h = window().unwrap();
    // SAFETY: plain call on our window.
    let before = unsafe { GetWindowLongW(h, GWL_STYLE) };
    let found: std::rc::Rc<std::cell::Cell<Option<(bool, [i32; 4], usize)>>> = Default::default();
    let at = found.clone();
    BEFORE_MODE.with(|b| {
        *b.borrow_mut() = Some(Box::new(move || {
            // SAFETY: plain call on our window.
            let style = unsafe { GetWindowLongW(h, GWL_STYLE) };
            at.set(Some((style != before, rect(h), mode_steps().len())));
        }))
    });
    mode_steps();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert_eq!(
        found.get(),
        Some((true, [0, 0, 640, 480], 0)),
        "restyled and placed, no mode step yet"
    );
    assert_eq!(mode_steps(), vec![Some((640, 480))]);
    drop(fs);
    destroy(h);
}

/// NF-4a and NR-1b (WIN) on two threads, against the lock design: a Direct3D 9 Reset on a
/// second thread gives the fullscreen swap chain up while the window's thread is inside NL-2's
/// mode step. The give-up waits at the mode lock until NL-2 has made the device lost, sees the
/// deactivation, and the call fails: the Reset asks for no mode, the display stays in the
/// desktop's mode, the window minimized, and the device ends not reset and unwatched.
#[test]
fn deactivation_against_a_reset_on_another_thread() {
    use std::time::{Duration, Instant};
    type Steps = Vec<Option<(u32, u32)>>;
    if !windows_or_skip("deactivation_against_a_reset_on_another_thread") {
        return;
    }
    let h = window().unwrap();
    let fs = Arc::new(Fs9::new(false, 0));
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    let reset: std::rc::Rc<RefCell<Option<std::thread::JoinHandle<(bool, Steps)>>>> =
        Default::default();
    let (device, started) = (fs.clone(), reset.clone());
    AFTER_MODE.with(|a| {
        *a.borrow_mut() = Some(Box::new(move || {
            let theirs = device.clone();
            *started.borrow_mut() = Some(std::thread::spawn(move || {
                let acted = theirs.give_up();
                if acted {
                    theirs.failed(true);
                }
                (acted, mode_steps())
            }));
            // until the Reset is giving up, and then long enough for a give-up that nothing
            // holds back
            let until = Instant::now() + Duration::from_secs(10);
            while !device.focus.in_reset.load(Ordering::SeqCst) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(300));
        }));
    });
    mode_steps();
    activate_app(h, false);
    let reset = reset.borrow_mut().take().expect("the seam ran");
    assert!(pump_until(|| reset.is_finished(), 30));
    assert_eq!(
        reset.join().unwrap(),
        (true, vec![]),
        "the give-up saw NL-2's deactivation, and the Reset asked for no mode"
    );
    assert_eq!(fs.state(), STATE_FAILED);
    assert_eq!(mode_steps().last(), Some(&None), "the desktop's mode");
    assert!(iconic(h), "as NL-2 left it");
    assert!(!watching(h.0 as usize, &fs.focus), "no longer watched");
    drop(fs);
    destroy(h);
}

/// Review of 4bb4856c, check 1 on two threads: a Reset to windowed runs on a second thread
/// while the window's thread is inside NL-3's mode step. The handler finds the swap chain
/// windowed at its state step: it leaves the state alone and puts the display back in the
/// desktop's mode itself, since the restore that the Reset's thread handed to a helper skips
/// itself after a later mode set. A Direct3D 9Ex device (a lost Direct3D 9 device's Reset
/// fails at step 1, NR-2); its ResetEx then ends operational (NR-8).
#[test]
fn activation_against_a_windowed_reset_on_another_thread() {
    use std::time::{Duration, Instant};
    if !windows_or_skip("activation_against_a_windowed_reset_on_another_thread") {
        return;
    }
    let (focus, h) = (window().unwrap(), window().unwrap());
    let w = h.0 as usize;
    let fs = Arc::new(Fs9::new(true, 0));
    fs.apply(&fullscreen(640, 480), h, focus, None);
    // a ResetEx from fullscreen to fullscreen first, so that NL-2 takes its four steps alone
    // (NL-2's Direct3D 9Ex exception, retained), and a separate focus window, since NL-3 (5)
    // swallows a TRUE at a focus window NL-2 minimized
    fs.apply(&fullscreen(640, 480), h, focus, None);
    activate_app(focus, false);
    assert_eq!(fs.state(), STATE_LOST);
    let reset: std::rc::Rc<RefCell<Option<std::thread::JoinHandle<()>>>> = Default::default();
    let (device, started) = (fs.clone(), reset.clone());
    AFTER_MODE.with(|a| {
        *a.borrow_mut() = Some(Box::new(move || {
            let theirs = device.clone();
            *started.borrow_mut() = Some(std::thread::spawn(move || {
                theirs.apply(&windowed(), HWND(w as *mut c_void), NONE, None);
            }));
            // until the Reset has taken the swap chain out of fullscreen
            let until = Instant::now() + Duration::from_secs(10);
            let left = || {
                let full = device.focus.full.lock().unwrap_or_else(|e| e.into_inner());
                full.is_none()
            };
            while !left() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
        }));
    });
    mode_steps();
    activate_app(focus, true);
    let reset = reset.borrow_mut().take().expect("the seam ran");
    assert!(pump_until(|| reset.is_finished(), 30));
    reset.join().unwrap();
    assert_eq!(
        mode_steps(),
        vec![Some((640, 480)), None],
        "NL-3 (2), then the desktop's mode for the windowed swap chain"
    );
    assert_eq!(
        fs.state(),
        STATE_LOST,
        "no NL-3 (3) for a windowed swap chain"
    );
    // what the ResetEx does at step 8 (NR-8)
    fs.set_state(STATE_OK);
    assert!(pump_until(restores_done, 10));
    drop(fs);
    destroy(h);
    destroy(focus);
}

/// NR-T11 on the state (NR-1b, WIN): the device window's procedure sends WM_ACTIVATEAPP FALSE
/// to the separate focus window from its first message of a Direct3D 9 Reset from fullscreen,
/// the style message of the give-up. NL-2 acts in full and the call fails: the device is not
/// reset and no longer watched, the window minimized and the display in the desktop's mode. A
/// second Reset to windowed succeeds, and NL-6 holds after it.
#[test]
fn nr_t11_deactivation_during_a_reset_from_fullscreen() {
    if !windows_or_skip("nr_t11_deactivation_during_a_reset_from_fullscreen") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    mode_steps();
    forget();
    TRIGGER.with(|t| t.set((dev.0 as usize, focus.0 as usize)));
    assert!(fs.give_up(), "NL-2 acted during the give-up");
    assert_eq!(
        TRIGGER.with(std::cell::Cell::get),
        (0, 0),
        "at the device window's first message"
    );
    fs.failed(true);
    assert_eq!(fs.state(), STATE_FAILED, "not reset, not lost");
    assert!(iconic(dev), "the window stays minimized");
    assert_eq!(
        mode_steps(),
        vec![None],
        "NL-2 (1), and no mode step after it"
    );
    assert!(
        seen()
            .iter()
            .any(|s| s.0 == focus.0 as usize && s.1 == WM_ACTIVATEAPP && s.2 == 0),
        "the message went on to the application"
    );
    assert!(!watched(focus), "no longer watched");
    // the second Reset, to windowed
    assert!(!fs.give_up());
    fs.apply(&windowed(), dev, focus, None);
    fs.settle(STATE_OK);
    assert_eq!(fs.state(), STATE_OK);
    activate_app(focus, false);
    assert_eq!(fs.state(), STATE_OK, "NL-6");
    drop(fs);
    // Direct3D 9Ex (NR-1b as amended for LIC-N-11): ResetEx to windowed ends the watch before the
    // style comes back, so the message is passed on and nothing else happens
    let fs = Fs9::new(true, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    forget();
    TRIGGER.with(|t| t.set((dev.0 as usize, focus.0 as usize)));
    fs.apply(&windowed(), dev, focus, None);
    assert_eq!(
        TRIGGER.with(std::cell::Cell::get),
        (0, 0),
        "the trigger fired"
    );
    assert_eq!(fs.state(), STATE_OK, "9Ex: NL-2 did not act");
    assert!(!iconic(dev), "9Ex: not minimized");
    assert!(
        seen()
            .iter()
            .any(|s| s.0 == focus.0 as usize && s.1 == WM_ACTIVATEAPP && s.2 == 0),
        "9Ex: the message went on to the application"
    );
    drop(fs);
    destroy(dev);
    destroy(focus);
}

/// NR-T9's second case on the state (NR-1a (2), WIN): a fullscreen Direct3D 9 device that was
/// sent FALSE and then TRUE, whose device window's procedure sends WM_ACTIVATEAPP FALSE to the
/// separate focus window from its first message of a Reset from fullscreen: the message goes on
/// to the application at once, with no mode step and no minimizing, and the call fails.
#[test]
fn nr_1a_2_deactivation_of_a_device_not_operational() {
    if !windows_or_skip("nr_1a_2_deactivation_of_a_device_not_operational") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    activate_app(focus, false);
    activate_app(focus, true);
    assert_eq!(fs.state(), STATE_NOT_RESET);
    assert!(!iconic(dev), "NL-3 (1) restored it");
    mode_steps();
    forget();
    TRIGGER.with(|t| t.set((dev.0 as usize, focus.0 as usize)));
    assert!(fs.give_up(), "the call fails");
    assert_eq!(
        TRIGGER.with(std::cell::Cell::get),
        (0, 0),
        "at the device window's first message"
    );
    assert_eq!(mode_steps(), Vec::new(), "no mode step");
    assert!(!iconic(dev), "no minimizing");
    assert!(
        seen()
            .iter()
            .any(|s| s.0 == focus.0 as usize && s.1 == WM_ACTIVATEAPP && s.2 == 0),
        "the message went on to the application"
    );
    fs.failed(true);
    assert_eq!(fs.state(), STATE_FAILED, "not reset, not lost");
    assert!(!watched(focus), "no longer watched");
    drop(fs);
    destroy(dev);
    destroy(focus);
}

/// NL-5 (a) (WIN): CheckDeviceState on a windowed implicit swap chain is occluded for a minimized
/// window and for a value that is no window, and not for NULL, the device window or another
/// window.
#[test]
fn nl_5_a_windowed_check_device_state() {
    if !windows_or_skip("nl_5_a_windowed_check_device_state") {
        return;
    }
    use windows::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, ShowWindow};
    let occluded = super::super::cds_windowed;
    let (h, other) = (window().unwrap(), window().unwrap());
    assert!(!occluded(HWND(std::ptr::null_mut())), "NULL");
    assert!(!occluded(h), "the device window");
    assert!(!occluded(other), "another window");
    assert!(occluded(HWND(0x1234_5678usize as *mut c_void)), "no window");
    // SAFETY: plain call on our window.
    let _ = unsafe { ShowWindow(h, SW_MINIMIZE) };
    assert!(occluded(h), "a minimized window");
    destroy(h);
    destroy(other);
}

/// NF-4 and NF-3b as amended for LIC-N-11, with the device window as focus window: during the
/// give-up of a Direct3D 9 Reset from fullscreen the watch still acts and withholds nothing. The
/// style messages reach the application's procedure, and a WM_ACTIVATEAPP FALSE sent from the
/// first of them is NL-2's (the window minimized, the call fails).
#[test]
fn nf_4_give_up_withholds_nothing() {
    if !windows_or_skip("nf_4_give_up_withholds_nothing") {
        return;
    }
    let h = window().unwrap();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    forget();
    TRIGGER.with(|t| t.set((h.0 as usize, h.0 as usize)));
    assert!(fs.give_up(), "NL-2 acted on the FALSE");
    assert_eq!(
        TRIGGER.with(std::cell::Cell::get),
        (0, 0),
        "the application's procedure received the call's first message"
    );
    let seen = seen();
    let got = |m: u32| seen.iter().any(|s| s.0 == h.0 as usize && s.1 == m);
    assert!(
        got(0x007C) && got(0x007D),
        "the style messages reached the application"
    );
    assert!(
        seen.iter()
            .any(|s| s.0 == h.0 as usize && s.1 == WM_ACTIVATEAPP && s.2 == 0),
        "the FALSE went on to the application"
    );
    assert!(iconic(h), "NL-2 (3)");
    assert!(!watched(h), "the watch has ended");
    fs.failed(true);
    assert_eq!(fs.state(), STATE_FAILED);
    drop(fs);
    destroy(h);
}

/// NR-1c (e) on the state (WIN, step C4): the give-up of a Direct3D 9 Reset on a lost device leaves
/// the display and the device window as NL-2 left them: no style or position message reaches the
/// window, it stays minimized, and no mode step is taken; the call then fails (NR-2) and the
/// device is not reset.
#[test]
fn nr_1c_e_lost_device_window_left_as_nl_2_left_it() {
    if !windows_or_skip("nr_1c_e_lost_device_window_left_as_nl_2_left_it") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    activate_app(focus, false);
    assert_eq!(fs.state(), STATE_LOST);
    assert!(iconic(dev), "NL-2 (3)");
    let at = rect(dev);
    mode_steps();
    forget();
    assert!(!fs.give_up(), "no deactivation during the call");
    assert!(
        !seen()
            .iter()
            .any(|s| s.0 == dev.0 as usize && matches!(s.1, 0x007C | 0x007D | 0x0046 | 0x0047)),
        "no style or position message"
    );
    assert!(iconic(dev), "still minimized");
    assert_eq!(rect(dev), at, "where NL-2 left it");
    assert_eq!(mode_steps(), Vec::new(), "no mode step");
    fs.failed(true);
    assert_eq!(fs.state(), STATE_FAILED, "NR-2, NR-1c: not reset");
    assert!(!watched(focus), "no longer watched");
    assert!(iconic(dev));
    drop(fs);
    destroy(dev);
    destroy(focus);
}

/// NR-1c and NF-1 (WIN): a Direct3D 9 Reset that fails after giving up a fullscreen swap chain
/// leaves the device not reset and unwatched (the focus window has the application's procedure
/// again), and an operational device that saw no deactivation leaves fullscreen as NF-4 says
/// (the desktop's mode). A later Reset to fullscreen takes the watch back.
#[test]
fn nr_1c_failed_reset_ends_the_watch() {
    if !windows_or_skip("nr_1c_failed_reset_ends_the_watch") {
        return;
    }
    let h = window().unwrap();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert!(watching(h.0 as usize, &fs.focus));
    mode_steps();
    assert!(!fs.give_up());
    assert!(!watched(h));
    assert_eq!(current_proc(h, true), app_proc as *const () as isize);
    fs.failed(false);
    assert_eq!(fs.state(), STATE_FAILED);
    assert_eq!(
        mode_steps(),
        vec![None],
        "left fullscreen: the desktop's mode"
    );
    activate_app(h, false);
    assert_eq!(fs.state(), STATE_FAILED, "nothing watches");
    assert!(!fs.give_up());
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    fs.settle(STATE_OK);
    assert_eq!(fs.state(), STATE_OK);
    assert!(watching(h.0 as usize, &fs.focus), "the watch is taken back");
    drop(fs);
    destroy(h);
}

/// NL-T10 on the state (NL-3a): the focus window of a lost fullscreen device is destroyed. The
/// watch ends and nothing else changes; the first Reset fails (NR-2, NR-1c) and leaves the
/// device not reset; the next one, to fullscreen with the device window, succeeds without a
/// watch, since the focus window is gone.
#[test]
fn nl_t10_lost_device_whose_focus_window_is_destroyed() {
    if !windows_or_skip("nl_t10_lost_device_whose_focus_window_is_destroyed") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    activate_app(focus, false);
    assert_eq!(fs.state(), STATE_LOST);
    destroy(focus);
    assert!(!watched(focus), "NF-5: the watch ends");
    assert_eq!(fs.state(), STATE_LOST, "nothing else changes");
    assert!(iconic(dev));
    // the first Reset: a lost device (NR-2)
    assert!(!fs.give_up());
    fs.failed(true);
    assert_eq!(fs.state(), STATE_FAILED);
    // the next one
    assert!(!fs.give_up());
    mode_steps();
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    fs.settle(STATE_OK);
    assert_eq!(fs.state(), STATE_OK);
    assert!(!watched(focus), "no watch begins");
    assert!(iconic(dev), "NL-3a (a): still minimized");
    assert_eq!(mode_steps(), vec![Some((640, 480))], "NL-3a (a): the mode");
    drop(fs);
    destroy(dev);
}

/// NL-T10a on the state (NL-3a (a)), Direct3D 9Ex: after the destruction a ResetEx to
/// fullscreen begins no watch and leaves the device window minimized, which makes the device
/// occluded ([Fs9::minimized_unwatched]); with a focus window that lives it is not.
#[test]
fn nl_t10a_direct3d9ex_minimized_and_unwatched() {
    if !windows_or_skip("nl_t10a_direct3d9ex_minimized_and_unwatched") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let fs = Fs9::new(true, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    assert!(!fs.minimized_unwatched());
    activate_app(focus, false);
    assert!(iconic(dev));
    assert!(!fs.minimized_unwatched(), "watched");
    destroy(focus);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    assert!(!watched(focus), "no watch begins");
    assert!(iconic(dev), "NL-3a (a): still minimized");
    assert!(fs.minimized_unwatched(), "NL-3a (a)");
    assert!(fs.unwatched(), "NL-5 (c)");
    let other = window().unwrap();
    fs.apply(&fullscreen(640, 480), dev, other, None);
    assert!(!iconic(dev), "NF-4 (5) with a focus window that lives");
    assert!(!fs.minimized_unwatched() && !fs.unwatched());
    drop(fs);
    destroy(other);
    destroy(dev);
}

/// NF-3 (WIN): in NL-2 the change of the device window lasts until the WM_ACTIVATEAPP has been
/// passed on, so the application's procedure receives the message while Direct3D still
/// changes the window, and the change has ended when SendMessageW returns.
#[test]
fn nf_3_change_lasts_until_the_message_is_passed_on() {
    if !windows_or_skip("nf_3_change_lasts_until_the_message_is_passed_on") {
        return;
    }
    let h = window().unwrap();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    CHANGING_AT.with(|c| c.borrow_mut().clear());
    activate_app(h, false);
    assert_eq!(CHANGING_AT.with(|c| c.borrow().clone()), vec![true]);
    assert!(!filtered(h.0 as usize));
    drop(fs);
    destroy(h);
}

/// NL-T9 (NL-2c): the device window is made by a second thread that takes its messages only
/// every 30 ms, and the focus window by this thread. Inside the application's procedure for
/// WM_ACTIVATEAPP at the focus window, NL-3 (1)'s placing has been made already (TRUE) and
/// the device window is minimized already (FALSE): the two steps are the waiting requests.
#[test]
fn nl_t9_device_window_of_another_thread() {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SW_SHOWNOACTIVATE,
    };
    if !windows_or_skip("nl_t9_device_window_of_another_thread") {
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (made, device_window) = std::sync::mpsc::channel();
    let stopped = stop.clone();
    let theirs = std::thread::spawn(move || {
        let h = window().unwrap();
        made.send(h.0 as usize).unwrap();
        while !stopped.load(Ordering::SeqCst) {
            let mut msg = MSG::default();
            // SAFETY: plain calls on this thread's queue.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        destroy(h);
    });
    let dev = HWND(device_window.recv().unwrap() as *mut c_void);
    let focus = window().unwrap();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    // what the application's procedure found at the first WM_ACTIVATEAPP with this wParam
    let found = |active: bool| {
        PROBED.with(|p| p.borrow_mut().clear());
        PROBE.with(|p| p.set(dev.0 as usize));
        activate_app(focus, active);
        PROBE.with(|p| p.set(0));
        PROBED.with(|p| {
            let p = p.borrow();
            p.iter().find(|e| (e.0 != 0) == active).map(|e| (e.1, e.2))
        })
    };
    // The session's own activation messages for the two threads' new windows reach the focus
    // window whenever the session sends them, later on a loaded host, and NL-2 and NL-3 act on
    // them as on the test's: one FALSE after the state below was set made the device lost, the
    // test's TRUE then made it not reset and its FALSE left it so (3 of 67 loaded x86_64 runs
    // under the Linux pregate's Wine). So an attempt counts only when the two WM_ACTIVATEAPP
    // below are all the focus window's procedure received in it; otherwise the steps are taken
    // again.
    let mut judged = false;
    for _ in 0..5 {
        forget();
        // whatever the session's own activation messages made of the device meanwhile
        fs.set_state(STATE_OK);
        // SAFETY: plain calls on the other thread's window.
        unsafe {
            let _ = ShowWindow(dev, SW_SHOWNOACTIVATE);
            SetWindowPos(dev, None, 40, 30, 200, 100, SWP_NOACTIVATE | SWP_NOZORDER).unwrap();
        }
        let shown = (iconic(dev), rect(dev));
        let (placed, minimized) = (found(true), found(false).map(|e| e.0));
        let state = fs.state();
        let received = seen()
            .iter()
            .filter(|s| s.0 == focus.0 as usize && s.1 == WM_ACTIVATEAPP)
            .count();
        if received != 2 {
            eprintln!("nl_t9: the focus window received {received} WM_ACTIVATEAPP: again");
            continue;
        }
        assert_eq!(shown, (false, [40, 30, 240, 130]));
        assert_eq!(
            placed,
            Some((false, [0, 0, 640, 480])),
            "NL-3 (1) is made before the message goes on"
        );
        assert_eq!(
            minimized,
            Some(true),
            "NL-2 (3): minimized before the message goes on"
        );
        assert_eq!(state, STATE_LOST);
        judged = true;
        break;
    }
    assert!(
        judged,
        "the session's activation messages came in every attempt"
    );
    drop(fs);
    // the device window's restore is made by a helper thread and taken by its own thread
    assert!(pump_until(restores_done, 10));
    stop.store(true, Ordering::SeqCst);
    theirs.join().unwrap();
    destroy(focus);
}

/// NL-T6 (NL-8): with VMMATE_D3D9_FOCUS_LOSS=0, read once per process, nothing is watched and
/// a deactivation changes nothing. The switch is the environment's, so the body runs in a
/// child process that has it.
#[test]
fn nl_t6_focus_loss_switch_off() {
    const NAME: &str = "d3d9::com::fs9::focus_tests::nl_t6_focus_loss_switch_off";
    if std::env::var("VMMATE_D3D9_FOCUS_LOSS").is_ok_and(|v| v == "0") {
        assert!(!focus_hook_enabled());
        if !windows_or_skip("nl_t6_focus_loss_switch_off") {
            return;
        }
        let h = window().unwrap();
        let app = current_proc(h, true);
        let fs = Fs9::new(false, 0);
        fs.apply(&fullscreen(640, 480), h, NONE, None);
        assert_eq!(fs.window(), Some(h), "fullscreen all the same");
        assert_eq!(rect(h), [0, 0, 640, 480], "section B still applies");
        assert_eq!(current_proc(h, true), app, "not watched");
        activate_app(h, false);
        assert_eq!(fs.state(), STATE_OK);
        assert!(!iconic(h));
        drop(fs);
        destroy(h);
        return;
    }
    assert!(focus_hook_enabled(), "on unless the switch says 0");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
        .env("VMMATE_D3D9_FOCUS_LOSS", "0")
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && out.contains("1 passed"),
        "child: {out}\n{}",
        String::from_utf8_lossy(&child.stderr)
    );
}

/// NL-3 (6) (WIN, run 17): the device window's fullscreen style is set again before it is
/// restored: bits of FS-2's masks that the application put back while the device was lost are
/// cleared again by the TRUE.
#[test]
fn nl_3_6_fullscreen_style_set_again() {
    if !windows_or_skip("nl_3_6_fullscreen_style_set_again") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    activate_app(focus, false);
    // SAFETY: plain calls on our window.
    let words = || unsafe {
        (
            GetWindowLongW(dev, GWL_STYLE),
            GetWindowLongW(dev, GWL_EXSTYLE),
        )
    };
    let (style, exstyle) = words();
    // SAFETY: plain calls on our window.
    unsafe {
        SetWindowLongW(dev, GWL_STYLE, style | 0x00C0_0000);
        SetWindowLongW(dev, GWL_EXSTYLE, exstyle | 0x200);
    }
    activate_app(focus, true);
    let (style, exstyle) = words();
    assert_eq!(style & 0x00C0_0000, 0, "NL-3 (6): WS_CAPTION cleared again");
    assert_eq!(
        exstyle & 0x200,
        0,
        "NL-3 (6): WS_EX_CLIENTEDGE cleared again"
    );
    assert!(!iconic(dev));
    drop(fs);
    destroy(dev);
    destroy(focus);
}

/// NL-4 and NL-3a (a) on com.rs's present_refusal: a Direct3D 9Ex device that is operational is
/// occluded only while its fullscreen device window is minimized with no watch, and that is asked
/// only of an operational Direct3D 9Ex device; the other states answer as NL-4 says.
#[test]
fn nl_4_present_refusal() {
    use super::super::{
        D3DERR_DEVICELOST_HR, D3DERR_INVALIDCALL, S_PRESENT_OCCLUDED_HR, present_refusal,
    };
    let occluded = Some(S_PRESENT_OCCLUDED_HR);
    let never = || -> bool { panic!("asked only of an operational Direct3D 9Ex device") };
    assert_eq!(present_refusal(true, STATE_OK, || false), None);
    assert_eq!(
        present_refusal(true, STATE_OK, || true),
        occluded,
        "NL-3a (a)"
    );
    for state in [STATE_LOST, STATE_NOT_RESET, STATE_FAILED] {
        assert_eq!(present_refusal(true, state, never), occluded, "NL-4, 9Ex");
    }
    assert_eq!(present_refusal(false, STATE_OK, never), None);
    assert_eq!(
        present_refusal(false, STATE_LOST, never),
        Some(D3DERR_DEVICELOST_HR)
    );
    assert_eq!(
        present_refusal(false, STATE_NOT_RESET, never),
        Some(D3DERR_DEVICELOST_HR)
    );
    assert_eq!(
        present_refusal(false, STATE_FAILED, never),
        Some(D3DERR_INVALIDCALL),
        "NR-5"
    );
}

/// Focus::put_back's first check (review of bae5b765, P1): the application's procedure takes the
/// swap chain out of fullscreen while it handles the FALSE of NL-2's Direct3D 9Ex exception.
/// put_back then finds another swap chain and does nothing: no fullscreen mode, no state change.
#[test]
fn put_back_after_the_application_went_windowed() {
    if !windows_or_skip("put_back_after_the_application_went_windowed") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let fs = Arc::new(Fs9::new(true, 0));
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    let other = fs.clone();
    ON_DEACTIVATE.with(|d| {
        *d.borrow_mut() = Some(Box::new(move || other.apply(&windowed(), dev, focus, None)))
    });
    mode_steps();
    activate_app(focus, false);
    assert!(
        ON_DEACTIVATE.with(|d| d.borrow().is_none()),
        "the application's procedure ran"
    );
    assert!(fs.window().is_none());
    assert_eq!(fs.state(), STATE_LOST, "put_back left the state alone");
    assert!(
        !mode_steps().contains(&Some((640, 480))),
        "no fullscreen mode for a windowed swap chain"
    );
    drop(fs);
    destroy(dev);
    destroy(focus);
}

/// Focus::put_back's second check and its correction (review of bae5b765, P2 and P3): a Reset
/// lands between put_back's first check and its mode step (seam AFTER_PUT_BACK). To windowed:
/// put_back does not make the device operational, and the display ends in the desktop's mode; to
/// another fullscreen size: the display ends in that size.
#[test]
fn put_back_against_a_reset() {
    if !windows_or_skip("put_back_against_a_reset") {
        return;
    }
    let (focus, dev) = (window().unwrap(), window().unwrap());
    for to in [None, Some((800u32, 600u32))] {
        let fs = Arc::new(Fs9::new(true, 0));
        fs.apply(&fullscreen(640, 480), dev, focus, None);
        let other = fs.clone();
        AFTER_PUT_BACK.with(|a| {
            *a.borrow_mut() = Some(Box::new(move || match to {
                None => other.apply(&windowed(), dev, focus, None),
                Some((w, h)) => other.apply(&fullscreen(w, h), dev, focus, None),
            }))
        });
        mode_steps();
        activate_app(focus, false);
        assert!(
            AFTER_PUT_BACK.with(|a| a.borrow().is_none()),
            "the seam ran ({to:?})"
        );
        assert_eq!(
            fs.state(),
            STATE_LOST,
            "put_back does not make the device operational ({to:?})"
        );
        assert_eq!(
            mode_steps().last().copied(),
            Some(to),
            "the mode the Reset asked for ({to:?})"
        );
        drop(fs);
    }
    destroy(dev);
    destroy(focus);
}

/// Makes foreground_is_ours take the foreground window for one of process on this thread until
/// dropped (NL-T15 on the state: a foreground window of another process).
struct Foreground;

impl Foreground {
    fn of(process: u32) -> Self {
        FOREGROUND_PROCESS.with(|f| f.set(Some(process)));
        Foreground
    }

    fn elsewhere() -> Self {
        Self::of(std::process::id().wrapping_add(4))
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        FOREGROUND_PROCESS.with(|f| f.set(None));
    }
}

/// NL-T15 on the state (NL-3 (7), WIN runs 17 and 20): while the foreground window is none of
/// the application's windows, a TRUE at the focus window goes on to the application's procedure
/// as FALSE and NL-2 acts on it: a Direct3D 9 device with a separate device window becomes lost
/// and its window minimized in the desktop's mode; with the focus window minimized (the device
/// window as the focus window) it reaches no procedure. A Direct3D 9Ex device's TRUE goes on as
/// FALSE as well and NL-2 acts (NEEDS-SOURCE, retained), here with its exception for a separate
/// device window. With this process's window in the foreground a TRUE is NL-3's.
#[test]
fn nl_t15_true_without_the_foreground() {
    if !windows_or_skip("nl_t15_true_without_the_foreground") {
        return;
    }
    let got = |h: HWND| {
        seen()
            .iter()
            .filter(|s| s.0 == h.0 as usize && s.1 == WM_ACTIVATEAPP)
            .map(|s| s.2)
            .collect::<Vec<_>>()
    };
    let (focus, dev) = (window().unwrap(), window().unwrap());
    // SAFETY: plain call on our window.
    if unsafe { SetForegroundWindow(focus) }.as_bool() {
        assert!(foreground_is_ours(), "a window of this process");
    }
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    {
        // the foreground window counted as this process's: the comparison answers ours, and a
        // TRUE is NL-3's (nothing to bring back on an operational device)
        let _here = Foreground::of(std::process::id());
        assert!(foreground_is_ours(), "this process's window");
        forget();
        activate_app(focus, true);
        assert_eq!(got(focus), vec![1], "NL-3 (4): goes on as TRUE");
        assert_eq!(fs.state(), STATE_OK);
    }
    mode_steps();
    forget();
    {
        let _away = Foreground::elsewhere();
        assert!(!foreground_is_ours(), "another process's window");
        activate_app(focus, true);
    }
    assert_eq!(got(focus), vec![0], "NL-3 (7): goes on with wParam FALSE");
    assert_eq!(fs.state(), STATE_LOST, "NL-3 (7): NL-2 acts");
    assert!(iconic(dev), "NL-2 (3)");
    assert_eq!(mode_steps(), vec![None], "NL-2 (1): the desktop's mode");
    drop(fs);
    // the device window as the focus window, minimized by NL-2: (5) holds instead
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), dev, NONE, None);
    activate_app(dev, false);
    assert!(iconic(dev));
    forget();
    {
        let _away = Foreground::elsewhere();
        activate_app(dev, true);
    }
    assert_eq!(got(dev), Vec::<usize>::new(), "NL-3 (5): no procedure");
    assert_eq!(fs.state(), STATE_LOST);
    drop(fs);
    // Direct3D 9Ex, a separate device window
    let fs = Fs9::new(true, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    forget();
    {
        let _away = Foreground::elsewhere();
        activate_app(focus, true);
    }
    assert_eq!(got(focus), vec![0], "NL-3 (7), Direct3D 9Ex");
    assert!(iconic(dev), "NL-2 acts (retained)");
    assert!(fs.focus.occluded.load(Ordering::SeqCst), "NL-5 (b)");
    drop(fs);
    destroy(dev);
    destroy(focus);
}

/// NL-5 (c) on com.rs's cds_other_window (WIN, runs 17 and 20): occluded while the device is
/// operational, not otherwise, and not once a Reset took it fullscreen again with no watch.
#[test]
fn nl_5_c_other_windows() {
    let other = super::super::cds_other_window;
    assert!(other(true, false));
    assert!(!other(false, false));
    assert!(
        !other(true, true),
        "run 20: the focus window destroyed, fullscreen again"
    );
    assert!(!other(false, true));
}

/// NF-4 (5) as amended for LIC-N-12 (WIN, run 24): a fullscreen Reset of a Direct3D 9Ex device
/// whose device window is the watched focus window and was minimized by NL-2 leaves the window
/// minimized where it is, while the display takes the fullscreen mode. Restored as before: a
/// separate 9Ex device window, a Direct3D 9 device window that is the focus window (NEEDS-SOURCE,
/// retained), and a 9Ex focus window the application minimized itself.
#[test]
fn nf_4_5_minimized_focus_window_stays_minimized() {
    if !windows_or_skip("nf_4_5_minimized_focus_window_stays_minimized") {
        return;
    }
    use windows::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, ShowWindow};
    // what reset_with does after a Reset that succeeds (NR-8, NL-5 (b))
    let reset_done = |fs: &Fs9| {
        fs.focus.occluded.store(false, Ordering::SeqCst);
        fs.set_state(STATE_OK);
    };
    let h = window().unwrap();
    let fs = Fs9::new(true, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    activate_app(h, false);
    assert!(iconic(h));
    let at = rect(h);
    mode_steps();
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    reset_done(&fs);
    assert!(iconic(h), "NF-4 (5): the 9Ex focus window stays minimized");
    assert_eq!(rect(h), at, "at its minimized position");
    assert_eq!(mode_steps(), vec![Some((640, 480))], "the fullscreen mode");
    assert_eq!(fs.state(), STATE_OK);
    drop(fs);
    destroy(h);
    // a separate 9Ex device window: restored
    let (focus, dev) = (window().unwrap(), window().unwrap());
    let fs = Fs9::new(true, 0);
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    activate_app(focus, false);
    assert!(iconic(dev));
    fs.apply(&fullscreen(640, 480), dev, focus, None);
    assert!(!iconic(dev), "a separate device window is restored");
    assert_eq!(rect(dev), [0, 0, 640, 480]);
    drop(fs);
    destroy(dev);
    destroy(focus);
    // Direct3D 9, the device window as the focus window: restored (NEEDS-SOURCE, retained)
    let h = window().unwrap();
    let fs = Fs9::new(false, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    activate_app(h, false);
    assert!(iconic(h));
    assert!(!fs.give_up());
    fs.failed(true);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert!(!iconic(h), "Direct3D 9: restored (retained)");
    drop(fs);
    destroy(h);
    // a 9Ex focus window the application minimized itself: restored as (5) says
    let h = window().unwrap();
    let fs = Fs9::new(true, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    // SAFETY: plain call on our window.
    let _ = unsafe { ShowWindow(h, SW_MINIMIZE) };
    assert!(iconic(h));
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    assert!(!iconic(h), "not minimized by NL-2: restored");
    drop(fs);
    destroy(h);
}

/// NF-4 (5) as amended 13 Nov 2026 for the unit's verify (NL-T18a; WIN, runs 10 to 24, step C4's
/// reset-back and step C6's back-reset): later fullscreen calls on the same Direct3D 9Ex device
/// leave the focus window NL-2 minimized minimized, also after a TRUE that NL-3 (5) withholds and
/// after the window's return to the foreground. Once the application has restored it, a
/// minimizing of its own is restored as (5) says.
#[test]
fn nf_4_5_later_resets_leave_it_minimized() {
    if !windows_or_skip("nf_4_5_later_resets_leave_it_minimized") {
        return;
    }
    use windows::Win32::UI::WindowsAndMessaging::{
        SW_MINIMIZE, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    // what reset_with does after a Reset that succeeds (NR-8, NL-5 (b))
    let reset_done = |fs: &Fs9| {
        fs.focus.occluded.store(false, Ordering::SeqCst);
        fs.set_state(STATE_OK);
    };
    let h = window().unwrap();
    let fs = Fs9::new(true, 0);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    activate_app(h, false);
    assert!(iconic(h));
    let at = rect(h);
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    reset_done(&fs);
    assert!(iconic(h), "the first call after NL-2");
    activate_app(h, true);
    assert!(iconic(h), "NL-3 (5): the TRUE is withheld");
    mode_steps();
    fs.apply(&fullscreen(640, 480), h, NONE, None);
    reset_done(&fs);
    assert!(iconic(h), "NL-T18a: the second call leaves it minimized");
    assert_eq!(rect(h), at, "at its minimized position");
    assert_eq!(mode_steps(), vec![Some((640, 480))], "the fullscreen mode");
    // the reference engine's list loses 800 x 600 after a real change to 640 x 480
    // (measured on a Mac); where the display refuses it, the rest runs at the size that is current
    let refused = sysmodes::can_change()
        && !sysmodes::all()
            .iter()
            .any(|m| m.bpp == 32 && (m.width, m.height) == (800, 600));
    let second = if refused {
        eprintln!(
            "nf_4_5_later_resets_leave_it_minimized: the 800x600 step was not tested: the display refused the mode"
        );
        (640, 480)
    } else {
        (800, 600)
    };
    // SAFETY: plain call on our window.
    let _ = unsafe { SetForegroundWindow(h) };
    fs.apply(&fullscreen(second.0, second.1), h, NONE, None);
    reset_done(&fs);
    assert!(iconic(h), "the foreground's return restores nothing");
    // SAFETY: plain calls on our window.
    let _ = unsafe { ShowWindow(h, SW_RESTORE) };
    assert!(!iconic(h), "the application restores it");
    // SAFETY: plain call on our window.
    let _ = unsafe { ShowWindow(h, SW_MINIMIZE) };
    assert!(iconic(h));
    fs.apply(&fullscreen(second.0, second.1), h, NONE, None);
    assert!(!iconic(h), "a minimizing of its own is restored");
    assert_eq!(rect(h), [0, 0, second.0 as i32, second.1 as i32]);
    drop(fs);
    destroy(h);
}

/// NF-4a as amended 13 Nov 2026 for the unit's verify (NL-T18b; NEEDS-SOURCE, retained): on a
/// Direct3D 9Ex device whose device window is the watched focus window, NL-2 acts on a FALSE during
/// a ResetEx from fullscreen to another fullscreen size, and the call ends in its own mode with the
/// window minimized wherever before the call's mode step the FALSE lands: just before the call,
/// from the first message the application's procedure receives in the call, and between the
/// window step and the mode step.
#[test]
fn nf_4a_focus_window_deactivated_during_a_reset_ex() {
    if !windows_or_skip("nf_4a_focus_window_deactivated_during_a_reset_ex") {
        return;
    }
    let run = |when: u8| {
        let h = window().unwrap();
        let fs = Fs9::new(true, 0);
        fs.apply(&fullscreen(640, 480), h, NONE, None);
        fs.apply(&fullscreen(640, 480), h, NONE, None);
        assert!(!iconic(h));
        forget();
        match when {
            0 => activate_app(h, false),
            1 => {
                // an application's procedure on top of the watch sends it from the first
                // message of the call
                TOP_TRIGGER.with(|t| t.set(h.0 as usize));
                // SAFETY: our window, a window procedure.
                TOP_NEXT
                    .with(|n| n.set(unsafe { set_proc(h, true, top_proc as *const () as isize) }));
            }
            _ => BEFORE_MODE.with(|b| {
                *b.borrow_mut() = Some(Box::new(move || activate_app(h, false)));
            }),
        }
        mode_steps();
        fs.apply(&fullscreen(800, 600), h, NONE, None);
        let fired = TOP_TRIGGER.with(|t| t.replace(0)) == 0;
        let steps = mode_steps();
        let out = (
            iconic(h),
            fs.state(),
            steps.last().copied().flatten(),
            watched(h),
        );
        if when == 1 {
            assert!(
                fired,
                "the call sent the window a message before its mode step"
            );
            // SAFETY: our window, the procedure from before the subclass.
            let _ = unsafe { set_proc(h, true, TOP_NEXT.with(std::cell::Cell::get)) };
        }
        fs.set_state(STATE_OK);
        drop(fs);
        destroy(h);
        out
    };
    for when in 0..3 {
        assert_eq!(
            run(when),
            (true, STATE_LOST, Some((800, 600)), true),
            "case {when}: NL-2 acted, the call's mode, the window still minimized"
        );
    }
}

thread_local! {
    /// NL-T18b: the window whose first message [`top_proc`] answers with WM_ACTIVATEAPP FALSE,
    /// once (0: not armed), and the procedure it passes on to.
    static TOP_TRIGGER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TOP_NEXT: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

/// An application's procedure set on top of the watch (NL-T18b).
unsafe extern "system" fn top_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if TOP_TRIGGER.with(std::cell::Cell::get) == h.0 as usize {
        TOP_TRIGGER.with(|t| t.set(0));
        activate_app(h, false);
    }
    // SAFETY: the procedure value this one replaced.
    unsafe {
        CallWindowProcW(
            std::mem::transmute::<isize, WNDPROC>(TOP_NEXT.with(std::cell::Cell::get)),
            h,
            m,
            w,
            l,
        )
    }
}
