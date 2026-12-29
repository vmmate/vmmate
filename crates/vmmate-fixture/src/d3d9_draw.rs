//! `--d3d9-draw`: a Direct3D 9 scene on window "vmmate d3d9 draw", one quadrant per
//! path (e2e `d3d9-draw` checks the pixels):
//! - top-left: a pre-transformed (XYZRHW | DIFFUSE) triangle fan, red, DrawPrimitiveUP;
//! - top-right: a 2x2 A8R8G8B8 texture (green, yellow / magenta, white) stretched with
//!   point filtering through the fixed-function stage (XYZRHW | TEX1), from a managed
//!   texture filled with LockRect;
//! - bottom-left: vs_2_0 + ps_2_0 shaders (oD0 = white, oC0 = v0 * c0 = orange) over a
//!   vertex declaration (POSITION float4 in clip space, COLOR D3DCOLOR) and a vertex buffer;
//! - bottom-right: DrawIndexedPrimitive of an indexed quad (FVF XYZ | DIFFUSE through
//!   identity transforms), cyan, from a vertex and an index buffer.
//!
//! On a blue clear, presented every frame. `C:\vmmate\d3d9.txt` gets the adapter name.

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D9::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

/// vs_2_0: dcl_position v0; dcl_color v1; mov oPos, v0; mov oD0, v1
const VS: [u32; 14] = [
    0xfffe_0200,
    0x0200_001f,
    0x8000_0000,
    0x900f_0000,
    0x0200_001f,
    0x8000_000a,
    0x900f_0001,
    0x0200_0001,
    0xc00f_0000,
    0x90e4_0000,
    0x0200_0001,
    0xd00f_0000,
    0x90e4_0001,
    0x0000_ffff,
];

/// ps_2_0: dcl v0; mul r0, v0, c0; mov oC0, r0
const PS: [u32; 12] = [
    0xffff_0200,
    0x0200_001f,
    0x8000_0000,
    0x900f_0000,
    0x0300_0005,
    0x800f_0000,
    0x90e4_0000,
    0xa0e4_0000,
    0x0200_0001,
    0x800f_0800,
    0x80e4_0000,
    0x0000_ffff,
];

fn words(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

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

pub fn run() -> i32 {
    match go() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::create_dir_all("C:\\vmmate");
            let _ = std::fs::write("C:\\vmmate\\d3d9.txt", format!("{{\"error\":\"{e}\"}}\n"));
            3
        }
    }
}

/// XYZRHW | DIFFUSE vertex.
fn rhw(x: f32, y: f32, c: u32) -> Vec<u8> {
    let mut b = words(&[x, y, 0.5, 1.0]);
    b.extend_from_slice(&c.to_le_bytes());
    b
}

/// XYZRHW | TEX1 vertex.
fn rhw_tex(x: f32, y: f32, u: f32, v: f32) -> Vec<u8> {
    words(&[x, y, 0.5, 1.0, u, v])
}

