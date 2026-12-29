//! vmmate-fixture: a tiny, deterministic Win32 app for contract tests (eng review D6).
//!
//! Window "vmmate fixture" with an Edit (ctrl id 101), a Button "Echo" (102) and a
//! Static label (103). Clicking Echo copies the edit text into the label and appends it
//! to `C:\vmmate\fixture.log`, so tests can assert a full input -> app -> output loop.
//! Key messages its loop retrieves go to `C:\vmmate\keys.log` with the modifier state
//! the app sees (key chords).
//!
//! Flags: `--crash` (access violation at start, for gap reports), `--crash-after <ms>` (the
//! same on a second thread with the main window up), `--crash-on-close` (the same after the
//! window is closed, the process ending 40 ms later: a fault at exit), `--crash-child <ms>` (a
//! child process started with `--crash` while this one lives on), `--exit <code>`,
//! `--painted` (the main window also paints windowless text: `read_text`),
//! `--bench-sync <n> <out.json>` (synchronization micro-benchmark), `--d3d11` (Direct3D 11
//! device + swap chain on window "vmmate d3d11", cleared to orange and presented each
//! frame; `C:\vmmate\d3d.txt` gets the adapter and feature level), `--d3d11-draw` (the
//! same on window "vmmate d3d11 draw", drawing the triangle scene of d3d_scene.rs: vertex
//! buffer, input layout, DXBC shaders, constant buffers), `--d3d11-compute` (compute
//! shaders and UAVs on window "vmmate d3d11 compute": d3d_compute.rs / d3d_cs.rs;
//! `C:\vmmate\d3d-compute.txt` gets a word-exact readback check and the per-dispatch
//! cost), `--gl` (OpenGL
//! presentation test: window "vmmate gl" cleared to magenta with a green square, swapped
//! continuously; `C:\vmmate\gl.txt` gets the GL strings and a glReadPixels probe so a
//! black window can be split into "GL renders nothing" vs "frames never reach the screen";
//! `--gl-ff`: a legacy context drawing with fixed function: matrices, a GL_LUMINANCE
//! texture modulated by the current colour, alpha test, a 9-pixel-wide line; `--gl-msaa`:
//! a 4x multisampled pixel format from wglChoosePixelFormatARB, an antialiased triangle edge),
//! `--xproc` (cross-process drawing: a child process blits into this process's window
//! "vmmate xproc", top half teal, bottom half purple; `C:\vmmate\xproc.txt` gets the
//! child's exit code), `--tray` (a notification-area icon owned by window "vmmate tray";
//! callbacks logged to `C:\vmmate\tray.txt`, the icon deletes itself on a click),
//! `--installer` (a licence-free stand-in installer: dialog "vmmate fixture setup"),
//! `--serial <COMn> <out> [<denied>]` (a serial client against a fake device: serial.rs),
//! `--serial-enum <COMn> <out>` (only its enumeration: SERIALCOMM, QueryDosDevice, SetupAPI,
//! WMI three ways; wmi.rs), `--d3d9-draw` (a Direct3D 9 scene, one draw path per quadrant:
//! d3d9_draw.rs), `--gamma <d3d9|dxgi> [windowed] [invert|half]` (GR1's gamma ramp probe:
//! gamma_probe.rs), `--vk [fifo|immediate|mailbox] [rgb10a2|bgr10a2|rgba16f]` (a Vulkan
//! swapchain cleared to red, or orange in a wide format, on window "vmmate vk": vk.rs).

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app {
    use std::ffi::c_void;

    type Hwnd = isize;
    type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

    #[repr(C)]
    struct WndClassW {
        style: u32,
        proc_: WndProc,
        cls_extra: i32,
        wnd_extra: i32,
        instance: isize,
        icon: isize,
        cursor: isize,
        background: isize,
        menu_name: *const u16,
        class_name: *const u16,
    }
    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: [i32; 2],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassW(c: *const WndClassW) -> u16;
        fn CreateWindowExW(
            ex: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: Hwnd,
            menu: isize,
            inst: isize,
            param: *mut c_void,
        ) -> Hwnd;
        fn DefWindowProcW(h: Hwnd, m: u32, w: usize, l: isize) -> isize;
        fn GetMessageW(m: *mut Msg, h: Hwnd, min: u32, max: u32) -> i32;
        fn TranslateMessage(m: *const Msg) -> i32;
        fn DispatchMessageW(m: *const Msg) -> isize;
        fn PostQuitMessage(code: i32);
        fn GetDlgItem(h: Hwnd, id: i32) -> Hwnd;
        fn GetWindowTextW(h: Hwnd, buf: *mut u16, n: i32) -> i32;
        fn SetWindowTextW(h: Hwnd, s: *const u16) -> i32;
        fn ShowWindow(h: Hwnd, cmd: i32) -> i32;
        fn LoadCursorW(inst: isize, id: usize) -> isize;
        fn GetKeyState(vk: i32) -> i16;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> isize;
    }

    /// Every key message the loop retrieves, with the modifier state the app sees while
    /// it is processed (what accelerators and TranslateMessage read), appended to
    /// `C:\vmmate\keys.log`: `down vk=0x53 ctrl=1 alt=0 shift=0`, `sysdown ...`,
    /// `char 0x13`, `syschar 0x66`.
    fn log_key(m: &Msg) {
        let held = |vk: i32| {
            // SAFETY: plain query of this thread's key state.
            (unsafe { GetKeyState(vk) } as u16 & 0x8000 != 0) as u8
        };
        let line = match m.message {
            0x0100 | 0x0104 => format!(
                "{} vk=0x{:02x} ctrl={} alt={} shift={}",
                if m.message == 0x0104 {
                    "sysdown"
                } else {
                    "down"
                },
                m.wparam,
                held(0x11),
                held(0x12),
                held(0x10)
            ),
            0x0102 => format!("char 0x{:02x}", m.wparam),
            0x0106 => format!("syschar 0x{:02x}", m.wparam),
            _ => return,
        };
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("C:\\vmmate\\keys.log")
        {
            let _ = writeln!(f, "{line}");
        }
    }

    const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
    const WS_VISIBLE: u32 = 0x1000_0000;
    const WS_CHILD: u32 = 0x4000_0000;
    const WS_BORDER: u32 = 0x0080_0000;
    const BS_PUSHBUTTON: u32 = 0;
    const WM_DESTROY: u32 = 0x0002;
    const WM_CREATE: u32 = 0x0001;
    const WM_COMMAND: u32 = 0x0111;
    const ID_EDIT: i32 = 101;
    const ID_BUTTON: i32 = 102;
    const ID_LABEL: i32 = 103;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn proc_(h: Hwnd, m: u32, wp: usize, lp: isize) -> isize {
        // SAFETY: standard window procedure; all handles come from this process.
        unsafe {
            match m {
                WM_CREATE => {
                    let inst = GetModuleHandleW(std::ptr::null());
                    CreateWindowExW(
                        0,
                        w("EDIT").as_ptr(),
                        w("").as_ptr(),
                        WS_CHILD | WS_VISIBLE | WS_BORDER,
                        10,
                        10,
                        260,
                        24,
                        h,
                        ID_EDIT as isize,
                        inst,
                        std::ptr::null_mut(),
                    );
                    CreateWindowExW(
                        0,
                        w("BUTTON").as_ptr(),
                        w("Echo").as_ptr(),
                        WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON,
                        280,
                        10,
                        80,
                        24,
                        h,
                        ID_BUTTON as isize,
                        inst,
                        std::ptr::null_mut(),
                    );
                    CreateWindowExW(
                        0,
                        w("STATIC").as_ptr(),
                        w("ready").as_ptr(),
                        WS_CHILD | WS_VISIBLE,
                        10,
                        44,
                        350,
                        24,
                        h,
                        ID_LABEL as isize,
                        inst,
                        std::ptr::null_mut(),
                    );
                    0
                }
                WM_COMMAND if (wp & 0xFFFF) as i32 == ID_BUTTON => {
                    let mut buf = [0u16; 1024];
                    let n =
                        GetWindowTextW(GetDlgItem(h, ID_EDIT), buf.as_mut_ptr(), buf.len() as i32)
                            .max(0) as usize;
                    let text = String::from_utf16_lossy(&buf[..n]);
                    SetWindowTextW(
                        GetDlgItem(h, ID_LABEL),
                        w(&format!("echo: {text}")).as_ptr(),
                    );
                    use std::io::Write;
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open("C:\\vmmate\\fixture.log")
                    {
                        let _ = writeln!(f, "{text}");
                    }
                    0
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    0
                }
                WM_PAINT if PAINTED.load(std::sync::atomic::Ordering::Relaxed) => {
                    paint_texts(h);
                    0
                }
                _ => DefWindowProcW(h, m, wp, lp),
            }
        }
    }

    /// `--painted`: the window also paints text that has no window of its own, as a Delphi
    /// TLabel or a message-form body does (agent-ux-findings.md gap 3, e2e `read-text`): a
    /// DrawTextW line with a prefix character, a TextOutA line, and one drawn into a back
    /// buffer first (double buffering).
    static PAINTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    const WM_PAINT: u32 = 0x000F;

    #[repr(C)]
    struct Rect {
        l: i32,
        t: i32,
        r: i32,
        b: i32,
    }
    #[repr(C)]
    struct PaintStruct {
        hdc: isize,
        erase: i32,
        rc: Rect,
        restore: i32,
        inc: i32,
        reserved: [u8; 32],
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn BeginPaint(h: Hwnd, ps: *mut PaintStruct) -> isize;
        fn EndPaint(h: Hwnd, ps: *const PaintStruct) -> i32;
        fn DrawTextW(hdc: isize, s: *const u16, n: i32, rc: *mut Rect, f: u32) -> i32;
    }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn TextOutA(hdc: isize, x: i32, y: i32, s: *const u8, n: i32) -> i32;
        fn CreateCompatibleDC(hdc: isize) -> isize;
        fn CreateCompatibleBitmap(hdc: isize, w: i32, h: i32) -> isize;
        fn SelectObject(hdc: isize, o: isize) -> isize;
        fn DeleteObject(o: isize) -> i32;
        fn DeleteDC(hdc: isize) -> i32;
        fn BitBlt(
            d: isize,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            s: isize,
            sx: i32,
            sy: i32,
            rop: u32,
        ) -> i32;
        fn PatBlt(hdc: isize, x: i32, y: i32, w: i32, h: i32, rop: u32) -> i32;
        fn SetBkMode(hdc: isize, mode: i32) -> i32;
    }

    unsafe fn paint_texts(h: Hwnd) {
        // SAFETY: standard WM_PAINT sequence on this window; everything created is released.
        unsafe {
            let mut ps: PaintStruct = std::mem::zeroed();
            let dc = BeginPaint(h, &mut ps);
            SetBkMode(dc, 1);
            let line = w("A &remote file is open: changes go to the device");
            let mut rc = Rect {
                l: 10,
                t: 72,
                r: 390,
                b: 90,
            };
            DrawTextW(
                dc,
                line.as_ptr(),
                -1,
                &mut rc,
                0x20, /* DT_SINGLELINE */
            );
            let ansi = b"Passwords might be required";
            TextOutA(dc, 10, 90, ansi.as_ptr(), ansi.len() as i32);
            // a back buffer for the last line, copied in at (200, 90)
            let mem = CreateCompatibleDC(dc);
            let bmp = CreateCompatibleBitmap(dc, 190, 16);
            let old = SelectObject(mem, bmp);
            PatBlt(mem, 0, 0, 190, 16, 0x00FF_0062 /* WHITENESS */);
            SetBkMode(mem, 1);
            let buffered = w("buffered note");
            let mut brc = Rect {
                l: 200,
                t: 90,
                r: 390,
                b: 106,
            };
            // drawn in the buffer at the window's coordinates minus the copy's origin
            brc.l -= 200;
            brc.r -= 200;
            brc.t -= 90;
            brc.b -= 90;
            DrawTextW(
                mem,
                buffered.as_ptr(),
                -1,
                &mut brc,
                0x20 | 0x800, /* DT_NOPREFIX */
            );
            BitBlt(dc, 200, 90, 190, 16, mem, 0, 0, 0x00CC_0020);
            SelectObject(mem, old);
            DeleteObject(bmp);
            DeleteDC(mem);
            EndPaint(h, &ps);
        }
    }

    pub fn run() -> i32 {
        if std::env::args().any(|a| a == "--painted") {
            PAINTED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // SAFETY: standard Win32 window creation and message loop.
        unsafe {
            let inst = GetModuleHandleW(std::ptr::null());
            let class = w("VmmateFixture");
            let wc = WndClassW {
                style: 0,
                proc_,
                cls_extra: 0,
                wnd_extra: 0,
                instance: inst,
                icon: 0,
                cursor: LoadCursorW(0, 32512),
                background: 6, // COLOR_WINDOW + 1
                menu_name: std::ptr::null(),
                class_name: class.as_ptr(),
            };
            if RegisterClassW(&wc) == 0 {
                return 10;
            }
            let h = CreateWindowExW(
                0,
                class.as_ptr(),
                w("vmmate fixture").as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                400,
                140,
                0,
                0,
                inst,
                std::ptr::null_mut(),
            );
            if h == 0 {
                return 11;
            }
            ShowWindow(h, 5);
            let mut msg: Msg = std::mem::zeroed();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                log_key(&msg);
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            msg.wparam as i32
        }
    }
}

