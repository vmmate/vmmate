//! `--dxgi-fs <out.txt> [null-adapter]`: end-to-end DXGI fullscreen gate probe (run for both i686
//! on the native provider route and x86_64 on the COM route by `scripts/d3d-native-fs-test.py`).
//!
//! Main mode checks:
//!   1. `get_adapter`: `IDXGIDevice::GetAdapter` identity, refcounts, `GetParent`, null-out guard
//!   2. `enum_outputs_and_modes`: `EnumOutputs(0/1)` and `GetDisplayModeList`
//!   3. `set_fullscreen_true`: `SetFullscreenState(TRUE)` style, monitor rect, `ALLOW_MODE_SWITCH`
//!      display mode, output `GetDesc` vs `GetMonitorInfoW`
//!   4. `get_fullscreen_state`: `GetFullscreenState` flag and target identity
//!   5. `present`: clear and `Present` while fullscreen
//!   6. `focus_loss`: activating another window leaves fullscreen state and window unchanged (as x64)
//!   7. `resize_target`: `ResizeTarget` in fullscreen switches mode and updates monitor/window rect
//!   8. `resize_buffers_zero`: `ResizeBuffers(0, 0, ...)` follows resized size and presents
//!   9. `leave_fullscreen`: `SetFullscreenState(FALSE)` restores exact style, exstyle, rect and mode
//!  10. `release_while_fullscreen`: dropping a fullscreen swap chain restores exact window and mode
//!  11. `create_windowed_false`: `CreateSwapChain(Windowed=FALSE)` enters fullscreen and restores on drop
//!  12. `create_device_and_swap_chain_windowed_false`: `D3D11CreateDeviceAndSwapChain` with the
//!      adapter and `Windowed=FALSE` enters fullscreen and restores on drop
//!  13. `window_destroyed_first`: destroying the window before dropping a fullscreen swap chain
//!      still restores the original display mode and output rect
//!  14. `create_errors`: on i386 a native adapter + `D3D_DRIVER_TYPE_HARDWARE` fails with
//!      `E_INVALIDARG` and null outs (x64 accepts it); native adapter + invalid `BufferCount` fails with null outs
//!  15. `create_flags`: native adapter + `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` succeeds and
//!      `GetCreationFlags` returns it
//!  16. `class_linkage`: `CreateClassLinkage` on a native-adapter device succeeds, `GetDevice`
//!      returns the same device, `CreateVertexShader` accepts the non-null linkage, and releasing
//!      the linkage restores the device refcount
//!
//! `null-adapter` mode runs only `null_adapter_create_windowed_false` (adapter `None`,
//! `D3D_DRIVER_TYPE_HARDWARE`, verifying that a native factory's output agrees with the mode set).
//!
//! Writes one `CHECK <name> PASS|FAIL <detail>` line per check and a final `SUMMARY pass=<p> fail=<f>`.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplaySettingsExW,
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const FRAME_STYLE: u32 =
    WS_CAPTION.0 | WS_SYSMENU.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0;
const EX_EDGES: u32 =
    WS_EX_DLGMODALFRAME.0 | WS_EX_WINDOWEDGE.0 | WS_EX_CLIENTEDGE.0 | WS_EX_STATICEDGE.0;

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: default window message handling.
    unsafe { DefWindowProcW(h, m, w, l) }
}

struct ScopedWindow(HWND);

impl Drop for ScopedWindow {
    fn drop(&mut self) {
        // SAFETY: window created by this process.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn create_window(title: PCWSTR, x: i32, y: i32, w: i32, h: i32) -> Result<ScopedWindow> {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: w!("vmmate_dxgi_fs_probe"),
            ..Default::default()
        };
        // SAFETY: static class registration.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: valid class registered above.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_dxgi_fs_probe"),
            title,
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            x,
            y,
            w,
            h,
            None,
            None,
            None,
            None,
        )
    }?;
    pump(Duration::from_millis(20));
    Ok(ScopedWindow(hwnd))
}

fn pump(dur: Duration) {
    let end = Instant::now() + dur;
    let mut msg = MSG::default();
    loop {
        // SAFETY: this thread's message queue.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if Instant::now() >= end {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn win_state(h: HWND) -> (u32, u32, RECT) {
    let mut r = RECT::default();
    // SAFETY: plain queries on our window.
    unsafe {
        let _ = GetWindowRect(h, &mut r);
        (
            GetWindowLongW(h, GWL_STYLE) as u32,
            GetWindowLongW(h, GWL_EXSTYLE) as u32,
            r,
        )
    }
}

fn current_mode() -> (u32, u32) {
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: sized DEVMODEW for the primary display.
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR::null(),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    if ok.as_bool() {
        (dm.dmPelsWidth, dm.dmPelsHeight)
    } else {
        (0, 0)
    }
}

fn monitor_rect(h: HWND) -> Option<RECT> {
    // SAFETY: plain monitor query.
    let mon = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTOPRIMARY) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: sized MONITORINFO.
    let ok = unsafe { GetMonitorInfoW(mon, &mut mi) };
    ok.as_bool().then_some(mi.rcMonitor)
}