fn go() -> Result<i32> {
    // SAFETY: Win32 + D3D9 calls with valid arguments on objects of this process.
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let class = w!("VmmateD3d9");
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
            w!("vmmate d3d9 draw"),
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
        let d3d = Direct3DCreate9(D3D_SDK_VERSION).ok_or_else(|| Error::from(E_FAIL))?;
        let mut id = D3DADAPTER_IDENTIFIER9::default();
        d3d.GetAdapterIdentifier(0, 0, &mut id)?;
        let name: String = id
            .Description
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8 as char)
            .collect();
        let mut pp = D3DPRESENT_PARAMETERS {
            Windowed: TRUE,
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
        let (w, h) = (pp.BackBufferWidth as f32, pp.BackBufferHeight as f32);
        let _ = std::fs::create_dir_all("C:\\vmmate");
        let _ = std::fs::write(
            "C:\\vmmate\\d3d9.txt",
            format!(
                "{{\"adapter\":{name:?},\"vendor\":{},\"width\":{},\"height\":{}}}\n",
                id.VendorId, pp.BackBufferWidth, pp.BackBufferHeight
            ),
        );

        // texture: 2x2 A8R8G8B8, managed, filled through LockRect
        let mut tex = None;
        dev.CreateTexture(
            2,
            2,
            1,
            0,
            D3DFMT_A8R8G8B8,
            D3DPOOL_MANAGED,
            &mut tex,
            std::ptr::null_mut(),
        )?;
        let tex = tex.ok_or_else(|| Error::from(E_FAIL))?;
        let mut lr = D3DLOCKED_RECT::default();
        tex.LockRect(0, &mut lr, std::ptr::null(), 0)?;
        let texels: [[u32; 2]; 2] = [[0xff00_ff00, 0xffff_ff00], [0xffff_00ff, 0xffff_ffff]];
        for (y, row) in texels.iter().enumerate() {
            let p = lr
                .pBits
                .cast::<u8>()
                .add(y * lr.Pitch as usize)
                .cast::<u32>();
            std::ptr::copy_nonoverlapping(row.as_ptr(), p, 2);
        }
        tex.UnlockRect(0)?;

        // shaders, declaration and vertex buffer (bottom-left quad, clip space)
        let vs = dev.CreateVertexShader(VS.as_ptr())?;
        let ps = dev.CreatePixelShader(PS.as_ptr())?;
        let elems = [
            D3DVERTEXELEMENT9 {
                Stream: 0,
                Offset: 0,
                Type: D3DDECLTYPE_FLOAT4.0 as u8,
                Method: 0,
                Usage: D3DDECLUSAGE_POSITION.0 as u8,
                UsageIndex: 0,
            },
            D3DVERTEXELEMENT9 {
                Stream: 0,
                Offset: 16,
                Type: D3DDECLTYPE_D3DCOLOR.0 as u8,
                Method: 0,
                Usage: D3DDECLUSAGE_COLOR.0 as u8,
                UsageIndex: 0,
            },
            D3DVERTEXELEMENT9 {
                Stream: 0xff,
                Offset: 0,
                Type: D3DDECLTYPE_UNUSED.0 as u8,
                Method: 0,
                Usage: 0,
                UsageIndex: 0,
            },
        ];
        let decl = dev.CreateVertexDeclaration(elems.as_ptr())?;
        let quad = |x0: f32, y0: f32, x1: f32, y1: f32, c: u32| -> Vec<u8> {
            [(x0, y0), (x1, y0), (x0, y1), (x0, y1), (x1, y0), (x1, y1)]
                .iter()
                .flat_map(|&(x, y)| {
                    let mut b = words(&[x, y, 0.5, 1.0]);
                    b.extend_from_slice(&c.to_le_bytes());
                    b
                })
                .collect()
        };
        let sh_verts = quad(-1.0, 0.0, 0.0, -1.0, 0xffff_ffff);
        let mut vb = None;
        dev.CreateVertexBuffer(
            sh_verts.len() as u32,
            D3DUSAGE_WRITEONLY as u32,
            0,
            D3DPOOL_DEFAULT,
            &mut vb,
            std::ptr::null_mut(),
        )?;
        let vb = vb.ok_or_else(|| Error::from(E_FAIL))?;
        let mut p = std::ptr::null_mut();
        vb.Lock(0, 0, &mut p, 0)?;
        std::ptr::copy_nonoverlapping(sh_verts.as_ptr(), p.cast::<u8>(), sh_verts.len());
        vb.Unlock()?;

        // indexed quad (bottom-right), FVF XYZ | DIFFUSE in clip space
        let corners = [(0.0f32, 0.0f32), (1.0, 0.0), (1.0, -1.0), (0.0, -1.0)];
        let iverts: Vec<u8> = corners
            .iter()
            .flat_map(|&(x, y)| {
                let mut b = words(&[x, y, 0.5]);
                b.extend_from_slice(&0xff00_ffffu32.to_le_bytes());
                b
            })
            .collect();
        let mut ivb = None;
        dev.CreateVertexBuffer(
            iverts.len() as u32,
            0,
            D3DFVF_XYZ | D3DFVF_DIFFUSE,
            D3DPOOL_MANAGED,
            &mut ivb,
            std::ptr::null_mut(),
        )?;
        let ivb = ivb.ok_or_else(|| Error::from(E_FAIL))?;
        vb_fill(&ivb, &iverts)?;
        let idx: [u16; 6] = [0, 1, 2, 0, 2, 3];
        let mut ib = None;
        dev.CreateIndexBuffer(
            12,
            0,
            D3DFMT_INDEX16,
            D3DPOOL_MANAGED,
            &mut ib,
            std::ptr::null_mut(),
        )?;
        let ib = ib.ok_or_else(|| Error::from(E_FAIL))?;
        let mut p = std::ptr::null_mut();
        ib.Lock(0, 0, &mut p, 0)?;
        std::ptr::copy_nonoverlapping(idx.as_ptr().cast::<u8>(), p.cast::<u8>(), 12);
        ib.Unlock()?;

        // top-left fan (pixel coordinates, D3D9 centres: -0.5 covers pixel 0)
        let (hw, hh) = (w / 2.0, h / 2.0);
        let fan: Vec<u8> = [
            rhw(-0.5, -0.5, 0xffff_0000),
            rhw(hw - 0.5, -0.5, 0xffff_0000),
            rhw(hw - 0.5, hh - 0.5, 0xffff_0000),
            rhw(-0.5, hh - 0.5, 0xffff_0000),
        ]
        .concat();
        let texq: Vec<u8> = [
            rhw_tex(hw - 0.5, -0.5, 0.0, 0.0),
            rhw_tex(w - 0.5, -0.5, 1.0, 0.0),
            rhw_tex(w - 0.5, hh - 0.5, 1.0, 1.0),
            rhw_tex(hw - 0.5, hh - 0.5, 0.0, 1.0),
        ]
        .concat();

        let mut msg = MSG::default();
        loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(msg.wParam.0 as i32);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            dev.Clear(
                0,
                std::ptr::null(),
                D3DCLEAR_TARGET as u32,
                0xff00_00ff,
                1.0,
                0,
            )?;
            dev.BeginScene()?;
            dev.SetRenderState(D3DRS_LIGHTING, 0)?;
            dev.SetRenderState(D3DRS_CULLMODE, D3DCULL_NONE.0 as u32)?;
            dev.SetRenderState(D3DRS_ZENABLE, 0)?;
            // top-left: fan
            dev.SetVertexShader(None)?;
            dev.SetPixelShader(None)?;
            dev.SetTexture(0, None)?;
            dev.SetTextureStageState(0, D3DTSS_COLOROP, D3DTOP_SELECTARG2.0 as u32)?;
            dev.SetTextureStageState(0, D3DTSS_COLORARG2, D3DTA_DIFFUSE)?;
            dev.SetTextureStageState(0, D3DTSS_ALPHAOP, D3DTOP_SELECTARG2.0 as u32)?;
            dev.SetTextureStageState(0, D3DTSS_ALPHAARG2, D3DTA_DIFFUSE)?;
            dev.SetFVF(D3DFVF_XYZRHW | D3DFVF_DIFFUSE)?;
            dev.DrawPrimitiveUP(D3DPT_TRIANGLEFAN, 2, fan.as_ptr().cast(), 20)?;
            // top-right: texture
            dev.SetTexture(0, &tex)?;
            dev.SetSamplerState(0, D3DSAMP_MINFILTER, D3DTEXF_POINT.0 as u32)?;
            dev.SetSamplerState(0, D3DSAMP_MAGFILTER, D3DTEXF_POINT.0 as u32)?;
            dev.SetTextureStageState(0, D3DTSS_COLOROP, D3DTOP_SELECTARG1.0 as u32)?;
            dev.SetTextureStageState(0, D3DTSS_COLORARG1, D3DTA_TEXTURE)?;
            dev.SetTextureStageState(0, D3DTSS_ALPHAOP, D3DTOP_SELECTARG1.0 as u32)?;
            dev.SetTextureStageState(0, D3DTSS_ALPHAARG1, D3DTA_TEXTURE)?;
            dev.SetFVF(D3DFVF_XYZRHW | D3DFVF_TEX1)?;
            dev.DrawPrimitiveUP(D3DPT_TRIANGLEFAN, 2, texq.as_ptr().cast(), 24)?;
            dev.SetTexture(0, None)?;
            // bottom-left: shaders
            dev.SetVertexDeclaration(&decl)?;
            dev.SetVertexShader(&vs)?;
            dev.SetPixelShader(&ps)?;
            dev.SetPixelShaderConstantF(0, [1.0f32, 0.5, 0.0, 1.0].as_ptr(), 1)?;
            dev.SetStreamSource(0, &vb, 0, 20)?;
            dev.DrawPrimitive(D3DPT_TRIANGLELIST, 0, 2)?;
            // bottom-right: indexed, fixed function
            dev.SetVertexShader(None)?;
            dev.SetPixelShader(None)?;
            dev.SetFVF(D3DFVF_XYZ | D3DFVF_DIFFUSE)?;
            dev.SetTextureStageState(0, D3DTSS_COLOROP, D3DTOP_SELECTARG2.0 as u32)?;
            dev.SetTextureStageState(0, D3DTSS_ALPHAOP, D3DTOP_SELECTARG2.0 as u32)?;
            dev.SetStreamSource(0, &ivb, 0, 16)?;
            dev.SetIndices(&ib)?;
            dev.DrawIndexedPrimitive(D3DPT_TRIANGLELIST, 0, 0, 4, 0, 2)?;
            dev.EndScene()?;
            let _ = dev.Present(
                std::ptr::null(),
                std::ptr::null(),
                HWND::default(),
                std::ptr::null(),
            );
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
    }
}

fn vb_fill(vb: &IDirect3DVertexBuffer9, data: &[u8]) -> Result<()> {
    let mut p = std::ptr::null_mut();
    // SAFETY: the lock covers the whole buffer of data.len() bytes.
    unsafe {
        vb.Lock(0, 0, &mut p, 0)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), p.cast::<u8>(), data.len());
        vb.Unlock()
    }
}