/// Homebrew's i686 MinGW ships SJLJ libgcc; with panic=abort this is never reached
/// (same stub as vmmate-helper). The 32-bit build exercises the WoW64 path.
#[cfg(all(windows, target_arch = "x86", panic = "abort"))]
#[unsafe(no_mangle)]
pub extern "C" fn _Unwind_Resume() -> ! {
    std::process::abort()
}

/// `--bench-sync <iterations> <out.json>`: NT synchronization micro-benchmark used to
/// measure msync/esync-style fast paths. Event ping-pong between two
/// threads (every wait is contended) and an uncontended mutex acquire/release loop
/// (a fast path stays in user space; plain Wine asks wineserver every time).
#[cfg(windows)]
mod bench {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateEventW(attr: isize, manual: i32, initial: i32, name: *const u16) -> isize;
        fn CreateMutexW(attr: isize, owner: i32, name: *const u16) -> isize;
        fn SetEvent(h: isize) -> i32;
        fn ReleaseMutex(h: isize) -> i32;
        fn WaitForSingleObject(h: isize, ms: u32) -> u32;
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(p: isize, c: *mut u64, e: *mut u64, k: *mut u64, u: *mut u64) -> i32;
    }
    const INFINITE: u32 = 0xFFFF_FFFF;

    fn cpu_ms() -> f64 {
        let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: valid out-pointers; pseudo-handle for this process.
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        (k + u) as f64 / 10_000.0
    }

    pub fn run(n: u64, out: &str) -> i32 {
        // SAFETY: plain Win32 object creation and waits on handles we own.
        unsafe {
            let e1 = CreateEventW(0, 0, 0, std::ptr::null());
            let e2 = CreateEventW(0, 0, 0, std::ptr::null());
            let (a, b) = (e1 as usize, e2 as usize);
            let t = std::time::Instant::now();
            let c0 = cpu_ms();
            let peer = std::thread::spawn(move || {
                for _ in 0..n {
                    WaitForSingleObject(a as isize, INFINITE);
                    SetEvent(b as isize);
                }
            });
            for _ in 0..n {
                SetEvent(e1);
                WaitForSingleObject(e2, INFINITE);
            }
            let _ = peer.join();
            let pp_wall = t.elapsed().as_secs_f64() * 1000.0;
            let pp_cpu = cpu_ms() - c0;

            let m = CreateMutexW(0, 0, std::ptr::null());
            let t = std::time::Instant::now();
            let c0 = cpu_ms();
            for _ in 0..n {
                WaitForSingleObject(m, INFINITE);
                ReleaseMutex(m);
            }
            let mx_wall = t.elapsed().as_secs_f64() * 1000.0;
            let mx_cpu = cpu_ms() - c0;
            let json = format!(
                "{{\"iterations\":{n},\"pingpong\":{{\"wall_ms\":{pp_wall:.1},\"cpu_ms\":{pp_cpu:.1},\"roundtrips_per_s\":{:.0}}},\"mutex\":{{\"wall_ms\":{mx_wall:.1},\"cpu_ms\":{mx_cpu:.1},\"ops_per_s\":{:.0}}}}}",
                n as f64 / (pp_wall / 1000.0),
                n as f64 / (mx_wall / 1000.0)
            );
            if std::fs::write(out, json).is_err() {
                return 3;
            }
            0
        }
    }
}

// Expected colours are read by vmmate-display's host test, not the app.
#[allow(
    dead_code,
    reason = "the expected colours are read by vmmate-display's host test, not by the app"
)]
mod d3d_scene;

// Expected values are read by vmmate-gpu's host test (tests/fixture_compute.rs).
#[cfg(windows)]
mod d2dfx;
#[cfg(windows)]
mod d2dgeom;
#[cfg(windows)]
mod d2drt;
#[cfg(windows)]
mod d3d11_rwsub;
#[cfg(windows)]
mod d3d9_draw;
#[allow(
    dead_code,
    reason = "the expected values are read by vmmate-gpu's host test (tests/fixture_compute.rs), not by the app"
)]
mod d3d_compute;
#[cfg(windows)]
mod d3d_cs;
#[cfg(windows)]
mod dcomp;
#[cfg(windows)]
mod dcomp_device;
#[cfg(windows)]
mod ddraw_draw;
#[cfg(windows)]
mod dxgi_fs;
#[cfg(windows)]
mod gamma_probe;
#[cfg(windows)]
mod hooktest;
#[cfg(windows)]
mod loadprobe;
#[cfg(windows)]
mod wicinfo;

#[cfg(windows)]
mod d3d {
    use crate::d3d_scene::*;
    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::*;

    pub(crate) extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        // SAFETY: standard window procedure.
        unsafe {
            if m == WM_DESTROY {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            DefWindowProcW(h, m, w, l)
        }
    }

    /// `draw`: the `--d3d11-draw` scene (d3d_scene.rs) instead of an orange clear.
    pub fn run(draw: bool) -> i32 {
        run_mode(draw, None)
    }

    /// `--d3d11-bench [W H [DRAWS]]`: the draw scene in a W x H client (default 1920x1080)
    /// with DRAWS draw calls a frame (default 2000; each with a constant buffer binding), 300
    /// frames presented without vsync. `C:\vmmate\d3d-bench.txt`: microseconds per
    /// (bind + draw) call, milliseconds per Present and per frame, frames per second.
    pub fn run_bench(w: i32, h: i32, draws: u32) -> i32 {
        run_mode(true, Some((w, h, draws)))
    }

