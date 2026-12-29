//! The appbar probe for M-DT1 (docs/designs/desktop-appbar.md): registers two bars on the top
//! edge and one on the left through `SHAppBarMessage`, as a docking app does (ABM_NEW, then
//! ABM_QUERYPOS / ABM_SETPOS and a re-query on ABN_POSCHANGED), checks that the reserved rects do
//! not overlap and that removing the first bar lets the second move up, prints ABM_GETTASKBARPOS
//! and ABM_GETSTATE, and removes the bars. One line per step; exit 0 when every check holds, 1
//! when one fails, 2 when SHAppBarMessage is not served at all (no `WineAppBar` window: the
//! switch is off).
//!
//!   cargo build -p vmmate-desktop --example appbar-probe --target x86_64-pc-windows-gnu --release
//!   VMMATE_DESKTOP_APPBAR=1 wine appbar-probe.exe

#[cfg(windows)]
fn main() {
    std::process::exit(probe::run());
}

#[cfg(not(windows))]
fn main() {
    eprintln!("appbar-probe runs inside a Windows environment");
    std::process::exit(2);
}

#[cfg(windows)]
mod probe {
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::UI::Shell::{
        ABE_LEFT, ABE_TOP, ABM_GETSTATE, ABM_GETTASKBARPOS, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE,
        ABM_SETPOS, APPBARDATA, SHAppBarMessage,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetDesktopWindow,
        GetSystemMetrics, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN,
        WM_APP, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::w;

    const CALLBACK: u32 = WM_APP + 7;

    struct Bar {
        hwnd: HWND,
        edge: u32,
        thickness: i32,
        rc: RECT,
    }

    unsafe extern "system" fn proc_(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if m == CALLBACK {
            return LRESULT(0);
        }
        // SAFETY: forwards this window procedure's own arguments.
        unsafe { DefWindowProcW(h, m, wp, lp) }
    }

    fn abd(hwnd: HWND, edge: u32, rc: RECT) -> APPBARDATA {
        APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: hwnd,
            uCallbackMessage: CALLBACK,
            uEdge: edge,
            rc,
            lParam: LPARAM(0),
        }
    }

    fn msg(m: u32, d: &mut APPBARDATA) -> usize {
        // SAFETY: d is a valid APPBARDATA with cbSize set.
        unsafe { SHAppBarMessage(m, d) }
    }

    fn pump() -> usize {
        let mut n = 0;
        let mut m = MSG::default();
        // SAFETY: m is a writable MSG; messages of this thread only.
        while unsafe { PeekMessageW(&mut m, None, 0, 0, PM_REMOVE) }.as_bool() {
            if m.message == CALLBACK {
                n += 1;
            }
            // SAFETY: m was just filled by PeekMessageW.
            unsafe { DispatchMessageW(&m) };
        }
        n
    }

    /// QUERYPOS the full edge, keep the thickness on the clipped inner side, SETPOS.
    fn place(b: &mut Bar, cx: i32, cy: i32) -> bool {
        let full = match b.edge {
            ABE_LEFT => RECT {
                left: 0,
                top: 0,
                right: b.thickness,
                bottom: cy,
            },
            _ => RECT {
                left: 0,
                top: 0,
                right: cx,
                bottom: b.thickness,
            },
        };
        let mut d = abd(b.hwnd, b.edge, full);
        if msg(ABM_QUERYPOS, &mut d) == 0 {
            return false;
        }
        match b.edge {
            ABE_LEFT => d.rc.right = d.rc.left + b.thickness,
            _ => d.rc.bottom = d.rc.top + b.thickness,
        }
        let ok = msg(ABM_SETPOS, &mut d) != 0;
        b.rc = d.rc;
        ok
    }

    fn overlap(a: &RECT, b: &RECT) -> bool {
        a.left.max(b.left) < a.right.min(b.right) && a.top.max(b.top) < a.bottom.min(b.bottom)
    }

