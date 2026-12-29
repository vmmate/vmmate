//! Foreground input: what `click`, `key` and `type` do with the `fg` prefix (the MCP tools'
//! default, `focus: true`). Many games and some apps act on input only while their window is
//! the foreground window (GetForegroundWindow, WM_ACTIVATE/WM_ACTIVATEAPP), and read it from
//! raw input (WM_INPUT), DirectInput or GetAsyncKeyState, none of which posted window messages
//! reach (docs/compat/games-steam.md finding 2).
//!
//! - `activate`: the target's top-level window becomes the environment's foreground and active
//!   window (SetForegroundWindow; Wine's set_active_window sends WM_ACTIVATEAPP, WM_NCACTIVATE,
//!   WM_ACTIVATE and WM_SETFOCUS in Windows' order), and a child target gets the keyboard focus.
//!   Wine's foreground lock lets a process take the foreground once and then only while it holds
//!   the newest input; the persistent helper therefore retries attached to the foreground
//!   thread's input (AttachThreadInput), which Windows allows too. The wineserver only accepts
//!   windows of the caller's own desktop, so this never reaches past the environment.
//! - `keys`/`click`: the input as hardware input of the environment (SendInput, exactly what the
//!   on-screen presenter's pump does), so every reader sees it: the focused window's
//!   WM_KEYDOWN/WM_*BUTTON*, raw input, DirectInput (its low-level hooks and raw input) and the
//!   async key state. Keys and buttons are held for `hold_ms` (games poll once per frame).
//!   Nothing leaves the guest: winemagic and the null driver do nothing with the cursor or
//!   activation on the Mac. Under any other driver (winemac for display "desktop", whose
//!   SetCursorPos would warp the Mac's pointer and whose activation raises and keys the Mac
//!   window) nothing is activated and input stays posted messages (`guest_display`).
//! - Activation runs on a worker thread with a bounded wait (it sends unbounded cross-thread
//!   messages); a worker that stays blocked poisons the helper, which exits after replying.

/// Set when an activation worker stayed blocked: the persistent helper exits after its reply.
pub static POISONED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Longest wait for the window's thread to take the activation (it processes
/// WM_WINE_SETACTIVEWINDOW from its message loop).
pub const ACTIVATE_WAIT_MS: u64 = 2_000;
/// How long a hardware key or button stays down by default: longer than a frame at 30 fps, so
/// a game polling DirectInput or GetAsyncKeyState once per frame sees it.
pub const HOLD_DEFAULT_MS: u32 = 50;
/// Longest hold the helper accepts.
pub const HOLD_MAX_MS: u32 = 5_000;
/// After a hardware click moved the pointer, how long before the button goes down by default:
/// a few frames at 30 fps, so a game that tracks the pointer once per frame has seen the move.
/// A click where the pointer already is waits nothing.
pub const MOVE_SETTLE_MS: u32 = 100;

/// `settle_ms` argument of a click: absent = the default; clamped to [0, HOLD_MAX_MS].
pub fn settle(arg: Option<&str>) -> Result<u32, String> {
    match arg {
        None | Some("") => Ok(MOVE_SETTLE_MS),
        Some(s) => Ok(super::parse_i64(s, "settle_ms")?.clamp(0, i64::from(HOLD_MAX_MS)) as u32),
    }
}

/// `hold_ms` argument: absent = the default; clamped to [0, HOLD_MAX_MS].
pub fn hold(arg: Option<&str>) -> Result<u32, String> {
    match arg {
        None | Some("") => Ok(HOLD_DEFAULT_MS),
        Some(s) => Ok(super::parse_i64(s, "hold_ms")?.clamp(0, i64::from(HOLD_MAX_MS)) as u32),
    }
}

/// The result of `activate`, reported as the input reply's `focus` member.
#[derive(Debug, Default)]
pub struct Focus {
    /// The top-level window made foreground.
    pub root: isize,
    /// It is the foreground and active window now.
    pub ok: bool,
    /// It already was.
    pub already: bool,
    /// The retry attached to the foreground thread's input was needed.
    pub attached: bool,
    /// A child target did not take the keyboard focus (keys must then not go to the window's
    /// current focus instead).
    pub child_focus_failed: bool,
    pub ms: u64,
    pub error: Option<String>,
}