fn refcount(u: &IUnknown) -> u32 {
    // SAFETY: balanced AddRef/Release pair on a live COM object.
    unsafe {
        (Interface::vtable(u).AddRef)(u.as_raw());
        (Interface::vtable(u).Release)(u.as_raw())
    }
}

fn fmt_rect(r: RECT) -> String {
    format!("({},{},{},{})", r.left, r.top, r.right, r.bottom)
}

struct Report {
    lines: Vec<String>,
    pass: u32,
    fail: u32,
}

impl Report {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            pass: 0,
            fail: 0,
        }
    }

    fn record(&mut self, name: &str, ok: bool, detail: String) {
        if ok {
            self.pass += 1;
            self.lines.push(format!("CHECK {name} PASS {detail}"));
        } else {
            self.fail += 1;
            self.lines.push(format!("CHECK {name} FAIL {detail}"));
        }
    }

    fn write(&self, path: &str) {
        if let Some(parent) = std::path::Path::new(path).parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut text = self.lines.join("\n");
        text.push_str(&format!(
            "\nSUMMARY pass={} fail={}\n",
            self.pass, self.fail
        ));
        let _ = std::fs::write(path, text);
    }
}

fn make_swapchain(
    factory: &IDXGIFactory,
    dev: &ID3D11Device,
    hwnd: HWND,
    w: u32,
    h: u32,
    windowed: bool,
    flags: u32,
) -> Result<IDXGISwapChain> {
    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 1,
        OutputWindow: hwnd,
        Windowed: windowed.into(),
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        Flags: flags,
    };
    let mut sc = None;
    // SAFETY: plain COM call.
    unsafe { factory.CreateSwapChain(dev, &desc, &mut sc) }.ok()?;
    sc.ok_or_else(|| Error::from(E_FAIL))
}

fn clear_and_present(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    sc: &IDXGISwapChain,
) -> Result<()> {
    // SAFETY: plain D3D11/DXGI calls; back buffer and RTV are dropped before returning so
    // ResizeBuffers later sees zero app references.
    unsafe {
        let bb: ID3D11Texture2D = sc.GetBuffer(0)?;
        let mut rtv = None;
        dev.CreateRenderTargetView(&bb, None, Some(&mut rtv))?;
        let rtv = rtv.ok_or_else(|| Error::from(E_FAIL))?;
        ctx.ClearRenderTargetView(&rtv, &[0.15, 0.35, 0.75, 1.0]);
        drop(rtv);
        drop(bb);
        sc.Present(0, DXGI_PRESENT(0)).ok()?;
    }
    Ok(())
}

fn enum_modes(output: &IDXGIOutput) -> Result<Vec<DXGI_MODE_DESC>> {
    let mut n = 0u32;
    // SAFETY: plain COM call querying display mode count.
    unsafe {
        output.GetDisplayModeList(DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_ENUM_MODES(0), &mut n, None)?;
    }
    let mut list = vec![DXGI_MODE_DESC::default(); n as usize];
    if n > 0 {
        // SAFETY: plain COM call filling our sized buffer.
        unsafe {
            output.GetDisplayModeList(
                DXGI_FORMAT_R8G8B8A8_UNORM,
                DXGI_ENUM_MODES(0),
                &mut n,
                Some(list.as_mut_ptr()),
            )?;
        }
        list.truncate(n as usize);
    }
    Ok(list)
}

/// Pick a listed mode whose `(Width, Height)` differs from `avoid`, preferring `prefer` (and
/// preferring sizes different from `also_avoid` when given), then any mode `>= 640x480`, then any
/// remaining listed mode. Returns `None` if no mode differs from `avoid`.
fn pick_mode(
    list: &[DXGI_MODE_DESC],
    prefer: (u32, u32),
    avoid: (u32, u32),
    also_avoid: Option<(u32, u32)>,
) -> Option<DXGI_MODE_DESC> {
    let pick = |extra_avoid: Option<(u32, u32)>| {
        let mut fallback = None;
        let mut vga = None;
        for &m in list {
            let sz = (m.Width, m.Height);
            if sz.0 == 0 || sz.1 == 0 || sz == avoid || extra_avoid == Some(sz) {
                continue;
            }
            if sz == prefer {
                return Some(m);
            }
            if vga.is_none() && sz.0 >= 640 && sz.1 >= 480 {
                vga = Some(m);
            }
            if fallback.is_none() {
                fallback = Some(m);
            }
        }
        vga.or(fallback)
    };
    also_avoid
        .and_then(|a| pick(Some(a)))
        .or_else(|| pick(None))
}

