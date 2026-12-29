//! `--gamma <d3d9|dxgi> [windowed] [invert|half] [--seconds N]`: the GR1 probe (M-GR1,
//! docs/designs/gamma-ramps.md). Window "vmmate gamma probe", fullscreen unless `windowed`,
//! shows 16 grey stripes (0, 17, .. 255) over the top half and red 200, green 100, blue 50
//! over the bottom half, presented every frame for N seconds (default 10) through gamma ramp
//! `invert` (255 - v, the default) or `half` (v / 2), set with D3D9 SetGammaRamp or DXGI
//! SetGammaControl. `C:\vmmate\gamma-<api>.txt` gets the API answers and, per stripe, its
//! value and the pixel expected with the ramp applied (fullscreen and VMMATE_GAMMA=1) and
//! without (windowed, or off). DXGI also records the output ownership sequence of Wine's
//! test_output_ownership and GetFullscreenDesc.

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D9::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const W: u32 = 640;
const H: u32 = 480;

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: standard window procedure.
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// The probe's ramp: `half` or `invert` (one channel; all three are the same).
fn ramp(half: bool) -> [u16; 256] {
    std::array::from_fn(|i| {
        let v = if half {
            i as u32 * 257 / 2
        } else {
            (255 - i as u32) * 257
        };
        v as u16
    })
}

/// The 8-bit value `v` is shown as through `r`.
fn through(r: &[u16; 256], v: u8) -> u8 {
    ((u32::from(r[usize::from(v)]) * 255 + 32767) / 65535) as u8
}

/// (rect, colour as 0x00RRGGBB) of every stripe.
fn stripes() -> Vec<(RECT, [u8; 3])> {
    let mut s = Vec::new();
    let w = W as i32 / 16;
    for k in 0..16 {
        let v = (k * 17) as u8;
        s.push((
            RECT {
                left: k * w,
                top: 0,
                right: (k + 1) * w,
                bottom: H as i32 / 2,
            },
            [v; 3],
        ));
    }
    let w = W as i32 / 3;
    for (k, c) in [[200, 0, 0], [0, 100, 0], [0, 0, 50]]
        .into_iter()
        .enumerate()
    {
        let k = k as i32;
        s.push((
            RECT {
                left: k * w,
                top: H as i32 / 2,
                right: (k + 1) * w,
                bottom: H as i32,
            },
            c,
        ));
    }
    s
}

fn report(api: &str, lines: &[String], r: &[u16; 256]) {
    let mut out = lines.join("\n");
    for (rc, c) in stripes() {
        let e = c.map(|v| through(r, v));
        out += &format!(
            "\nstripe {} {} {} {} rgb {:?} expected_fullscreen {:?} expected_windowed {:?}",
            rc.left, rc.top, rc.right, rc.bottom, c, e, c
        );
    }
    let _ = std::fs::create_dir_all("C:\\vmmate");
    let _ = std::fs::write(format!("C:\\vmmate\\gamma-{api}.txt"), out + "\n");
}

fn hr<T>(r: &Result<T>) -> String {
    match r {
        Ok(_) => "0x0".into(),
        Err(e) => format!("{:#x}", e.code().0),
    }
}

pub fn run(args: &[String]) -> i32 {
    let dxgi = args.first().is_some_and(|a| a == "dxgi");
    let windowed = args.iter().any(|a| a == "windowed");
    let half = args.iter().any(|a| a == "half");
    let seconds = args
        .windows(2)
        .find(|w| w[0] == "--seconds")
        .and_then(|w| w[1].parse::<u64>().ok())
        .unwrap_or(10);
    let r = ramp(half);
    let res = if dxgi {
        go_dxgi(windowed, &r, seconds)
    } else {
        go_d3d9(windowed, &r, seconds)
    };
    let api = if dxgi { "dxgi" } else { "d3d9" };
    match res {
        Ok(lines) => {
            report(api, &lines, &r);
            0
        }
        Err(e) => {
            report(api, &[format!("error {e}")], &r);
            3
        }
    }
}

fn window() -> Result<HWND> {
    // SAFETY: plain Win32 calls with valid arguments.
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let class = w!("VmmateGamma");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("vmmate gamma probe"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100,
            100,
            W as i32,
            H as i32,
            None,
            None,
            Some(inst.into()),
            None,
        )
    }
}

fn pump() {
    let mut msg = MSG::default();
    // SAFETY: plain message pump of this thread.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn go_d3d9(windowed: bool, r: &[u16; 256], seconds: u64) -> Result<Vec<String>> {
    let hwnd = window()?;
    let mut lines = vec![format!("api d3d9 windowed {windowed}")];
    // SAFETY: D3D9 calls with valid arguments on objects of this process.
    unsafe {
        let d3d = Direct3DCreate9(D3D_SDK_VERSION).ok_or_else(|| Error::from(E_FAIL))?;
        let mut pp = D3DPRESENT_PARAMETERS {
            BackBufferWidth: W,
            BackBufferHeight: H,
            BackBufferFormat: D3DFMT_X8R8G8B8,
            BackBufferCount: 1,
            Windowed: windowed.into(),
            SwapEffect: D3DSWAPEFFECT_DISCARD,
            hDeviceWindow: hwnd,
            PresentationInterval: D3DPRESENT_INTERVAL_ONE as u32,
            ..Default::default()
        };
        let mut dev = None;
        d3d.CreateDevice(
            0,
            D3DDEVTYPE_HAL,
            hwnd,
            D3DCREATE_HARDWARE_VERTEXPROCESSING as u32,
            &mut pp,
            &mut dev,
        )?;
        let dev = dev.ok_or_else(|| Error::from(E_FAIL))?;
        let g = D3DGAMMARAMP {
            red: *r,
            green: *r,
            blue: *r,
        };
        dev.SetGammaRamp(0, D3DSGR_NO_CALIBRATION as u32, &g);
        let mut back = D3DGAMMARAMP::default();
        dev.GetGammaRamp(0, &mut back);
        lines.push(format!(
            "get_gamma_ramp_matches {}",
            back.red == *r && back.blue == *r
        ));
        let bb = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO)?;
        let end = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        let mut frames = 0u32;
        while std::time::Instant::now() < end {
            pump();
            for (rc, c) in stripes() {
                let argb =
                    0xff00_0000 | u32::from(c[0]) << 16 | u32::from(c[1]) << 8 | u32::from(c[2]);
                dev.ColorFill(&bb, &rc, argb)?;
            }
            dev.Present(
                std::ptr::null(),
                std::ptr::null(),
                HWND::default(),
                std::ptr::null(),
            )?;
            frames += 1;
        }
        lines.push(format!("frames {frames}"));
    }
    Ok(lines)
}