    fn run_mode(draw: bool, bench: Option<(i32, i32, u32)>) -> i32 {
        match go(draw, bench) {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::create_dir_all("C:\\vmmate");
                let _ = std::fs::write("C:\\vmmate\\d3d.txt", format!("{{\"error\":\"{e}\"}}\n"));
                3
            }
        }
    }

    /// The draw scene's pipeline objects.
    pub(crate) struct Scene {
        pub(crate) vb: ID3D11Buffer,
        pub(crate) vs: ID3D11VertexShader,
        pub(crate) ps: ID3D11PixelShader,
        pub(crate) layout: ID3D11InputLayout,
        pub(crate) vs_cb: ID3D11Buffer,
        pub(crate) ps_cb: ID3D11Buffer,
        pub(crate) viewport: D3D11_VIEWPORT,
    }

    pub(crate) fn buffer(
        dev: &ID3D11Device,
        bytes: &[u8],
        bind: D3D11_BIND_FLAG,
    ) -> Result<ID3D11Buffer> {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: bytes.len() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            ..Default::default()
        };
        let mut b = None;
        // SAFETY: valid desc and initial data of ByteWidth bytes.
        unsafe { dev.CreateBuffer(&desc, Some(&init), Some(&mut b))? };
        b.ok_or_else(|| E_FAIL.into())
    }

    pub(crate) fn scene(dev: &ID3D11Device, width: u32, height: u32) -> Result<Scene> {
        let (vs_bytes, ps_bytes) = (scene_bytes(&SCENE_VS), scene_bytes(&SCENE_PS));
        let (mut vs, mut ps, mut layout) = (None, None, None);
        let elements = [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("POSITION"),
                Format: DXGI_FORMAT_R32G32_FLOAT,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("COLOR"),
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                AlignedByteOffset: 8,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
        ];
        // SAFETY: valid DXBC containers and element descriptions.
        unsafe {
            dev.CreateVertexShader(&vs_bytes, None, Some(&mut vs))?;
            dev.CreatePixelShader(&ps_bytes, None, Some(&mut ps))?;
            dev.CreateInputLayout(&elements, &vs_bytes, Some(&mut layout))?;
        }
        let fail = || Error::from(E_FAIL);
        Ok(Scene {
            vb: buffer(dev, &scene_bytes(&SCENE_VERTICES), D3D11_BIND_VERTEX_BUFFER)?,
            vs: vs.ok_or_else(fail)?,
            ps: ps.ok_or_else(fail)?,
            layout: layout.ok_or_else(fail)?,
            vs_cb: buffer(dev, &scene_bytes(&SCENE_VS_CB), D3D11_BIND_CONSTANT_BUFFER)?,
            ps_cb: buffer(dev, &scene_bytes(&SCENE_PS_CB), D3D11_BIND_CONSTANT_BUFFER)?,
            viewport: D3D11_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            },
        })
    }

    /// GPU completion as an app sees it, after one recorded frame: an event query polled
    /// with GetData until TRUE, then `IDXGIDevice2::EnqueueSetEvent` + a wait on the event.
    /// JSON for `C:\vmmate\d3d-fence.txt` (the e2e test asserts both complete).
    fn fence_check(dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> String {
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        let t = std::time::Instant::now();
        let limit = std::time::Duration::from_secs(5);
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut q = None;
        // SAFETY: valid query description and out pointer.
        let made = unsafe { dev.CreateQuery(&desc, Some(&mut q)) };
        let (mut done, mut polls) = (FALSE, 0u32);
        if let (Ok(()), Some(q)) = (made, q) {
            // SAFETY: live query; GetData writes a BOOL (S_FALSE leaves it unchanged).
            unsafe {
                ctx.End(&q);
                while !done.as_bool() && t.elapsed() < limit {
                    polls += 1;
                    let _ = ctx.GetData(&q, Some((&mut done as *mut BOOL).cast()), 4, 0);
                    if !done.as_bool() {
                        std::thread::yield_now();
                    }
                }
            }
        }
        let query_us = t.elapsed().as_micros();
        // SAFETY: plain event creation, our own device, a wait on our own event.
        let set = unsafe {
            CreateEventW(None, true, false, None).is_ok_and(|ev| {
                let ok = dev
                    .cast::<IDXGIDevice2>()
                    .and_then(|d| d.EnqueueSetEvent(ev))
                    .is_ok()
                    && WaitForSingleObject(ev, 5000) == WAIT_OBJECT_0;
                let _ = CloseHandle(ev);
                ok
            })
        };
        format!(
            "{{\"event_query\":{},\"polls\":{polls},\"query_us\":{query_us},\"enqueue_set_event\":{set}}}\n",
            done.as_bool()
        )
    }

    /// Records one frame of the draw scene (the caller presents).
    fn draw_scene(ctx: &ID3D11DeviceContext, rtv: &ID3D11RenderTargetView, s: &Scene) {
        // SAFETY: plain D3D11 state and draw calls on live objects.
        unsafe {
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.ClearRenderTargetView(rtv, &SCENE_CLEAR);
            ctx.IASetInputLayout(&s.layout);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            let vb = Some(s.vb.clone());
            ctx.IASetVertexBuffers(0, 1, Some(&vb), Some(&SCENE_STRIDE), Some(&0));
            ctx.VSSetShader(&s.vs, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(s.vs_cb.clone())]));
            ctx.PSSetShader(&s.ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(s.ps_cb.clone())]));
            ctx.RSSetViewports(Some(&[s.viewport]));
            ctx.Draw(3, 0);
        }
    }

    /// This process's CPU time (user + kernel, all threads) in seconds.
    fn process_cpu() -> f64 {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: valid out pointers; the pseudo handle of this process.
        if unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) }.is_err()
        {
            return 0.0;
        }
        let t =
            |f: FILETIME| ((u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)) as f64;
        (t(k) + t(u)) / 1e7
    }

    /// The vsync probe of `--d3d11-bench ... --sync N` (VS1, M-VS1): after each counted Present,
    /// its return time (QPC) and the swap chain's frame statistics. `C:\vmmate\d3d-vsync.txt`:
    /// present-to-present intervals (mean, standard deviation, worst), missed vblanks (a frame
    /// shown more than N refreshes after the previous one), and how long after the vblank the
    /// statistics report each Present returned (the pacer's phase: steady when it is locked to
    /// the display, drifting when it is not).
    #[derive(Default)]
    struct VsyncProbe {
        returns: Vec<i64>,
        stats: Vec<DXGI_FRAME_STATISTICS>,
        stat_errors: u32,
    }

    impl VsyncProbe {
        fn qpc() -> i64 {
            let mut c = 0i64;
            // SAFETY: valid out pointer.
            let _ = unsafe { windows::Win32::System::Performance::QueryPerformanceCounter(&mut c) };
            c
        }
        fn freq() -> f64 {
            let mut f = 0i64;
            // SAFETY: valid out pointer.
            let _ =
                unsafe { windows::Win32::System::Performance::QueryPerformanceFrequency(&mut f) };
            if f > 0 { f as f64 } else { 1e7 }
        }
        /// # Safety
        /// A live swap chain.
        unsafe fn sample(&mut self, sc: &IDXGISwapChain) {
            self.returns.push(Self::qpc());
            let mut st = DXGI_FRAME_STATISTICS::default();
            // SAFETY: per the contract; valid out pointer.
            match unsafe { sc.GetFrameStatistics(&mut st) } {
                Ok(()) => self.stats.push(st),
                Err(_) => self.stat_errors += 1,
            }
        }
        fn mean_sd(v: &[f64]) -> (f64, f64) {
            if v.is_empty() {
                return (0.0, 0.0);
            }
            let n = v.len() as f64;
            let mean = v.iter().sum::<f64>() / n;
            let var = v.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / n;
            (mean, var.sqrt())
        }
        fn report(&self, sync: u32) -> String {
            let ms = 1e3 / Self::freq();
            let intervals: Vec<f64> = self
                .returns
                .windows(2)
                .map(|w| (w[1] - w[0]) as f64 * ms)
                .collect();
            let (mean, sd) = Self::mean_sd(&intervals);
            let worst = intervals.iter().copied().fold(0.0, f64::max);
            let missed = self
                .stats
                .windows(2)
                .filter(|w| {
                    w[1].PresentCount == w[0].PresentCount.wrapping_add(1)
                        && w[1]
                            .PresentRefreshCount
                            .wrapping_sub(w[0].PresentRefreshCount)
                            > sync
                })
                .count();
            let lags: Vec<f64> = self
                .returns
                .iter()
                .zip(&self.stats)
                .map(|(r, s)| (r - s.SyncQPCTime) as f64 * ms)
                .collect();
            let (lag, lag_sd) = Self::mean_sd(&lags);
            format!(
                "{{\"sync\":{sync},\"frames\":{},\"interval_ms\":{mean:.4},\"interval_sd_ms\":{sd:.4},\"interval_worst_ms\":{worst:.4},\"missed_vblanks\":{missed},\"return_after_vblank_ms\":{lag:.4},\"return_after_vblank_sd_ms\":{lag_sd:.4},\"stat_errors\":{}}}\n",
                self.returns.len(),
                self.stat_errors
            )
        }
    }

    /// The `--d3d11-bench` loop (see [`run_bench`]); keeps presenting after the report.
    ///
    /// # Safety
    /// Live D3D11 objects of one device.
    unsafe fn bench_loop(
        sc: &IDXGISwapChain,
        ctx: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        s: &Scene,
        draws: u32,
        size: (u32, u32),
    ) -> Result<i32> {
        use std::time::Instant;
        let frames = 300u32;
        // `--sync N`: Present(N) (default 0, no vsync)
        let args: Vec<String> = std::env::args().collect();
        let sync = args
            .windows(2)
            .find(|w| w[0] == "--sync")
            .and_then(|w| w[1].parse().ok())
            .unwrap_or(0u32);
        let (mut t_draw, mut t_present) = (0f64, 0f64);
        let mut vsync = VsyncProbe::default();
        let mut msg = MSG::default();
        let mut start = Instant::now();
        let mut cpu0 = process_cpu();
        for f in 0..frames + 30 {
            if f == 30 {
                // 30 warm-up frames (shader and pipeline compiles) are not counted
                t_draw = 0.0;
                t_present = 0.0;
                start = Instant::now();
                cpu0 = process_cpu();
            }
            let t_frame = Instant::now();
            // SAFETY: per the contract.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                draw_scene(ctx, rtv, s);
                let t = Instant::now();
                let cb = [Some(s.vs_cb.clone())];
                for _ in 0..draws {
                    ctx.VSSetConstantBuffers(0, Some(&cb));
                    ctx.Draw(3, 0);
                }
                t_draw += t.elapsed().as_secs_f64();
                let t = Instant::now();
                let _ = sc.Present(sync, DXGI_PRESENT(0));
                t_present += t.elapsed().as_secs_f64();
                if sync > 0 && f >= 30 {
                    vsync.sample(sc);
                }
            }
            let _ = t_frame;
        }
        let total = start.elapsed().as_secs_f64();
        let cpu = process_cpu() - cpu0;
        let n = f64::from(frames);
        let report = format!(
            "{{\"width\":{},\"height\":{},\"draws\":{draws},\"frames\":{frames},\"sync\":{sync},\"us_per_draw\":{:.3},\"present_ms\":{:.3},\"frame_ms\":{:.3},\"fps\":{:.2},\"cpu_ms_per_frame\":{:.3}}}\n",
            size.0,
            size.1,
            t_draw * 1e6 / (n * f64::from(draws.max(1))),
            t_present * 1e3 / n,
            total * 1e3 / n,
            n / total,
            cpu * 1e3 / n,
        );
        let _ = std::fs::write("C:\\vmmate\\d3d-bench.txt", report);
        if sync > 0 {
            let _ = std::fs::write("C:\\vmmate\\d3d-vsync.txt", vsync.report(sync));
        }
        if std::env::args().any(|a| a == "--exit") {
            return Ok(0);
        }
        loop {
            // SAFETY: per the contract.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return Ok(0);
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                draw_scene(ctx, rtv, s);
                let _ = sc.Present(1, DXGI_PRESENT(0));
            }
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
    }

    fn go(draw: bool, bench: Option<(i32, i32, u32)>) -> Result<i32> {
        // SAFETY: Win32 + D3D11 calls with valid arguments; handles from this process.
        unsafe {
            let inst = GetModuleHandleW(None)?;
            let class = w!("VmmateD3d11");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: inst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                if draw {
                    w!("vmmate d3d11 draw")
                } else {
                    w!("vmmate d3d11")
                },
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                120,
                120,
                480,
                360,
                None,
                None,
                Some(inst.into()),
                None,
            )?;
            if let Some((w, h, _)) = bench {
                // the client area W x H: the swap chain takes the client size
                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                };
                let _ = AdjustWindowRect(&mut rc, WS_OVERLAPPEDWINDOW, false);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    rc.right - rc.left,
                    rc.bottom - rc.top,
                    SWP_NOMOVE | SWP_NOZORDER,
                );
            }
            let desc = DXGI_SWAP_CHAIN_DESC {
                BufferDesc: DXGI_MODE_DESC {
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    ..Default::default()
                },
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                OutputWindow: hwnd,
                Windowed: TRUE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let (mut sc, mut dev, mut ctx, mut level) =
                (None, None, None, D3D_FEATURE_LEVEL::default());
            D3D11CreateDeviceAndSwapChain(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_0]),
                D3D11_SDK_VERSION,
                Some(&desc),
                Some(&mut sc),
                Some(&mut dev),
                Some(&mut level),
                Some(&mut ctx),
            )?;
            let (sc, dev, ctx) = (sc.unwrap(), dev.unwrap(), ctx.unwrap());
            let adapter = dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?;
            let name = String::from_utf16_lossy(&adapter.Description)
                .trim_end_matches('\0')
                .to_string();
            let _ = std::fs::create_dir_all("C:\\vmmate");
            let _ = std::fs::write(
                "C:\\vmmate\\d3d.txt",
                format!(
                    "{{\"adapter\":{name:?},\"vendor\":{},\"feature_level\":\"{:#x}\"}}\n",
                    adapter.VendorId, level.0
                ),
            );
            let back: ID3D11Texture2D = sc.GetBuffer(0)?;
            let mut rtv = None;
            dev.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
            let rtv = rtv.unwrap();
            let mut bdesc = D3D11_TEXTURE2D_DESC::default();
            back.GetDesc(&mut bdesc);
            let scene = if draw {
                Some(scene(&dev, bdesc.Width, bdesc.Height)?)
            } else {
                None
            };
            if let (Some(s), Some((_, _, draws))) = (&scene, bench) {
                return bench_loop(&sc, &ctx, &rtv, s, draws, (bdesc.Width, bdesc.Height));
            }
            if let Some(s) = &scene {
                draw_scene(&ctx, &rtv, s);
                let _ = std::fs::write("C:\\vmmate\\d3d-fence.txt", fence_check(&dev, &ctx));
            }
            // The draw scene presents through IDXGISwapChain1::Present1 after its first
            // frame, with the centre half of the buffer as the dirty rect (the image does
            // not change, so the window must look the same: e2e d3d11-draw checks it).
            let sc1 = sc.cast::<IDXGISwapChain1>().ok().filter(|_| draw);
            let (bw, bh) = (bdesc.Width as i32, bdesc.Height as i32);
            let mut dirty = [RECT {
                left: bw / 4,
                top: bh / 4,
                right: bw * 3 / 4,
                bottom: bh * 3 / 4,
            }];
            let mut first = true;
            let mut msg = MSG::default();
            loop {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return Ok(msg.wParam.0 as i32);
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                match &scene {
                    Some(s) => draw_scene(&ctx, &rtv, s),
                    None => {
                        ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                        ctx.ClearRenderTargetView(&rtv, &[1.0, 0.5, 0.0, 1.0]);
                    }
                }
                match &sc1 {
                    Some(sc1) if !first => {
                        let params = DXGI_PRESENT_PARAMETERS {
                            DirtyRectsCount: 1,
                            pDirtyRects: dirty.as_mut_ptr(),
                            pScrollRect: std::ptr::null_mut(),
                            pScrollOffset: std::ptr::null_mut(),
                        };
                        let _ = sc1.Present1(1, DXGI_PRESENT(0), &params);
                    }
                    _ => {
                        let _ = sc.Present(1, DXGI_PRESENT(0));
                    }
                }
                first = false;
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
        }
    }
}

