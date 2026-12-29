//! The C ABI Wine's d2d1 calls (engine lane patch "d2d1: draw effect graphs through
//! vmmate-d2dfx"); vmmate_d3d.dll exports these under the `vmmate_d2dfx_*` names. Keep in
//! step with the structs in that patch (`struct vmm_fx_*`, version [`ABI_VERSION`]).

use crate::builtin::{self, Guid};
use crate::graph::{Mapper, Node, Op, Unsupported, plan};
use crate::rect::{Rect, invert_3x2};
use crate::shaders::{MAX_INPUTS, Slot, decode_slots, encode_slots, slots};
use std::ffi::c_void;
use std::sync::OnceLock;
use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, E_POINTER, RECT, S_OK};
use windows::Win32::Graphics::Direct2D::{
    D2D1_PROPERTY_TYPE_UNKNOWN, ID2D1ColorContext, ID2D1DrawTransform, ID2D1Effect,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device1, ID3D11PixelShader, ID3D11ShaderResourceView,
};
use windows_core::{HRESULT, Interface};

pub const ABI_VERSION: u32 = 3;

pub const KIND_BITMAP: u32 = 1;
pub const KIND_BUILTIN: u32 = 2;
pub const KIND_DRAW: u32 = 3;
pub const KIND_OFFSET: u32 = 4;
pub const KIND_BOUNDS: u32 = 5;
/// ABI 3: an image d2d1 draws on request ([`FxGraph::raster`]): `object` is d2d1's (a
/// command list), `params` its bounds (l, t, r, b; i32::MIN / i32::MAX = unbounded).
pub const KIND_SOURCE: u32 = 6;

/// No input connected.
pub const NO_INPUT: u32 = u32::MAX;

/// One node (`struct vmm_fx_node`).
#[repr(C)]
pub struct FxNode {
    pub kind: u32,
    pub input_count: u32,
    /// `input_count` indices of earlier nodes (or NO_INPUT).
    pub inputs: *const u32,
    /// BUILTIN: the ID2D1Effect; DRAW: the ID2D1DrawTransform (borrowed).
    pub object: *mut c_void,
    /// BUILTIN: the effect CLSID; DRAW: the pixel shader id.
    pub id: Guid,
    /// DRAW: the ID3D11PixelShader loaded for `id` (borrowed).
    pub ps: *mut c_void,
    /// DRAW: the constant buffer set by SetPixelShaderConstantBuffer.
    pub cb: *const u8,
    pub cb_size: u32,
    /// BITMAP: an ID3D11ShaderResourceView of the bitmap (borrowed), its pixel size.
    pub srv: *mut c_void,
    pub width: u32,
    pub height: u32,
    /// OFFSET: x, y; BOUNDS: l, t, r, b.
    pub params: [i32; 4],
}

/// d2d1 draws SOURCE node `object` for image-space pixel rect `rect` (l, t, r, b) into a new
/// texture of exactly that size and returns a new reference to its view in `*srv`.
pub type RasterFn = unsafe extern "system" fn(
    ctx: *mut c_void,
    object: *mut c_void,
    rect: *const i32,
    srv: *mut *mut c_void,
) -> HRESULT;

/// The graph (`struct vmm_fx_graph`).
#[repr(C)]
pub struct FxGraph {
    pub version: u32,
    pub node_count: u32,
    pub nodes: *const FxNode,
    pub output: u32,
    /// ABI 3: draws SOURCE nodes (None: a graph with one is not drawn).
    pub raster: Option<RasterFn>,
    pub raster_ctx: *mut c_void,
}

/// Where the image lands (`struct vmm_fx_target`): `xform` maps image space to target
/// pixels (D2D1_MATRIX_3X2_F, target offset included), the target's pixel size, and the
/// DrawImage image rectangle when given.
#[repr(C)]
pub struct FxTarget {
    pub xform: [f32; 6],
    pub width: u32,
    pub height: u32,
    pub image_rect: [f32; 4],
    pub has_image_rect: u32,
}

fn env_flag(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by(env_flag("VMMATE_D2D").as_deref()))
}

