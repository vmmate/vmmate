//! vmmate-playinput: scripted game input inside a CrossOver bottle (test tool, never shipped;
//! docs/designs/gameplay-both-runtimes.md).
//!
//! games-v2 play runs replay one per-title script (`scripts/gameplay.py`, one timer) on both
//! runtimes. On vmmate the controller's in-guest tools deliver it. On CrossOver this program,
//! run with CrossOver's own `wine` in the run's throwaway bottle copy, does it: it makes the
//! game's window the bottle's foreground window and sends the bottle's keyboard and mouse
//! (SendInput), which every reader sees (WM_KEYDOWN, raw input, DirectInput, GetAsyncKeyState).
//!
//! Protocol: one request per stdin line, one JSON reply per stdout line. A request may start
//! with `#<id>` (a decimal number); its reply then carries `"id":<id>`, so a caller that gave up
//! on a slow reply can tell it from the answer to its next request.
//!   ping                              -> {"ok":true,"driver":"winemac.drv"|...}
//!   find <exe-name>                   -> the game's window: the largest visible top-level window
//!                                        of a process with that image name, not one of Wine's own
//!   key <hwnd> <chord> <hold_ms>      -> chord as hardware input, held hold_ms (vmmate-helper's
//!                                        key names, e.g. w, space, enter, ctrl+s)
//!   click <hwnd> <left|right> <hold_ms> -> a button press where the guest cursor is
//!   quit
//!
//! Never anything on the Mac: no CGEvent, no Mac focus. A click never moves the cursor, because
//! under winemac an injected move warps the Mac's pointer (win32u's send_hardware_message calls the
//! driver's SetCursorPos). Activation inside the bottle keys and orders the game's own Mac window
//! but does not activate the app: winemac activates only within 2 s of a Mac hotkey or systray
//! click (`activate_on_following_focus`).

#![cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "the host build only compiles the platform-independent parts for tests"
    )
)]

#[path = "../../vmmate-helper/src/keys.rs"]
mod keys;

/// Longest request line accepted (bytes); longer lines are refused.
const MAX_LINE: usize = 4096;
/// Longest hold of a key or button.
const HOLD_MAX_MS: u32 = 5_000;
/// Longest wait for the game's window to become the foreground window.
const ACTIVATE_WAIT_MS: u64 = 2_000;

/// Window classes that belong to Wine itself, never the game's window.
const WINE_CLASSES: &[&str] = &[
    "Shell_TrayWnd",
    "#32769",
    "WineDbg",
    "ConsoleWindowClass",
    "tooltips_class32",
    "IME",
    "MSCTFIME UI",
];

#[derive(Debug, PartialEq, Eq)]
enum Req {
    Ping,
    Quit,
    Find(String),
    Key {
        hwnd: isize,
        chord: keys::Chord,
        hold: u32,
    },
    Click {
        hwnd: isize,
        right: bool,
        hold: u32,
    },
}

fn hold(s: Option<&str>) -> Result<u32, String> {
    match s {
        None => Ok(50),
        Some(v) => v
            .parse::<i64>()
            .map(|n| n.clamp(0, i64::from(HOLD_MAX_MS)) as u32)
            .map_err(|_| format!("bad hold_ms {v:?}")),
    }
}

fn hwnd(s: Option<&str>) -> Result<isize, String> {
    let v = s.ok_or("missing hwnd")?;
    match v.parse::<isize>() {
        Ok(h) if h != 0 => Ok(h),
        _ => Err(format!("bad hwnd {v:?}")),
    }
}