#[cfg(windows)]
mod gl {
    use std::ffi::{CStr, c_void};

    type Hwnd = isize;
    type Hdc = isize;
    type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

    #[repr(C)]
    struct WndClassW {
        style: u32,
        proc_: WndProc,
        cls_extra: i32,
        wnd_extra: i32,
        instance: isize,
        icon: isize,
        cursor: isize,
        background: isize,
        menu_name: *const u16,
        class_name: *const u16,
    }
    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: [i32; 2],
    }
    #[repr(C)]
    #[derive(Default)]
    struct Pfd {
        size: u16,
        version: u16,
        flags: u32,
        pixel_type: u8,
        color_bits: u8,
        rest: [u8; 22],
        depth_bits: u8,
        stencil_bits: u8,
        aux: u8,
        layer_type: u8,
        reserved: u8,
        masks: [u32; 3],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassW(c: *const WndClassW) -> u16;
        fn CreateWindowExW(
            ex: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: Hwnd,
            menu: isize,
            inst: isize,
            param: *mut c_void,
        ) -> Hwnd;
        fn DefWindowProcW(h: Hwnd, m: u32, w: usize, l: isize) -> isize;
        fn PeekMessageW(m: *mut Msg, h: Hwnd, min: u32, max: u32, remove: u32) -> i32;
        fn TranslateMessage(m: *const Msg) -> i32;
        fn DispatchMessageW(m: *const Msg) -> isize;
        fn PostQuitMessage(code: i32);
        fn GetDC(h: Hwnd) -> Hdc;
        fn DestroyWindow(h: Hwnd) -> i32;
    }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn ChoosePixelFormat(dc: Hdc, pfd: *const Pfd) -> i32;
        fn SetPixelFormat(dc: Hdc, fmt: i32, pfd: *const Pfd) -> i32;
        fn SwapBuffers(dc: Hdc) -> i32;
    }
    #[link(name = "opengl32")]
    unsafe extern "system" {
        fn wglCreateContext(dc: Hdc) -> isize;
        fn wglMakeCurrent(dc: Hdc, ctx: isize) -> i32;
        fn wglGetProcAddress(name: *const u8) -> *const c_void;
        fn wglDeleteContext(ctx: isize) -> i32;
        fn glClearColor(r: f32, g: f32, b: f32, a: f32);
        fn glClear(mask: u32);
        fn glColor3f(r: f32, g: f32, b: f32);
        fn glBegin(mode: u32);
        fn glVertex2f(x: f32, y: f32);
        fn glEnd();
        fn glFinish();
        fn glFlush();
        fn glGetString(name: u32) -> *const u8;
        fn glReadPixels(x: i32, y: i32, w: i32, h: i32, fmt: u32, ty: u32, data: *mut c_void);
        fn glGetError() -> u32;
        fn glGetIntegerv(pname: u32, out: *mut i32);
        fn glDrawArrays(mode: u32, first: i32, count: i32);
        fn glMatrixMode(mode: u32);
        fn glLoadIdentity();
        fn glOrtho(l: f64, r: f64, b: f64, t: f64, n: f64, f: f64);
        fn glTranslatef(x: f32, y: f32, z: f32);
        fn glEnable(cap: u32);
        fn glDisable(cap: u32);
        fn glGenTextures(n: i32, ids: *mut u32);
        fn glBindTexture(target: u32, id: u32);
        fn glTexParameteri(target: u32, pname: u32, v: i32);
        fn glTexImage2D(
            target: u32,
            level: i32,
            internal: i32,
            w: i32,
            h: i32,
            border: i32,
            format: u32,
            ty: u32,
            data: *const c_void,
        );
        fn glTexEnvi(target: u32, pname: u32, v: i32);
        fn glTexCoord2f(s: f32, t: f32);
        fn glColor4f(r: f32, g: f32, b: f32, a: f32);
        fn glAlphaFunc(func: u32, r: f32);
        fn glLineWidth(w: f32);
        fn glPixelStorei(pname: u32, v: i32);
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> isize;
    }

    const WM_DESTROY: u32 = 0x0002;
    const WM_QUIT: u32 = 0x0012;
    const PFD_DRAW_TO_WINDOW: u32 = 4;
    const PFD_SUPPORT_OPENGL: u32 = 0x20;
    const PFD_DOUBLEBUFFER: u32 = 1;
    const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
    const GL_QUADS: u32 = 7;
    const GL_RGBA: u32 = 0x1908;
    const GL_UNSIGNED_BYTE: u32 = 0x1401;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn proc_(h: Hwnd, m: u32, wp: usize, lp: isize) -> isize {
        // SAFETY: standard window procedure.
        unsafe {
            if m == WM_DESTROY {
                PostQuitMessage(0);
                return 0;
            }
            DefWindowProcW(h, m, wp, lp)
        }
    }

    fn gl_str(name: u32) -> String {
        // SAFETY: a context is current; glGetString returns a static NUL-terminated string.
        let p = unsafe { glGetString(name) };
        if p.is_null() {
            return "(null)".into();
        }
        // SAFETY: non-null, NUL-terminated per the GL spec.
        unsafe { CStr::from_ptr(p.cast()) }
            .to_string_lossy()
            .into_owned()
    }

    /// Context kinds: legacy (`wglCreateContext`), 3.2 core, 3.2 compatibility profile,
    /// and legacy drawing with fixed function (`Ff`).
    #[derive(Clone, Copy, PartialEq)]
    pub enum Mode {
        Legacy,
        Core,
        Compat,
        Ff,
        /// A legacy context on a 4x multisampled pixel format (wglChoosePixelFormatARB with
        /// WGL_SAMPLES_ARB): a green triangle whose diagonal edge must come out antialiased.
        Msaa,
        /// A single-buffered legacy drawable that never calls SwapBuffers: a red frame
        /// flushed, then right after it the legacy frame (magenta, green square) flushed, then
        /// nothing more is drawn: the window must show the second (the last glFlush).
        Single,
    }

    /// The fixed-function frame of `--gl-ff`: a yellow textured square in the centre (a
    /// 1x1 GL_LUMINANCE texel 255 modulated by yellow), a red square on top of it that the
    /// alpha test discards, and a 9-pixel-wide blue line across the window at y = -0.8.
    unsafe fn draw_ff() {
        static TEX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        // SAFETY: a context is current on this thread.
        unsafe {
            if TEX.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                let mut t = 0;
                glGenTextures(1, &mut t);
                glBindTexture(0x0DE1, t);
                glTexParameteri(0x0DE1, 0x2801, 0x2600);
                glTexParameteri(0x0DE1, 0x2800, 0x2600);
                glTexParameteri(0x0DE1, 0x2802, 0x2900); // GL_CLAMP
                glPixelStorei(0x0CF5, 1);
                let lum = [255u8];
                glTexImage2D(
                    0x0DE1,
                    0,
                    0x1909,
                    1,
                    1,
                    0,
                    0x1909,
                    GL_UNSIGNED_BYTE,
                    lum.as_ptr().cast(),
                );
                TEX.store(t, std::sync::atomic::Ordering::Relaxed);
            }
            glMatrixMode(0x1701);
            glLoadIdentity();
            glOrtho(0.0, 2.0, 0.0, 2.0, -1.0, 1.0);
            glMatrixMode(0x1700);
            glLoadIdentity();
            glTranslatef(1.0, 1.0, 0.0);
            glEnable(0x0DE1);
            glTexEnvi(0x2300, 0x2200, 0x2100); // MODULATE
            glColor4f(1.0, 1.0, 0.0, 1.0);
            glBegin(GL_QUADS);
            for (x, y) in [(-0.5, -0.5), (0.5, -0.5), (0.5, 0.5), (-0.5, 0.5)] {
                glTexCoord2f(0.5, 0.5);
                glVertex2f(x, y);
            }
            glEnd();
            glDisable(0x0DE1);
            glAlphaFunc(0x0204, 0.5); // GREATER
            glEnable(0x0BC0);
            glColor4f(1.0, 0.0, 0.0, 0.25);
            glBegin(GL_QUADS);
            for (x, y) in [(-0.25, -0.25), (0.25, -0.25), (0.25, 0.25), (-0.25, 0.25)] {
                glVertex2f(x, y);
            }
            glEnd();
            glDisable(0x0BC0);
            glLineWidth(9.0);
            glColor4f(0.0, 0.0, 1.0, 1.0);
            glBegin(1); // GL_LINES
            glVertex2f(-1.0, -0.8);
            glVertex2f(1.0, -0.8);
            glEnd();
            glLineWidth(1.0);
        }
    }

    /// Whether glGetStringi works for every index GL_NUM_EXTENSIONS promises (Luanti's
    /// crash on Apple's 2.1 context), and that count.
    unsafe fn stringi_ok() -> (bool, i32) {
        // SAFETY: a context is current; the name maps to glGetStringi's signature.
        unsafe {
            let mut n = 0;
            glGetIntegerv(0x821D, &mut n);
            let _ = glGetError();
            let p = wglGetProcAddress(c"glGetStringi".as_ptr().cast());
            if p.is_null() || n <= 0 {
                return (false, n);
            }
            let f: unsafe extern "system" fn(u32, u32) -> *const u8 = std::mem::transmute(p);
            ((0..n as u32).all(|i| !f(0x1F03, i).is_null()), n)
        }
    }

    /// GL 2.0 entry points the compatibility mode needs (resolved by wglGetProcAddress).
    struct Gl2 {
        create_shader: unsafe extern "system" fn(u32) -> u32,
        shader_source: unsafe extern "system" fn(u32, i32, *const *const u8, *const i32),
        compile_shader: unsafe extern "system" fn(u32),
        get_shaderiv: unsafe extern "system" fn(u32, u32, *mut i32),
        create_program: unsafe extern "system" fn() -> u32,
        attach_shader: unsafe extern "system" fn(u32, u32),
        bind_attrib_location: unsafe extern "system" fn(u32, u32, *const u8),
        link_program: unsafe extern "system" fn(u32),
        use_program: unsafe extern "system" fn(u32),
        vertex_attrib_pointer: unsafe extern "system" fn(u32, i32, u32, u8, i32, *const c_void),
        enable_vertex_attrib_array: unsafe extern "system" fn(u32),
    }

    /// A centred quad (two triangles) and its cyan vertex colours, drawn straight from
    /// this client memory with no buffer object or vertex array: compatibility-profile GL.
    static QUAD: [[f32; 2]; 6] = [
        [-0.5, -0.5],
        [0.5, -0.5],
        [0.5, 0.5],
        [-0.5, -0.5],
        [0.5, 0.5],
        [-0.5, 0.5],
    ];
    static CYAN: [[u8; 4]; 6] = [[0, 255, 255, 255]; 6];

    /// Load the GL 2.0 functions and build a GLSL 1.20 program (attribute / varying /
    /// gl_FragColor: legal in a compatibility profile, not in core). Ok(compiled).
    unsafe fn compat_program() -> Option<(Gl2, bool)> {
        // SAFETY: a context is current; each name maps to the matching signature.
        unsafe {
            unsafe fn load<T: Copy>(name: &str) -> Option<T> {
                // SAFETY: name is NUL-terminated; T is the function's pointer type.
                unsafe {
                    let p = wglGetProcAddress(name.as_ptr());
                    (!p.is_null()).then(|| std::mem::transmute_copy(&p))
                }
            }
            macro_rules! f {
                ($n:literal) => {
                    load(concat!($n, "\0"))?
                };
            }
            let gl = Gl2 {
                create_shader: f!("glCreateShader"),
                shader_source: f!("glShaderSource"),
                compile_shader: f!("glCompileShader"),
                get_shaderiv: f!("glGetShaderiv"),
                create_program: f!("glCreateProgram"),
                attach_shader: f!("glAttachShader"),
                bind_attrib_location: f!("glBindAttribLocation"),
                link_program: f!("glLinkProgram"),
                use_program: f!("glUseProgram"),
                vertex_attrib_pointer: f!("glVertexAttribPointer"),
                enable_vertex_attrib_array: f!("glEnableVertexAttribArray"),
            };
            let vs = "#version 120\nattribute vec2 pos; attribute vec4 col; varying vec4 v;\n\
                      void main() { v = col; gl_Position = vec4(pos, 0.0, 1.0); }\n\0";
            let fs = "#version 120\nvarying vec4 v;\nvoid main() { gl_FragColor = v; }\n\0";
            let prog = (gl.create_program)();
            let mut ok = true;
            for (ty, src) in [(0x8B31, vs), (0x8B30, fs)] {
                let s = (gl.create_shader)(ty);
                let p = src.as_ptr();
                (gl.shader_source)(s, 1, &p, std::ptr::null());
                (gl.compile_shader)(s);
                let mut status = 0;
                (gl.get_shaderiv)(s, 0x8B81, &mut status);
                ok &= status == 1;
                (gl.attach_shader)(prog, s);
            }
            (gl.bind_attrib_location)(prog, 0, c"pos".as_ptr().cast());
            (gl.bind_attrib_location)(prog, 1, c"col".as_ptr().cast());
            (gl.link_program)(prog);
            (gl.use_program)(prog);
            Some((gl, ok))
        }
    }

    fn draw(mode: Mode, gl2: Option<&Gl2>) {
        // SAFETY: a context is current on this thread.
        unsafe {
            glClearColor(1.0, 0.0, 1.0, 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            if mode == Mode::Compat {
                if let Some(gl) = gl2 {
                    (gl.vertex_attrib_pointer)(0, 2, 0x1406, 0, 0, QUAD.as_ptr().cast());
                    (gl.vertex_attrib_pointer)(1, 4, GL_UNSIGNED_BYTE, 1, 0, CYAN.as_ptr().cast());
                    (gl.enable_vertex_attrib_array)(0);
                    (gl.enable_vertex_attrib_array)(1);
                    glDrawArrays(4, 0, 6);
                }
                return;
            }
            if mode == Mode::Core {
                return;
            }
            if mode == Mode::Ff {
                draw_ff();
                return;
            }
            glColor3f(0.0, 1.0, 0.0);
            if mode == Mode::Msaa {
                glBegin(4); // GL_TRIANGLES: the centre inside, a diagonal edge beside it
                glVertex2f(-0.5, -0.5);
                glVertex2f(0.6, -0.5);
                glVertex2f(-0.5, 0.6);
                glEnd();
                return;
            }
            glBegin(GL_QUADS);
            glVertex2f(-0.5, -0.5);
            glVertex2f(0.5, -0.5);
            glVertex2f(0.5, 0.5);
            glVertex2f(-0.5, 0.5);
            glEnd();
        }
    }

    type CreateContextAttribs = unsafe extern "system" fn(Hdc, isize, *const i32) -> isize;
    type ChoosePixelFormatArb =
        unsafe extern "system" fn(Hdc, *const i32, *const f32, u32, *mut i32, *mut u32) -> i32;

    /// A 4x multisampled double-buffered RGBA8 + D24 format for windows, through
    /// wglChoosePixelFormatARB (found with a throwaway window and context, as apps do); 0
    /// when there is none.
    unsafe fn choose_msaa(inst: isize, class: &[u16], pfd: &Pfd) -> i32 {
        // SAFETY: plain Win32 + WGL calls on objects made here.
        unsafe {
            let tmp = CreateWindowExW(
                0,
                class.as_ptr(),
                w("vmmate gl probe").as_ptr(),
                0x00CF_0000,
                0,
                0,
                64,
                64,
                0,
                0,
                inst,
                std::ptr::null_mut(),
            );
            let dc = GetDC(tmp);
            SetPixelFormat(dc, ChoosePixelFormat(dc, pfd), pfd);
            let ctx = wglCreateContext(dc);
            wglMakeCurrent(dc, ctx);
            let f = wglGetProcAddress(c"wglChoosePixelFormatARB".as_ptr().cast());
            let mut fmt = 0;
            if !f.is_null() {
                let choose: ChoosePixelFormatArb = std::mem::transmute(f);
                // draw to window, support OpenGL, double buffer, RGBA, 32-bit colour, 24-bit
                // depth, 1 sample buffer, 4 samples
                let attrs = [
                    0x2001, 1, 0x2010, 1, 0x2011, 1, 0x2013, 0x202B, 0x2014, 32, 0x2022, 24,
                    0x2041, 1, 0x2042, 4, 0,
                ];
                let mut n = 0u32;
                if choose(dc, attrs.as_ptr(), std::ptr::null(), 1, &mut fmt, &mut n) == 0 || n == 0
                {
                    fmt = 0;
                }
            }
            wglMakeCurrent(0, 0);
            wglDeleteContext(ctx);
            DestroyWindow(tmp);
            // the class's window procedure quits on WM_DESTROY: that quit was the probe
            // window's, not the app's
            let mut msg: Msg = std::mem::zeroed();
            while PeekMessageW(&mut msg, 0, WM_QUIT, WM_QUIT, 1) != 0 {}
            fmt
        }
    }

    /// `Core`: replace the legacy context with a 3.2 core-profile one (what SDL2, Qt and
    /// most engines request); core has no immediate mode, so only the clear is drawn.
    /// `Compat`: a 3.2 compatibility-profile one (Luanti's renderer) drawing a cyan quad
    /// from client memory with a GLSL 1.20 program.
    pub fn run(mode: Mode) -> i32 {
        run_in(mode, None)
    }

    /// `--gl-fullscreen W H`: what a fullscreen GL game does (Penny Arcade's Torque engine):
    /// switch the display to W x H (`ChangeDisplaySettings(CDS_FULLSCREEN)`, an emulated
    /// mode under winemagic), then draw the legacy frame into a popup covering that screen.
    /// The display mode is not restored (the environment's processes end with the run).
    pub fn run_fullscreen(w: i32, h: i32) -> i32 {
        use windows::Win32::Graphics::Gdi::{
            CDS_FULLSCREEN, ChangeDisplaySettingsW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
            DM_BITSPERPEL, DM_PELSHEIGHT, DM_PELSWIDTH,
        };
        let mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL,
            dmPelsWidth: w as u32,
            dmPelsHeight: h as u32,
            dmBitsPerPel: 32,
            ..Default::default()
        };
        // SAFETY: a complete DEVMODEW.
        let rc = unsafe { ChangeDisplaySettingsW(Some(&mode), CDS_FULLSCREEN) };
        let _ = std::fs::create_dir_all("C:\\vmmate");
        let _ = std::fs::write(
            "C:\\vmmate\\gl-mode.txt",
            format!(
                "{{\"change\":{},\"ok\":{}}}\n",
                rc.0,
                rc == DISP_CHANGE_SUCCESSFUL
            ),
        );
        run_in(Mode::Legacy, Some((w, h)))
    }

    fn run_in(mode: Mode, fullscreen: Option<(i32, i32)>) -> i32 {
        // SAFETY: plain Win32 + WGL setup; every handle comes from this process.
        unsafe {
            let inst = GetModuleHandleW(std::ptr::null());
            let class = w("VmmateGl");
            let wc = WndClassW {
                style: 0x20,
                proc_,
                cls_extra: 0,
                wnd_extra: 0,
                instance: inst,
                icon: 0,
                cursor: 0,
                background: 0,
                menu_name: std::ptr::null(),
                class_name: class.as_ptr(),
            };
            RegisterClassW(&wc);
            // a fullscreen popup (WS_POPUP | WS_VISIBLE) at the mode's size, else an
            // overlapped window
            let (style, x, y, cw, ch) = match fullscreen {
                Some((fw, fh)) => (0x9000_0000, 0, 0, fw, fh),
                None => (0x10CF_0000, 100, 100, 480, 360),
            };
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                w("vmmate gl").as_ptr(),
                style,
                x,
                y,
                cw,
                ch,
                0,
                0,
                inst,
                std::ptr::null_mut(),
            );
            let dc = GetDC(hwnd);
            let pfd = Pfd {
                size: std::mem::size_of::<Pfd>() as u16,
                version: 1,
                flags: PFD_DRAW_TO_WINDOW
                    | PFD_SUPPORT_OPENGL
                    | if mode == Mode::Single {
                        0
                    } else {
                        PFD_DOUBLEBUFFER
                    },
                color_bits: 32,
                depth_bits: 24,
                ..Default::default()
            };
            let fmt = if mode == Mode::Msaa {
                choose_msaa(inst, &class, &pfd)
            } else {
                ChoosePixelFormat(dc, &pfd)
            };
            let set = SetPixelFormat(dc, fmt, &pfd);
            let mut ctx = wglCreateContext(dc);
            let mut cur = wglMakeCurrent(dc, ctx);
            if !matches!(mode, Mode::Legacy | Mode::Ff | Mode::Msaa | Mode::Single) {
                let f = wglGetProcAddress(c"wglCreateContextAttribsARB".as_ptr().cast());
                if f.is_null() {
                    let _ = std::fs::write(
                        "C:\\vmmate\\gl.txt",
                        "{\"error\":\"no wglCreateContextAttribsARB\"}\n",
                    );
                    return 4;
                }
                let create: CreateContextAttribs = std::mem::transmute(f);
                // MAJOR 3, MINOR 2, PROFILE_MASK = CORE (1) or COMPATIBILITY (2)
                let profile = if mode == Mode::Core { 1 } else { 2 };
                let attrs = [0x2091, 3, 0x2092, 2, 0x9126, profile, 0];
                let new_ctx = create(dc, 0, attrs.as_ptr());
                wglMakeCurrent(0, 0);
                wglDeleteContext(ctx);
                ctx = new_ctx;
                cur = wglMakeCurrent(dc, ctx);
            }
            let mut profile_mask = 0;
            glGetIntegerv(0x9126, &mut profile_mask);
            let _ = glGetError(); // legacy contexts do not know the query
            let (gl2, shader_ok) = match mode {
                Mode::Compat => match compat_program() {
                    Some((gl, ok)) => (Some(gl), ok),
                    None => (None, false),
                },
                _ => (None, true),
            };
            if mode == Mode::Single {
                glClearColor(1.0, 0.0, 0.0, 1.0);
                glClear(GL_COLOR_BUFFER_BIT);
                glFlush();
                draw(mode, gl2.as_ref());
                glFlush();
            } else {
                draw(mode, gl2.as_ref());
            }
            glFinish();
            let mut px = [0u8; 4];
            glReadPixels(
                10,
                10,
                1,
                1,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                px.as_mut_ptr().cast(),
            );
            let mut center = [0u8; 4];
            glReadPixels(
                240,
                160,
                1,
                1,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                center.as_mut_ptr().cast(),
            );
            // The wide line's row: y = -0.8 in NDC.
            let mut vp = [0i32; 4];
            glGetIntegerv(0x0BA2, vp.as_mut_ptr());
            let mut line = [0u8; 4];
            glReadPixels(
                vp[2] / 2,
                vp[3] / 10,
                1,
                1,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                line.as_mut_ptr().cast(),
            );
            // --gl-msaa: the samples of framebuffer 0 and the antialiased pixels of the
            // centre row (green partly over magenta: neither 0 nor 255 green)
            let mut samples = 0;
            glGetIntegerv(0x80A9, &mut samples);
            let mut row = vec![0u8; vp[2].max(0) as usize * 4];
            glReadPixels(
                0,
                vp[3] / 2,
                vp[2],
                1,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                row.as_mut_ptr().cast(),
            );
            let edge_partial = row
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[1] > 0 && p[1] < 255)
                .count();
            let gl_error = glGetError();
            let (stringi, num_ext) = stringi_ok();
            let report = format!(
                "{{\"samples\":{samples},\"edge_partial\":{edge_partial},\"pixel_format\":{fmt},\"set\":{set},\"context\":{},\"current\":{cur},\"profile_mask\":{profile_mask},\"shader_ok\":{shader_ok},\"vendor\":{:?},\"renderer\":{:?},\"version\":{:?},\"corner_rgba\":{:?},\"center_rgba\":{:?},\"line_rgba\":{:?},\"stringi_ok\":{stringi},\"num_extensions\":{num_ext},\"gl_error\":{gl_error}}}\n",
                ctx != 0,
                gl_str(0x1F00),
                gl_str(0x1F01),
                gl_str(0x1F02),
                px,
                center,
                line,
            );
            let _ = std::fs::create_dir_all("C:\\vmmate");
            let _ = std::fs::write("C:\\vmmate\\gl.txt", report);
            let mut msg: Msg = std::mem::zeroed();
            loop {
                while PeekMessageW(&mut msg, 0, 0, 0, 1) != 0 {
                    if msg.message == WM_QUIT {
                        return msg.wparam as i32;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if mode != Mode::Single {
                    draw(mode, gl2.as_ref());
                    SwapBuffers(dc);
                }
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
        }
    }
}

