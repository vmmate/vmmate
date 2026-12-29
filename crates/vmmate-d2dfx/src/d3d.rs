//! The Direct3D 11 passes: one full-target quad per pass into an R16G16B16A16_FLOAT
//! intermediate covering the node's needed rect, a last copy into B8G8R8A8. All drawing
//! happens in our own ID3DDeviceContextState (swapped in and back), so neither the app's
//! nor Wine's d2d1 state changes.

use crate::abi::{Decoded, fxtrace};
use crate::cpu::blur_mid_rect;
use crate::graph::{Op, Plan, Unsupported, blur_weights, composite_factors};
use crate::pool::{Key, Pool};
use crate::rect::{Rect, invert_3x2};
use crate::shaders::{
    BLUR_CB_VEC4, Builtin, MAX_INPUTS, Slot, ps_source, slots, vs_key, vs_source,
};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D::{
    D3D_FEATURE_LEVEL_10_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_core::{HRESULT, Interface, PCSTR, s, w};

fn be<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> Unsupported + '_ {
    move |e| Unsupported::Backend(format!("{what}: {e}"))
}

// --- HLSL compilation (d3dcompiler_47, loaded on first use; device independent cache) ---

type D3DCompileFn = unsafe extern "system" fn(
    *const c_void,
    usize,
    PCSTR,
    *const c_void,
    *mut c_void,
    PCSTR,
    PCSTR,
    u32,
    u32,
    *mut *mut c_void,
    *mut *mut c_void,
) -> HRESULT;

fn d3dcompile() -> Option<D3DCompileFn> {
    static F: OnceLock<Option<usize>> = OnceLock::new();
    let p = F.get_or_init(|| {
        // SAFETY: plain library load and symbol lookup.
        unsafe {
            let h = LoadLibraryW(w!("d3dcompiler_47.dll")).ok()?;
            GetProcAddress(h, s!("D3DCompile")).map(|f| f as usize)
        }
    });
    // SAFETY: the address is D3DCompile, whose signature D3DCompileFn spells out.
    p.map(|a| unsafe { std::mem::transmute::<usize, D3DCompileFn>(a) })
}

type CompileCache = Mutex<HashMap<(String, &'static str), Vec<u8>>>;

fn compile(src: &str, target: &'static str) -> Result<Vec<u8>, Unsupported> {
    static CACHE: OnceLock<CompileCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(src.to_string(), target))
    {
        return Ok(v.clone());
    }
    let f = d3dcompile().ok_or(Unsupported::Backend("no d3dcompiler_47".into()))?;
    let tgt = format!("{target}\0");
    let (mut code, mut errs): (*mut c_void, *mut c_void) =
        (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: source and NUL-terminated strings live across the call; out pointers are locals.
    let hr = unsafe {
        f(
            src.as_ptr().cast(),
            src.len(),
            s!("vmmate-d2dfx"),
            std::ptr::null(),
            std::ptr::null_mut(),
            s!("main"),
            PCSTR(tgt.as_ptr()),
            0,
            0,
            &mut code,
            &mut errs,
        )
    };
    let blob_bytes = |p: *mut c_void| -> Option<Vec<u8>> {
        // SAFETY: an owned ID3DBlob reference from D3DCompile (or null).
        let b = unsafe { ID3DBlob::from_raw(p.as_mut()? as *mut c_void) };
        // SAFETY: the blob's buffer is GetBufferSize bytes.
        Some(
            unsafe {
                std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
            }
            .to_vec(),
        )
    };
    let err_text = blob_bytes(errs)
        .map(|v| String::from_utf8_lossy(&v).into_owned())
        .unwrap_or_default();
    let code = blob_bytes(code);
    match code {
        Some(c) if hr.is_ok() => {
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((src.to_string(), target), c.clone());
            Ok(c)
        }
        _ => Err(Unsupported::Backend(format!(
            "D3DCompile {target} {hr:?}: {err_text}"
        ))),
    }
}

// --- per-device objects ---

struct DevCache {
    state: ID3DDeviceContextState,
    rs: ID3D11RasterizerState,
    /// linear/border (transparent), linear/clamp, point/border
    samplers: [ID3D11SamplerState; 3],
    vs: HashMap<String, ID3D11VertexShader>,
    ps: HashMap<Builtin, (ID3D11PixelShader, Vec<Slot>)>,
    clear: ID3D11ShaderResourceView,
    /// Free f16 intermediates by size.
    pool: Pool<Target>,
    /// Immutable constant buffers by content (cleared when CB_CACHE are held).
    cbs: HashMap<Vec<u8>, ID3D11Buffer>,
}

const CB_CACHE: usize = 256;
/// Larger constant buffers are not kept (bounds the cache at 1 MiB of keys).
const CB_CACHE_MAX_LEN: usize = 4096;

/// Pool bounds per device: 24 targets, 192 MiB of f16 pixels.
const POOL_ITEMS: usize = 24;
const POOL_BYTES: u64 = 192 << 20;

// SAFETY: Direct3D 11 device children are free-threaded; the immediate context is used
// only while the CACHES lock is held.
unsafe impl Send for DevCache {}

fn caches() -> &'static Mutex<HashMap<usize, DevCache>> {
    static C: OnceLock<Mutex<HashMap<usize, DevCache>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn forget_device(dev: usize) {
    caches()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&dev);
}

