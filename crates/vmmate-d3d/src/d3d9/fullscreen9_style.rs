//! The device window's style words on going fullscreen and back (docs/specs/d3d9-tables.md
//! section B, FS-2 to FS-5; WIN, runs 3 and 4). Written from the specification.
//! The window calls that apply them are `Fs9::enter_window` and
//! `restore_entry` in fullscreen9.rs.

/// FS-2's style mask: WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX |
/// WS_MAXIMIZEBOX.
const FS_STYLE: i32 = 0x80CF_0000_u32 as i32;
/// FS-2's extended style mask: WS_EX_TOOLWINDOW | WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE.
const FS_EXSTYLE: i32 = 0x0000_0380;
const WS_VISIBLE: i32 = 0x1000_0000;
const WS_EX_TOPMOST: i32 = 0x0000_0008;

/// FS-2a: the style while fullscreen, the mask's bits cleared and none added (bits outside the
/// mask stay: FS-5.1).
pub(super) fn fullscreen_style(style: i32) -> i32 {
    style & !FS_STYLE
}

/// FS-2a: the extended style while fullscreen.
pub(super) fn fullscreen_exstyle(exstyle: i32) -> i32 {
    exstyle & !FS_EXSTYLE
}

/// What a device records for its window on going fullscreen (FS-2a).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) window: usize,
    /// The window's thread and process when it was recorded: a handle that names another
    /// window by the time of the restore (the recorded one destroyed, the handle reused) is
    /// left alone.
    pub(super) owner: (u32, u32),
    /// The bits of the masks the window had (`style & FS_STYLE`, `exstyle & FS_EXSTYLE`).
    cleared: i32,
    cleared_ex: i32,
    /// Whether the window was topmost and visible before it went fullscreen: a D3D9Ex device
    /// puts both back (FS-3, unconfirmed, value retained).
    pub(super) topmost: bool,
    pub(super) visible: bool,
}

impl Entry {
    /// The record for `window` with `style` and `exstyle` (FS-2a). `earlier` is the same
    /// window's record while the device is still fullscreen on it (a fullscreen Reset of a
    /// fullscreen device, FS-2e, unconfirmed, value retained): it is kept, the mask's bits the
    /// window has now are added to it, and its topmost state and visibility from before
    /// fullscreen stay.
    pub(super) fn new(
        window: usize,
        owner: (u32, u32),
        style: i32,
        exstyle: i32,
        earlier: Option<&Entry>,
    ) -> Entry {
        let entry = Entry {
            window,
            owner,
            cleared: style & FS_STYLE,
            cleared_ex: exstyle & FS_EXSTYLE,
            topmost: exstyle & WS_EX_TOPMOST != 0,
            visible: style & WS_VISIBLE != 0,
        };
        earlier.map_or(entry, |e| Entry {
            cleared: e.cleared | entry.cleared,
            cleared_ex: e.cleared_ex | entry.cleared_ex,
            ..*e
        })
    }

    /// FS-2b: the words on going windowed or on the release, from the window's current
    /// `style` and `exstyle`: the recorded bits added, every other change kept.
    pub(super) fn restored(&self, style: i32, exstyle: i32) -> (i32, i32) {
        (style | self.cleared, exstyle | self.cleared_ex)
    }
}