/// Cross-process drawing (how Chromium's GPU process presents into the browser window):
/// the parent owns window "vmmate xproc"; a child process gets the window's DC and blits
/// a bottom-up DIB into it (top half teal, bottom half purple); then the parent changes
/// its title, which repaints its own frame and must not wipe the child's pixels.
#[cfg(windows)]
mod xproc {
    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::*;

    pub const TOP: (u8, u8, u8) = (0, 160, 160);
    pub const BOTTOM: (u8, u8, u8) = (160, 0, 160);

    extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        // SAFETY: standard window procedure.
        unsafe {
            if m == WM_DESTROY {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            DefWindowProcW(h, m, w, l)
        }
    }

    fn pump(ms: u64) {
        let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        let mut msg = MSG::default();
        while std::time::Instant::now() < end {
            // SAFETY: message loop on this thread's queue.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    pub fn run() -> i32 {
        // SAFETY: Win32 calls with valid arguments; handles from this process.
        let hwnd = unsafe {
            let Ok(inst) = GetModuleHandleW(None) else {
                return 3;
            };
            let class = w!("VmmateXproc");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: inst.into(),
                lpszClassName: class,
                hbrBackground: HBRUSH(GetStockObject(WHITE_BRUSH).0),
                ..Default::default()
            };
            RegisterClassW(&wc);
            match CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("vmmate xproc"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                120,
                120,
                480,
                360,
                None,
                None,
                Some(inst.into()),
                None,
            ) {
                Ok(h) => h,
                Err(_) => return 3,
            }
        };
        pump(300);
        let child = std::env::current_exe()
            .and_then(|exe| {
                std::process::Command::new(exe)
                    .args(["--xproc-child", &(hwnd.0 as usize).to_string()])
                    .status()
            })
            .map(|s| s.code().unwrap_or(-1))
            .unwrap_or(-2);
        // The owner repaints its frame (caption text + frame change) after the child drew.
        // SAFETY: our own window.
        unsafe {
            let _ = SetWindowTextW(hwnd, w!("vmmate xproc drawn"));
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );
        }
        pump(200);
        let _ = std::fs::create_dir_all("C:\\vmmate");
        let _ = std::fs::write(
            "C:\\vmmate\\xproc.txt",
            format!("{{\"child_exit\":{child}}}\n"),
        );
        loop {
            pump(1000);
        }
    }

    /// The other process: blit a bottom-up 32-bit DIB into the parent's client area.
    pub fn child(hwnd: usize) -> i32 {
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        // SAFETY: GDI calls on handles created here; `hwnd` belongs to the parent.
        unsafe {
            let mut rc = RECT::default();
            if GetClientRect(hwnd, &mut rc).is_err() {
                return 4;
            }
            let (w, h) = (rc.right, rc.bottom);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: h, // positive: bottom-up rows
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let dc = GetDC(Some(hwnd));
            let mem = CreateCompatibleDC(Some(dc));
            let mut bits = std::ptr::null_mut();
            let Ok(dib) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                return 5;
            };
            let px = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (w * h) as usize);
            let bgrx = |c: (u8, u8, u8)| u32::from_le_bytes([c.2, c.1, c.0, 0]);
            for (i, p) in px.iter_mut().enumerate() {
                // memory row 0 is the bottom row of the image
                let image_row = h - 1 - (i as i32 / w);
                *p = bgrx(if image_row < h / 2 { TOP } else { BOTTOM });
            }
            let old = SelectObject(mem, dib.into());
            let ok = BitBlt(dc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY).is_ok();
            SelectObject(mem, old);
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(mem);
            ReleaseDC(Some(hwnd), dc);
            if ok { 0 } else { 6 }
        }
    }
}