/// Splits an optional leading `#<id>` off a request line: (id, rest of the line).
fn split_id(line: &str) -> Result<(Option<u64>, &str), String> {
    let Some(rest) = line.strip_prefix('#') else {
        return Ok((None, line));
    };
    let (num, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let id = num
        .parse::<u64>()
        .map_err(|_| format!("bad request id {num:?}"))?;
    Ok((Some(id), rest.trim_start()))
}

/// The reply with `"id":<id>` first when the request had one.
fn with_id(reply: &str, id: Option<u64>) -> String {
    match (id, reply.strip_prefix('{')) {
        (Some(id), Some(body)) => format!("{{\"id\":{id},{body}"),
        _ => reply.to_string(),
    }
}

fn parse(line: &str) -> Result<Req, String> {
    if line.len() > MAX_LINE {
        return Err("request too long".into());
    }
    let mut w = line.split_whitespace();
    let cmd = w.next().ok_or("empty request")?;
    let r = match cmd {
        "ping" => Req::Ping,
        "quit" => Req::Quit,
        "find" => Req::Find(w.next().ok_or("missing exe name")?.to_ascii_lowercase()),
        "key" => {
            let h = hwnd(w.next())?;
            let chord = keys::parse(w.next().ok_or("missing key")?)?;
            Req::Key {
                hwnd: h,
                chord,
                hold: hold(w.next())?,
            }
        }
        "click" => {
            let h = hwnd(w.next())?;
            let right = match w.next().unwrap_or("left") {
                "left" => false,
                "right" => true,
                b => return Err(format!("bad button {b:?} (left, right)")),
            };
            Req::Click {
                hwnd: h,
                right,
                hold: hold(w.next())?,
            }
        }
        other => return Err(format!("unknown command {other:?}")),
    };
    if w.next().is_some() {
        return Err("too many arguments".into());
    }
    Ok(r)
}

/// One top-level window as `find` sees it.
#[derive(Debug, Clone)]
struct Win {
    hwnd: isize,
    pid: u32,
    class: String,
    title: String,
    rect: [i32; 4],
    image: String,
}

/// The game's window among `wins`: visible top-level windows of a process whose image file
/// name is `exe` (case-insensitive), not one of Wine's own classes; the largest one wins.
fn pick(wins: &[Win], exe: &str) -> Option<Win> {
    wins.iter()
        .filter(|w| {
            let base = w.image.rsplit(['\\', '/']).next().unwrap_or("");
            base.eq_ignore_ascii_case(exe) && !WINE_CLASSES.contains(&w.class.as_str())
        })
        .max_by_key(|w| {
            i64::from(w.rect[2] - w.rect[0]).abs() * i64::from(w.rect[3] - w.rect[1]).abs()
        })
        .cloned()
}

fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn err_json(e: &str) -> String {
    let mut s = String::from("{\"ok\":false,\"error\":");
    json_str(&mut s, e);
    s.push('}');
    s
}

fn win_json(w: &Win) -> String {
    let mut s = format!(
        "{{\"ok\":true,\"hwnd\":{},\"pid\":{},\"class\":",
        w.hwnd, w.pid
    );
    json_str(&mut s, &w.class);
    s.push_str(",\"title\":");
    json_str(&mut s, &w.title);
    s.push_str(&format!(
        ",\"rect\":[{},{},{},{}]}}",
        w.rect[0], w.rect[1], w.rect[2], w.rect[3]
    ));
    s
}

#[cfg(windows)]
mod imp {
    use super::{ACTIVATE_WAIT_MS, Win};
    use std::time::{Duration, Instant};

    type Hwnd = isize;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        flags: u32,
        time: u32,
        extra: usize,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeybdInput {
        vk: u16,
        scan: u16,
        flags: u32,
        time: u32,
        extra: usize,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    union InputUnion {
        mi: MouseInput,
        ki: KeybdInput,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Input {
        kind: u32,
        u: InputUnion,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        l: i32,
        t: i32,
        r: i32,
        b: i32,
    }

    const INPUT_MOUSE: u32 = 0;
    const INPUT_KEYBOARD: u32 = 1;
    const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
    const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
    const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
    const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    const GA_ROOT: u32 = 2;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SendInput(n: u32, inputs: *const Input, size: i32) -> u32;
        fn MapVirtualKeyW(code: u32, map_type: u32) -> u32;
        fn EnumWindows(cb: extern "system" fn(Hwnd, isize) -> i32, lparam: isize) -> i32;
        fn IsWindowVisible(h: Hwnd) -> i32;
        fn IsWindow(h: Hwnd) -> i32;
        fn GetWindowRect(h: Hwnd, r: *mut Rect) -> i32;
        fn GetClassNameW(h: Hwnd, buf: *mut u16, n: i32) -> i32;
        fn GetWindowTextW(h: Hwnd, buf: *mut u16, n: i32) -> i32;
        fn GetWindowThreadProcessId(h: Hwnd, pid: *mut u32) -> u32;
        fn GetAncestor(h: Hwnd, flags: u32) -> Hwnd;
        fn GetForegroundWindow() -> Hwnd;
        fn SetForegroundWindow(h: Hwnd) -> i32;
        fn AttachThreadInput(a: u32, b: u32, attach: i32) -> i32;
        fn GetDC(h: Hwnd) -> isize;
        fn ReleaseDC(h: Hwnd, dc: isize) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn CloseHandle(h: isize) -> i32;
        fn QueryFullProcessImageNameW(p: isize, flags: u32, buf: *mut u16, n: *mut u32) -> i32;
        fn GetModuleHandleW(name: *const u16) -> isize;
    }

    fn wide(buf: &[u16], n: usize) -> String {
        String::from_utf16_lossy(&buf[..n.min(buf.len())])
    }

    extern "system" fn collect(h: Hwnd, lparam: isize) -> i32 {
        // SAFETY: lparam is the &mut Vec<Hwnd> that `windows` passes to EnumWindows, alive for the
        // whole (synchronous) enumeration.
        let v = unsafe { &mut *(lparam as *mut Vec<Hwnd>) };
        v.push(h);
        1
    }

    fn image(pid: u32) -> String {
        // SAFETY: plain call; a 0 handle is checked.
        let p = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if p == 0 {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        // SAFETY: buf holds n UTF-16 units; p is the handle opened above, closed right after.
        let ok = unsafe { QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut n) } != 0;
        // SAFETY: closing our own handle.
        unsafe { CloseHandle(p) };
        if ok {
            wide(&buf, n as usize)
        } else {
            String::new()
        }
    }

    /// The visible top-level windows of this desktop (the bottle's).
    pub fn windows() -> Vec<Win> {
        let mut hs: Vec<Hwnd> = Vec::new();
        // SAFETY: `collect` only pushes into the Vec passed as lparam, which outlives the call.
        unsafe { EnumWindows(collect, &mut hs as *mut Vec<Hwnd> as isize) };
        let mut out = Vec::new();
        for h in hs {
            // SAFETY: plain queries on a window handle (a stale one fails harmlessly).
            if unsafe { IsWindowVisible(h) } == 0 {
                continue;
            }
            let mut r = Rect::default();
            let mut cls = [0u16; 256];
            let mut title = [0u16; 256];
            let mut pid = 0u32;
            // SAFETY: valid out-pointers and buffer sizes.
            let (nc, nt) = unsafe {
                GetWindowRect(h, &mut r);
                GetWindowThreadProcessId(h, &mut pid);
                (
                    GetClassNameW(h, cls.as_mut_ptr(), cls.len() as i32),
                    GetWindowTextW(h, title.as_mut_ptr(), title.len() as i32),
                )
            };
            out.push(Win {
                hwnd: h,
                pid,
                class: wide(&cls, nc.max(0) as usize),
                title: wide(&title, nt.max(0) as usize),
                rect: [r.l, r.t, r.r, r.b],
                image: image(pid),
            });
        }
        out
    }

    /// The display driver this bottle uses (winemac.drv under CrossOver), for the record.
    pub fn driver() -> &'static str {
        // SAFETY: the screen DC is released at once; loading the driver is its side effect.
        unsafe {
            let dc = GetDC(0);
            if dc != 0 {
                ReleaseDC(0, dc);
            }
        }
        for n in [
            "winemac.drv",
            "winex11.drv",
            "winewayland.drv",
            "winemagic.drv",
        ] {
            let w: Vec<u16> = n.encode_utf16().chain(Some(0)).collect();
            // SAFETY: a NUL-terminated module name.
            if unsafe { GetModuleHandleW(w.as_ptr()) } != 0 {
                return n;
            }
        }
        "none"
    }

    /// Make `h`'s top-level window the bottle's foreground window (bounded: the activation
    /// messages go to the game's thread, which may be busy). Ok(already) or why not.
    pub fn activate(h: Hwnd) -> Result<bool, String> {
        // SAFETY: plain queries.
        let root = unsafe {
            if IsWindow(h) == 0 {
                return Err(format!("no such window: {h}"));
            }
            let r = GetAncestor(h, GA_ROOT);
            if r == 0 { h } else { r }
        };
        // SAFETY: plain query.
        if unsafe { GetForegroundWindow() } == root {
            return Ok(true);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("activate".into())
            .spawn(move || {
                // SAFETY: a top-level window of this desktop (the wineserver refuses others).
                let mut set = unsafe { SetForegroundWindow(root) } != 0;
                if !set {
                    // Wine's foreground lock: retry sharing the foreground thread's input.
                    // SAFETY: plain queries; the attachment is undone right after.
                    unsafe {
                        let fg = GetForegroundWindow();
                        let me = GetCurrentThreadId();
                        let fg_tid = if fg == 0 {
                            0
                        } else {
                            GetWindowThreadProcessId(fg, std::ptr::null_mut())
                        };
                        if fg_tid != 0 && fg_tid != me && AttachThreadInput(me, fg_tid, 1) != 0 {
                            set = SetForegroundWindow(root) != 0;
                            AttachThreadInput(me, fg_tid, 0);
                        }
                    }
                }
                let _ = tx.send(set);
            })
            .map_err(|e| format!("activation thread: {e}"))?;
        match rx.recv_timeout(Duration::from_millis(ACTIVATE_WAIT_MS + 2_000)) {
            Ok(true) => {}
            Ok(false) => return Err("SetForegroundWindow was refused".into()),
            Err(_) => {
                return Err(format!(
                    "activation blocked: window {root} did not answer within {} ms",
                    ACTIVATE_WAIT_MS + 2_000
                ));
            }
        }
        let t0 = Instant::now();
        // SAFETY: plain query.
        while unsafe { GetForegroundWindow() } != root {
            if t0.elapsed() > Duration::from_millis(ACTIVATE_WAIT_MS) {
                return Err(format!(
                    "window {root} did not become the foreground window"
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(false)
    }

    fn send(inputs: &[Input]) -> Result<(), String> {
        // SAFETY: a valid array of inputs.len() INPUT structs of the declared size.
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

    fn button(flags: u32) -> Input {
        Input {
            kind: INPUT_MOUSE,
            u: InputUnion {
                mi: MouseInput {
                    dx: 0,
                    dy: 0,
                    mouse_data: 0,
                    flags,
                    time: 0,
                    extra: 0,
                },
            },
        }
    }

    /// The chord as hardware input, held `hold_ms`; the release is always sent.
    pub fn keys(chord: crate::keys::Chord, hold_ms: u32) -> Result<(), String> {
        let (press, release) = chord.strokes();
        let down: Vec<Input> = press.iter().map(|&(vk, d)| key_input(vk, d)).collect();
        let up: Vec<Input> = release.iter().map(|&(vk, d)| key_input(vk, d)).collect();
        let r = send(&down);
        std::thread::sleep(Duration::from_millis(u64::from(hold_ms)));
        r.and(send(&up))
    }

    /// A button press where the cursor is (no move: see the module doc).
    pub fn click(right: bool, hold_ms: u32) -> Result<(), String> {
        let (dn, up) = if right {
            (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
        } else {
            (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
        };
        let r = send(&[button(dn)]);
        std::thread::sleep(Duration::from_millis(u64::from(hold_ms)));
        r.and(send(&[button(up)]))
    }
}

#[cfg(windows)]
fn handle(req: Req) -> (String, bool) {
    let t0 = std::time::Instant::now();
    let ms = |s: String| {
        let body = s.strip_suffix('}').unwrap_or(&s).to_string();
        format!("{body},\"ms\":{}}}", t0.elapsed().as_millis())
    };
    match req {
        Req::Ping => {
            let mut s = String::from("{\"ok\":true,\"driver\":");
            json_str(&mut s, imp::driver());
            s.push('}');
            (s, false)
        }
        Req::Quit => ("{\"ok\":true}".into(), true),
        Req::Find(exe) => match pick(&imp::windows(), &exe) {
            Some(w) => (win_json(&w), false),
            None => (err_json(&format!("no visible window of {exe}")), false),
        },
        Req::Key { hwnd, chord, hold } => {
            let r =
                imp::activate(hwnd).and_then(|already| imp::keys(chord, hold).map(|()| already));
            (
                ms(match r {
                    Ok(a) => {
                        format!("{{\"ok\":true,\"delivery\":\"input\",\"already_foreground\":{a}}}")
                    }
                    Err(e) => err_json(&e),
                }),
                false,
            )
        }
        Req::Click { hwnd, right, hold } => {
            let r =
                imp::activate(hwnd).and_then(|already| imp::click(right, hold).map(|()| already));
            (
                ms(match r {
                    Ok(a) => format!(
                        "{{\"ok\":true,\"delivery\":\"input (button only, no pointer move)\",\"already_foreground\":{a}}}"
                    ),
                    Err(e) => err_json(&e),
                }),
                false,
            )
        }
    }
}

#[cfg(windows)]
fn main() {
    use std::io::{BufRead, Write};
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (id, req) = match split_id(line) {
            Ok((id, rest)) => (id, parse(rest)),
            Err(e) => (None, Err(e)),
        };
        let (reply, stop) = match req {
            Ok(r) => handle(r),
            Err(e) => (err_json(&e), false),
        };
        let reply = with_id(&reply, id);
        if writeln!(out, "{reply}").and_then(|()| out.flush()).is_err() || stop {
            break;
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("vmmate-playinput runs inside a Windows environment (x86_64-pc-windows-gnu)");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_parse() {
        assert_eq!(parse("ping"), Ok(Req::Ping));
        assert_eq!(parse("find Godot.EXE"), Ok(Req::Find("godot.exe".into())));
        match parse("key 65538 w 1500").unwrap() {
            Req::Key { hwnd, chord, hold } => {
                assert_eq!((hwnd, chord.vk, hold), (65538, 0x57, 1500));
            }
            r => panic!("{r:?}"),
        }
        assert!(matches!(
            parse("key 1 space"),
            Ok(Req::Key { hold: 50, .. })
        ));
        assert!(matches!(
            parse("key 1 w 999999"),
            Ok(Req::Key {
                hold: HOLD_MAX_MS,
                ..
            })
        ));
        assert!(matches!(
            parse("click 7 right 30"),
            Ok(Req::Click {
                hwnd: 7,
                right: true,
                hold: 30
            })
        ));
        for bad in [
            "",
            "key",
            "key 0 w",
            "key x w",
            "key 1 nope",
            "click 1 middle",
            "key 1 w 5 6",
            "jump",
            "key 1 w x",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(parse(&format!("find {}", "a".repeat(MAX_LINE))).is_err());
    }

    fn w(h: isize, class: &str, image: &str, side: i32) -> Win {
        Win {
            hwnd: h,
            pid: 1,
            class: class.into(),
            title: String::new(),
            rect: [0, 0, side, side],
            image: image.into(),
        }
    }

    #[test]
    fn the_game_window_is_the_largest_of_its_process() {
        let ws = [
            w(1, "Shell_TrayWnd", "C:\\windows\\explorer.exe", 9000),
            w(2, "Engine", "C:\\games\\x\\Godot_v4.exe", 100),
            w(3, "Engine", "C:\\games\\x\\Godot_v4.exe", 1080),
            w(4, "IME", "C:\\games\\x\\Godot_v4.exe", 5000),
            w(5, "Other", "C:\\other.exe", 4000),
        ];
        assert_eq!(pick(&ws, "godot_v4.exe").map(|w| w.hwnd), Some(3));
        assert!(pick(&ws, "missing.exe").is_none());
    }

    #[test]
    fn request_ids_round_trip() {
        assert_eq!(split_id("ping"), Ok((None, "ping")));
        assert_eq!(split_id("#42 key 1 w 50"), Ok((Some(42), "key 1 w 50")));
        assert_eq!(split_id("#7"), Ok((Some(7), "")));
        assert!(split_id("#x ping").is_err() && split_id("#-1 ping").is_err());
        assert_eq!(with_id("{\"ok\":true}", Some(3)), "{\"id\":3,\"ok\":true}");
        assert_eq!(with_id("{\"ok\":true}", None), "{\"ok\":true}");
        assert!(parse(split_id("#7").unwrap().1).is_err());
    }

    #[test]
    fn replies_are_json() {
        assert_eq!(
            err_json("a \"b\"\n"),
            "{\"ok\":false,\"error\":\"a \\\"b\\\"\\u000a\"}"
        );
        let s = win_json(&w(3, "C\"", "x.exe", 10));
        assert!(
            s.starts_with("{\"ok\":true,\"hwnd\":3,") && s.ends_with("\"rect\":[0,0,10,10]}"),
            "{s}"
        );
    }
}
