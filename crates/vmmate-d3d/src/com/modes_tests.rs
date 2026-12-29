//! The system's display modes in DXGI (Windows target; run under Wine with
//! scripts/d3d-wine-tests.py): the mode list comes from the display
//! (several sizes, 16 bpp for 16-bit formats), the output follows the current mode, and a
//! fullscreen swap chain with DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH switches the mode and
//! leaving fullscreen restores it.

use super::release_tests::device;
use super::*;
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE,
    EnumDisplaySettingsExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WNDCLASSW,
};
use windows::core::w;

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: default handling.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn window() -> HWND {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: w!("vmmate_modes_test"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain call; the class is registered above.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_modes_test"),
            w!("modes"),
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
    .expect("window")
}

fn current() -> (u32, u32) {
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: a sized DEVMODEW.
    unsafe {
        EnumDisplaySettingsExW(
            PCWSTR::null(),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    }
    .ok()
    .unwrap();
    (dm.dmPelsWidth, dm.dmPelsHeight)
}

/// The primary display's own sizes at 32 bpp (EnumDisplaySettingsEx, 0 bpp counted as 32, as
/// sysmodes reads them), ascending and without duplicates, and whether it listed any mode.
fn display_sizes() -> (Vec<(u32, u32)>, bool) {
    let (mut v, mut any) = (Vec::new(), false);
    for i in 0..4096u32 {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: a sized DEVMODEW.
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR::null(),
                ENUM_DISPLAY_SETTINGS_MODE(i),
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        };
        if !ok.as_bool() || dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
            break;
        }
        any = true;
        if matches!(dm.dmBitsPerPel, 0 | 32) {
            v.push((dm.dmPelsWidth, dm.dmPelsHeight));
        }
    }
    v.sort_unstable();
    v.dedup();
    (v, any)
}

fn output(dev: &ID3D11Device) -> IDXGIOutput {
    let dxgi: IDXGIDevice = dev.cast().unwrap();
    // SAFETY: plain COM calls.
    unsafe { dxgi.GetAdapter().unwrap().EnumOutputs(0).unwrap() }
}

fn modes(o: &IDXGIOutput, f: DXGI_FORMAT) -> Vec<DXGI_MODE_DESC> {
    let mut n = 0;
    // SAFETY: plain COM calls with sized buffers.
    unsafe {
        o.GetDisplayModeList(f, DXGI_ENUM_MODES(0), &mut n, None)
            .unwrap();
        let mut v = vec![DXGI_MODE_DESC::default(); n as usize];
        o.GetDisplayModeList(f, DXGI_ENUM_MODES(0), &mut n, Some(v.as_mut_ptr()))
            .unwrap();
        v.truncate(n as usize);
        v
    }
}

#[test]
fn dxgi_modes_come_from_the_display() {
    let _devices = crate::com::test_devices::shared();
    let (dev, _ctx) = device();
    let o = output(&dev);
    let m32 = modes(&o, DXGI_FORMAT_R8G8B8A8_UNORM);
    // ascending
    assert!(
        m32.windows(2)
            .all(|p| (p[0].Width, p[0].Height) <= (p[1].Width, p[1].Height))
    );
    let (shown, any) = display_sizes();
    if any {
        let mut sizes: Vec<(u32, u32)> = m32.iter().map(|m| (m.Width, m.Height)).collect();
        sizes.dedup();
        assert_eq!(sizes, shown, "the display's own 32 bpp sizes");
    }
    if any && (shown.len() < 3 || !shown.contains(&(640, 480))) {
        eprintln!(
            "dxgi_modes_come_from_the_display: skipped: several modes with 640x480 (the display lists {shown:?} at 32 bpp; Xvfb lists only its screen)"
        );
    } else {
        assert!(m32.len() >= 3, "several modes: {}", m32.len());
        assert!(
            m32.iter().any(|m| (m.Width, m.Height) == (640, 480)),
            "640x480 listed"
        );
    }
    assert!(
        modes(&o, DXGI_FORMAT_UNKNOWN).is_empty(),
        "no modes without a format"
    );
    // SAFETY: plain COM call.
    let d = unsafe { o.GetDesc() }.unwrap();
    let (w, h) = current();
    assert_eq!(
        (d.DesktopCoordinates.right, d.DesktopCoordinates.bottom),
        (w as i32, h as i32),
        "output desc follows the current mode"
    );
}