/// `--busy <ms>`: a window whose UI thread blocks right after showing it (no message
/// pumping, like OBS's start-up network polls on its Qt thread), then paints its
/// client area in one exact colour and pumps normally. Reproduces "blank main window"
/// that is a busy app, not a display gap: VMMate must report it `hung` while blocked and
/// show the exact colour once the thread paints.
#[cfg(windows)]
mod busy {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::*;

    /// The colour of the client area once the UI thread is free again.
    pub const PAINTED: (u8, u8, u8) = (30, 144, 60);
    static READY: AtomicBool = AtomicBool::new(false);

    extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        // SAFETY: standard window procedure; GDI objects created and freed here.
        unsafe {
            match m {
                WM_DESTROY => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                WM_ERASEBKGND => LRESULT(1),
                WM_PAINT => {
                    let mut ps = PAINTSTRUCT::default();
                    let dc = BeginPaint(h, &mut ps);
                    if READY.load(Ordering::Acquire) {
                        let (r, g, b) = PAINTED;
                        let brush = CreateSolidBrush(COLORREF(
                            r as u32 | (g as u32) << 8 | (b as u32) << 16,
                        ));
                        let mut rc = RECT::default();
                        let _ = GetClientRect(h, &mut rc);
                        FillRect(dc, &rc, brush);
                        let _ = DeleteObject(brush.into());
                    }
                    let _ = EndPaint(h, &ps);
                    LRESULT(0)
                }
                _ => DefWindowProcW(h, m, w, l),
            }
        }
    }

    pub fn run(block_ms: u64) -> i32 {
        // SAFETY: Win32 calls with valid arguments; handles from this process.
        let hwnd = unsafe {
            let Ok(inst) = GetModuleHandleW(None) else {
                return 3;
            };
            let class = w!("VmmateBusy");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: inst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
            match CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("vmmate busy"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                140,
                140,
                400,
                300,
                None,
                None,
                Some(inst.into()),
                None,
            ) {
                Ok(h) => h,
                Err(_) => return 3,
            }
        };
        // Like a toolkit's event loop starting up: the window is shown and its first
        // WM_PAINT handled (nothing is drawn yet), then work is queued for the loop.
        let mut msg = MSG::default();
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_millis(300) {
            // SAFETY: message loop on this thread's queue.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // SAFETY: our own window.
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP, WPARAM(0), LPARAM(0));
        }
        // The UI thread is busy with pending input: Windows (and Wine) call it hung
        // after 5 s, and nothing is painted.
        std::thread::sleep(std::time::Duration::from_millis(block_ms));
        READY.store(true, Ordering::Release);
        // SAFETY: our own window.
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
        // SAFETY: message loop on this thread's queue.
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        0
    }
}

/// `--tray`: a notification-area icon (Shell_NotifyIcon, version 4) owned by window
/// "vmmate tray": a 16x16 opaque red icon, id 7, callback WM_APP+1. Every callback is
/// appended to `C:\vmmate\tray.txt` (`event 0x<msg> id <id>`); on NIN_SELECT (a left
/// click) the icon deletes itself (`delete <ok>`), so the tray must hide again.
/// `--installer`: a stand-in first-run installer for the visible-installer e2e (eng review
/// D5), licence-free and hash-pinned by the test. A "vmmate fixture setup" dialog asks to
/// install; Yes writes the program file and a shared tools folder (as installers that
/// write to `C:\users\Public` do) and exits 0, No exits 3.
#[cfg(windows)]
mod installer {
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::*;

    pub fn run() -> i32 {
        // SAFETY: a plain modal message box with static strings.
        let answer = unsafe {
            MessageBoxW(
                None,
                w!("Install the vmmate fixture app?"),
                w!("vmmate fixture setup"),
                MB_YESNO | MB_ICONQUESTION,
            )
        };
        if answer != IDYES {
            return 3;
        }
        let files = [
            ("C:\\Program Files\\vmmate fixture", "app.txt"),
            ("C:\\users\\Public\\vmmate fixture tools", "Done.txt"),
        ];
        for (dir, name) in files {
            if std::fs::create_dir_all(dir).is_err()
                || std::fs::write(format!("{dir}\\{name}"), b"installed\r\n").is_err()
            {
                return 4;
            }
        }
        0
    }
}

#[cfg(windows)]
mod tray {
    use std::sync::Mutex;
    use windows::Win32::Foundation::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::*;

    const CALLBACK: u32 = WM_APP + 1;
    const ID: u32 = 7;
    const SELECT: u32 = WM_USER; // NIN_SELECT
    static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static OWNER: Mutex<usize> = Mutex::new(0);

    fn log(line: String) {
        let Ok(mut l) = LOG.lock() else { return };
        l.push(line);
        let _ = std::fs::create_dir_all("C:\\vmmate");
        let _ = std::fs::write("C:\\vmmate\\tray.txt", l.join("\n") + "\n");
    }