    pub fn run() -> i32 {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc_),
            lpszClassName: w!("vmmate-appbar-probe"),
            ..Default::default()
        };
        // SAFETY: wc is initialised; the class name is a static wide string.
        unsafe { RegisterClassW(&wc) };
        // SAFETY: plain metric queries.
        let (cx, cy) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        println!("screen {cx}x{cy}");
        let mut bars: Vec<Bar> = Vec::new();
        for (edge, thickness) in [(ABE_TOP, 20), (ABE_TOP, 12), (ABE_LEFT, 16)] {
            // SAFETY: the class is registered above; a 0x0 popup is enough for a bar.
            let hwnd = match unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    w!("vmmate-appbar-probe"),
                    w!("appbar-probe"),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    None,
                    None,
                )
            } {
                Ok(h) => h,
                Err(e) => {
                    println!("FAIL window: {e:?}");
                    return 1;
                }
            };
            bars.push(Bar {
                hwnd,
                edge,
                thickness,
                rc: RECT::default(),
            });
        }
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            println!("{} {what}", if ok { "ok  " } else { "FAIL" });
            fails += !ok as i32;
        };
        let mut d = abd(bars[0].hwnd, 0, RECT::default());
        if msg(ABM_NEW, &mut d) == 0 {
            println!(
                "SHAppBarMessage(ABM_NEW) answered 0: no appbar server (VMMATE_DESKTOP_APPBAR unset?)"
            );
            return 2;
        }
        for b in &bars[1..] {
            let mut d = abd(b.hwnd, 0, RECT::default());
            check(msg(ABM_NEW, &mut d) == 1, "ABM_NEW");
        }
        let mut d = abd(bars[0].hwnd, 0, RECT::default());
        check(msg(ABM_NEW, &mut d) == 0, "ABM_NEW twice answers 0");
        // another process's window (the desktop's): VMMate's desktop refuses it, Wine's
        // explorer accepts it: reported, not checked
        // SAFETY: argument-less query.
        let mut d = abd(unsafe { GetDesktopWindow() }, 0, RECT::default());
        let foreign = msg(ABM_NEW, &mut d);
        println!("     ABM_NEW for a window of another process -> {foreign}");
        if foreign != 0 {
            msg(ABM_REMOVE, &mut d);
        }
        for (i, b) in bars.iter_mut().enumerate() {
            check(place(b, cx, cy), "ABM_QUERYPOS + ABM_SETPOS");
            println!("     bar {i} edge {} rc {:?}", b.edge, b.rc);
        }
        let told = pump();
        println!("     ABN_POSCHANGED received: {told}");
        for i in 0..bars.len() {
            for j in i + 1..bars.len() {
                check(
                    !overlap(&bars[i].rc, &bars[j].rc),
                    &format!("bars {i} and {j} apart"),
                );
            }
        }
        check(
            bars[1].rc.top == bars[0].rc.bottom,
            "second top bar stacked under the first",
        );
        let mut d = abd(bars[0].hwnd, 0, RECT::default());
        check(msg(ABM_REMOVE, &mut d) == 1, "ABM_REMOVE");
        // SAFETY: our window, removed from the list first.
        let _ = unsafe { DestroyWindow(bars[0].hwnd) };
        let first = bars.remove(0);
        let _ = first;
        let told = pump();
        check(told >= 1, "the others were told (ABN_POSCHANGED)");
        for b in bars.iter_mut() {
            place(b, cx, cy);
        }
        check(
            bars[0].rc.top == 0,
            "second top bar moved up into the freed space",
        );
        // a bar whose app dies without ABM_REMOVE: VMMate's desktop drops it at the next message
        // and tells the others (Wine's explorer keeps it): reported, not checked
        let mut dead = Bar {
            hwnd: bars[0].hwnd,
            edge: ABE_TOP,
            thickness: 0,
            rc: RECT::default(),
        };
        // SAFETY: the class is registered above.
        if let Ok(h) = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("vmmate-appbar-probe"),
                w!("appbar-probe"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        } {
            dead.hwnd = h;
            dead.thickness = 8;
            let mut d = abd(h, 0, RECT::default());
            msg(ABM_NEW, &mut d);
            place(&mut dead, cx, cy);
            pump();
            // SAFETY: our window, deliberately left on the appbar list.
            let _ = unsafe { DestroyWindow(h) };
            let mut d = abd(
                bars[0].hwnd,
                ABE_TOP,
                RECT {
                    left: 0,
                    top: 0,
                    right: cx,
                    bottom: 1,
                },
            );
            msg(ABM_QUERYPOS, &mut d);
            println!(
                "     dead bar dropped, others told: {}",
                if pump() >= 1 { "yes" } else { "no" }
            );
        }
        let mut d = abd(HWND::default(), 0, RECT::default());
        let r = msg(ABM_GETTASKBARPOS, &mut d);
        println!(
            "     ABM_GETTASKBARPOS -> {r} edge {} rc {:?}",
            d.uEdge, d.rc
        );
        check(r == 1 && d.rc.right > d.rc.left, "ABM_GETTASKBARPOS");
        let mut d = abd(HWND::default(), 0, RECT::default());
        println!("     ABM_GETSTATE -> {:#x}", msg(ABM_GETSTATE, &mut d));
        for b in &bars {
            let mut d = abd(b.hwnd, 0, RECT::default());
            check(msg(ABM_REMOVE, &mut d) == 1, "ABM_REMOVE");
            // SAFETY: our window.
            let _ = unsafe { DestroyWindow(b.hwnd) };
        }
        println!("appbar-probe: {}", if fails == 0 { "PASS" } else { "FAIL" });
        (fails != 0) as i32
    }
}