#[test]
fn dxgi_fullscreen_with_mode_switch_changes_the_mode_and_restores_it() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip(
        "dxgi_fullscreen_with_mode_switch_changes_the_mode_and_restores_it",
    ) {
        return;
    }
    let before = current();
    let (dev, _ctx) = device();
    let h = window();
    let mut f = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { CreateDXGIFactory1(&IDXGIFactory::IID, &mut f) }.unwrap();
    // SAFETY: the reference CreateDXGIFactory1 returned.
    let f = unsafe { IDXGIFactory::from_raw(f) };
    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: 640,
            Height: 480,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 1,
        OutputWindow: h,
        Windowed: true.into(),
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        Flags: DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    };
    let mut sc = None;
    // SAFETY: plain COM call.
    unsafe { f.CreateSwapChain(&dev, &desc, &mut sc) }
        .ok()
        .unwrap();
    let sc = sc.unwrap();
    // SAFETY: plain COM calls.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    assert_eq!(current(), (640, 480), "the mode follows the buffers");
    let mut r = RECT::default();
    // SAFETY: plain call on our window.
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(h, &mut r) }.unwrap();
    assert_eq!(
        (r.right - r.left, r.bottom - r.top),
        (640, 480),
        "window covers the mode"
    );
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(false, None) }.unwrap();
    assert_eq!(current(), before, "windowed: the registry mode again");
    // released while fullscreen: restored too
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    assert_eq!(current(), (640, 480));
    drop(sc);
    assert_eq!(current(), before, "released: the registry mode again");
    // SAFETY: our window.
    unsafe { DestroyWindow(h) }.unwrap();
}

/// A fullscreen swap chain in a mode smaller than the screen: its Present covers the
/// whole (scaled) window, read back through the window's DC (whose surface is the
/// winemagic frame the GPU writes). Needs winemagic (headless display).
#[test]
fn present_in_a_smaller_mode_covers_the_window() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("present_in_a_smaller_mode_covers_the_window") {
        return;
    }
    smaller_mode_present(1);
}

/// The same through the CPU path (a multisampled back buffer is read back and blitted:
/// `Frame::blit` scales it).
#[test]
fn cpu_present_in_a_smaller_mode_covers_the_window() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("cpu_present_in_a_smaller_mode_covers_the_window") {
        return;
    }
    smaller_mode_present(4);
}

fn smaller_mode_present(samples: u32) {
    let before = current();
    if before.0 <= 640 {
        eprintln!("present_in_a_smaller_mode_covers_the_window: screen {before:?}, skipped");
        return; // no smaller mode to emulate
    }
    let (dev, ctx) = device();
    let h = window();
    let mut f = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { CreateDXGIFactory1(&IDXGIFactory::IID, &mut f) }.unwrap();
    // SAFETY: the reference CreateDXGIFactory1 returned.
    let f = unsafe { IDXGIFactory::from_raw(f) };
    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: 640,
            Height: 480,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: samples,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 1,
        OutputWindow: h,
        Windowed: true.into(),
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        Flags: DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    };
    let mut sc = None;
    // SAFETY: plain COM calls.
    unsafe { f.CreateSwapChain(&dev, &desc, &mut sc) }
        .ok()
        .unwrap();
    let sc = sc.unwrap();
    // SAFETY: plain COM calls.
    unsafe {
        sc.SetFullscreenState(true, None).unwrap();
        let bb: ID3D11Texture2D = sc.GetBuffer(0).unwrap();
        let mut rtv = None;
        dev.CreateRenderTargetView(&bb, None, Some(&mut rtv))
            .unwrap();
        ctx.ClearRenderTargetView(rtv.as_ref().unwrap(), &[1.0, 0.0, 0.0, 1.0]);
        sc.Present(0, DXGI_PRESENT(0)).ok().unwrap();
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    // the window's frame file (`VMMATE_FRAMES/<hwnd>.frame`, vmmate-display's layout:
    // width at 8, height at 12, stride at 16, BGRX pixels from 128), read through Wine's
    // \\?\unix path prefix
    let frame = std::env::var("VMMATE_FRAMES")
        .ok()
        .and_then(|dir| std::fs::read(format!("\\\\?\\unix{dir}/{:x}.frame", h.0 as usize)).ok());
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(false, None) }.unwrap();
    drop(sc);
    assert_eq!(current(), before);
    // SAFETY: our window.
    unsafe { DestroyWindow(h) }.unwrap();
    let Some(f) = frame else {
        eprintln!("present_in_a_smaller_mode_covers_the_window: no frame file, skipped");
        return;
    };
    if let Ok(dir) = std::env::var("VMMATE_TEST_DUMP") {
        let _ = std::fs::write(format!("\\\\?\\unix{dir}/present.frame"), &f);
    }
    let u = |o: usize| u32::from_le_bytes(f[o..o + 4].try_into().unwrap()) as usize;
    let i = |o: usize| u(o) as i32;
    let stride = u(16);
    // the surface is the visible rect (header 80..96), the frame padded beyond it
    let (vw, vh) = ((i(88) - i(80)) as usize, (i(92) - i(84)) as usize);
    let (fw, fh) = (u(8), u(12));
    // the surface covers its visible rect: the frame's origin is where its pixels are
    // (a fullscreen window's monitor-wide visible rect is not)
    assert!(
        vw <= fw && vh <= fh,
        "visible {vw}x{vh} beyond the {fw}x{fh} frame (samples {samples})"
    );
    let red = |x: usize, y: usize| {
        let o = 128 + y * stride + x * 4;
        f[o..o + 3] == [0, 0, 255]
    };
    let (mut n, mut bbox) = (0, (usize::MAX, usize::MAX, 0, 0));
    for y in (0..vh).step_by(4) {
        for x in (0..vw).step_by(4) {
            if red(x, y) {
                n += 1;
                bbox = (bbox.0.min(x), bbox.1.min(y), bbox.2.max(x), bbox.3.max(y));
            }
        }
    }
    let info = format!(
        "visible {:?} client {:?} virtual client {:?} flags {:#x}, red samples {n} in {bbox:?}",
        [i(80), i(84), i(88), i(92)],
        [i(64), i(68), i(72), i(76)],
        [i(108), i(112), i(116), i(120)],
        u(96)
    );
    // the client in frame pixels (screen pixels from the frame's origin), clipped to the
    // frame's surface
    let (cl, ct) = (
        (i(64) - i(80)).max(0) as usize,
        (i(68) - i(84)).max(0) as usize,
    );
    let (cr, cb) = (
        ((i(72) - i(80)).max(0) as usize).min(fw.min(vw)),
        ((i(76) - i(84)).max(0) as usize).min(fh.min(vh)),
    );
    assert!(
        cr - cl > 640 && cb - ct > 480,
        "the client covers more screen pixels: {info}"
    );
    for (x, y) in [
        (cl + 4, ct + 4),
        ((cl + cr) / 2, (ct + cb) / 2),
        (cr - 5, cb - 5),
    ] {
        assert!(red(x, y), "red at {x},{y} (samples {samples}): {info}");
    }
}