    fn data(hwnd: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ID,
            ..Default::default()
        }
    }

    extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        // SAFETY: standard window procedure; the icon data refers to this window.
        unsafe {
            if m == CALLBACK {
                // Version 4: LOWORD(lParam) = event, HIWORD(lParam) = icon id.
                let (ev, id) = ((l.0 & 0xffff) as u32, ((l.0 >> 16) & 0xffff) as u32);
                log(format!("event {ev:#x} id {id}"));
                if ev == SELECT {
                    let ok = Shell_NotifyIconW(NIM_DELETE, &data(h)).as_bool();
                    log(format!("delete {ok}"));
                }
                return LRESULT(0);
            }
            match m {
                WM_DESTROY => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(h, m, w, l),
            }
        }
    }

    pub fn run() -> i32 {
        // SAFETY: Win32 calls with valid arguments; handles from this process.
        unsafe {
            let Ok(inst) = GetModuleHandleW(None) else {
                return 3;
            };
            let class = w!("VmmateTray");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: inst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let Ok(hwnd) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("vmmate tray"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                160,
                160,
                320,
                200,
                None,
                None,
                Some(inst.into()),
                None,
            ) else {
                return 3;
            };
            if let Ok(mut o) = OWNER.lock() {
                *o = hwnd.0 as usize;
            }
            // 16x16, 32 bpp opaque red (BGRA), all-zero AND mask.
            let color: Vec<u8> = (0..16 * 16).flat_map(|_| [0u8, 0, 255, 255]).collect();
            let mask = [0u8; 16 * 16 / 8];
            let icon = CreateIcon(None, 16, 16, 1, 32, mask.as_ptr(), color.as_ptr()).ok();
            let mut nid = data(hwnd);
            nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            nid.uCallbackMessage = CALLBACK;
            nid.hIcon = icon.unwrap_or_default();
            // The 32-bit layout is packed: build the tip and copy it in whole.
            let mut tip = [0u16; 128];
            for (d, c) in tip.iter_mut().zip("vmmate tray".encode_utf16()) {
                *d = c;
            }
            nid.szTip = tip;
            let add = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let ver = Shell_NotifyIconW(NIM_SETVERSION, &nid).as_bool();
            log(format!("add {add} version {ver}"));
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                DispatchMessageW(&msg);
            }
        }
        0
    }
}

/// `--suspend`: SuspendThread + GetThreadContext on a thread spinning in user code, which
/// Wine can only do by having wineserver signal that thread (SIGUSR1). Exit 0 when the
/// thread stopped and its context was read, 7 when not; a run that never ends means the
/// server's signal was refused (a process outside the server's sandbox instance).
/// `C:\vmmate\suspend.txt` gets the details. x86_64 and aarch64.
#[cfg(all(
    windows,
    any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86")
))]
mod suspend {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateThread(
            attr: *mut c_void,
            stack: usize,
            start: unsafe extern "system" fn(*mut c_void) -> u32,
            param: *mut c_void,
            flags: u32,
            tid: *mut u32,
        ) -> isize;
        fn SuspendThread(h: isize) -> u32;
        fn ResumeThread(h: isize) -> u32;
        fn GetThreadContext(h: isize, ctx: *mut u8) -> i32;
        fn WaitForSingleObject(h: isize, ms: u32) -> u32;
    }

    static STOP: AtomicBool = AtomicBool::new(false);
    static SPINS: AtomicU64 = AtomicU64::new(0);

    unsafe extern "system" fn spin(_: *mut c_void) -> u32 {
        while !STOP.load(Ordering::Relaxed) {
            SPINS.fetch_add(1, Ordering::Relaxed);
        }
        0
    }

    /// x64 CONTEXT: 1232 bytes, 16-byte aligned; ContextFlags at 0x30, Rip at 0xF8.
    #[cfg(target_arch = "x86_64")]
    mod layout {
        pub const SIZE: usize = 1232;
        pub const FLAGS: usize = 0x30;
        pub const CONTROL: u32 = 0x0010_0001; // CONTEXT_AMD64 | CONTEXT_CONTROL
        pub const PC: usize = 0xF8;
    }
    /// ARM64 CONTEXT: 0x390 bytes, 16-byte aligned; ContextFlags at 0, Pc at 0x108.
    #[cfg(target_arch = "aarch64")]
    mod layout {
        pub const SIZE: usize = 0x390;
        pub const FLAGS: usize = 0;
        pub const CONTROL: u32 = 0x0040_0001; // CONTEXT_ARM64 | CONTEXT_CONTROL
        pub const PC: usize = 0x108;
    }
    #[cfg(target_arch = "x86")]
    mod layout {
        pub const SIZE: usize = 0x2cc;
        pub const FLAGS: usize = 0;
        pub const CONTROL: u32 = 0x0001_0001; // CONTEXT_i386 | CONTEXT_CONTROL
        pub const PC: usize = 0xb8; // Eip (32-bit: the upper half read below is SegCs, masked)
    }
    #[repr(C, align(16))]
    struct Context([u8; layout::SIZE]);

    pub fn run() -> i32 {
        // SAFETY: thread and context calls with valid arguments; the buffer is a CONTEXT.
        unsafe {
            let h = CreateThread(
                std::ptr::null_mut(),
                0,
                spin,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
            );
            if h == 0 {
                return 3;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            let t0 = std::time::Instant::now();
            let prev = SuspendThread(h);
            let mut ctx = Context([0; layout::SIZE]);
            ctx.0[layout::FLAGS..layout::FLAGS + 4].copy_from_slice(&layout::CONTROL.to_le_bytes());
            let ok = GetThreadContext(h, ctx.0.as_mut_ptr()) != 0;
            let ms = t0.elapsed().as_millis();
            let rip = u64::from_le_bytes(
                ctx.0[layout::PC..layout::PC + 8]
                    .try_into()
                    .unwrap_or_default(),
            ) & if cfg!(target_arch = "x86") {
                0xffff_ffff
            } else {
                u64::MAX
            };
            let a = SPINS.load(Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(50));
            let frozen = SPINS.load(Ordering::Relaxed) == a;
            ResumeThread(h);
            STOP.store(true, Ordering::Relaxed);
            WaitForSingleObject(h, 2000);
            let line =
                format!("suspend prev={prev} context={ok} rip=0x{rip:x} frozen={frozen} ms={ms}\n");
            let _ = std::fs::write("C:\\vmmate\\suspend.txt", line);
            if ok && frozen && rip != 0 { 0 } else { 7 }
        }
    }
}