fn sampler(
    dev: &ID3D11Device1,
    filter: D3D11_FILTER,
    addr: D3D11_TEXTURE_ADDRESS_MODE,
) -> Result<ID3D11SamplerState, Unsupported> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: filter,
        AddressU: addr,
        AddressV: addr,
        AddressW: addr,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
    };
    let mut s = None;
    // SAFETY: a valid descriptor and out pointer.
    unsafe { dev.CreateSamplerState(&desc, Some(&mut s)) }.map_err(be("sampler"))?;
    s.ok_or(Unsupported::Backend("sampler".into()))
}

/// A fresh (default) device context state at the device's feature level.
fn new_state(dev: &ID3D11Device1) -> Result<ID3DDeviceContextState, Unsupported> {
    let mut state = None;
    // SAFETY: a plain device call with a valid out pointer.
    unsafe {
        dev.CreateDeviceContextState(
            0,
            &[dev.GetFeatureLevel()],
            D3D11_SDK_VERSION,
            &ID3D11Device1::IID,
            None,
            Some(&mut state),
        )
    }
    .map_err(be("context state"))?;
    state.ok_or(Unsupported::Backend("context state".into()))
}

fn new_cache(dev: &ID3D11Device1) -> Result<DevCache, Unsupported> {
    // SAFETY: plain device calls with valid descriptors and out pointers.
    unsafe {
        let fl = dev.GetFeatureLevel();
        if fl.0 < D3D_FEATURE_LEVEL_10_0.0 {
            return Err(Unsupported::Backend(format!("feature level {:#x}", fl.0)));
        }
        let state = new_state(dev)?;
        let rd = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        };
        let mut rs = None;
        dev.CreateRasterizerState(&rd, Some(&mut rs))
            .map_err(be("rasterizer"))?;
        let td = D3D11_TEXTURE2D_DESC {
            Width: 1,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let zero = [0u8; 4];
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: zero.as_ptr().cast(),
            SysMemPitch: 4,
            SysMemSlicePitch: 4,
        };
        let mut tex = None;
        dev.CreateTexture2D(&td, Some(&init), Some(&mut tex))
            .map_err(be("clear texture"))?;
        let tex = tex.ok_or(Unsupported::Backend("clear texture".into()))?;
        let mut clear = None;
        dev.CreateShaderResourceView(&tex, None, Some(&mut clear))
            .map_err(be("clear view"))?;
        Ok(DevCache {
            state,
            rs: rs.ok_or(Unsupported::Backend("rasterizer".into()))?,
            samplers: [
                sampler(
                    dev,
                    D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    D3D11_TEXTURE_ADDRESS_BORDER,
                )?,
                sampler(
                    dev,
                    D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    D3D11_TEXTURE_ADDRESS_CLAMP,
                )?,
                sampler(
                    dev,
                    D3D11_FILTER_MIN_MAG_MIP_POINT,
                    D3D11_TEXTURE_ADDRESS_BORDER,
                )?,
            ],
            vs: HashMap::new(),
            ps: HashMap::new(),
            clear: clear.ok_or(Unsupported::Backend("clear view".into()))?,
            pool: Pool::new(POOL_ITEMS, POOL_BYTES),
            cbs: HashMap::new(),
        })
    }
}