pub(crate) fn trace() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_flag("VMMATE_D2D_TRACE").is_some_and(|v| v != "0"))
}

macro_rules! fxtrace {
    ($($a:tt)*) => { if $crate::abi::trace() { eprintln!("vmmate-d2dfx: {}", format!($($a)*)); } };
}
pub(crate) use fxtrace;

/// Private-data GUID under which a pixel shader keeps its input layout
/// ([`encode_slots`]): {5c2f3d1e-9a47-4b6e-8f0d-d2df0c5a1e01}. The layout lives and dies with
/// the ID3D11PixelShader, so it is per device and never outlives (or outlasts a reuse of)
/// the shader, unlike a table keyed by the D2D shader GUID.
const SLOTS_GUID: windows_core::GUID =
    windows_core::GUID::from_u128(0x5c2f3d1e_9a47_4b6e_8f0d_d2df0c5a1e01);

/// ID2D1EffectContext::LoadPixelShader created `ps` from `code` for `id`: keep the
/// shader's input layout on it.
///
/// # Safety
/// `id` points to a GUID, `ps` is a borrowed ID3D11PixelShader and `code` points to
/// `size` readable bytes (or is null with size 0).
pub unsafe fn shader_loaded(
    id: *const Guid,
    ps: *mut c_void,
    code: *const u8,
    size: u32,
) -> HRESULT {
    if id.is_null() || (code.is_null() && size != 0) {
        return E_POINTER;
    }
    // SAFETY: a borrowed pixel shader pointer or null.
    let Some(ps) = (unsafe { ID3D11PixelShader::from_raw_borrowed(&ps) }) else {
        return E_POINTER;
    };
    // SAFETY: checked non-null; the caller passes a valid GUID and `size` bytes.
    let (id, bytes) = unsafe { (*id, std::slice::from_raw_parts(code, size as usize)) };
    let layout = vmmate_dxbc::Container::parse(bytes)
        .ok()
        .and_then(|c| c.input_signature().ok())
        .and_then(|s| slots(&s));
    match layout {
        Some(l) => {
            fxtrace!("shader {id:?}: inputs {}", crate::shaders::vs_key(&l));
            let b = encode_slots(&l);
            // SAFETY: b.len() readable bytes; the shader copies them.
            match unsafe { ps.SetPrivateData(&SLOTS_GUID, b.len() as u32, Some(b.as_ptr().cast())) }
            {
                Ok(()) => S_OK,
                Err(e) => e.code(),
            }
        }
        None => {
            fxtrace!("shader {id:?}: input signature not usable");
            E_INVALIDARG
        }
    }
}

/// The input layout [`shader_loaded`] kept on `ps`.
fn shader_slots(ps: &ID3D11PixelShader) -> Option<Vec<Slot>> {
    let mut b = [0u8; 33 * 4]; // header word + up to 32 slots
    let mut n = b.len() as u32;
    // SAFETY: `n` bytes writable at `b`; the shader writes at most `n` and stores the size.
    unsafe { ps.GetPrivateData(&SLOTS_GUID, &mut n, Some(b.as_mut_ptr().cast())) }.ok()?;
    decode_slots(b.get(..n as usize)?)
}

pub(crate) struct DrawRes {
    pub transform: ID2D1DrawTransform,
    pub ps: ID3D11PixelShader,
    pub cb: Vec<u8>,
    pub slots: Vec<Slot>,
}

struct ComMapper<'a>(&'a [DrawRes]);

fn to_rect(r: &Rect) -> RECT {
    let v = r.to_i32();
    RECT {
        left: v[0],
        top: v[1],
        right: v[2],
        bottom: v[3],
    }
}

fn from_rect(r: &RECT) -> Rect {
    Rect::from_i32([r.left, r.top, r.right, r.bottom])
}