fn check_create_device_and_swap_chain_windowed_false(
    rep: &mut Report,
    name: &str,
    adapter: Option<&IDXGIAdapter>,
    driver: D3D_DRIVER_TYPE,
    output: &IDXGIOutput,
    mode1: DXGI_MODE_DESC,
    orig_mode: (u32, u32),
) -> Result<()> {
    let w4 = create_window(w!("dxgi_fs_4"), 80, 90, 320, 240)?;
    let (s4, ex4, r4) = win_state(w4.0);
    let desc4 = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: mode1.Width,
            Height: mode1.Height,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 1,
        OutputWindow: w4.0,
        Windowed: FALSE,
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        Flags: DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    };
    // SAFETY: D3D11CreateDeviceAndSwapChain with valid desc and out pointers.
    let (sc4, dev4, ctx4) = unsafe {
        let (mut sc, mut dev, mut ctx) = (None, None, None);
        let levels = [D3D_FEATURE_LEVEL_11_0];
        D3D11CreateDeviceAndSwapChain(
            adapter,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&desc4),
            Some(&mut sc),
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )?;
        (
            sc.ok_or_else(|| Error::from(E_FAIL))?,
            dev.ok_or_else(|| Error::from(E_FAIL))?,
            ctx.ok_or_else(|| Error::from(E_FAIL))?,
        )
    };
    pump(Duration::from_millis(30));
    let mut c4_on = BOOL(0);
    // SAFETY: plain COM call.
    unsafe { sc4.GetFullscreenState(Some(&mut c4_on), None)? };
    let (cs4, cex4, cr4) = win_state(w4.0);
    let c4_mode = current_mode();
    let c4_mon = monitor_rect(w4.0);
    // SAFETY: plain COM call.
    let c4_out = unsafe { output.GetDesc()? }.DesktopCoordinates;
    let c4_want_s = (s4 | WS_POPUP.0) & !FRAME_STYLE;
    let c4_want_ex = (ex4 & !EX_EDGES) | WS_EX_TOPMOST.0;
    let c4_entered = c4_on.as_bool()
        && cs4 == c4_want_s
        && cex4 == c4_want_ex
        && c4_mode == (mode1.Width, mode1.Height)
        && c4_mon == Some(c4_out)
        && cr4 == c4_out;
    drop(sc4);
    drop(ctx4);
    drop(dev4);
    pump(Duration::from_millis(30));
    let (rs4, rex4, rr4) = win_state(w4.0);
    let r4_mode = current_mode();
    let c4_restored = rs4 == s4 && rex4 == ex4 && rr4 == r4 && r4_mode == orig_mode;
    rep.record(
        name,
        c4_entered && c4_restored,
        format!(
            "entered={c4_entered} on={} style={cs4:#x}/{c4_want_s:#x} mode={c4_mode:?} \
             restored={c4_restored} back_style={rs4:#x}/{s4:#x} back_rect={}/{} back_mode={r4_mode:?}",
            c4_on.as_bool(),
            fmt_rect(rr4),
            fmt_rect(r4)
        ),
    );
    drop(w4);
    Ok(())
}

pub fn run(args: &[String]) -> i32 {
    let out_path = args
        .first()
        .map(String::as_str)
        .unwrap_or("C:\\vmmate\\dxgi-fs.txt");
    let null_adapter = args.get(1).is_some_and(|a| a == "null-adapter");
    let mut rep = Report::new();
    let res = if null_adapter {
        run_null_adapter_check(&mut rep)
    } else {
        run_checks(&mut rep)
    };
    if let Err(e) = res {
        rep.record("fatal", false, format!("unhandled error {:#x}", e.code().0));
    }
    rep.write(out_path);
    if rep.fail == 0 { 0 } else { 1 }
}

fn run_null_adapter_check(rep: &mut Report) -> Result<()> {
    // SAFETY: plain DXGI factory, adapter and output queries.
    let output = unsafe {
        let factory: IDXGIFactory = CreateDXGIFactory1()?;
        let adapter = factory.EnumAdapters(0)?;
        adapter.EnumOutputs(0)?
    };
    let orig_mode = current_mode();
    let list = enum_modes(&output)?;
    let Some(mode1) = pick_mode(&list, (640, 480), orig_mode, None) else {
        rep.record(
            "null_adapter_create_windowed_false",
            false,
            format!(
                "count={} orig={orig_mode:?} no display mode different from current mode",
                list.len()
            ),
        );
        return Ok(());
    };
    check_create_device_and_swap_chain_windowed_false(
        rep,
        "null_adapter_create_windowed_false",
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        &output,
        mode1,
        orig_mode,
    )
}