/// A node's pixels: a view of a texture that holds image-space `rect`.
#[derive(Clone)]
struct Surface {
    srv: ID3D11ShaderResourceView,
    rect: Rect,
}

enum Ps<'a> {
    Builtin(Builtin),
    App(&'a ID3D11PixelShader, &'a [Slot]),
}

struct Pass<'a> {
    dev: &'a ID3D11Device1,
    ctx: ID3D11DeviceContext1,
    cache: &'a mut DevCache,
    /// Pool targets this render drew into; back to the pool when it ends.
    used: Vec<(Key, u64, Target)>,
}

/// A render target texture with its two views.
#[derive(Clone)]
struct Target {
    tex: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    srv: ID3D11ShaderResourceView,
}

fn new_target(dev: &ID3D11Device1, out: &Rect, format: DXGI_FORMAT) -> Result<Target, Unsupported> {
    let mut tex = None;
    // SAFETY: valid descriptor and out pointer.
    unsafe { dev.CreateTexture2D(&tex_desc(out, format), None, Some(&mut tex)) }
        .map_err(be("texture"))?;
    let tex = tex.ok_or(Unsupported::Backend("texture".into()))?;
    let (mut rtv, mut srv) = (None, None);
    // SAFETY: views of the texture just made.
    unsafe {
        dev.CreateRenderTargetView(&tex, None, Some(&mut rtv))
            .map_err(be("rtv"))?;
        dev.CreateShaderResourceView(&tex, None, Some(&mut srv))
            .map_err(be("srv"))?;
    }
    Ok(Target {
        tex,
        rtv: rtv.ok_or(Unsupported::Backend("rtv".into()))?,
        srv: srv.ok_or(Unsupported::Backend("srv".into()))?,
    })
}

fn tex_desc(r: &Rect, format: DXGI_FORMAT) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: r.width() as u32,
        Height: r.height() as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

fn floats_bytes(v: &[[f32; 4]]) -> Vec<u8> {
    v.iter()
        .flat_map(|q| q.iter().flat_map(|f| f.to_le_bytes()))
        .collect()
}