fn go_dxgi(windowed: bool, r: &[u16; 256], seconds: u64) -> Result<Vec<String>> {
    let hwnd = window()?;
    let mut lines = vec![format!("api dxgi windowed {windowed}")];
    // SAFETY: D3D11/DXGI calls with valid arguments on objects of this process.
    unsafe {
        let desc = DXGI_SWAP_CHAIN_DESC {
            BufferDesc: DXGI_MODE_DESC {
                Width: W,
                Height: H,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ..Default::default()
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 1,
            OutputWindow: hwnd,
            Windowed: TRUE,
            SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
            Flags: 0,
        };
        let (mut sc, mut dev, mut ctx) = (None, None, None);
        D3D11CreateDeviceAndSwapChain(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&desc),
            Some(&mut sc),
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )?;
        let (sc, dev, ctx): (IDXGISwapChain, ID3D11Device, ID3D11DeviceContext) = (
            sc.ok_or_else(|| Error::from(E_FAIL))?,
            dev.ok_or_else(|| Error::from(E_FAIL))?,
            ctx.ok_or_else(|| Error::from(E_FAIL))?,
        );
        let output = sc.GetContainingOutput()?;
        let mut caps = DXGI_GAMMA_CONTROL_CAPABILITIES::default();
        lines.push(format!(
            "caps_windowed {}",
            hr(&output.GetGammaControlCapabilities(&mut caps))
        ));
        if !windowed {
            lines.push(format!(
                "set_fullscreen {}",
                hr(&sc.SetFullscreenState(true, None))
            ));
        }
        let fs = sc.cast::<IDXGISwapChain1>()?.GetFullscreenDesc();
        lines.push(format!(
            "fullscreen_desc {} windowed {}",
            hr(&fs),
            fs.map(|d| d.Windowed.as_bool()).unwrap_or(true)
        ));
        let caps_hr = output.GetGammaControlCapabilities(&mut caps);
        lines.push(format!(
            "caps {} points {} min {} max {}",
            hr(&caps_hr),
            caps.NumGammaControlPoints,
            caps.MinConvertedValue,
            caps.MaxConvertedValue
        ));
        let mut got = DXGI_GAMMA_CONTROL::default();
        lines.push(format!(
            "get_before_set {}",
            hr(&output.GetGammaControl(&mut got))
        ));
        let mut control = DXGI_GAMMA_CONTROL {
            Scale: DXGI_RGB {
                Red: 1.0,
                Green: 1.0,
                Blue: 1.0,
            },
            ..Default::default()
        };
        for (i, p) in control.GammaCurve.iter_mut().take(256).enumerate() {
            let v = f32::from(r[i]) / 65535.0;
            *p = DXGI_RGB {
                Red: v,
                Green: v,
                Blue: v,
            };
        }
        lines.push(format!(
            "set_gamma_control {}",
            hr(&output.SetGammaControl(&control))
        ));
        let get = output.GetGammaControl(&mut got);
        lines.push(format!(
            "get_gamma_control {} matches {}",
            hr(&get),
            got.GammaCurve[..256] == control.GammaCurve[..256]
        ));
        // Wine's test_output_ownership sequence (D3D10/11)
        let unk: IUnknown = dev.cast()?;
        let mut own = Vec::new();
        own.push(hr(&output.TakeOwnership(None, false)));
        own.push(hr(&output.TakeOwnership(&unk, false)));
        own.push(hr(&output.TakeOwnership(&unk, true)));
        output.ReleaseOwnership();
        own.push(hr(&output.TakeOwnership(&unk, false)));
        output.ReleaseOwnership();
        lines.push(format!("ownership {}", own.join(" ")));

        let bb: ID3D11Texture2D = sc.GetBuffer(0)?;
        let mut img = vec![0u8; (W * H * 4) as usize];
        for (rc, c) in stripes() {
            for y in rc.top..rc.bottom {
                for x in rc.left..rc.right {
                    let i = ((y as u32 * W + x as u32) * 4) as usize;
                    img[i..i + 4].copy_from_slice(&[c[2], c[1], c[0], 255]);
                }
            }
        }
        ctx.UpdateSubresource(&bb, 0, None, img.as_ptr().cast(), W * 4, 0);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        let mut frames = 0u32;
        while std::time::Instant::now() < end {
            pump();
            let _ = sc.Present(1, DXGI_PRESENT(0));
            frames += 1;
        }
        lines.push(format!("frames {frames}"));
        let _ = sc.SetFullscreenState(false, None);
    }
    Ok(lines)
}