#[test]
fn failed_set_does_not_cancel_deferred_restore_but_successful_set_does() {
    let _devices = crate::com::test_devices::exclusive();
    let _lock = sysmodes::TEST_MODE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            sysmodes::TEST_SET_FAIL.store(false, Ordering::SeqCst);
            sysmodes::TEST_MODE_OK.store(false, Ordering::SeqCst);
        }
    }
    let _guard = Guard;
    sysmodes::TEST_SET_FAIL.store(false, Ordering::SeqCst);
    sysmodes::TEST_MODE_OK.store(true, Ordering::SeqCst);

    let mode = crate::modes::Mode {
        width: 800,
        height: 600,
        bpp: 32,
        hz: 60,
    };

    // 1. A failed mode set must NOT cancel a pending deferred restore.
    let ran = Arc::new(AtomicBool::new(false));
    let ran_cb = ran.clone();
    let restore = sysmodes::deferred_restore_then(Some(Box::new(move || {
        ran_cb.store(true, Ordering::SeqCst);
    })));
    sysmodes::TEST_SET_FAIL.store(true, Ordering::SeqCst);
    assert!(!sysmodes::set(mode), "hooked set fails");
    sysmodes::TEST_SET_FAIL.store(false, Ordering::SeqCst);
    restore();
    assert!(
        ran.load(Ordering::SeqCst),
        "a failed set must not cancel a pending deferred restore"
    );

    // 2. A successful mode set MUST cancel a pending deferred restore.
    let ran = Arc::new(AtomicBool::new(false));
    let ran_cb = ran.clone();
    let restore = sysmodes::deferred_restore_then(Some(Box::new(move || {
        ran_cb.store(true, Ordering::SeqCst);
    })));
    assert!(sysmodes::set(mode), "hooked set succeeds");
    restore();
    assert!(
        !ran.load(Ordering::SeqCst),
        "a successful set must cancel a pending deferred restore"
    );
}

/// Qt 6's refresh thread (`QDxgiVSyncThread::run` in qtbase) on the real wait: it reports a
/// refresh only after a wait of more than 1 ms and sleeps for the whole milliseconds of a
/// refresh after a shorter one. Started just before a refresh, it must report one soon.
#[test]
fn a_refresh_thread_like_qts_reports_refreshes() {
    let _devices = crate::com::test_devices::shared();
    let (dev, _ctx) = device();
    let o = output(&dev);
    let sleep = std::time::Duration::from_millis(u64::from(1000 / display_clock().hz()));
    for before in [200_000, 500_000, 800_000] {
        sleep_until(display_clock().next_after(now_ns() + 2_000_000) - before);
        let mut short = 0;
        loop {
            let t = now_ns();
            // SAFETY: plain COM call.
            unsafe { o.WaitForVBlank() }.unwrap();
            if now_ns() - t > 1_000_000 {
                break;
            }
            short += 1;
            assert!(
                short <= vblank::SHORT_WAITS,
                "{before} ns: {short} short waits"
            );
            std::thread::sleep(sleep);
        }
    }
}