impl Pass<'_> {
    /// An immutable constant buffer holding `bytes`, shared by content: a redrawn graph asks
    /// for the same constants every frame.
    fn cbuffer(&mut self, bytes: &[u8]) -> Result<Option<ID3D11Buffer>, Unsupported> {
        if bytes.is_empty() {
            return Ok(None);
        }
        if let Some(b) = self.cache.cbs.get(bytes) {
            return Ok(Some(b.clone()));
        }
        let b = self.new_cbuffer(bytes)?;
        if let Some(b) = b.as_ref().filter(|_| bytes.len() <= CB_CACHE_MAX_LEN) {
            if self.cache.cbs.len() >= CB_CACHE {
                self.cache.cbs.clear();
            }
            self.cache.cbs.insert(bytes.to_vec(), b.clone());
        }
        Ok(b)
    }

    fn new_cbuffer(&self, bytes: &[u8]) -> Result<Option<ID3D11Buffer>, Unsupported> {
        let size = bytes.len().div_ceil(16) * 16;
        if size > 65536 {
            return Err(Unsupported::Backend("constant buffer over 64 KiB".into()));
        }
        let mut data = bytes.to_vec();
        data.resize(size, 0);
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: size as u32,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: data.as_ptr().cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut b = None;
        // SAFETY: valid descriptor, initial data of ByteWidth bytes, out pointer.
        unsafe { self.dev.CreateBuffer(&desc, Some(&init), Some(&mut b)) }
            .map_err(be("constant buffer"))?;
        Ok(b)
    }

    fn vs(&mut self, slots: &[Slot]) -> Result<ID3D11VertexShader, Unsupported> {
        let key = vs_key(slots);
        if let Some(v) = self.cache.vs.get(&key) {
            return Ok(v.clone());
        }
        let code = compile(&vs_source(slots), "vs_4_0")?;
        let mut v = None;
        // SAFETY: bytecode from D3DCompile, out pointer.
        unsafe { self.dev.CreateVertexShader(&code, None, Some(&mut v)) }
            .map_err(be("vertex shader"))?;
        let v = v.ok_or(Unsupported::Backend("vertex shader".into()))?;
        self.cache.vs.insert(key, v.clone());
        Ok(v)
    }

    fn builtin_ps(&mut self, b: Builtin) -> Result<(ID3D11PixelShader, Vec<Slot>), Unsupported> {
        if let Some(p) = self.cache.ps.get(&b) {
            return Ok(p.clone());
        }
        let code = compile(&ps_source(b), "ps_4_0")?;
        let sig = vmmate_dxbc::Container::parse(&code)
            .ok()
            .and_then(|c| c.input_signature().ok())
            .and_then(|s| slots(&s))
            .ok_or(Unsupported::Backend("builtin signature".into()))?;
        let mut p = None;
        // SAFETY: bytecode from D3DCompile, out pointer.
        unsafe { self.dev.CreatePixelShader(&code, None, Some(&mut p)) }
            .map_err(be("pixel shader"))?;
        let p = (p.ok_or(Unsupported::Backend("pixel shader".into()))?, sig);
        self.cache.ps.insert(b, p.clone());
        Ok(p)
    }

    /// One pass: `ps` over image-space `out` from `inputs`, constants `cb`.
    fn run(
        &mut self,
        ps: Ps,
        out: Rect,
        format: DXGI_FORMAT,
        inputs: &[&Surface],
        cb: &[u8],
    ) -> Result<(ID3D11Texture2D, Surface), Unsupported> {
        if out.is_empty() || inputs.len() > MAX_INPUTS {
            return Err(Unsupported::Backend("pass shape".into()));
        }
        let (shader, sig, builtin) = match ps {
            Ps::Builtin(b) => {
                let (p, s) = self.builtin_ps(b)?;
                (p, s, true)
            }
            Ps::App(p, s) => (p.clone(), s.to_vec(), false),
        };
        let vs = self.vs(&sig)?;
        let mut vc = vec![[
            out.l as f32,
            out.t as f32,
            out.width() as f32,
            out.height() as f32,
        ]];
        for i in 0..MAX_INPUTS {
            vc.push(match inputs.get(i) {
                Some(s) => [
                    s.rect.l as f32,
                    s.rect.t as f32,
                    s.rect.width().max(1) as f32,
                    s.rect.height().max(1) as f32,
                ],
                None => [0.0, 0.0, 1.0, 1.0],
            });
        }
        let vcb = self.cbuffer(&floats_bytes(&vc))?;
        let pcb = self.cbuffer(cb)?;
        // intermediates come from (and go back to) the device's pool; the final B8G8R8A8
        // texture is d2d1's to keep, so always a new one
        let pooled = format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        let key = (out.width() as u32, out.height() as u32, format.0);
        let t = match pooled.then(|| self.cache.pool.take(key)).flatten() {
            Some(t) => t,
            None => new_target(self.dev, &out, format)?,
        };
        if pooled {
            let bytes = key.0 as u64 * key.1 as u64 * 8;
            self.used.push((key, bytes, t.clone()));
        }
        // every pass covers its whole target with one quad (no blending): a reused target's
        // old pixels are all overwritten
        let Target { tex, rtv, srv } = t;
        let srvs: Vec<Option<ID3D11ShaderResourceView>> =
            inputs.iter().map(|s| Some(s.srv.clone())).collect();
        let samplers: Vec<Option<ID3D11SamplerState>> = if builtin {
            self.cache.samplers.iter().cloned().map(Some).collect()
        } else {
            (0..inputs.len().max(1))
                .map(|_| Some(self.cache.samplers[0].clone()))
                .collect()
        };
        let vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: out.width() as f32,
            Height: out.height() as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // SAFETY: immediate-context calls with objects of this device, under the cache lock.
        unsafe {
            let c = &self.ctx;
            c.IASetInputLayout(None);
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            c.VSSetShader(&vs, None);
            c.VSSetConstantBuffers(0, Some(&[vcb]));
            c.PSSetShader(&shader, None);
            c.PSSetConstantBuffers(0, Some(&[pcb]));
            if !srvs.is_empty() {
                c.PSSetShaderResources(0, Some(&srvs));
            }
            c.PSSetSamplers(0, Some(&samplers));
            c.RSSetState(&self.cache.rs);
            c.RSSetViewports(Some(&[vp]));
            c.OMSetBlendState(None, None, 0xffff_ffff);
            c.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            c.Draw(4, 0);
            // unbind, so the next pass may render into what this one read
            c.OMSetRenderTargets(None, None);
            if !srvs.is_empty() {
                let none: Vec<Option<ID3D11ShaderResourceView>> = vec![None; srvs.len()];
                c.PSSetShaderResources(0, Some(&none));
            }
        }
        Ok((tex, Surface { srv, rect: out }))
    }
}