impl Focus {
    pub fn json(&self) -> String {
        let mut s = format!(
            "{{\"window\":{},\"foreground\":{},\"already\":{},\"ms\":{}",
            self.root, self.ok, self.already, self.ms
        );
        if self.attached {
            s.push_str(",\"attached\":true");
        }
        if let Some(e) = &self.error {
            s.push_str(",\"error\":");
            super::json_str(&mut s, e);
        }
        s.push('}');
        s
    }
}

/// Append `,"focus":{..},"delivery":".."` (and a `note`) to an input reply object.
pub fn annotate(json: String, focus: &Focus, delivery: &str, note: Option<&str>) -> String {
    let Some(body) = json.strip_suffix('}') else {
        return json;
    };
    let mut s = String::from(body);
    if !s.ends_with('{') {
        s.push(',');
    }
    s.push_str("\"focus\":");
    s.push_str(&focus.json());
    s.push_str(",\"delivery\":");
    super::json_str(&mut s, delivery);
    if let Some(n) = note {
        s.push_str(",\"note\":");
        super::json_str(&mut s, n);
    }
    s.push('}');
    s
}

#[cfg(windows)]
pub mod imp {
    use super::Focus;
    use crate::imp::is_hung;
    use crate::pump::sys::*;
    use crate::win::{
        AttachThreadInput, GA_ROOT, GetAncestor, GetCurrentThreadId, GetForegroundWindow,
        GetGUIThreadInfo, GetModuleHandleW, GetWindowThreadProcessId, GuiThreadInfo, Hwnd, IsChild,
        IsWindowEnabled, MapWindowPoints, Point, ReleaseDC,
    };
    use std::time::{Duration, Instant};

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetForegroundWindow(h: Hwnd) -> i32;
        fn SetFocus(h: Hwnd) -> Hwnd;
        fn WindowFromPoint(p: Point) -> Hwnd;
        fn GetCursorPos(p: *mut Point) -> i32;
        fn SetCursorPos(x: i32, y: i32) -> i32;
        fn GetDC(h: Hwnd) -> isize;
    }

    /// The active and focused windows of thread `tid` (0, 0 when it has no queue).
    fn gui(tid: u32) -> (Hwnd, Hwnd) {
        let mut info = GuiThreadInfo {
            size: std::mem::size_of::<GuiThreadInfo>() as u32,
            ..Default::default()
        };
        // SAFETY: info is a valid out-structure with its size set.
        if tid != 0 && unsafe { GetGUIThreadInfo(tid, &mut info) } != 0 {
            (info.active, info.focus)
        } else {
            (0, 0)
        }
    }

    /// Whether `root` is the foreground window and its thread's active window.
    fn is_active(root: Hwnd, tid: u32) -> bool {
        // SAFETY: plain query.
        unsafe { GetForegroundWindow() == root && gui(tid).0 == root }
    }

    fn wait_until(ms: u64, mut done: impl FnMut() -> bool) -> bool {
        let t0 = Instant::now();
        loop {
            if done() {
                return true;
            }
            if t0.elapsed() >= Duration::from_millis(ms) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Longest wait for `activate`'s worker: its own waits plus the probes.
    const WORKER_WAIT_MS: u64 = super::ACTIVATE_WAIT_MS + 2_500;

    /// Make `h`'s top-level window the environment's foreground and active window, and (with
    /// `focus_child`) give a child `h` the keyboard focus unless the focus is already in it.
    /// Activation sends messages to other threads with no time bound (Wine's set_active_window
    /// and set_focus_window: WM_NCACTIVATE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_KILLFOCUS,
    /// WM_SETFOCUS), so it runs on a worker thread the helper waits for at most
    /// `WORKER_WAIT_MS`; a worker still blocked then marks the helper poisoned (it exits after
    /// its reply, so the controller starts a fresh one). Not under a display driver that reaches
    /// the Mac (`guest_display`): there activation would raise and key the Mac window.
    pub fn activate(h: Hwnd, focus_child: bool) -> Focus {
        if !guest_display() {
            return Focus {
                error: Some(
                    "display desktop: the window is not activated (that would raise it on the Mac); input posted".into(),
                ),
                ..Default::default()
            };
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("activate".into())
            .spawn(move || {
                let _ = tx.send(activate_here(h, focus_child));
            });
        if spawned.is_err() {
            return Focus {
                error: Some("could not start the activation thread".into()),
                ..Default::default()
            };
        }
        match rx.recv_timeout(Duration::from_millis(WORKER_WAIT_MS)) {
            Ok(f) => f,
            Err(_) => {
                super::POISONED.store(true, std::sync::atomic::Ordering::SeqCst);
                Focus {
                    error: Some(format!(
                        "activation blocked: a window did not answer an activation message within {WORKER_WAIT_MS} ms (input posted; the helper restarts)"
                    )),
                    ms: WORKER_WAIT_MS,
                    ..Default::default()
                }
            }
        }
    }

    fn activate_here(h: Hwnd, focus_child: bool) -> Focus {
        let t0 = Instant::now();
        // SAFETY: plain queries on a validated window.
        let root = unsafe { GetAncestor(h, GA_ROOT) };
        let root = if root == 0 { h } else { root };
        let mut f = Focus {
            root,
            ..Default::default()
        };
        // SAFETY: plain queries.
        let (tid, me) = unsafe {
            (
                GetWindowThreadProcessId(root, std::ptr::null_mut()),
                GetCurrentThreadId(),
            )
        };
        let fail = |mut f: Focus, e: String| {
            f.error = Some(e);
            f.ms = t0.elapsed().as_millis() as u64;
            f
        };
        if tid == 0 {
            return fail(f, format!("no such window: {root}"));
        }
        // SAFETY: plain query.
        if unsafe { IsWindowEnabled(root) } == 0 {
            return fail(
                f,
                format!("window {root} is disabled (a modal dialog of it is open): not activated"),
            );
        }
        if is_hung(root) {
            return fail(f, format!("window {root} is not responding: not activated"));
        }
        if is_active(root, tid) {
            f.already = true;
        } else {
            // SAFETY: a top-level window of this desktop (the wineserver refuses others).
            let mut set = unsafe { SetForegroundWindow(root) } != 0;
            if !set {
                // Wine's foreground lock: retry sharing the foreground thread's input.
                // SAFETY: plain query.
                let fg = unsafe { GetForegroundWindow() };
                let fg_tid = if fg == 0 {
                    0
                } else {
                    // SAFETY: plain query on a window handle.
                    unsafe { GetWindowThreadProcessId(fg, std::ptr::null_mut()) }
                };
                if fg_tid != 0 && fg_tid != me && !is_hung(fg) {
                    // SAFETY: attaching this worker thread's input; detached right after (a
                    // worker blocked in between is abandoned with the whole helper).
                    if unsafe { AttachThreadInput(me, fg_tid, 1) } != 0 {
                        // SAFETY: a window of this desktop.
                        set = unsafe { SetForegroundWindow(root) } != 0;
                        // SAFETY: undoing our own attachment.
                        unsafe { AttachThreadInput(me, fg_tid, 0) };
                        f.attached = true;
                    }
                }
            }
            if !set {
                return fail(f, "SetForegroundWindow was refused".into());
            }
            if !wait_until(super::ACTIVATE_WAIT_MS, || is_active(root, tid)) {
                return fail(
                    f,
                    format!(
                        "window {root} did not become the active window within {} ms",
                        super::ACTIVATE_WAIT_MS
                    ),
                );
            }
        }
        f.ok = true;
        if focus_child && h != root {
            let (_, focus) = gui(tid);
            // SAFETY: plain query.
            let inside = focus == h || (focus != 0 && unsafe { IsChild(h, focus) } != 0);
            if !inside {
                // SetFocus works only on the caller's input: share the window thread's for it.
                // SAFETY: attaching our own thread; detached right after.
                if unsafe { AttachThreadInput(me, tid, 1) } != 0 {
                    // SAFETY: plain calls on a window handle (a stale one only makes SetFocus
                    // fail); the detach undoes the attach that just succeeded.
                    unsafe {
                        SetFocus(h);
                        AttachThreadInput(me, tid, 0);
                    }
                }
                // a control may pass the focus on to a child (a combo box to its edit)
                // SAFETY: plain query.
                let has =
                    |focus: Hwnd| focus == h || (focus != 0 && unsafe { IsChild(h, focus) } != 0);
                if !wait_until(500, || has(gui(tid).1)) {
                    f.child_focus_failed = true;
                    f.error = Some(format!("window {h} did not take the keyboard focus"));
                }
            }
        }
        f.ms = t0.elapsed().as_millis() as u64;
        f
    }

    /// Whether this desktop's display driver keeps activation and the cursor inside the guest:
    /// winemagic (headless), or Wine's null driver (no driver module). Any other driver
    /// (winemac for display "desktop", whose SetCursorPos warps the Mac's pointer and whose
    /// activation raises and keys the Mac window; winex11, winewayland) counts as reaching the
    /// host. The driver is loaded first (GetDC), then looked up among this process's modules.
    pub fn guest_display() -> bool {
        static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *OK.get_or_init(|| {
            let loaded = |n: &str| {
                let w: Vec<u16> = n.encode_utf16().chain(Some(0)).collect();
                // SAFETY: a NUL-terminated module name.
                unsafe { GetModuleHandleW(w.as_ptr()) != 0 }
            };
            // SAFETY: the screen DC is released at once.
            unsafe {
                let dc = GetDC(0);
                if dc != 0 {
                    ReleaseDC(0, dc);
                }
            }
            loaded("winemagic.drv")
                || !["winemac.drv", "winex11.drv", "winewayland.drv"]
                    .iter()
                    .any(|n| loaded(n))
        })
    }

    fn send(inputs: &[Input]) -> Result<(), String> {
        // SAFETY: a valid array of `inputs.len()` INPUT structs of the declared size.
        let n = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<Input>() as i32,
            )
        };
        if n as usize == inputs.len() {
            Ok(())
        } else {
            Err(format!(
                "SendInput delivered {n} of {} events",
                inputs.len()
            ))
        }
    }

    fn key_input(vk: u32, down: bool) -> Input {
        // SAFETY: plain call (MAPVK_VK_TO_VSC = 0).
        let scan = unsafe { MapVirtualKeyW(vk, 0) } as u16;
        let mut flags = if down { 0 } else { KEYEVENTF_KEYUP };
        if crate::keys::extended(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        Input {
            kind: INPUT_KEYBOARD,
            u: InputUnion {
                ki: KeybdInput {
                    vk: vk as u16,
                    scan,
                    flags,
                    time: 0,
                    extra: 0,
                },
            },
        }
    }

    fn mouse_input(dx: i32, dy: i32, flags: u32) -> Input {
        Input {
            kind: INPUT_MOUSE,
            u: InputUnion {
                mi: MouseInput {
                    dx,
                    dy,
                    mouse_data: 0,
                    flags,
                    time: 0,
                    extra: 0,
                },
            },
        }
    }

    /// Ok while `root` is the foreground window (checked right before input is sent; a guest
    /// window can take the foreground at any time).
    pub fn still_foreground(root: Hwnd) -> Result<(), String> {
        // SAFETY: plain query.
        let fg = unsafe { GetForegroundWindow() };
        if fg == root {
            Ok(())
        } else {
            Err(format!(
                "window {root} lost the foreground to {fg} before the input was sent"
            ))
        }
    }

    /// Press the chord as hardware input: modifiers and key down, `hold_ms`, then up. The
    /// release is sent even if the press was cut short, so no key stays down.
    pub fn keys(chord: crate::keys::Chord, hold_ms: u32) -> Result<(), String> {
        let (press, release) = chord.strokes();
        let down: Vec<Input> = press.iter().map(|&(vk, d)| key_input(vk, d)).collect();
        let up: Vec<Input> = release.iter().map(|&(vk, d)| key_input(vk, d)).collect();
        // the input guard: the foreground window and its focused control get the keys
        crate::imp::guard_foreground()?;
        let r = send(&down);
        std::thread::sleep(Duration::from_millis(u64::from(hold_ms)));
        let r2 = send(&up);
        r.and(r2)
    }

    /// The screen point of client point `p` of `target` when a hardware click there reaches
    /// `root`'s window tree (it is still the foreground window and no other top-level window
    /// covers the point); otherwise why not. Nothing is sent.
    pub fn click_point(root: Hwnd, target: Hwnd, p: Point) -> Result<Point, String> {
        still_foreground(root)?;
        let mut s = p;
        // SAFETY: s is a valid in/out point; 0 = screen coordinates.
        unsafe { MapWindowPoints(target, 0, &mut s, 1) };
        // SAFETY: plain query with a by-value point.
        let under = unsafe { WindowFromPoint(s) };
        let under_root = if under == 0 {
            0
        } else {
            // SAFETY: plain query on a window handle; a stale one returns 0.
            unsafe { GetAncestor(under, GA_ROOT) }
        };
        if under_root != root {
            return Err(format!(
                "the point ({}, {}) on screen is covered by window {under_root}",
                s.x, s.y
            ));
        }
        Ok(s)
    }

    /// Click `button` ("left", "right", "double") at screen point `s` as hardware input, each
    /// press held `hold_ms` (a double click's at most 40 ms).
    pub fn click(s: Point, button: &str, hold_ms: u32, settle_ms: u32) -> Result<(), String> {
        let mut was = Point::default();
        // SAFETY: valid out-pointer.
        let before = (unsafe { GetCursorPos(&mut was) } != 0).then_some((was.x, was.y));
        // SAFETY: GetSystemMetrics has no preconditions.
        let (o, size) = unsafe {
            (
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                ),
                (
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                ),
            )
        };
        let (ax, ay) = crate::pump::absolute(s.x, s.y, o, size);
        send(&[mouse_input(
            ax,
            ay,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )])?;
        // The absolute range is 0..65535: make the pixel exact.
        let mut at = Point::default();
        // SAFETY: valid out-pointer; SetCursorPos stays in the guest (hardware_mouse_ok).
        unsafe {
            if GetCursorPos(&mut at) != 0 && (at.x != s.x || at.y != s.y) {
                SetCursorPos(s.x, s.y);
            }
        }
        // A person moves the pointer, then presses. Games that track the pointer once per
        // frame (Source's VGUI: the panel under the cursor as of the last frame takes the
        // press) missed a press sent in the same instant as the move: DoD:S and CS:S menu
        // buttons ignored every click and took the same click 1.5 s later, with the pointer
        // already there (games-steam.md). The move gets a few frames first.
        if before != Some((s.x, s.y)) {
            std::thread::sleep(Duration::from_millis(u64::from(settle_ms)));
        }
        let (dn, up) = match button {
            "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        };
        let presses = if button == "double" { 2 } else { 1 };
        for i in 0..presses {
            // the input guard: the window under the pointer now gets the press (a popup may
            // have taken the point during the settle time)
            // SAFETY: plain query with a by-value point.
            crate::imp::guard_final(unsafe { WindowFromPoint(s) })?;
            send(&[mouse_input(0, 0, dn)])?;
            // a double click's two presses are quick (well inside the double-click time)
            let ms = if presses == 2 {
                hold_ms.min(40)
            } else {
                hold_ms
            };
            std::thread::sleep(Duration::from_millis(u64::from(ms)));
            send(&[mouse_input(0, 0, up)])?;
            if i + 1 < presses {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settle_defaults_and_clamps() {
        assert_eq!(settle(None), Ok(MOVE_SETTLE_MS));
        assert_eq!(settle(Some("")), Ok(MOVE_SETTLE_MS));
        assert_eq!(settle(Some("0")), Ok(0));
        assert_eq!(settle(Some("999999")), Ok(HOLD_MAX_MS));
        assert!(settle(Some("x")).is_err());
    }

    #[test]
    fn hold_defaults_and_clamps() {
        assert_eq!(hold(None), Ok(HOLD_DEFAULT_MS));
        assert_eq!(hold(Some("0")), Ok(0));
        assert_eq!(hold(Some("120")), Ok(120));
        assert_eq!(hold(Some("999999")), Ok(HOLD_MAX_MS));
        assert_eq!(hold(Some("-5")), Ok(0));
        assert!(hold(Some("x")).is_err());
    }

    #[test]
    fn focus_and_delivery_are_appended_to_the_reply() {
        let f = Focus {
            root: 42,
            ok: true,
            ms: 7,
            ..Default::default()
        };
        let s = annotate("{\"ok\":true}".into(), &f, "input", None);
        assert_eq!(
            s,
            "{\"ok\":true,\"focus\":{\"window\":42,\"foreground\":true,\"already\":false,\"ms\":7},\"delivery\":\"input\"}"
        );
        let f = Focus {
            error: Some("x \"y\"".into()),
            ..Default::default()
        };
        let s = annotate("{}".into(), &f, "messages", Some("n"));
        assert!(s.starts_with("{\"focus\":"), "{s}");
        assert!(s.contains("\"error\":\"x \\\"y\\\"\"") && s.ends_with("\"note\":\"n\"}"));
    }
}