/// FS-T1 to FS-T3 (d3d9-tables.md FS-T), on the style words of a real window driven through
/// `Fs9::enter_window` and `Fs9::restore_window`. The expected values are FS-4's (WIN, runs
/// 3 and 4; x64, where the window was made topmost, as FS-3 retains).
#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetWindowRect, RegisterClassW, WINDOW_EX_STYLE,
        WINDOW_STYLE, WNDCLASSW,
    };

    /// WS_OVERLAPPEDWINDOW | WS_VISIBLE (FS-4's W1).
    const W1: u32 = 0x10CF_0000;
    /// WS_POPUP | WS_CAPTION | WS_THICKFRAME | WS_VISIBLE (FS-4's W2).
    const W2: u32 = 0x90C4_0000;
    /// WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE | WS_EX_APPWINDOW.
    const EX: u32 = 0x0004_0300;
    /// FS-4 step 4: what the application sets while fullscreen.
    const APP: (u32, u32) = (0x9408_0000, 0x0000_0080);
    const D3DCREATE_NOWINDOWCHANGES: u32 = 0x800;
    /// The steps that leave fullscreen (2, 5, 7, 9) and step 10.
    const WINDOWED: [usize; 5] = [2, 5, 7, 9, 10];

    unsafe extern "system" fn proc_(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        // SAFETY: default handling.
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    /// A window made with `style`; None where windows cannot be made (Wine without a display
    /// driver: the Linux pregate), and the test skips.
    fn window(style: u32) -> Option<HWND> {
        static CLASS: std::sync::Once = std::sync::Once::new();
        CLASS.call_once(|| {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc_),
                lpszClassName: windows::core::w!("vmmate_d3d9_fs_style"),
                ..Default::default()
            };
            // SAFETY: a static class description.
            unsafe { RegisterClassW(&wc) };
        });
        // SAFETY: plain window creation; the class is registered above.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(EX),
                windows::core::w!("vmmate_d3d9_fs_style"),
                windows::core::w!("fs-t"),
                WINDOW_STYLE(style),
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

    fn words(h: HWND) -> (u32, u32) {
        // SAFETY: plain calls on our window.
        unsafe {
            (
                GetWindowLongW(h, GWL_STYLE) as u32,
                GetWindowLongW(h, GWL_EXSTYLE) as u32,
            )
        }
    }

    fn rect(h: HWND) -> [i32; 4] {
        let mut r = RECT::default();
        // SAFETY: plain call on our window.
        unsafe { GetWindowRect(h, &mut r) }.unwrap();
        [r.left, r.top, r.right, r.bottom]
    }

    /// The words and the rectangles of [`steps`].
    type Steps = (Vec<(u32, u32)>, Vec<[i32; 4]>);

    /// FS-4's steps for a window made with `style`: the words and the rectangle before step 1
    /// and after each of steps 1 to 10. The release while fullscreen (step 7) is
    /// `restore_window`, which `Fs9::leave` runs on the window's thread.
    fn steps(style: u32, ex: bool, behavior: u32) -> Option<Steps> {
        let h = window(style)?;
        let pp = D3DPRESENT_PARAMETERS {
            BackBufferWidth: 1024,
            BackBufferHeight: 768,
            Windowed: false.into(),
            ..Default::default()
        };
        let (mut w, mut r) = (vec![words(h)], vec![rect(h)]);
        let step = |w: &mut Vec<(u32, u32)>, r: &mut Vec<[i32; 4]>| {
            w.push(words(h));
            r.push(rect(h));
        };
        let fs = Fs9::new(ex, behavior);
        fs.enter_window(&pp, h, false, false);
        step(&mut w, &mut r);
        fs.restore_window();
        step(&mut w, &mut r);
        fs.enter_window(&pp, h, false, false);
        step(&mut w, &mut r);
        // SAFETY: plain calls on our window.
        unsafe {
            SetWindowLongW(h, GWL_STYLE, APP.0 as i32);
            SetWindowLongW(h, GWL_EXSTYLE, APP.1 as i32);
        }
        step(&mut w, &mut r);
        fs.restore_window();
        step(&mut w, &mut r);
        fs.enter_window(&pp, h, false, false);
        step(&mut w, &mut r);
        fs.restore_window();
        drop(fs);
        step(&mut w, &mut r);
        let fs = Fs9::new(ex, behavior);
        fs.enter_window(&pp, h, false, false);
        step(&mut w, &mut r);
        fs.restore_window();
        step(&mut w, &mut r);
        drop(fs);
        step(&mut w, &mut r);
        // SAFETY: our window.
        unsafe { DestroyWindow(h) }.unwrap();
        Some((w, r))
    }

    /// Whether this process can make windows; prints the skip line when it cannot.
    fn windows_or_skip(test: &str) -> bool {
        let Some(h) = window(W1) else {
            eprintln!("{test}: skipped: no display (CreateWindowExW failed)");
            return false;
        };
        // SAFETY: our window.
        unsafe { DestroyWindow(h) }.unwrap();
        true
    }

    /// FS-4's table for W1 (the style bits 0x00CF0000 throughout) or W2 (0x00C40000 before the
    /// application's change, 0x00CC0000 after it).
    fn fs4(w1: bool) -> Vec<(u32, u32)> {
        let (before, after_app) = if w1 {
            (0x14CF_0000, 0x94CF_0000)
        } else {
            (0x94C4_0000, 0x94CC_0000)
        };
        let full = 0x1400_0000;
        vec![
            (before, 0x0004_0300),
            (full, 0x0004_0008),
            (before, 0x0004_0308),
            (full, 0x0004_0008),
            (0x9408_0000, 0x0000_0088),
            (after_app, 0x0000_0388),
            (full, 0x0000_0008),
            (after_app, 0x0000_0388),
            (full, 0x0000_0008),
            (after_app, 0x0000_0388),
            (after_app, 0x0000_0388),
        ]
    }

    /// FS-T1 (FS-2a, FS-2b; WIN, runs 3 and 4): W1's and W2's sequences of FS-4 step by step,
    /// for a Direct3DCreate9 device; the window keeps the fullscreen rectangle (FS-2b).
    #[test]
    fn fs_t1_fs4_sequences() {
        if !windows_or_skip("fs_t1_fs4_sequences") {
            return;
        }
        for (name, style, w1) in [("W1", W1, true), ("W2", W2, false)] {
            let (got, rects) = steps(style, false, 0).unwrap();
            assert_eq!(got, fs4(w1), "{name}");
            assert_eq!(rects[0], [100, 80, 500, 380], "{name}");
            for (i, r) in rects.iter().enumerate().skip(1) {
                assert_eq!(*r, [0, 0, 1024, 768], "{name} step {i}");
            }
        }
    }

    /// FS-2d with FS-3 (unconfirmed, value retained): a Direct3DCreate9Ex device gives the same
    /// style words; on leaving fullscreen it puts back the window's earlier topmost state (not
    /// topmost here).
    #[test]
    fn fs_t1_ex_device_puts_back_the_topmost_state() {
        if !windows_or_skip("fs_t1_ex_device_puts_back_the_topmost_state") {
            return;
        }
        for (name, style, w1) in [("W1", W1, true), ("W2", W2, false)] {
            let mut want = fs4(w1);
            for i in WINDOWED {
                want[i].1 &= !0x8;
            }
            assert_eq!(steps(style, true, 0).unwrap().0, want, "{name}");
        }
    }

    /// FS-T2 (FS-2c; WIN, runs 3 and 4): with D3DCREATE_NOWINDOWCHANGES no step changes the
    /// style, the extended style or the rectangle; from step 4 on the words stay as the
    /// application set them.
    #[test]
    fn fs_t2_no_window_changes() {
        if !windows_or_skip("fs_t2_no_window_changes") {
            return;
        }
        for (name, style) in [("W1", W1), ("W2", W2)] {
            for ex in [false, true] {
                let (got, rects) = steps(style, ex, D3DCREATE_NOWINDOWCHANGES).unwrap();
                for (i, w) in got.iter().enumerate() {
                    let want = if i < 4 { got[0] } else { APP };
                    assert_eq!(*w, want, "{name} ex {ex} step {i}");
                }
                assert!(rects.iter().all(|r| *r == [100, 80, 500, 380]), "{name}");
            }
        }
    }

    /// FS-T3 (FS-2a, FS-2b; WIN, runs 3 and 4): a style the application sets while fullscreen
    /// survives going windowed with the cleared bits added (steps 4 and 5), and the next entry
    /// records the new cleared bits (steps 6 and 7).
    #[test]
    fn fs_t3_application_changes_survive() {
        if !windows_or_skip("fs_t3_application_changes_survive") {
            return;
        }
        for (name, style, w1) in [("W1", W1, true), ("W2", W2, false)] {
            let (got, _) = steps(style, false, 0).unwrap();
            assert_eq!(got[4..=7], fs4(w1)[4..=7], "{name}");
        }
    }

    /// FS-2a and FS-2b on the words alone (no window): FS-4's W2 at steps 6 and 7.
    #[test]
    fn fs2_record_and_restore_words() {
        let e = Entry::new(1, (2, 3), 0x94CC_0000_u32 as i32, 0x388, None);
        assert_eq!(
            e.restored(0x1400_0000, 0x8),
            (0x94CC_0000_u32 as i32, 0x388)
        );
        assert_eq!(fullscreen_style(0x94CC_0000_u32 as i32), 0x1400_0000);
        assert_eq!(fullscreen_exstyle(0x388), 0x8);
    }

    fn fullscreen_pp() -> D3DPRESENT_PARAMETERS {
        D3DPRESENT_PARAMETERS {
            BackBufferWidth: 1024,
            BackBufferHeight: 768,
            Windowed: false.into(),
            ..Default::default()
        }
    }

    /// FS-4's step 2 for W1: the words after leaving fullscreen.
    fn w1_windowed(ex: bool) -> (u32, u32) {
        (0x14CF_0000, if ex { 0x0004_0300 } else { 0x0004_0308 })
    }

    /// Takes this thread's messages (the window calls of a helper thread wait for them) until
    /// no restore of `h` is with a helper thread, at most 10 s; then `h`'s words.
    fn pump_until_restored(h: HWND) -> (u32, u32) {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
        };
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let mut msg = MSG::default();
            // SAFETY: plain message loop on this thread.
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                // SAFETY: a message just taken.
                unsafe { DispatchMessageW(&msg) };
            }
            let pending = DEFERRED
                .lock()
                .is_ok_and(|d| d.iter().any(|e| e.entry.window == h.0 as usize));
            if !pending || std::time::Instant::now() > end {
                return words(h);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Runs `f` on another thread; false when it did not end within 10 s (it waited for
    /// this thread, which takes no messages meanwhile).
    fn on_another_thread(f: impl FnOnce() + Send + 'static) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok()
    }

    /// FS-2b for a device released while fullscreen on a thread other than its window's (a
    /// render thread's device): the release does not wait for the window's thread, and the
    /// window gets FS-4's step 2 words back from a helper thread once its thread takes
    /// messages.
    #[test]
    fn fs2b_release_on_another_thread() {
        if !windows_or_skip("fs2b_release_on_another_thread") {
            return;
        }
        for ex in [false, true] {
            let h = window(W1).unwrap();
            let fs = Fs9::new(ex, 0);
            fs.enter_window(&fullscreen_pp(), h, false, false);
            let mode = Mode {
                width: 1024,
                height: 768,
                bpp: 32,
                hz: 0,
            };
            if let Ok(mut f) = fs.focus.full.lock() {
                *f = Some((h.0 as usize, 1024, 768, mode));
            }
            assert_eq!(words(h), (0x1400_0000, 0x0004_0008), "ex {ex}");
            assert!(
                on_another_thread(move || drop(fs)),
                "ex {ex}: the release waited"
            );
            assert_eq!(pump_until_restored(h), w1_windowed(ex), "ex {ex}");
            // SAFETY: our window.
            unsafe { DestroyWindow(h) }.unwrap();
        }
    }

    /// A device leaving fullscreen from another thread (CreateDevice or Reset there) restores
    /// the window on a helper thread too; a fullscreen entry on the window before the helper
    /// is done records the words the restore gives, so FS-4's steps 1 to 3 come out whichever
    /// thread gets there first.
    #[test]
    fn fs2_restore_from_another_thread_then_enter() {
        if !windows_or_skip("fs2_restore_from_another_thread_then_enter") {
            return;
        }
        for ex in [false, true] {
            let h = window(W1).unwrap();
            let fs = std::sync::Arc::new(Fs9::new(ex, 0));
            fs.enter_window(&fullscreen_pp(), h, false, false);
            let other = fs.clone();
            assert!(
                on_another_thread(move || other.restore_window()),
                "ex {ex}: the restore waited"
            );
            fs.enter_window(&fullscreen_pp(), h, false, false);
            assert_eq!(
                pump_until_restored(h),
                (0x1400_0000, 0x0004_0008),
                "ex {ex}"
            );
            fs.restore_window();
            assert_eq!(words(h), w1_windowed(ex), "ex {ex}");
            // SAFETY: our window.
            unsafe { DestroyWindow(h) }.unwrap();
        }
    }

    /// A handle that names another window when the device leaves fullscreen (the recorded one
    /// destroyed and the handle reused by another thread's window) is left alone.
    #[test]
    fn fs2b_reused_handle_is_left_alone() {
        if !windows_or_skip("fs2b_reused_handle_is_left_alone") {
            return;
        }
        let h = window(W1).unwrap();
        let fs = Fs9::new(false, 0);
        fs.enter_window(&fullscreen_pp(), h, false, false);
        if let Ok(mut s) = fs.saved.lock()
            && let Some(e) = s.as_mut()
        {
            e.owner.0 = e.owner.0.wrapping_add(1);
        }
        let full = words(h);
        fs.restore_window();
        assert_eq!(words(h), full);
        // SAFETY: our window.
        unsafe { DestroyWindow(h) }.unwrap();
    }

    /// FS-T4 (FS-2e, unconfirmed, value retained): a fullscreen Reset of a fullscreen device
    /// (same size, then another back buffer size) keeps the record, so going windowed gives
    /// FS-4's step 2 words; bits the application sets while fullscreen are added to the record
    /// (WS_CAPTION on W1 as FS-T4 says; WS_SYSMENU on W2, which lacks it, ends with it set).
    #[test]
    fn fs_t4_fullscreen_reset_keeps_the_record() {
        if !windows_or_skip("fs_t4_fullscreen_reset_keeps_the_record") {
            return;
        }
        const WS_CAPTION: u32 = 0x00C0_0000;
        const WS_SYSMENU: u32 = 0x0008_0000;
        let small = D3DPRESENT_PARAMETERS {
            BackBufferWidth: 800,
            BackBufferHeight: 600,
            ..fullscreen_pp()
        };
        let w2_windowed = (0x94C4_0000, 0x0004_0308);
        for (name, style, app, want) in [
            ("W1", W1, 0, w1_windowed(false)),
            ("W1 + WS_CAPTION", W1, WS_CAPTION, w1_windowed(false)),
            ("W2", W2, 0, w2_windowed),
            (
                "W2 + WS_SYSMENU",
                W2,
                WS_SYSMENU,
                (w2_windowed.0 | WS_SYSMENU, w2_windowed.1),
            ),
        ] {
            let h = window(style).unwrap();
            let fs = Fs9::new(false, 0);
            fs.enter_window(&fullscreen_pp(), h, false, false);
            if app != 0 {
                // SAFETY: plain calls on our window.
                unsafe { SetWindowLongW(h, GWL_STYLE, (words(h).0 | app) as i32) };
            }
            fs.enter_window(&fullscreen_pp(), h, false, false);
            assert_eq!(words(h), (0x1400_0000, 0x0004_0008), "{name}");
            fs.enter_window(&small, h, false, false);
            assert_eq!(words(h), (0x1400_0000, 0x0004_0008), "{name}");
            assert_eq!(rect(h), [0, 0, 800, 600], "{name}");
            fs.restore_window();
            assert_eq!(words(h), want, "{name}");
            // SAFETY: our window.
            unsafe { DestroyWindow(h) }.unwrap();
        }
    }

    /// FS-2e on the words alone: the earlier record is kept and the bits set meanwhile added.
    #[test]
    fn fs2e_record_kept_on_words() {
        let first = Entry::new(1, (2, 3), 0x94C4_0000_u32 as i32, 0x300, None);
        let again = Entry::new(1, (2, 3), 0x1408_0000, 0x8, Some(&first));
        assert_eq!(
            again.restored(0x1400_0000, 0x8),
            (0x94CC_0000_u32 as i32, 0x308)
        );
        assert!(!again.topmost, "the state from before fullscreen stays");
    }

    /// A device that took over a restore still running on a helper thread, and leaves
    /// fullscreen before the helper is done, hands its own restore to the helper, which does
    /// it last: the window ends with FS-4's step 2 words, not without its frame. Taking the
    /// handed restore back by going fullscreen again ends fullscreen.
    #[test]
    fn fs2b_restore_handed_to_a_running_helper() {
        if !windows_or_skip("fs2b_restore_handed_to_a_running_helper") {
            return;
        }
        for again in [false, true] {
            let h = window(W1).unwrap();
            let first = std::sync::Arc::new(Fs9::new(false, 0));
            first.enter_window(&fullscreen_pp(), h, false, false);
            let other = first.clone();
            assert!(on_another_thread(move || other.restore_window()));
            // the helper starts and then waits for this thread, which takes no messages yet
            let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !DEFERRED.lock().is_ok_and(|d| {
                d.iter()
                    .any(|e| e.entry.window == h.0 as usize && e.running)
            }) {
                assert!(std::time::Instant::now() < end, "the helper never started");
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let second = Fs9::new(false, 0);
            second.enter_window(&fullscreen_pp(), h, false, false);
            second.restore_window();
            if again {
                second.enter_window(&fullscreen_pp(), h, false, false);
            }
            let want = if again {
                (0x1400_0000, 0x0004_0008)
            } else {
                w1_windowed(false)
            };
            assert_eq!(pump_until_restored(h), want, "again {again}");
            if again {
                second.restore_window();
                assert_eq!(words(h), w1_windowed(false));
            }
            // SAFETY: our window.
            unsafe { DestroyWindow(h) }.unwrap();
        }
    }

    /// FS-2b (WIN, run 13, nprobe step C8): at the release of a fullscreen device, a window that
    /// is minimized stays minimized where it is (neither restored nor moved), and a window that is
    /// not keeps the fullscreen rectangle; for Direct3DCreate9 and Direct3DCreate9Ex devices
    /// alike (FS-2d). The release while fullscreen is `restore_window`, as in [`steps`].
    #[test]
    fn fs2b_release_keeps_a_minimized_window_minimized() {
        if !windows_or_skip("fs2b_release_keeps_a_minimized_window_minimized") {
            return;
        }
        use windows::Win32::UI::WindowsAndMessaging::{IsIconic, SW_MINIMIZE, ShowWindow};
        let pp = D3DPRESENT_PARAMETERS {
            BackBufferWidth: 800,
            BackBufferHeight: 600,
            ..fullscreen_pp()
        };
        for ex in [false, true] {
            for minimized in [true, false] {
                let h = window(W1).unwrap();
                let fs = Fs9::new(ex, 0);
                fs.enter_window(&pp, h, false, false);
                if minimized {
                    // SAFETY: plain call on our window.
                    let _ = unsafe { ShowWindow(h, SW_MINIMIZE) };
                }
                // SAFETY: plain call on our window.
                let iconic = || unsafe { IsIconic(h) }.as_bool();
                assert_eq!(
                    iconic(),
                    minimized,
                    "ex {ex}, minimized {minimized}: set up"
                );
                let before = rect(h);
                if !minimized {
                    assert_eq!(before, [0, 0, 800, 600], "ex {ex}: fullscreen");
                }
                fs.restore_window();
                drop(fs);
                assert_eq!(
                    iconic(),
                    minimized,
                    "ex {ex}, minimized {minimized}: released"
                );
                assert_eq!(rect(h), before, "ex {ex}, minimized {minimized}: released");
                // SAFETY: our window.
                unsafe { DestroyWindow(h) }.unwrap();
            }
        }
    }

    /// FS-3a (unconfirmed, value retained): going fullscreen, going windowed and the release do
    /// not activate the device window; the foreground window before stays in the foreground.
    #[test]
    fn fs3a_no_activation() {
        if !windows_or_skip("fs3a_no_activation") {
            return;
        }
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SetForegroundWindow};
        // SAFETY: plain call.
        let foreground = || unsafe { GetForegroundWindow() };
        for ex in [false, true] {
            let (active, h) = (window(W1).unwrap(), window(W1).unwrap());
            // SAFETY: plain call on our window.
            let _ = unsafe { SetForegroundWindow(active) };
            assert_eq!(foreground(), active, "ex {ex}: set up");
            let fs = Fs9::new(ex, 0);
            fs.enter_window(&fullscreen_pp(), h, false, false);
            assert_eq!(foreground(), active, "ex {ex}: fullscreen");
            fs.restore_window();
            assert_eq!(foreground(), active, "ex {ex}: windowed");
            fs.enter_window(&fullscreen_pp(), h, false, false);
            drop(fs);
            assert_eq!(foreground(), active, "ex {ex}: released");
            // SAFETY: our windows.
            unsafe {
                DestroyWindow(h).unwrap();
                DestroyWindow(active).unwrap();
            }
        }
    }
}