const COPY_ALL: [f32; 4] = [-1.0e30, -1.0e30, 1.0e30, 1.0e30];

fn uv_clamp(c: &Rect, t: &Rect) -> [f32; 4] {
    let (w, h) = (t.width().max(1) as f32, t.height().max(1) as f32);
    [
        ((c.l - t.l) as f32 + 0.5) / w,
        ((c.t - t.t) as f32 + 0.5) / h,
        ((c.r - t.l) as f32 - 0.5) / w,
        ((c.b - t.t) as f32 - 0.5) / h,
    ]
}

fn eval(p: &mut Pass, d: &Decoded, plan: &Plan) -> Result<ID3D11Texture2D, Unsupported> {
    let clear = Surface {
        srv: p.cache.clear.clone(),
        rect: Rect::new(0, 0, 1, 1),
    };
    let mut done: Vec<Option<Surface>> = vec![None; d.nodes.len()];
    let f16 = DXGI_FORMAT_R16G16B16A16_FLOAT;
    for i in 0..d.nodes.len() {
        let Some(out) = plan.need[i] else { continue };
        let node = &d.nodes[i];
        let ins: Vec<Surface> = node
            .inputs
            .iter()
            .map(|o| {
                o.and_then(|j| done[j].clone())
                    .unwrap_or_else(|| clear.clone())
            })
            .collect();
        let s = match &node.op {
            Op::Bitmap { w, h } => Surface {
                srv: d.leaves[i]
                    .clone()
                    .ok_or(Unsupported::Graph("bitmap view"))?,
                rect: Rect::new(0, 0, *w as i64, *h as i64),
            },
            // drawn for exactly `out` before this render (abi::render)
            Op::Source { .. } => Surface {
                srv: d.leaves[i]
                    .clone()
                    .ok_or(Unsupported::Graph("source not drawn"))?,
                rect: out,
            },
            Op::Pixel { op } => {
                let (unpremul, premul, transfer) = op.flags();
                let mut c: Vec<[f32; 4]> = (0..5)
                    .map(|r| {
                        let mut row = [0.0; 4];
                        if r < 4 {
                            row[r] = 1.0;
                        }
                        row
                    })
                    .collect();
                c.push([
                    unpremul as u8 as f32,
                    0.0,
                    premul as u8 as f32,
                    transfer as f32,
                ]);
                p.run(
                    Ps::Builtin(Builtin::Matrix),
                    out,
                    f16,
                    &[&ins[0]],
                    &floats_bytes(&c),
                )?
                .1
            }
            Op::Flood { color } => {
                p.run(
                    Ps::Builtin(Builtin::Flood),
                    out,
                    f16,
                    &[],
                    &floats_bytes(&[*color]),
                )?
                .1
            }
            Op::Crop { rect } => {
                p.run(
                    Ps::Builtin(Builtin::Copy),
                    out,
                    f16,
                    &[&ins[0]],
                    &floats_bytes(&[*rect]),
                )?
                .1
            }
            Op::BoundsAdjust { rect } => {
                let r = [rect.l as f32, rect.t as f32, rect.r as f32, rect.b as f32];
                p.run(
                    Ps::Builtin(Builtin::Copy),
                    out,
                    f16,
                    &[&ins[0]],
                    &floats_bytes(&[r]),
                )?
                .1
            }
            Op::ColorMatrix {
                m,
                premultiplied,
                clamp,
            } => {
                let mut c: Vec<[f32; 4]> = (0..5)
                    .map(|r| [m[4 * r], m[4 * r + 1], m[4 * r + 2], m[4 * r + 3]])
                    .collect();
                let pm = *premultiplied as u8 as f32;
                c.push([pm, *clamp as u8 as f32, pm, 0.0]);
                p.run(
                    Ps::Builtin(Builtin::Matrix),
                    out,
                    f16,
                    &[&ins[0]],
                    &floats_bytes(&c),
                )?
                .1
            }
            Op::Composite { mode } => {
                let f =
                    composite_factors(*mode).ok_or(Unsupported::Effect("composite mode".into()))?;
                let cb = floats_bytes(&[f, [(*mode == 9) as u8 as f32, 0.0, 0.0, 0.0]]);
                let mut acc = ins.first().cloned().unwrap_or_else(|| clear.clone());
                if ins.len() < 2 {
                    acc = p
                        .run(
                            Ps::Builtin(Builtin::Copy),
                            out,
                            f16,
                            &[&acc],
                            &floats_bytes(&[COPY_ALL]),
                        )?
                        .1;
                }
                for src in ins.iter().skip(1) {
                    acc = p
                        .run(Ps::Builtin(Builtin::Composite), out, f16, &[&acc, src], &cb)?
                        .1;
                }
                acc
            }
            Op::GaussianBlur { sigma, hard } => {
                let ib = node.inputs[0].map_or(Rect::EMPTY, |j| plan.bounds[j]);
                let w = blur_weights(*sigma);
                let mid = blur_mid_rect(out, *sigma, *hard, ib);
                if mid.is_empty() {
                    return Err(Unsupported::Backend("empty blur".into()));
                }
                let a = &ins[0];
                let cl = uv_clamp(&ib.intersect(&a.rect), &a.rect);
                let mut c = vec![
                    [
                        1.0 / a.rect.width().max(1) as f32,
                        0.0,
                        w.len() as f32,
                        *hard as u8 as f32,
                    ],
                    cl,
                ];
                c.extend(w.iter().map(|v| [*v, 0.0, 0.0, 0.0]));
                debug_assert!(c.len() <= BLUR_CB_VEC4);
                let h = p
                    .run(
                        Ps::Builtin(Builtin::Blur),
                        mid,
                        f16,
                        &[a],
                        &floats_bytes(&c),
                    )?
                    .1;
                c[0] = [
                    0.0,
                    1.0 / mid.height() as f32,
                    w.len() as f32,
                    *hard as u8 as f32,
                ];
                c[1] = uv_clamp(&mid, &mid);
                p.run(
                    Ps::Builtin(Builtin::Blur),
                    out,
                    f16,
                    &[&h],
                    &floats_bytes(&c),
                )?
                .1
            }
            Op::Affine { m, nearest } => {
                let inv = invert_3x2(m).ok_or(Unsupported::Effect("singular affine".into()))?;
                let a = &ins[0];
                let c = [
                    [inv[0], inv[2], inv[4], 0.0],
                    [inv[1], inv[3], inv[5], 0.0],
                    [
                        a.rect.l as f32,
                        a.rect.t as f32,
                        1.0 / a.rect.width().max(1) as f32,
                        1.0 / a.rect.height().max(1) as f32,
                    ],
                    [*nearest as u8 as f32, 0.0, 0.0, 0.0],
                ];
                p.run(
                    Ps::Builtin(Builtin::Affine),
                    out,
                    f16,
                    &[a],
                    &floats_bytes(&c),
                )?
                .1
            }
            Op::Offset { dx, dy } => Surface {
                srv: ins[0].srv.clone(),
                rect: ins[0].rect.offset(*dx, *dy),
            },
            Op::Draw { draw } => {
                let r = &d.draws[*draw];
                let refs: Vec<&Surface> = ins.iter().collect();
                p.run(Ps::App(&r.ps, &r.slots), out, f16, &refs, &r.cb)?.1
            }
        };
        done[i] = Some(s);
    }
    let out = plan.need[plan.output].ok_or(Unsupported::Graph("nothing to draw"))?;
    let last = done[plan.output]
        .clone()
        .ok_or(Unsupported::Graph("output not drawn"))?;
    let (tex, _) = p.run(
        Ps::Builtin(Builtin::Copy),
        out,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        &[&last],
        &floats_bytes(&[COPY_ALL]),
    )?;
    Ok(tex)
}

