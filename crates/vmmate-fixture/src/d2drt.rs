// `--d2d-rt`: Direct2D's factory render targets, the ones that need no Direct3D device from the
// app: a WIC bitmap render target (Paint.NET's DeviceContext.FromBitmap(IWICBitmap)), a device
// context made from that target's ID2D1Device (ID2D1Device::CreateDeviceContext), and a DC render
// target bound to a GDI DIB section. Each clears to one colour, fills a rectangle with another and
// reads the pixels back (WIC lock, CPU-read bitmap, DIB bits). On Apple Silicon Wine's d2d1 makes
// these on Wine's d3d11 (wined3d, no device: E_FAIL) unless VMMATE_D2D=ours routes its factory
// device to vmmate's Direct3D 11 (engine patch, d2d1 factory.c).
// One line `d2drt: {...}` on stdout; exit 0 every target drew right, 1 a pixel mismatch, 2 a
// target could not be made (the device failure), 3 setup failure.

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows_core::Interface;

const SIDE: u32 = 32;
// cleared to red, a blue rectangle over [8, 24)
const CLEAR: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 1.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};
const FILL: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.0,
    g: 0.0,
    b: 1.0,
    a: 1.0,
};
const RECT_F: D2D_RECT_F = D2D_RECT_F {
    left: 8.0,
    top: 8.0,
    right: 24.0,
    bottom: 24.0,
};

/// Expected BGRA at (x, y).
fn expect(x: u32, y: u32) -> [u8; 4] {
    if (8..24).contains(&x) && (8..24).contains(&y) {
        [255, 0, 0, 255]
    } else {
        [0, 0, 255, 255]
    }
}

/// Mismatching pixels of a BGRA image read row by row (`row(y)` gives SIDE*4 bytes); the alpha
/// byte is only compared when `alpha` (a DIB keeps whatever GDI leaves there).
fn mismatches(row: impl Fn(u32) -> Vec<u8>, alpha: bool) -> (u32, String) {
    let mut bad = 0;
    let mut first = String::new();
    for y in 0..SIDE {
        let r = row(y);
        for x in 0..SIDE {
            let p = &r[(x * 4) as usize..(x * 4 + 4) as usize];
            let want = expect(x, y);
            let n = if alpha { 4 } else { 3 };
            if (0..n).any(|i| (p[i] as i32 - want[i] as i32).abs() > 1) {
                if bad == 0 {
                    first = format!("({x},{y}) {p:?} want {want:?}");
                }
                bad += 1;
            }
        }
    }
    (bad, first)
}

/// One target's outcome: "ok", "make: <error>" (code 2) or "pixels: ..." (code 1).
struct Outcome {
    code: i32,
    text: String,
}

impl Outcome {
    fn ok() -> Self {
        Self {
            code: 0,
            text: "ok".into(),
        }
    }
    fn make(what: &str, err: windows_core::Error) -> Self {
        Self {
            code: 2,
            text: format!("make {what}: {err}"),
        }
    }
    fn other(what: &str, err: windows_core::Error) -> Self {
        Self {
            code: 3,
            text: format!("{what}: {err}"),
        }
    }
    fn pixels(bad: u32, first: String) -> Self {
        if bad == 0 {
            Self::ok()
        } else {
            Self {
                code: 1,
                text: format!("pixels: {bad} wrong, first {first}"),
            }
        }
    }
}

/// Clear + fill on any render target, then EndDraw.
///
/// SAFETY (caller): `rt` is a live render target.
unsafe fn draw(rt: &ID2D1RenderTarget) -> windows_core::Result<()> {
    // SAFETY: Direct2D calls on a live target with valid arguments.
    unsafe {
        let brush = rt.CreateSolidColorBrush(&FILL, None)?;
        rt.BeginDraw();
        rt.Clear(Some(&CLEAR));
        rt.FillRectangle(&RECT_F, &brush);
        rt.EndDraw(None, None)
    }
}

fn premul_bgra() -> D2D1_PIXEL_FORMAT {
    D2D1_PIXEL_FORMAT {
        format: DXGI_FORMAT_B8G8R8A8_UNORM,
        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
    }
}

fn rt_props(fmt: D2D1_PIXEL_FORMAT) -> D2D1_RENDER_TARGET_PROPERTIES {
    D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
        pixelFormat: fmt,
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
    }
}