fn run_checks(rep: &mut Report) -> Result<()> {
    // SAFETY: D3D11CreateDevice with valid out pointers.
    let (dev, ctx) = unsafe {
        let (mut dev, mut ctx) = (None, None);
        let levels = [D3D_FEATURE_LEVEL_11_0];
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )?;
        (
            dev.ok_or_else(|| Error::from(E_FAIL))?,
            ctx.ok_or_else(|| Error::from(E_FAIL))?,
        )
    };
    let dxgi_dev: IDXGIDevice = dev.cast()?;

    // 1. GetAdapter identity, refcounts, GetParent and NULL-out guard
    // SAFETY: plain COM calls on this process's live DXGI device and adapter.
    let (adapter, ok_adapter, adapter_detail) = unsafe {
        let null_hr =
            (Interface::vtable(&dxgi_dev).GetAdapter)(dxgi_dev.as_raw(), std::ptr::null_mut());
        let a1 = dxgi_dev.GetAdapter()?;
        let c1 = refcount(&a1.cast::<IUnknown>()?);
        let a2 = dxgi_dev.GetAdapter()?;
        let c2 = refcount(&a1.cast::<IUnknown>()?);
        let same_id = a1.cast::<IUnknown>()?.as_raw() == a2.cast::<IUnknown>()?.as_raw();
        let parent: IDXGIAdapter = dxgi_dev.GetParent()?;
        let same_parent = a1.cast::<IUnknown>()?.as_raw() == parent.cast::<IUnknown>()?.as_raw();
        let c3 = refcount(&a1.cast::<IUnknown>()?);
        drop(parent);
        drop(a2);
        let c_after = refcount(&a1.cast::<IUnknown>()?);
        let ok = null_hr == E_INVALIDARG
            && same_id
            && same_parent
            && c1 >= 2
            && c2 == c1 + 1
            && c3 == c2 + 1
            && c_after == c1;
        let detail = format!(
            "null_hr={:#x} same_id={same_id} same_parent={same_parent} counts=({c1},{c2},{c3},{c_after})",
            null_hr.0
        );
        (a1, ok, detail)
    };
    rep.record("get_adapter", ok_adapter, adapter_detail);

    // 2. EnumOutputs and GetDisplayModeList through the device's adapter
    let orig_mode = current_mode();
    let (output, mode1, mode2) = {
        // SAFETY: plain COM calls on this process's live adapter.
        let (o0, o1_err) = unsafe {
            (
                adapter.EnumOutputs(0)?,
                adapter.EnumOutputs(1).err().map(|e| e.code()),
            )
        };
        let list = enum_modes(&o0)?;
        let non_zero = !list.is_empty() && list.iter().all(|m| m.Width > 0 && m.Height > 0);
        let m1 = pick_mode(&list, (640, 480), orig_mode, None);
        let m2 = match m1 {
            Some(m) => pick_mode(&list, (800, 600), (m.Width, m.Height), Some(orig_mode)),
            None => None,
        };
        match (m1, m2) {
            (Some(m1), Some(m2)) => {
                let ok = o1_err == Some(DXGI_ERROR_NOT_FOUND) && non_zero;
                rep.record(
                    "enum_outputs_and_modes",
                    ok,
                    format!(
                        "count={} o1={:#x} orig={orig_mode:?} mode1=({},{}) mode2=({},{})",
                        list.len(),
                        o1_err.map_or(0, |h| h.0),
                        m1.Width,
                        m1.Height,
                        m2.Width,
                        m2.Height
                    ),
                );
                (o0, m1, m2)
            }
            _ => {
                rep.record(
                    "enum_outputs_and_modes",
                    false,
                    format!(
                        "count={} o1={:#x} orig={orig_mode:?} insufficient distinct display modes \
                         (need mode1 != orig and mode2 != mode1)",
                        list.len(),
                        o1_err.map_or(0, |h| h.0)
                    ),
                );
                return Ok(());
            }
        }
    };

    // Factory from adapter's parent (matches real apps)
    // SAFETY: plain COM call.
    let factory: IDXGIFactory = unsafe { adapter.GetParent()? };

    // 3. SetFullscreenState TRUE (style without caption, covers monitor, ALLOW_MODE_SWITCH,
    // output GetDesc agrees with GetMonitorInfoW)
    let w1 = create_window(w!("dxgi_fs_1"), 20, 30, 400, 300)?;
    let (orig_style, orig_exstyle, orig_rect) = win_state(w1.0);
    let sc = make_swapchain(
        &factory,
        &dev,
        w1.0,
        mode1.Width,
        mode1.Height,
        true,
        DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    )?;
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None)? };
    pump(Duration::from_millis(30));
    let (fs_style, fs_exstyle, fs_rect) = win_state(w1.0);
    let fs_mode = current_mode();
    let mon_rc = monitor_rect(w1.0);
    // SAFETY: plain COM call.
    let out_rc = unsafe { output.GetDesc()? }.DesktopCoordinates;
    let want_style = (orig_style | WS_POPUP.0) & !FRAME_STYLE;
    let want_exstyle = (orig_exstyle & !EX_EDGES) | WS_EX_TOPMOST.0;
    let no_caption = fs_style & WS_CAPTION.0 == 0;
    let style_ok = no_caption && fs_style == want_style && fs_exstyle == want_exstyle;
    let mode_ok = fs_mode == (mode1.Width, mode1.Height);
    let mon_ok = mon_rc == Some(out_rc);
    let rect_ok = fs_rect == out_rc
        && (fs_rect.right - fs_rect.left) as u32 == mode1.Width
        && (fs_rect.bottom - fs_rect.top) as u32 == mode1.Height;
    rep.record(
        "set_fullscreen_true",
        style_ok && mode_ok && mon_ok && rect_ok,
        format!(
            "style={fs_style:#x}/{want_style:#x} ex={fs_exstyle:#x}/{want_exstyle:#x} \
             mode={fs_mode:?}/({},{}) rect={} out={} mon={:?}",
            mode1.Width,
            mode1.Height,
            fmt_rect(fs_rect),
            fmt_rect(out_rc),
            mon_rc.map(fmt_rect)
        ),
    );

    // 4. GetFullscreenState
    // SAFETY: plain COM call on this process's live swap chain.
    let (gfs_ok, gfs_detail) = unsafe {
        let mut on = BOOL(0);
        let mut tgt: Option<IDXGIOutput> = None;
        sc.GetFullscreenState(Some(&mut on), Some(&mut tgt))?;
        let same_out = tgt.as_ref().is_some_and(|t| {
            t.cast::<IUnknown>().ok().map(|u| u.as_raw())
                == output.cast::<IUnknown>().ok().map(|u| u.as_raw())
        });
        (
            on.as_bool() && same_out,
            format!("on={} same_out={same_out}", on.as_bool()),
        )
    };
    rep.record("get_fullscreen_state", gfs_ok, gfs_detail);

    // 5. Present while fullscreen
    let pres_res = clear_and_present(&dev, &ctx, &sc);
    rep.record(
        "present",
        pres_res.is_ok(),
        format!(
            "hr={:#x}",
            pres_res.as_ref().err().map_or(0, |e| e.code().0)
        ),
    );

    // 6. Focus loss (activate another window): state unchanged as on x64
    let other = create_window(w!("dxgi_fs_other"), 50, 50, 200, 150)?;
    // SAFETY: plain window activation calls on our own second window.
    unsafe {
        let _ = ShowWindow(other.0, SW_SHOW);
        let _ = BringWindowToTop(other.0);
        let _ = SetForegroundWindow(other.0);
    }
    pump(Duration::from_millis(50));
    let mut after_focus = BOOL(0);
    // SAFETY: plain COM call.
    unsafe { sc.GetFullscreenState(Some(&mut after_focus), None)? };
    let (fl_style, fl_exstyle, fl_rect) = win_state(w1.0);
    let fl_mode = current_mode();
    let fl_ok = after_focus.as_bool()
        && fl_style == fs_style
        && fl_exstyle == fs_exstyle
        && fl_rect == fs_rect
        && fl_mode == fs_mode;
    rep.record(
        "focus_loss",
        fl_ok,
        format!(
            "on={} style={fl_style:#x} rect={} mode={fl_mode:?}",
            after_focus.as_bool(),
            fmt_rect(fl_rect)
        ),
    );
    drop(other);

    // 7. ResizeTarget in fullscreen
    // SAFETY: plain COM call.
    unsafe { sc.ResizeTarget(&mode2)? };
    pump(Duration::from_millis(30));
    let rt_mode = current_mode();
    let (_, _, rt_rect) = win_state(w1.0);
    let rt_mon = monitor_rect(w1.0);
    // SAFETY: plain COM call.
    let rt_out = unsafe { output.GetDesc()? }.DesktopCoordinates;
    let rt_ok = rt_mode == (mode2.Width, mode2.Height)
        && rt_mon == Some(rt_out)
        && rt_rect == rt_out
        && (rt_rect.right - rt_rect.left) as u32 == mode2.Width
        && (rt_rect.bottom - rt_rect.top) as u32 == mode2.Height;
    rep.record(
        "resize_target",
        rt_ok,
        format!(
            "mode={rt_mode:?}/({},{}) rect={} out={} mon={:?}",
            mode2.Width,
            mode2.Height,
            fmt_rect(rt_rect),
            fmt_rect(rt_out),
            rt_mon.map(fmt_rect)
        ),
    );

    // 8. ResizeBuffers(0, 0)
    // SAFETY: plain COM calls.
    unsafe {
        sc.ResizeBuffers(
            0,
            0,
            0,
            DXGI_FORMAT_UNKNOWN,
            DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH,
        )?;
        let d = sc.GetDesc()?;
        let p = clear_and_present(&dev, &ctx, &sc);
        let ok = d.BufferDesc.Width == mode2.Width
            && d.BufferDesc.Height == mode2.Height
            && !d.Windowed.as_bool()
            && p.is_ok();
        rep.record(
            "resize_buffers_zero",
            ok,
            format!(
                "size=({},{})/({},{}) windowed={} present_hr={:#x}",
                d.BufferDesc.Width,
                d.BufferDesc.Height,
                mode2.Width,
                mode2.Height,
                d.Windowed.as_bool(),
                p.as_ref().err().map_or(0, |e| e.code().0)
            ),
        );
    }

    // 9. Leaving fullscreen: exact style, exstyle, rect and mode back
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(false, None)? };
    pump(Duration::from_millis(30));
    let mut left_on = BOOL(1);
    // SAFETY: plain COM call.
    unsafe { sc.GetFullscreenState(Some(&mut left_on), None)? };
    let (l_style, l_exstyle, l_rect) = win_state(w1.0);
    let l_mode = current_mode();
    // SAFETY: plain COM call.
    let l_out = unsafe { output.GetDesc()? }.DesktopCoordinates;
    let leave_ok = !left_on.as_bool()
        && l_style == orig_style
        && l_exstyle == orig_exstyle
        && l_rect == orig_rect
        && l_mode == orig_mode
        && (l_out.right - l_out.left) as u32 == orig_mode.0
        && (l_out.bottom - l_out.top) as u32 == orig_mode.1;
    rep.record(
        "leave_fullscreen",
        leave_ok,
        format!(
            "on={} style={l_style:#x}/{orig_style:#x} ex={l_exstyle:#x}/{orig_exstyle:#x} \
             rect={}/{} mode={l_mode:?}/{orig_mode:?} out={}",
            left_on.as_bool(),
            fmt_rect(l_rect),
            fmt_rect(orig_rect),
            fmt_rect(l_out)
        ),
    );
    drop(sc);
    drop(w1);

    // 10. Release while fullscreen restores exact style, exstyle, rect and mode
    let w2 = create_window(w!("dxgi_fs_2"), 40, 50, 360, 280)?;
    let (s2, ex2, r2) = win_state(w2.0);
    let sc2 = make_swapchain(
        &factory,
        &dev,
        w2.0,
        mode1.Width,
        mode1.Height,
        true,
        DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    )?;
    // SAFETY: plain COM call.
    unsafe { sc2.SetFullscreenState(true, None)? };
    pump(Duration::from_millis(20));
    let entered_mode = current_mode();
    drop(sc2);
    pump(Duration::from_millis(30));
    let (rs2, rex2, rr2) = win_state(w2.0);
    let rel_mode = current_mode();
    // SAFETY: plain COM call.
    let rel_out = unsafe { output.GetDesc()? }.DesktopCoordinates;
    let rel_ok = entered_mode == (mode1.Width, mode1.Height)
        && rs2 == s2
        && rex2 == ex2
        && rr2 == r2
        && rel_mode == orig_mode
        && (rel_out.right - rel_out.left) as u32 == orig_mode.0
        && (rel_out.bottom - rel_out.top) as u32 == orig_mode.1;
    rep.record(
        "release_while_fullscreen",
        rel_ok,
        format!(
            "entered={entered_mode:?} style={rs2:#x}/{s2:#x} ex={rex2:#x}/{ex2:#x} \
             rect={}/{} mode={rel_mode:?}/{orig_mode:?} out={}",
            fmt_rect(rr2),
            fmt_rect(r2),
            fmt_rect(rel_out)
        ),
    );
    drop(w2);

    // 11. Creation with Windowed=FALSE enters fullscreen, and Release restores
    let w3 = create_window(w!("dxgi_fs_3"), 60, 70, 320, 240)?;
    let (s3, ex3, r3) = win_state(w3.0);
    let sc3 = make_swapchain(
        &factory,
        &dev,
        w3.0,
        mode1.Width,
        mode1.Height,
        false,
        DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    )?;
    pump(Duration::from_millis(30));
    let mut c3_on = BOOL(0);
    // SAFETY: plain COM call.
    unsafe { sc3.GetFullscreenState(Some(&mut c3_on), None)? };
    let (cs3, cex3, cr3) = win_state(w3.0);
    let c3_mode = current_mode();
    let c3_mon = monitor_rect(w3.0);
    // SAFETY: plain COM call.
    let c3_out = unsafe { output.GetDesc()? }.DesktopCoordinates;
    let c3_want_s = (s3 | WS_POPUP.0) & !FRAME_STYLE;
    let c3_want_ex = (ex3 & !EX_EDGES) | WS_EX_TOPMOST.0;
    let c3_entered = c3_on.as_bool()
        && cs3 == c3_want_s
        && cex3 == c3_want_ex
        && c3_mode == (mode1.Width, mode1.Height)
        && c3_mon == Some(c3_out)
        && cr3 == c3_out;
    drop(sc3);
    pump(Duration::from_millis(30));
    let (rs3, rex3, rr3) = win_state(w3.0);
    let r3_mode = current_mode();
    let c3_restored = rs3 == s3 && rex3 == ex3 && rr3 == r3 && r3_mode == orig_mode;
    rep.record(
        "create_windowed_false",
        c3_entered && c3_restored,
        format!(
            "entered={c3_entered} on={} style={cs3:#x}/{c3_want_s:#x} mode={c3_mode:?} \
             restored={c3_restored} back_style={rs3:#x}/{s3:#x} back_rect={}/{} back_mode={r3_mode:?}",
            c3_on.as_bool(),
            fmt_rect(rr3),
            fmt_rect(r3)
        ),
    );
    drop(w3);

    // 12. D3D11CreateDeviceAndSwapChain with Windowed=FALSE enters fullscreen, and Release restores
    check_create_device_and_swap_chain_windowed_false(
        rep,
        "create_device_and_swap_chain_windowed_false",
        Some(&adapter),
        D3D_DRIVER_TYPE_UNKNOWN,
        &output,
        mode1,
        orig_mode,
    )?;

    // 13. Destroying the window before releasing a fullscreen swap chain still restores mode
    let w5 = create_window(w!("dxgi_fs_5"), 100, 110, 320, 240)?;
    let sc5 = make_swapchain(
        &factory,
        &dev,
        w5.0,
        mode1.Width,
        mode1.Height,
        true,
        DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    )?;
    // SAFETY: plain COM call.
    unsafe { sc5.SetFullscreenState(true, None)? };
    pump(Duration::from_millis(30));
    let wdf_entered = current_mode() == (mode1.Width, mode1.Height);
    // SAFETY: window created by this process.
    let destroyed = unsafe { DestroyWindow(w5.0) }.is_ok();
    std::mem::forget(w5);
    drop(sc5);
    let deadline = Instant::now() + Duration::from_secs(2);
    let (wdf_mode, wdf_out, wdf_restored) = loop {
        pump(Duration::from_millis(10));
        let m = current_mode();
        // SAFETY: plain COM call.
        let out = unsafe { output.GetDesc()? }.DesktopCoordinates;
        let ok = m == orig_mode
            && (out.right - out.left) as u32 == orig_mode.0
            && (out.bottom - out.top) as u32 == orig_mode.1;
        if ok || Instant::now() >= deadline {
            break (m, out, ok);
        }
    };
    rep.record(
        "window_destroyed_first",
        wdf_entered && destroyed && wdf_restored,
        format!(
            "entered={wdf_entered} destroyed={destroyed} mode={wdf_mode:?}/{orig_mode:?} out={}",
            fmt_rect(wdf_out)
        ),
    );

    // 14. Creation errors with a native adapter clear all non-null outs
    let w6 = create_window(w!("dxgi_fs_6"), 120, 130, 320, 240)?;
    let levels = [D3D_FEATURE_LEVEL_11_0];
    let valid_desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: 320,
            Height: 240,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 1,
        OutputWindow: w6.0,
        Windowed: TRUE,
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        Flags: 0,
    };
    let sentinel = std::ptr::dangling_mut::<std::ffi::c_void>();
    let (mut hw_sc, mut hw_dev, mut hw_ctx) = (sentinel, sentinel, sentinel);
    // SAFETY: valid adapter, desc and writable pointer slots (windows-rs passes them directly
    // to d3d11 without dereferencing); any unexpectedly returned COM pointers are released below.
    let hw_res = unsafe {
        D3D11CreateDeviceAndSwapChain(
            &adapter,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&valid_desc),
            Some((&raw mut hw_sc).cast()),
            Some((&raw mut hw_dev).cast()),
            None,
            Some((&raw mut hw_ctx).cast()),
        )
    };
    let hw_hr = hw_res.as_ref().err().map(|e| e.code());
    let hw_null = hw_sc.is_null() && hw_dev.is_null() && hw_ctx.is_null();
    if hw_res.is_ok() {
        for p in [hw_sc, hw_ctx, hw_dev] {
            if !p.is_null() && p != sentinel {
                // SAFETY: owned COM pointer returned by a successful creation.
                drop(unsafe { IUnknown::from_raw(p) });
            }
        }
    }
    let bad_desc = DXGI_SWAP_CHAIN_DESC {
        BufferCount: 0,
        ..valid_desc
    };
    let (mut bad_sc, mut bad_dev, mut bad_ctx) = (sentinel, sentinel, sentinel);
    // SAFETY: valid adapter, desc and writable pointer slots; any unexpectedly returned COM
    // pointers are released below.
    let bad_res = unsafe {
        D3D11CreateDeviceAndSwapChain(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&bad_desc),
            Some((&raw mut bad_sc).cast()),
            Some((&raw mut bad_dev).cast()),
            None,
            Some((&raw mut bad_ctx).cast()),
        )
    };
    let bad_hr = bad_res.as_ref().err().map(|e| e.code());
    let bad_null = bad_sc.is_null() && bad_dev.is_null() && bad_ctx.is_null();
    if bad_res.is_ok() {
        for p in [bad_sc, bad_ctx, bad_dev] {
            if !p.is_null() && p != sentinel {
                // SAFETY: owned COM pointer returned by a successful creation.
                drop(unsafe { IUnknown::from_raw(p) });
            }
        }
    }
    drop(w6);
    // x64 ignores the driver type beside an adapter (com.rs create_device_i686)
    let hw_ok = !cfg!(target_arch = "x86") || hw_hr == Some(E_INVALIDARG) && hw_null;
    let err_ok = hw_ok && bad_hr == Some(DXGI_ERROR_INVALID_CALL) && bad_null;
    rep.record(
        "create_errors",
        err_ok,
        format!(
            "hw_hr={:#x} hw_null={hw_null} bad_hr={:#x} bad_null={bad_null}",
            hw_hr.map_or(0, |h| h.0),
            bad_hr.map_or(0, |h| h.0)
        ),
    );

    // 15. Native adapter + VIDEO_SUPPORT succeeds and GetCreationFlags returns it
    let (mut vdev, mut vctx) = (None, None);
    // SAFETY: valid adapter, level list and out pointers.
    let vres = unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut vdev),
            None,
            Some(&mut vctx),
        )
    };
    let got_flags = vdev.as_ref().map(|d| {
        // SAFETY: plain COM call on the newly created device.
        unsafe { d.GetCreationFlags() }
    });
    drop(vctx);
    drop(vdev);
    let flags_ok = vres.is_ok() && got_flags == Some(D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0);
    rep.record(
        "create_flags",
        flags_ok,
        format!(
            "hr={:#x} flags={:?}/{:#x}",
            vres.as_ref().err().map_or(0, |e| e.code().0),
            got_flags.map(|f| format!("{f:#x}")),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0
        ),
    );

    // 16. CreateClassLinkage from the native-adapter device, passed to CreateVertexShader
    let (mut cdev, mut cctx) = (None, None);
    // SAFETY: valid adapter, level list and out pointers.
    let cres = unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut cdev),
            None,
            Some(&mut cctx),
        )
    };
    let (cl_ok, cl_detail) = match (cres, cdev) {
        (Ok(()), Some(cdev)) => {
            let cdev_unk = cdev.cast::<IUnknown>()?;
            let c_before = refcount(&cdev_unk);
            // SAFETY: vtable call with null out pointer on live device.
            let null_hr = unsafe {
                (Interface::vtable(&cdev).CreateClassLinkage)(cdev.as_raw(), std::ptr::null_mut())
            };
            // SAFETY: plain COM call on live device.
            let lres = unsafe { cdev.CreateClassLinkage() };
            match lres {
                Ok(linkage) => {
                    let c_during = refcount(&cdev_unk);
                    // SAFETY: plain COM call on live class linkage.
                    let gres = unsafe { linkage.GetDevice() };
                    let same_dev = gres
                        .as_ref()
                        .ok()
                        .and_then(|d| d.cast::<IUnknown>().ok())
                        .is_some_and(|u| u.as_raw() == cdev_unk.as_raw());
                    drop(gres);
                    let vs_bytes = crate::d3d_scene::scene_bytes(&crate::d3d_scene::SCENE_VS);
                    let mut vs = None;
                    // SAFETY: valid DXBC vertex shader, live linkage and out pointer.
                    let vs_res =
                        unsafe { cdev.CreateVertexShader(&vs_bytes, &linkage, Some(&mut vs)) };
                    let vs_ok = vs_res.is_ok() && vs.is_some();
                    drop(vs);
                    // SAFETY: valid C string name; shader interfaces stay unsupported.
                    let gci_hr = unsafe { linkage.GetClassInstance(s!("c"), 0) }
                        .err()
                        .map(|e| e.code());
                    drop(linkage);
                    let c_after = refcount(&cdev_unk);
                    let ok = null_hr == E_INVALIDARG
                        && c_during == c_before + 1
                        && same_dev
                        && vs_ok
                        && gci_hr == Some(E_NOTIMPL)
                        && c_after == c_before;
                    (
                        ok,
                        format!(
                            "null_hr={:#x} counts=({c_before},{c_during},{c_after}) \
                             same_dev={same_dev} vs_ok={vs_ok} vs_hr={:#x} gci_hr={:#x}",
                            null_hr.0,
                            vs_res.as_ref().err().map_or(0, |e| e.code().0),
                            gci_hr.map_or(0, |h| h.0)
                        ),
                    )
                }
                Err(e) => (
                    false,
                    format!("CreateClassLinkage failed hr={:#x}", e.code().0),
                ),
            }
        }
        (Err(e), _) => (
            false,
            format!("D3D11CreateDevice failed hr={:#x}", e.code().0),
        ),
        (Ok(()), None) => (false, "D3D11CreateDevice returned None".to_owned()),
    };
    drop(cctx);
    rep.record("class_linkage", cl_ok, cl_detail);
    Ok(())
}