pub(crate) fn render(
    dev: &ID3D11Device1,
    d: &Decoded,
    plan: &Plan,
) -> Result<ID3D11Texture2D, Unsupported> {
    let key = dev.as_raw() as usize;
    let mut caches = caches().lock().unwrap_or_else(|e| e.into_inner());
    let cache = match caches.entry(key) {
        std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
        std::collections::hash_map::Entry::Vacant(v) => {
            let c = new_cache(dev)?;
            fxtrace!("device {key:#x}: objects created");
            v.insert(c)
        }
    };
    // SAFETY: the device's immediate context.
    let ctx = unsafe { dev.GetImmediateContext1() }.map_err(be("immediate context"))?;
    let mut prev = None;
    // SAFETY: our state object was made by this device; the previous one is restored below.
    unsafe { ctx.SwapDeviceContextState(&cache.state, Some(&mut prev)) };
    let Some(prev) = prev else {
        // The context handed back no state object, so the caller's state cannot be restored
        // after drawing: do not draw, and leave a fresh default state bound rather than ours
        // (our pipeline objects must not leak into the app's or d2d1's draws).
        let fresh = new_state(dev);
        if let Ok(s) = &fresh {
            // SAFETY: a state object made by this device.
            unsafe { ctx.SwapDeviceContextState(s, None) };
        }
        fxtrace!("no previous context state (fresh state: {})", fresh.is_ok());
        return Err(Unsupported::Backend(
            "no previous device context state".into(),
        ));
    };
    let mut p = Pass {
        dev,
        ctx: ctx.clone(),
        cache,
        used: vec![],
    };
    let r = eval(&mut p, d, plan);
    // the immediate context orders the next render's writes after this one's reads
    for (k, b, t) in std::mem::take(&mut p.used) {
        p.cache.pool.put(k, b, t);
    }
    fxtrace!(
        "pool: {} free, {} KiB, {} hits, {} misses",
        p.cache.pool.len(),
        p.cache.pool.bytes() >> 10,
        p.cache.pool.hits,
        p.cache.pool.misses
    );
    // SAFETY: restores the state that was current on entry.
    unsafe { ctx.SwapDeviceContextState(&prev, None) };
    r
}