/// The WIC bitmap render target, then a device context of its device.
fn wic_and_device_context(factory: &ID2D1Factory1) -> (Outcome, Outcome) {
    // SAFETY: COM / Direct2D calls with valid arguments; the objects live for this scope and
    // the locked WIC pointer only while its lock does.
    unsafe {
        let wic: IWICImagingFactory =
            match CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) {
                Ok(w) => w,
                Err(e) => {
                    return (
                        Outcome::other("WIC factory", e.clone()),
                        Outcome::other("WIC factory", e),
                    );
                }
            };
        let bmp = match wic.CreateBitmap(
            SIDE,
            SIDE,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapCacheOnLoad,
        ) {
            Ok(b) => b,
            Err(e) => {
                return (
                    Outcome::other("WIC bitmap", e.clone()),
                    Outcome::other("WIC bitmap", e),
                );
            }
        };
        let props = rt_props(D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_UNKNOWN,
            alphaMode: D2D1_ALPHA_MODE_UNKNOWN,
        });
        let rt = match factory.CreateWicBitmapRenderTarget(&bmp, &props) {
            Ok(rt) => rt,
            Err(e) => {
                return (
                    Outcome::make("CreateWicBitmapRenderTarget", e.clone()),
                    Outcome::make("CreateWicBitmapRenderTarget", e),
                );
            }
        };
        let wic_out = match draw(&rt) {
            Err(e) => Outcome::other("EndDraw", e),
            Ok(()) => {
                let r = WICRect {
                    X: 0,
                    Y: 0,
                    Width: SIDE as i32,
                    Height: SIDE as i32,
                };
                match bmp.Lock(&r, WICBitmapLockRead.0 as u32) {
                    Err(e) => Outcome::other("Lock", e),
                    Ok(lock) => {
                        let mut size = 0;
                        let mut ptr = std::ptr::null_mut();
                        let stride = lock.GetStride().unwrap_or(0);
                        if lock.GetDataPointer(&mut size, &mut ptr).is_err()
                            || ptr.is_null()
                            || (size as u64) < stride as u64 * SIDE as u64
                            || stride < SIDE * 4
                        {
                            Outcome::other("GetDataPointer", windows_core::Error::empty())
                        } else {
                            let (bad, first) = mismatches(
                                |y| {
                                    std::slice::from_raw_parts(
                                        ptr.add((y * stride) as usize),
                                        (SIDE * 4) as usize,
                                    )
                                    .to_vec()
                                },
                                true,
                            );
                            Outcome::pixels(bad, first)
                        }
                    }
                }
            }
        };
        (wic_out, device_context(&rt))
    }
}

/// ID2D1Device::CreateDeviceContext from the WIC target's device, drawn into a target bitmap and
/// read back through a CPU-read bitmap.
fn device_context(rt: &ID2D1RenderTarget) -> Outcome {
    // SAFETY: Direct2D calls with valid arguments on live objects; the mapped bits are read
    // only while mapped, within pitch * SIDE bytes.
    unsafe {
        let ctx: ID2D1DeviceContext = match rt.cast() {
            Ok(c) => c,
            Err(e) => return Outcome::other("ID2D1DeviceContext", e),
        };
        let dev = match ctx.GetDevice() {
            Ok(d) => d,
            Err(e) => return Outcome::other("GetDevice", e),
        };
        let dc = match dev.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) {
            Ok(d) => d,
            Err(e) => return Outcome::make("CreateDeviceContext", e),
        };
        let props = |opt: D2D1_BITMAP_OPTIONS| D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: premul_bgra(),
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: opt,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let size = D2D_SIZE_U {
            width: SIDE,
            height: SIDE,
        };
        let target = match dc.CreateBitmap(size, None, 0, &props(D2D1_BITMAP_OPTIONS_TARGET)) {
            Ok(t) => t,
            Err(e) => return Outcome::make("CreateBitmap target", e),
        };
        let read = match dc.CreateBitmap(
            size,
            None,
            0,
            &props(D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW),
        ) {
            Ok(t) => t,
            Err(e) => return Outcome::make("CreateBitmap read", e),
        };
        dc.SetTarget(&target);
        let as_rt: ID2D1RenderTarget = match dc.cast() {
            Ok(r) => r,
            Err(e) => return Outcome::other("ID2D1RenderTarget", e),
        };
        if let Err(e) = draw(&as_rt) {
            return Outcome::other("EndDraw dc", e);
        }
        dc.SetTarget(None);
        if let Err(e) = read.CopyFromBitmap(None, &target, None) {
            return Outcome::other("CopyFromBitmap", e);
        }
        let map = match read.Map(D2D1_MAP_OPTIONS_READ) {
            Ok(m) => m,
            Err(e) => return Outcome::other("Map", e),
        };
        let out = if map.bits.is_null() || map.pitch < SIDE * 4 {
            Outcome::other("Map bits", windows_core::Error::empty())
        } else {
            let (bad, first) = mismatches(
                |y| {
                    std::slice::from_raw_parts(
                        map.bits.add((y * map.pitch) as usize),
                        (SIDE * 4) as usize,
                    )
                    .to_vec()
                },
                true,
            );
            Outcome::pixels(bad, first)
        };
        let _ = read.Unmap();
        out
    }
}