#[cfg(windows)]
mod devices;
#[cfg(windows)]
mod fginput;
#[cfg(windows)]
mod net;
#[cfg(windows)]
mod oauth;
#[cfg(windows)]
mod serial;
mod settings;
#[cfg(windows)]
mod shellwin;
#[cfg(windows)]
mod vk;
#[cfg(windows)]
mod winrt;
#[cfg(windows)]
mod wmi;

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_sample_settings = std::env::current_exe()
        .ok()
        .and_then(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("sample-settings"))
        })
        .unwrap_or(false);
    if is_sample_settings || args.iter().any(|a| a == "--settings") {
        std::process::exit(settings::run());
    }
    if let Some(i) = args.iter().position(|a| a == "--serial-enum") {
        let com = args.get(i + 1).cloned().unwrap_or_else(|| "COM3".into());
        let out = args
            .get(i + 2)
            .cloned()
            .unwrap_or_else(|| "C:\\vmmate\\serial-enum.txt".into());
        std::process::exit(serial::run_enum(&com, &out));
    }
    if let Some(i) = args.iter().position(|a| a == "--serial") {
        let com = args.get(i + 1).cloned().unwrap_or_else(|| "COM3".into());
        let out = args
            .get(i + 2)
            .cloned()
            .unwrap_or_else(|| "C:\\vmmate\\serial.txt".into());
        std::process::exit(serial::run(&com, &out, args.get(i + 3).map(String::as_str)));
    }
    let arg = |i: usize, n: usize| args.get(i + n).cloned().unwrap_or_default();
    if let Some(i) = args.iter().position(|a| a == "--loopback") {
        let out = args.get(i + 1).cloned();
        std::process::exit(net::run(
            out.as_deref().unwrap_or("C:\\vmmate\\loopback.txt"),
        ));
    }
    if let Some(i) = args.iter().position(|a| a == "--oauth") {
        std::process::exit(oauth::run(&arg(i, 1), &arg(i, 2)));
    }
    if let Some(i) = args.iter().position(|a| a == "--loopback-client") {
        std::process::exit(net::client(&arg(i, 1)));
    }
    if let Some(i) = args.iter().position(|a| a == "--loopback-serve") {
        std::process::exit(net::serve(&arg(i, 1), &arg(i, 2)));
    }
    if let Some(i) = args.iter().position(|a| a == "--loopback-connect") {
        std::process::exit(net::connect(&arg(i, 1)));
    }
    if args.iter().any(|a| a == "--shellwindows") {
        std::process::exit(shellwin::run());
    }
    if args.iter().any(|a| a == "--winrt-appdata") {
        std::process::exit(winrt::run());
    }
    if let Some(i) = args.iter().position(|a| a == "--clip-set") {
        std::process::exit(devices::clip_set(&arg(i, 1)));
    }
    if args.iter().any(|a| a == "--clip-get") {
        std::process::exit(devices::clip_get());
    }
    if args.iter().any(|a| a == "--pads") {
        std::process::exit(devices::pads());
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86"))]
    if args.iter().any(|a| a == "--suspend") {
        std::process::exit(suspend::run());
    }
    if let Some(i) = args.iter().position(|a| a == "--fg-input") {
        std::process::exit(fginput::run(arg(i, 1) == "dinput"));
    }
    if args.iter().any(|a| a == "--fg-decoy") {
        std::process::exit(fginput::decoy());
    }
    if args.iter().any(|a| a == "--tray") {
        std::process::exit(tray::run());
    }
    // first: the child's own flags (e.g. --loaded-dll) follow it and are not the parent's
    if let Some(i) = args.iter().position(|a| a == "--spawn-child") {
        let exe = args.get(i + 1).cloned().unwrap_or_default();
        std::process::exit(loadprobe::spawn_child(
            &exe,
            args.get(i + 2..).unwrap_or(&[]),
        ));
    }
    if let Some(i) = args.iter().position(|a| a == "--loaded-dll") {
        let name = args
            .get(i + 1)
            .cloned()
            .unwrap_or_else(|| "dinput8.dll".into());
        let out = args
            .get(i + 2)
            .cloned()
            .unwrap_or_else(|| "C:\\vmmate\\loaded-dll.txt".into());
        std::process::exit(loadprobe::loaded_dll(&name, &out));
    }
    if args.iter().any(|a| a == "--installer") {
        std::process::exit(installer::run());
    }
    if let Some(i) = args.iter().position(|a| a == "--xproc-child") {
        let hwnd = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(0);
        std::process::exit(xproc::child(hwnd));
    }
    if let Some(i) = args.iter().position(|a| a == "--busy") {
        let ms = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(8000);
        std::process::exit(busy::run(ms));
    }
    if args.iter().any(|a| a == "--xproc") {
        std::process::exit(xproc::run());
    }
    if let Some(i) = args.iter().position(|a| a == "--popups") {
        let n = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(200);
        std::process::exit(popups::run(n));
    }
    if args.iter().any(|a| a == "--d3d11") {
        std::process::exit(d3d::run(false));
    }
    if let Some(i) = args.iter().position(|a| a == "--d3d11-bench") {
        let num = |k: usize, d: u32| args.get(i + k).and_then(|v| v.parse().ok()).unwrap_or(d);
        // `--set K=V`: an environment knob of VMMate's Direct3D (VMMATE_D3D_*) for A/B
        // runs, set before the DLL is loaded
        for kv in args.windows(2).filter(|w| w[0] == "--set").map(|w| &w[1]) {
            if let Some((k, v)) = kv.split_once('=')
                && k.starts_with("VMMATE_D3D_")
            {
                // SAFETY: single-threaded here: no D3D or other threads exist yet.
                unsafe { std::env::set_var(k, v) };
            }
        }
        std::process::exit(d3d::run_bench(
            num(1, 1920) as i32,
            num(2, 1080) as i32,
            num(3, 2000),
        ));
    }
    if args.iter().any(|a| a == "--d3d11-draw") {
        std::process::exit(d3d::run(true));
    }
    if args.iter().any(|a| a == "--ddraw-draw") {
        std::process::exit(ddraw_draw::run());
    }
    if let Some(i) = args.iter().position(|a| a == "--hook-test") {
        std::process::exit(hooktest::run(&args[i + 1..]));
    }
    if args.iter().any(|a| a == "--d3d9-draw") {
        std::process::exit(d3d9_draw::run());
    }
    if let Some(i) = args.iter().position(|a| a == "--gamma") {
        std::process::exit(gamma_probe::run(&args[i + 1..]));
    }
    if let Some(i) = args.iter().position(|a| a == "--dxgi-fs") {
        std::process::exit(dxgi_fs::run(&args[i + 1..]));
    }
    if let Some(i) = args.iter().position(|a| a == "--d3d11-rwsub") {
        std::process::exit(d3d11_rwsub::run(&args[i + 1..]));
    }
    if args.iter().any(|a| a == "--d2d-effects") {
        std::process::exit(d2dfx::run());
    }
    if args.iter().any(|a| a == "--d2d-geom") {
        std::process::exit(d2dgeom::run());
    }
    if args.iter().any(|a| a == "--wic-info") {
        std::process::exit(wicinfo::run());
    }
    if args.iter().any(|a| a == "--d2d-rt") {
        std::process::exit(d2drt::run());
    }
    if args.iter().any(|a| a == "--dcomp") {
        std::process::exit(dcomp::run());
    }
    if args.iter().any(|a| a == "--dcomp-device") {
        std::process::exit(dcomp_device::run());
    }
    if args.iter().any(|a| a == "--d3d11-compute") {
        std::process::exit(d3d_cs::run());
    }
    if let Some(i) = args.iter().position(|a| a == "--vk") {
        std::process::exit(vk::run(
            args.get(i + 1).map_or("fifo", String::as_str),
            args.get(i + 2).map(String::as_str),
        ));
    }
    if args.iter().any(|a| a == "--gl") {
        std::process::exit(gl::run(gl::Mode::Legacy));
    }
    if args.iter().any(|a| a == "--gl-core") {
        std::process::exit(gl::run(gl::Mode::Core));
    }
    if args.iter().any(|a| a == "--gl-compat") {
        std::process::exit(gl::run(gl::Mode::Compat));
    }
    if args.iter().any(|a| a == "--gl-ff") {
        std::process::exit(gl::run(gl::Mode::Ff));
    }
    if args.iter().any(|a| a == "--gl-single") {
        std::process::exit(gl::run(gl::Mode::Single));
    }
    if args.iter().any(|a| a == "--gl-msaa") {
        std::process::exit(gl::run(gl::Mode::Msaa));
    }
    if let Some(i) = args.iter().position(|a| a == "--gl-fullscreen") {
        let num = |k: usize, d: i32| args.get(i + k).and_then(|v| v.parse().ok()).unwrap_or(d);
        std::process::exit(gl::run_fullscreen(num(1, 640), num(2, 480)));
    }
    if let Some(i) = args.iter().position(|a| a == "--bench-sync") {
        let n = args
            .get(i + 1)
            .and_then(|v| v.parse().ok())
            .unwrap_or(100_000);
        let out = args
            .get(i + 2)
            .cloned()
            .unwrap_or_else(|| "C:\\vmmate\\bench.json".into());
        std::process::exit(bench::run(n, &out));
    }
    if args.iter().any(|a| a == "--crash") {
        // Deliberate access violation so gap analysis has a real crash to report.
        // SAFETY: intentionally invalid; this is the point of the flag.
        unsafe { std::ptr::write_volatile(8 as *mut u32, 1) };
    }
    if args.iter().any(|a| a == "--crash-in-system-dll") {
        // An access violation inside ntdll (RtlInitializeCriticalSection writing through NULL):
        // in an x64 process ntdll is a hybrid ARM64X DLL whose code is ARM64EC, so the crash
        // report must not show an x64 view of it.
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn InitializeCriticalSection(cs: *mut u8);
        }
        // SAFETY: intentionally invalid; this is the point of the flag.
        unsafe { InitializeCriticalSection(std::ptr::null_mut()) };
    }
    if args.iter().any(|a| a == "--crash-in-jit") {
        // An access violation in code outside any module, as a JIT's (.NET, browsers): the bytes
        // of `mov dword ptr [8], 1; ret` in fresh executable memory. In an x64 process the crash
        // report must show its x64 view (winedbg finds no module there: the ARM64EC code bitmap
        // decides).
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn VirtualAlloc(addr: *mut u8, size: usize, kind: u32, protect: u32) -> *mut u8;
        }
        const CODE: [u8; 12] = [0xc7, 0x04, 0x25, 0x08, 0, 0, 0, 0x01, 0, 0, 0, 0xc3];
        // SAFETY: a fresh RWX page (MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) gets the
        // code, then is called as a function; the fault in it is the point of the flag.
        unsafe {
            let p = VirtualAlloc(std::ptr::null_mut(), 4096, 0x3000, 0x40);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(CODE.as_ptr(), p, CODE.len());
                let f: extern "C" fn() = std::mem::transmute(p);
                f();
            }
        }
    }
    if let Some(i) = args.iter().position(|a| a == "--exit") {
        std::process::exit(args.get(i + 1).and_then(|c| c.parse().ok()).unwrap_or(0));
    }
    if let Some(i) = args.iter().position(|a| a == "--crash-after") {
        // An access violation on a second thread after <ms> (default 3000), the main window up:
        // the crash notice's "a fault under a live window" (docs/designs/crash-notice.md).
        let ms = args.get(i + 1).and_then(|c| c.parse().ok()).unwrap_or(3000);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            // SAFETY: intentionally invalid; this is the point of the flag.
            unsafe { std::ptr::write_volatile(8 as *mut u32, 1) };
        });
    }
    if let Some(i) = args.iter().position(|a| a == "--crash-child") {
        // After <ms> (default 3000) a child process of this program faults at its start while
        // this one lives on with its window up: a fault the program recovers from (the crash
        // notice records it and shows nothing, docs/designs/crash-notice.md).
        let ms = args.get(i + 1).and_then(|c| c.parse().ok()).unwrap_or(3000);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe).arg("--crash").spawn();
            }
        });
    }
    let code = app::run();
    if args.iter().any(|a| a == "--crash-on-close") {
        // A fault while the program is on its way out, its window gone (the crash notice's
        // silent case): a second thread faults and the main thread ends the process 40 ms
        // later, before a debugger can attach, as an app's unjoined worker does at exit.
        std::thread::spawn(|| {
            // SAFETY: intentionally invalid; this is the point of the flag.
            unsafe { std::ptr::write_volatile(8 as *mut u32, 1) };
        });
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    std::process::exit(code);
}

#[cfg(not(windows))]
fn main() {
    eprintln!("vmmate-fixture is a Windows program; build with --target x86_64-pc-windows-gnu");
    std::process::exit(2);
}

/// `--popups N`: popup churn, like an editor's autocomplete list. An owned
/// WS_POPUP is created, shown, painted, resized and destroyed N times, alternating red and
/// green; then one cyan popup titled "vmmate popup final" stays up after three resizes
/// (each a new window surface). `C:\vmmate\popups.txt` gets the count and the mean time
/// per popup; e2e `popups` checks the final popup has only cyan pixels (no stale content).
#[cfg(windows)]
mod popups {
    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::*;

    pub const RED: u32 = 0x0000_00ff; // COLORREF 0x00BBGGRR
    pub const GREEN: u32 = 0x0000_ff00;
    pub const CYAN: u32 = 0x00ff_ff00;

    extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        // SAFETY: standard window procedure; GWLP_USERDATA holds the popup's COLORREF.
        unsafe {
            match m {
                WM_ERASEBKGND => {
                    let mut rc = RECT::default();
                    let _ = GetClientRect(h, &mut rc);
                    let color = GetWindowLongPtrW(h, GWLP_USERDATA) as u32;
                    let brush = CreateSolidBrush(COLORREF(color));
                    FillRect(HDC(w.0 as *mut core::ffi::c_void), &rc, brush);
                    let _ = DeleteObject(brush.into());
                    LRESULT(1)
                }
                WM_DESTROY if GetWindowLongPtrW(h, GWL_STYLE) as u32 & WS_POPUP.0 == 0 => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(h, m, w, l),
            }
        }
    }

    fn pump(ms: u64) {
        let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        let mut msg = MSG::default();
        loop {
            // SAFETY: message loop on this thread's queue.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if std::time::Instant::now() >= end {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// An owned popup of `color` at (x, y) w x h, shown and painted.
    ///
    /// # Safety
    /// `owner` is a window of this thread.
    unsafe fn popup(
        owner: HWND,
        inst: HINSTANCE,
        title: PCWSTR,
        color: u32,
        r: (i32, i32, i32, i32),
    ) -> HWND {
        // SAFETY: per the contract; class registered by `run`.
        unsafe {
            let Ok(h) = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("VmmatePopup"),
                title,
                WS_POPUP | WS_BORDER,
                r.0,
                r.1,
                r.2,
                r.3,
                Some(owner),
                None,
                Some(inst),
                None,
            ) else {
                return HWND::default();
            };
            SetWindowLongPtrW(h, GWLP_USERDATA, color as _);
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            let _ = UpdateWindow(h);
            h
        }
    }

    pub fn run(n: u32) -> i32 {
        // SAFETY: Win32 calls with valid arguments on windows of this thread.
        unsafe {
            let Ok(inst) = GetModuleHandleW(None) else {
                return 3;
            };
            let inst: HINSTANCE = inst.into();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: inst,
                lpszClassName: w!("VmmatePopup"),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let Ok(main) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("VmmatePopup"),
                w!("vmmate popups"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                640,
                480,
                None,
                None,
                Some(inst),
                None,
            ) else {
                return 3;
            };
            SetWindowLongPtrW(main, GWLP_USERDATA, 0x00ff_ffff);
            let _ = UpdateWindow(main);
            pump(300);
            let t0 = std::time::Instant::now();
            for i in 0..n {
                let color = if i % 2 == 0 { RED } else { GREEN };
                let w = 180 + (i % 5) as i32 * 24;
                let h = popup(main, inst, w!("vmmate popup"), color, (160, 160, w, 120));
                pump(2);
                // a size change gives the popup a new surface (autocomplete lists resize)
                let _ = SetWindowPos(
                    h,
                    None,
                    0,
                    0,
                    w + 16,
                    140,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = UpdateWindow(h);
                pump(2);
                let _ = DestroyWindow(h);
            }
            let per = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(n.max(1));
            let h = popup(
                main,
                inst,
                w!("vmmate popup final"),
                CYAN,
                (200, 200, 240, 120),
            );
            for (w, hh) in [(300, 160), (220, 100), (260, 140)] {
                pump(20);
                let _ = SetWindowPos(
                    h,
                    None,
                    0,
                    0,
                    w,
                    hh,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = UpdateWindow(h);
            }
            pump(200);
            let _ = std::fs::create_dir_all("C:\\vmmate");
            let _ = std::fs::write(
                "C:\\vmmate\\popups.txt",
                format!("{{\"popups\":{n},\"ms_per_popup\":{per:.3}}}\n"),
            );
            loop {
                pump(1000);
            }
        }
    }
}
