//! `--d3d11-compute`: Direct3D 11 compute on window "vmmate d3d11 compute" (the scene of
//! d3d_compute.rs). Each frame a compute shader fills a UAV texture with a checkerboard
//! that is copied into the back buffer, a second one writes the triangle's vertex buffer,
//! and the d3d_scene triangle is drawn from it. Once at start: a DispatchIndirect sum, a
//! UAV clear and a Map(READ) checked word by word, and a timed run of
//! `BENCH_DISPATCHES` dispatches; `C:\vmmate\d3d-compute.txt` gets the results.

use crate::d3d::{Scene, scene, wndproc};
use crate::d3d_compute::*;
use crate::d3d_scene::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const REPORT: &str = "C:\\vmmate\\d3d-compute.txt";

pub fn run() -> i32 {
    match go() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::create_dir_all("C:\\vmmate");
            let _ = std::fs::write(REPORT, format!("{{\"error\":\"{e}\"}}\n"));
            3
        }
    }
}

fn some<T>(v: Option<T>) -> Result<T> {
    v.ok_or_else(|| E_FAIL.into())
}

/// A buffer with initial bytes; raw-viewable (ALLOW_RAW_VIEWS) when it binds as an SRV or UAV
/// (D3D11 refuses raw views on a buffer with neither: E_INVALIDARG); `misc` adds flags.
fn raw_buffer(
    dev: &ID3D11Device,
    bytes: &[u8],
    bind: D3D11_BIND_FLAG,
    misc: D3D11_RESOURCE_MISC_FLAG,
) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: bytes.len() as u32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        MiscFlags: (if bind.0 & (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_UNORDERED_ACCESS.0) != 0
        {
            D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0
        } else {
            0
        } | misc.0) as u32,
        ..Default::default()
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr().cast(),
        ..Default::default()
    };
    let mut b = None;
    // SAFETY: valid desc and initial data of ByteWidth bytes.
    unsafe { dev.CreateBuffer(&desc, Some(&init), Some(&mut b))? };
    some(b)
}

fn raw_srv(dev: &ID3D11Device, b: &ID3D11Buffer, words: u32) -> Result<ID3D11ShaderResourceView> {
    let mut desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D_SRV_DIMENSION_BUFFEREX,
        ..Default::default()
    };
    desc.Anonymous.BufferEx = D3D11_BUFFEREX_SRV {
        FirstElement: 0,
        NumElements: words,
        Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32,
    };
    let mut v = None;
    // SAFETY: valid raw view of a raw-viewable buffer.
    unsafe { dev.CreateShaderResourceView(b, Some(&desc), Some(&mut v))? };
    some(v)
}

fn raw_uav(dev: &ID3D11Device, b: &ID3D11Buffer, words: u32) -> Result<ID3D11UnorderedAccessView> {
    let mut desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
        ..Default::default()
    };
    desc.Anonymous.Buffer = D3D11_BUFFER_UAV {
        FirstElement: 0,
        NumElements: words,
        Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32,
    };
    let mut v = None;
    // SAFETY: valid raw UAV of a raw-viewable buffer.
    unsafe { dev.CreateUnorderedAccessView(b, Some(&desc), Some(&mut v))? };
    some(v)
}

fn compute_shader(dev: &ID3D11Device, words: &[u32]) -> Result<ID3D11ComputeShader> {
    let mut cs = None;
    // SAFETY: a valid DXBC container.
    unsafe { dev.CreateComputeShader(&scene_bytes(words), None, Some(&mut cs))? };
    some(cs)
}

fn bind_uav(ctx: &ID3D11DeviceContext, uav: Option<&ID3D11UnorderedAccessView>) {
    let v = uav.cloned();
    // SAFETY: one UAV slot, no initial counts.
    unsafe { ctx.CSSetUnorderedAccessViews(0, 1, Some(&v), None) };
}

/// Blocks until the GPU has finished everything recorded so far (an event query).
fn finish(dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> Result<()> {
    let desc = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_EVENT,
        MiscFlags: 0,
    };
    let mut q = None;
    // SAFETY: valid query description; GetData writes a BOOL.
    unsafe {
        dev.CreateQuery(&desc, Some(&mut q))?;
        let q = some(q)?;
        ctx.End(&q);
        let t = std::time::Instant::now();
        let mut done = FALSE;
        while !done.as_bool() && t.elapsed() < std::time::Duration::from_secs(10) {
            let _ = ctx.GetData(&q, Some((&mut done as *mut BOOL).cast()), 4, 0);
            if !done.as_bool() {
                std::thread::yield_now();
            }
        }
    }
    Ok(())
}