/// A DC render target bound to a 32-bit top-down DIB section, drawn through its
/// ID2D1RenderTarget or (`via_dc`, Paint.NET 5's toolbar labels) its ID2D1DeviceContext.
fn dc_render_target(factory: &ID2D1Factory1, via_dc: bool) -> Outcome {
    // SAFETY: GDI / Direct2D calls with valid arguments; the DIB bits are SIDE*SIDE*4 bytes and
    // read only while the section is alive.
    unsafe {
        let props = rt_props(D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        });
        let rt = match factory.CreateDCRenderTarget(&props) {
            Ok(rt) => rt,
            Err(e) => return Outcome::make("CreateDCRenderTarget", e),
        };
        let hdc = CreateCompatibleDC(None);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SIDE as i32,
                biHeight: -(SIDE as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let dib = match CreateDIBSection(Some(hdc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(d) if !bits.is_null() => d,
            _ => {
                let _ = DeleteDC(hdc);
                return Outcome::other("CreateDIBSection", windows_core::Error::empty());
            }
        };
        let old = SelectObject(hdc, dib.into());
        let r = RECT {
            left: 0,
            top: 0,
            right: SIDE as i32,
            bottom: SIDE as i32,
        };
        let out = match rt.BindDC(hdc, &r) {
            Err(e) => Outcome::make("BindDC", e),
            // the device context's own methods (its vtable, not the DC render target's)
            Ok(()) => match if via_dc {
                rt.cast::<ID2D1DeviceContext>().and_then(|c| draw(&c))
            } else {
                rt.cast::<ID2D1RenderTarget>().and_then(|t| draw(&t))
            } {
                Err(e) => Outcome::make("EndDraw dcrt", e),
                Ok(()) => {
                    let _ = GdiFlush();
                    let base = bits as *const u8;
                    let (bad, first) = mismatches(
                        |y| {
                            std::slice::from_raw_parts(
                                base.add((y * SIDE * 4) as usize),
                                (SIDE * 4) as usize,
                            )
                            .to_vec()
                        },
                        false,
                    );
                    Outcome::pixels(bad, first)
                }
            },
        };
        SelectObject(hdc, old);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(hdc);
        out
    }
}

/// Paint.NET 5's toolbar labels: one DC render target re-bound (BindDC) to rects at (4, 6) of a
/// pre-filled DIB with a different size each time, drawn through its ID2D1DeviceContext in HDC
/// coordinates (transform translate(-4, -6)). After each EndDraw the bound rect holds the clear
/// colour with the fill and every pixel outside it keeps the pre-fill. Paint.NET does not clear: it
/// draws the label text over what the DC already holds (WinForms copies the toolstrip background
/// into the item DC first), so the second pass skips Clear and the bound rect must keep the pre-fill
/// around the fill. Native D2D starts the target from the DC's bits at BeginDraw on either
/// interface (the DC render target or its ID2D1DeviceContext); the last pass draws through the DC
/// render target's own BeginDraw.
fn dc_render_target_offset(factory: &ID2D1Factory1) -> Outcome {
    const W: u32 = 96;
    const H: u32 = 32;
    const PRE: [u8; 4] = [0x44, 0x33, 0x22, 0xff];
    const GREY: [u8; 4] = [240, 240, 240, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    // SAFETY: GDI / Direct2D calls with valid arguments; the DIB bits are W*H*4 bytes and used
    // only while the section is alive.
    unsafe {
        // as Paint.NET makes it (its trace: usage GDI_COMPATIBLE)
        let mut props = rt_props(D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        });
        props.usage = D2D1_RENDER_TARGET_USAGE_GDI_COMPATIBLE;
        let rt = match factory.CreateDCRenderTarget(&props) {
            Ok(rt) => rt,
            Err(e) => return Outcome::make("CreateDCRenderTarget", e),
        };
        let hdc = CreateCompatibleDC(None);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: W as i32,
                biHeight: -(H as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let dib = match CreateDIBSection(Some(hdc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(d) if !bits.is_null() => d,
            _ => {
                let _ = DeleteDC(hdc);
                return Outcome::other("CreateDIBSection", windows_core::Error::empty());
            }
        };
        let old = SelectObject(hdc, dib.into());
        let px = std::slice::from_raw_parts_mut(bits as *mut u8, (W * H * 4) as usize);
        let grey = D2D1_COLOR_F {
            r: 240.0 / 255.0,
            g: 240.0 / 255.0,
            b: 240.0 / 255.0,
            a: 1.0,
        };
        let mut out = Outcome::ok();
        // (rect right, Clear, BeginDraw on the DC render target itself instead of its device context)
        for (right, clear, own) in [
            (42, true, false),
            (72, true, false),
            (45, true, false),
            (38, false, false),
            (60, false, false),
            (50, false, true),
        ] {
            for p in px.as_chunks_mut::<4>().0 {
                *p = PRE;
            }
            let r = RECT {
                left: 4,
                top: 6,
                right,
                bottom: 19,
            };
            if let Err(e) = rt.BindDC(hdc, &r) {
                out = Outcome::make("BindDC", e);
                break;
            }
            let fill = D2D_RECT_F {
                left: 8.0,
                top: 8.0,
                right: 16.0,
                bottom: 12.0,
            };
            let m = windows_numerics::Matrix3x2::translation(-4.0, -6.0);
            let drawn = if own {
                rt.CreateSolidColorBrush(&FILL, None).and_then(|brush| {
                    rt.BeginDraw();
                    rt.SetTransform(&m);
                    rt.FillRectangle(&fill, &brush);
                    rt.EndDraw(None, None)
                })
            } else {
                rt.cast::<ID2D1DeviceContext>().and_then(|c| {
                    let brush = c.CreateSolidColorBrush(&FILL, None)?;
                    c.BeginDraw();
                    c.SetTransform(&m);
                    if clear {
                        c.Clear(Some(&grey));
                    }
                    c.FillRectangle(&fill, &brush);
                    c.EndDraw(None, None)
                })
            };
            if let Err(e) = drawn {
                out = Outcome::make("EndDraw dcrt offset", e);
                break;
            }
            let _ = GdiFlush();
            let mut bad = 0;
            let mut first = String::new();
            for y in 0..H {
                for x in 0..W {
                    let i = ((y * W + x) * 4) as usize;
                    let p = &px[i..i + 4];
                    let inside = (4..right as u32).contains(&x) && (6..19).contains(&y);
                    let want = if !inside {
                        PRE
                    } else if (8..16).contains(&x) && (8..12).contains(&y) {
                        BLUE
                    } else if clear {
                        GREY
                    } else {
                        PRE
                    };
                    if (0..3).any(|k| (p[k] as i32 - want[k] as i32).abs() > 1) {
                        if bad == 0 {
                            first = format!(
                                "rect right {right} clear {clear} own {own}: ({x},{y}) {p:?} want {want:?}"
                            );
                        }
                        bad += 1;
                    }
                }
            }
            if bad != 0 {
                out = Outcome::pixels(bad, first);
                break;
            }
        }
        SelectObject(hdc, old);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(hdc);
        out
    }
}

pub fn run() -> i32 {
    // SAFETY: COM initialisation of this thread.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let factory = match crate::d2dfx::d2d_factory() {
        Ok(f) => f,
        Err(msg) => {
            println!("d2drt: {{\"error\": {msg:?}}}");
            return 3;
        }
    };
    let (wic, ctx) = wic_and_device_context(&factory);
    let dcrt = dc_render_target(&factory, false);
    let dcrt_dc = dc_render_target(&factory, true);
    let dcrt_off = dc_render_target_offset(&factory);
    let all = [&wic, &ctx, &dcrt, &dcrt_dc, &dcrt_off];
    // a mismatch outranks a failure to make a target, a setup failure outranks both
    let code = if all.iter().any(|o| o.code == 3) {
        3
    } else if all.iter().any(|o| o.code == 1) {
        1
    } else if all.iter().any(|o| o.code == 2) {
        2
    } else {
        0
    };
    println!(
        "d2drt: {{\"wic\": {:?}, \"device_context\": {:?}, \"dc_render_target\": {:?}, \"dc_render_target_dc\": {:?}, \"dc_render_target_offset\": {:?}, \"code\": {code}}}",
        wic.text, ctx.text, dcrt.text, dcrt_dc.text, dcrt_off.text
    );
    code
}