impl Mapper for ComMapper<'_> {
    fn inputs_to_output(&self, draw: usize, inputs: &[Rect]) -> Result<Rect, Unsupported> {
        let ins: Vec<RECT> = inputs.iter().map(to_rect).collect();
        let opaque = vec![RECT::default(); ins.len()];
        let (mut out, mut out_opaque) = (RECT::default(), RECT::default());
        // SAFETY: the transform is a live COM object the caller lent us; the arrays hold
        // `ins.len()` rects each and the out pointers are locals.
        unsafe {
            self.0[draw].transform.MapInputRectsToOutputRect(
                ins.as_ptr(),
                opaque.as_ptr(),
                ins.len() as u32,
                &mut out,
                &mut out_opaque,
            )
        }
        .map_err(|e| {
            fxtrace!(
                "draw {draw}: MapInputRectsToOutputRect({inputs:?}): {:#x}",
                e.code().0 as u32
            );
            Unsupported::Mapper(e.code().0)
        })?;
        Ok(from_rect(&out))
    }

    fn output_to_inputs(
        &self,
        draw: usize,
        output: Rect,
        n: usize,
    ) -> Result<Vec<Rect>, Unsupported> {
        let mut ins = vec![RECT::default(); n];
        let o = to_rect(&output);
        // SAFETY: as above; `ins` holds `n` rects for the transform to fill.
        unsafe {
            self.0[draw]
                .transform
                .MapOutputRectToInputRects(&o, &mut ins)
        }
        .map_err(|e| {
            fxtrace!(
                "draw {draw}: MapOutputRectToInputRects({output:?}, {n}): {:#x}",
                e.code().0 as u32
            );
            Unsupported::Mapper(e.code().0)
        })?;
        Ok(ins.iter().map(from_rect).collect())
    }
}

fn read_props(effect: &ID2D1Effect) -> impl Fn(u32) -> Option<Vec<u8>> + '_ {
    move |i| {
        // SAFETY: a live ID2D1Effect; the buffer is exactly the size the effect reports.
        unsafe {
            let n = effect.GetValueSize(i);
            if n == 0 {
                return None;
            }
            let mut v = vec![0u8; n as usize];
            effect
                .GetValue(i, D2D1_PROPERTY_TYPE_UNKNOWN, &mut v)
                .ok()?;
            Some(v)
        }
    }
}

pub(crate) struct Decoded {
    pub nodes: Vec<Node>,
    /// BITMAP views; SOURCE views once drawn ([`draw_sources`]).
    pub leaves: Vec<Option<ID3D11ShaderResourceView>>,
    /// SOURCE nodes: (node, d2d1's object).
    pub sources: Vec<(usize, *mut c_void)>,
    pub draws: Vec<DrawRes>,
    pub output: usize,
}