/// The one-off checks: DispatchIndirect sum + UAV clear read back through a staging
/// buffer, then the per-dispatch cost. Returns the report JSON.
fn checks(dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> Result<String> {
    let cs = compute_shader(dev, &CS_SUM)?;
    let input: Vec<u8> = (0..SUM_WORDS)
        .flat_map(|i| sum_input(i).to_le_bytes())
        .collect();
    let args: Vec<u8> = SUM_ARGS.iter().flat_map(|v| v.to_le_bytes()).collect();
    let none = D3D11_RESOURCE_MISC_FLAG(0);
    let src = raw_buffer(dev, &input, D3D11_BIND_SHADER_RESOURCE, none)?;
    let dst = raw_buffer(
        dev,
        &vec![0; input.len()],
        D3D11_BIND_UNORDERED_ACCESS,
        none,
    )?;
    let args = raw_buffer(
        dev,
        &args,
        D3D11_BIND_FLAG(0),
        D3D11_RESOURCE_MISC_DRAWINDIRECT_ARGS,
    )?;
    let (srv, uav) = (
        raw_srv(dev, &src, SUM_WORDS)?,
        raw_uav(dev, &dst, SUM_WORDS)?,
    );
    let head = raw_uav(dev, &dst, CLEARED)?;
    let staging_desc = D3D11_BUFFER_DESC {
        ByteWidth: input.len() as u32,
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut staging = None;
    let aligned;
    // SAFETY: plain D3D11 calls on live objects with valid arguments; Map gives
    // ByteWidth readable bytes until Unmap.
    let words: Vec<u32> = unsafe {
        dev.CreateBuffer(&staging_desc, None, Some(&mut staging))?;
        let staging = some(staging)?;
        ctx.CSSetShader(&cs, None);
        ctx.CSSetShaderResources(0, Some(&[Some(srv.clone())]));
        bind_uav(ctx, Some(&uav));
        ctx.DispatchIndirect(&args, 0);
        bind_uav(ctx, None);
        ctx.ClearUnorderedAccessViewUint(&head, &[CLEAR_VALUE; 4]);
        ctx.CopyResource(&staging, &dst);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
        // Windows drivers return 16-byte aligned memory; apps fill it with MOVAPS
        aligned = (m.pData as usize).is_multiple_of(16);
        let bytes = std::slice::from_raw_parts(m.pData as *const u8, input.len());
        let words = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        ctx.Unmap(&staging, 0);
        words
    };
    let bad: Vec<u32> = (0..SUM_WORDS)
        .filter(|&i| words[i as usize] != sum_expected(i))
        .collect();

    // Per-dispatch cost: recording on the app thread, then through the ring, the
    // executor and the GPU until an event query completes.
    finish(dev, ctx)?;
    let t = std::time::Instant::now();
    // SAFETY: as above.
    unsafe {
        bind_uav(ctx, Some(&uav));
        for _ in 0..BENCH_DISPATCHES {
            ctx.Dispatch(SUM_ARGS[0], 1, 1);
        }
    }
    let record = t.elapsed();
    finish(dev, ctx)?;
    let total = t.elapsed();
    let per = |d: std::time::Duration| d.as_secs_f64() * 1e6 / f64::from(BENCH_DISPATCHES);
    Ok(format!(
        "{{\"sum_ok\":{},\"map_aligned16\":{aligned},\"bad_words\":{},\"first_bad\":{},\"dispatches\":{BENCH_DISPATCHES},\"record_us_per_dispatch\":{:.3},\"total_us_per_dispatch\":{:.3}}}\n",
        bad.is_empty() && aligned,
        bad.len(),
        bad.first().map_or(-1, |&i| i as i64),
        per(record),
        per(total),
    ))
}

struct Frame {
    fill: ID3D11ComputeShader,
    copy: ID3D11ComputeShader,
    fill_tex: ID3D11Texture2D,
    fill_uav: ID3D11UnorderedAccessView,
    src_srv: ID3D11ShaderResourceView,
    vb: ID3D11Buffer,
    vb_uav: ID3D11UnorderedAccessView,
    groups: (u32, u32),
    scene: Scene,
}

/// One frame: checkerboard by compute -> back buffer, vertices by compute -> the
/// triangle drawn over it (the caller presents).
fn frame(
    ctx: &ID3D11DeviceContext,
    back: &ID3D11Texture2D,
    rtv: &ID3D11RenderTargetView,
    f: &Frame,
) {
    let s = &f.scene;
    // SAFETY: plain D3D11 calls on live objects.
    unsafe {
        ctx.CSSetShader(&f.fill, None);
        bind_uav(ctx, Some(&f.fill_uav));
        ctx.Dispatch(f.groups.0, f.groups.1, 1);
        bind_uav(ctx, None);
        ctx.CopyResource(back, &f.fill_tex);
        ctx.CSSetShader(&f.copy, None);
        ctx.CSSetShaderResources(0, Some(&[Some(f.src_srv.clone())]));
        bind_uav(ctx, Some(&f.vb_uav));
        ctx.Dispatch(1, 1, 1);
        bind_uav(ctx, None);
        ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
        ctx.IASetInputLayout(&s.layout);
        ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        let vb = Some(f.vb.clone());
        ctx.IASetVertexBuffers(0, 1, Some(&vb), Some(&SCENE_STRIDE), Some(&0));
        ctx.VSSetShader(&s.vs, None);
        ctx.VSSetConstantBuffers(0, Some(&[Some(s.vs_cb.clone())]));
        ctx.PSSetShader(&s.ps, None);
        ctx.PSSetConstantBuffers(0, Some(&[Some(s.ps_cb.clone())]));
        ctx.RSSetViewports(Some(&[s.viewport]));
        ctx.Draw(3, 0);
    }
}

fn go() -> Result<i32> {
    // SAFETY: Win32 + D3D11 calls with valid arguments; handles from this process.
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let class = w!("VmmateD3d11Compute");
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
            w!("vmmate d3d11 compute"),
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
        let desc = DXGI_SWAP_CHAIN_DESC {
            BufferDesc: DXGI_MODE_DESC {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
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
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&desc),
            Some(&mut sc),
            Some(&mut dev),
            Some(&mut level),
            Some(&mut ctx),
        )?;
        let (sc, dev, ctx) = (some(sc)?, some(dev)?, some(ctx)?);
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
        let rtv = some(rtv)?;
        let mut bdesc = D3D11_TEXTURE2D_DESC::default();
        back.GetDesc(&mut bdesc);
        let (w, h) = (bdesc.Width, bdesc.Height);

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let mut fill_tex = None;
        dev.CreateTexture2D(&tex_desc, None, Some(&mut fill_tex))?;
        let fill_tex = some(fill_tex)?;
        let mut fill_uav = None;
        dev.CreateUnorderedAccessView(&fill_tex, None, Some(&mut fill_uav))?;
        let verts = scene_bytes(&SCENE_VERTICES);
        let n = (verts.len() / 4) as u32;
        let none = D3D11_RESOURCE_MISC_FLAG(0);
        let src = raw_buffer(&dev, &verts, D3D11_BIND_SHADER_RESOURCE, none)?;
        let vb_bind = D3D11_BIND_FLAG(D3D11_BIND_VERTEX_BUFFER.0 | D3D11_BIND_UNORDERED_ACCESS.0);
        let vb = raw_buffer(&dev, &vec![0; verts.len()], vb_bind, none)?;
        let f = Frame {
            fill: compute_shader(&dev, &CS_FILL)?,
            copy: compute_shader(&dev, &CS_COPY)?,
            fill_uav: some(fill_uav)?,
            fill_tex,
            src_srv: raw_srv(&dev, &src, n)?,
            vb_uav: raw_uav(&dev, &vb, n)?,
            vb,
            groups: (w.div_ceil(8), h.div_ceil(8)),
            scene: scene(&dev, w, h)?,
        };
        frame(&ctx, &back, &rtv, &f);
        let _ = std::fs::write(REPORT, checks(&dev, &ctx)?);
        let mut msg = MSG::default();
        loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(msg.wParam.0 as i32);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            frame(&ctx, &back, &rtv, &f);
            let _ = sc.Present(1, DXGI_PRESENT(0));
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
    }
}