/// # Safety
/// `g` is a valid graph per the ABI with live borrowed COM pointers.
unsafe fn decode(g: &FxGraph) -> Result<Decoded, Unsupported> {
    if g.version != ABI_VERSION {
        return Err(Unsupported::Graph("ABI version"));
    }
    if g.nodes.is_null() || g.node_count == 0 || g.node_count > 4096 {
        return Err(Unsupported::Graph("node array"));
    }
    // SAFETY: the caller passes node_count nodes.
    let raw = unsafe { std::slice::from_raw_parts(g.nodes, g.node_count as usize) };
    let mut d = Decoded {
        nodes: vec![],
        leaves: vec![],
        sources: vec![],
        draws: vec![],
        output: g.output as usize,
    };
    for n in raw {
        if n.input_count as usize > MAX_INPUTS * 8 || (n.inputs.is_null() && n.input_count != 0) {
            return Err(Unsupported::Graph("inputs"));
        }
        let inputs: Vec<Option<usize>> = if n.input_count == 0 {
            vec![]
        } else {
            // SAFETY: input_count indices.
            unsafe { std::slice::from_raw_parts(n.inputs, n.input_count as usize) }
                .iter()
                .map(|&i| (i != NO_INPUT).then_some(i as usize))
                .collect()
        };
        let mut leaf = None;
        let op = match n.kind {
            KIND_BITMAP => {
                // SAFETY: a borrowed SRV pointer or null.
                let srv = unsafe { ID3D11ShaderResourceView::from_raw_borrowed(&n.srv) }
                    .ok_or(Unsupported::Graph("bitmap without a view"))?;
                leaf = Some(srv.clone());
                Op::Bitmap {
                    w: n.width,
                    h: n.height,
                }
            }
            KIND_BUILTIN => {
                // SAFETY: a borrowed ID2D1Effect pointer or null.
                let e = unsafe { ID2D1Effect::from_raw_borrowed(&n.object) }
                    .ok_or(Unsupported::Graph("effect"))?;
                if n.id == builtin::CLSID_D2D1_COLOR_MANAGEMENT {
                    // D2D1_COLORMANAGEMENT_PROP_SOURCE_COLOR_CONTEXT (0), _DESTINATION_ (2)
                    builtin::color_management(color_space(e, 0), color_space(e, 2))
                } else {
                    let props = read_props(e);
                    builtin::decode(&n.id, &props)?
                }
            }
            KIND_SOURCE => {
                if n.object.is_null() {
                    return Err(Unsupported::Graph("source without an object"));
                }
                d.sources.push((d.nodes.len(), n.object));
                Op::Source {
                    bounds: Rect::from_i32(n.params),
                }
            }
            KIND_DRAW => {
                // SAFETY: borrowed transform and shader pointers or null.
                let (t, ps) = unsafe {
                    (
                        ID2D1DrawTransform::from_raw_borrowed(&n.object),
                        ID3D11PixelShader::from_raw_borrowed(&n.ps),
                    )
                };
                let (t, ps) = (
                    t.ok_or(Unsupported::Graph("draw transform"))?,
                    ps.ok_or(Unsupported::Graph("no pixel shader"))?,
                );
                if inputs.len() > MAX_INPUTS {
                    return Err(Unsupported::Graph("more than 8 draw inputs"));
                }
                let slots = shader_slots(ps).ok_or_else(|| {
                    Unsupported::Effect(format!("shader {:?} not registered", n.id))
                })?;
                let cb = if n.cb.is_null() || n.cb_size == 0 {
                    vec![]
                } else {
                    // SAFETY: cb_size bytes.
                    unsafe { std::slice::from_raw_parts(n.cb, n.cb_size as usize) }.to_vec()
                };
                d.draws.push(DrawRes {
                    transform: t.clone(),
                    ps: ps.clone(),
                    cb,
                    slots,
                });
                Op::Draw {
                    draw: d.draws.len() - 1,
                }
            }
            KIND_OFFSET => Op::Offset {
                dx: n.params[0] as i64,
                dy: n.params[1] as i64,
            },
            KIND_BOUNDS => Op::BoundsAdjust {
                rect: Rect::from_i32(n.params),
            },
            k => {
                return Err(Unsupported::Graph(if k == 0 {
                    "kind 0"
                } else {
                    "unknown kind"
                }));
            }
        };
        d.nodes.push(Node { op, inputs });
        d.leaves.push(leaf);
    }
    Ok(d)
}

/// The D2D1_COLOR_SPACE of the colour context in property `index` of `e` (None: no context).
fn color_space(e: &ID2D1Effect, index: u32) -> Option<u32> {
    let mut raw = [0u8; size_of::<usize>()];
    // SAFETY: a live effect; the buffer is pointer-sized, as a colour-context value is.
    unsafe { e.GetValue(index, D2D1_PROPERTY_TYPE_UNKNOWN, &mut raw) }.ok()?;
    let p = usize::from_ne_bytes(raw) as *mut c_void;
    if p.is_null() {
        return None;
    }
    // SAFETY: GetValue of a colour-context property hands out a new reference (released when
    // `cc` drops).
    let cc = unsafe { ID2D1ColorContext::from_raw(p) };
    // SAFETY: a live colour context.
    Some(unsafe { cc.GetColorSpace() }.0 as u32)
}

/// Has d2d1 draw every needed SOURCE node for its planned rect (before the renderer swaps
/// any device context state: d2d1 draws with the same immediate context, and a source may
/// hold effect graphs that render through here again).
///
/// # Safety
/// `g` is the graph `d` was decoded from, its objects still live.
unsafe fn draw_sources(
    g: &FxGraph,
    d: &mut Decoded,
    need: &[Option<Rect>],
) -> Result<(), Unsupported> {
    for &(i, object) in &d.sources {
        let Some(r) = need[i] else { continue };
        let raster = g
            .raster
            .ok_or(Unsupported::Graph("source without a raster callback"))?;
        let rect = r.to_i32();
        let mut srv = std::ptr::null_mut();
        // SAFETY: d2d1's callback with its own context and object, a 4-int rect and an out
        // pointer.
        let hr = unsafe { raster(g.raster_ctx, object, rect.as_ptr(), &mut srv) };
        if hr.is_err() || srv.is_null() {
            return Err(Unsupported::Backend(format!(
                "source {i}: {:#x}",
                hr.0 as u32
            )));
        }
        // SAFETY: the callback returned a new reference to a shader resource view.
        d.leaves[i] = Some(unsafe { ID3D11ShaderResourceView::from_raw(srv) });
    }
    Ok(())
}

/// The image-space region to draw: the image rect, else the target's pixels mapped back.
pub fn request_rect(t: &FxTarget) -> Rect {
    let visible = match invert_3x2(&t.xform) {
        Some(inv) => Rect::new(0, 0, t.width as i64, t.height as i64)
            .transform_bbox(&inv)
            .inflate(1),
        None => Rect::EMPTY,
    };
    if t.has_image_rect != 0 {
        visible.intersect(&Rect::round_out(t.image_rect))
    } else {
        visible
    }
}

/// Render the graph; on S_OK `*out_tex` is a B8G8R8A8 premultiplied texture (a new
/// reference, or null when nothing is visible) holding image-space rect `*out_rect`.
///
/// # Safety
/// Pointers per the ABI: a valid graph, an ID3D11Device1, a target, two out pointers.
pub unsafe fn render(
    graph: *const FxGraph,
    device: *mut c_void,
    target: *const FxTarget,
    out_tex: *mut *mut c_void,
    out_rect: *mut [i32; 4],
) -> HRESULT {
    if graph.is_null() || target.is_null() || out_tex.is_null() || out_rect.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; valid per the caller.
    let (g, t) = unsafe { (&*graph, &*target) };
    // SAFETY: out pointers are writable.
    unsafe {
        *out_tex = std::ptr::null_mut();
        *out_rect = [0; 4];
    }
    // SAFETY: a borrowed device pointer or null.
    let Some(dev) = (unsafe { ID3D11Device1::from_raw_borrowed(&device) }) else {
        return E_POINTER;
    };
    // SAFETY: the graph's pointers are valid for this call.
    let mut d = match unsafe { decode(g) } {
        Ok(d) => d,
        Err(e) => {
            fxtrace!("unsupported graph: {e:?}");
            return E_NOTIMPL;
        }
    };
    let request = request_rect(t);
    let mapper = ComMapper(&d.draws);
    let p = match plan(&d.nodes, d.output, request, &mapper) {
        Ok(p) => p,
        Err(e) => {
            fxtrace!("plan failed: {e:?}");
            return E_NOTIMPL;
        }
    };
    let Some(rect) = p.need[p.output] else {
        fxtrace!(
            "nothing visible: request {request:?}, nodes {:?}, bounds {:?}",
            d.nodes,
            p.bounds
        );
        return S_OK;
    };
    // SAFETY: the graph's objects are live for this call.
    if let Err(e) = unsafe { draw_sources(g, &mut d, &p.need) } {
        fxtrace!("source failed: {e:?}");
        return E_NOTIMPL;
    }
    match crate::d3d::render(dev, &d, &p) {
        Ok(tex) => {
            fxtrace!("drew {} nodes into {rect:?}", d.nodes.len());
            // SAFETY: out pointers are writable; ownership of the reference moves out.
            unsafe {
                *out_tex = tex.into_raw();
                *out_rect = rect.to_i32();
            }
            S_OK
        }
        Err(e) => {
            fxtrace!("render failed: {e:?}");
            E_NOTIMPL
        }
    }
}

/// A D2D device on `device` went away: drop the per-device objects.
pub fn device_released(device: *mut c_void) {
    crate::d3d::forget_device(device as usize);
}
