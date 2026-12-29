//! The stream differential's program (docs/designs/d3d-wow64-w3a.md "Stream
//! differential"): a seeded list of ID3D11DeviceContext(1-4) calls on a fixed set of objects,
//! replayed once through today's i686 vmmate-d3d (com/w64diff_tests.rs, real COM objects under
//! wine32) and once through the native core, whose gpucmd streams must be byte-identical.
//!
//! Dependency-free (std only, no unsafe) so both sides include this file with #[path].
//!
//! The contract both replays follow:
//! - Objects: Program::objects are created in order through ID3D11Device(1) before any call
//!   (Create names the method and carries the exact i686 descriptor bytes; descriptors hold no
//!   pointers, so the same bytes serve x86_64). A creation that fails leaves the object null.
//!   Create::Slot objects start null and are filled by Arg::NewObj (command lists, previous
//!   context states).
//! - Contexts: Call::ctx 0 is the immediate context, k the k-th Create::Deferred object. Calls go
//!   through the context's ID3D11DeviceContext4 vtable at Call::slot (IUnknown's 3 and
//!   ID3D11DeviceChild's 4 slots counted), with this, then one machine word per argument.
//! - Arguments: see Arg. A resource argument is the object's own interface pointer (an
//!   ID3D11Buffer or ID3D11Texture2D is its ID3D11Resource face), an asynchronous argument the
//!   query's or predicate's pointer, a view argument the view's.
//! - After each call, left to right over the arguments: every non-null pointer an Arg::OutObjs
//!   slot received is logged (as an object index) and Released at once; an Arg::NewObj(k) slot's
//!   value replaces object k, whose previous occupant is Released.
//! - Op::WriteMapped writes its bytes at offset into the pData of the Map call just before it
//!   (the generator emits it only right after a Map), and does nothing when that Map failed or
//!   returned a null pData.
//! - Capture: setup's commands are flushed and drained before the first call (the stream's
//!   SETUP-END line), the calls' after the last one (END).

use std::fmt::Write as _;

/// Bumped whenever generation changes, so streams of different programs are never compared.
pub const VERSION: u32 = 1;

/// xorshift64* (Vigna 2016).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform in 0..n (0 for n = 0).
    pub fn below(&mut self, n: u32) -> u32 {
        (((self.next_u64() >> 32) * u64::from(n)) >> 32) as u32
    }

    /// Uniform in lo..=hi.
    pub fn range(&mut self, lo: u32, hi: u32) -> u32 {
        lo + self.below(hi - lo + 1)
    }

    pub fn chance(&mut self, pct: u32) -> bool {
        self.below(100) < pct
    }

    pub fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len() as u32) as usize]
    }

    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| (self.next_u64() >> 56) as u8).collect()
    }
}

/// What a method returns in eax.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ret {
    Void,
    Hresult,
    U32,
    F32,
}

/// One vtable row.
pub struct Method {
    pub iface: &'static str,
    pub name: &'static str,
    pub ret: Ret,
}

const fn m(iface: &'static str, name: &'static str, ret: Ret) -> Method {
    Method { iface, name, ret }
}

const DC: &str = "ID3D11DeviceContext";
const DC1: &str = "ID3D11DeviceContext1";
const DC2: &str = "ID3D11DeviceContext2";
const DC3: &str = "ID3D11DeviceContext3";
const DC4: &str = "ID3D11DeviceContext4";
use Ret::{F32 as RF, Hresult as H, U32 as RU, Void as V};

/// ID3D11DeviceContext4's vtable, slot = index (windows-rs 0.62.2's _Vtbl order).
pub const VTABLE: [Method; 149] = [
    m("IUnknown", "QueryInterface", H),
    m("IUnknown", "AddRef", RU),
    m("IUnknown", "Release", RU),
    m("ID3D11DeviceChild", "GetDevice", V),
    m("ID3D11DeviceChild", "GetPrivateData", H),
    m("ID3D11DeviceChild", "SetPrivateData", H),
    m("ID3D11DeviceChild", "SetPrivateDataInterface", H),
    m(DC, "VSSetConstantBuffers", V),
    m(DC, "PSSetShaderResources", V),
    m(DC, "PSSetShader", V),
    m(DC, "PSSetSamplers", V),
    m(DC, "VSSetShader", V),
    m(DC, "DrawIndexed", V),
    m(DC, "Draw", V),
    m(DC, "Map", H),
    m(DC, "Unmap", V),
    m(DC, "PSSetConstantBuffers", V),
    m(DC, "IASetInputLayout", V),
    m(DC, "IASetVertexBuffers", V),
    m(DC, "IASetIndexBuffer", V),
    m(DC, "DrawIndexedInstanced", V),
    m(DC, "DrawInstanced", V),
    m(DC, "GSSetConstantBuffers", V),
    m(DC, "GSSetShader", V),
    m(DC, "IASetPrimitiveTopology", V),
    m(DC, "VSSetShaderResources", V),
    m(DC, "VSSetSamplers", V),
    m(DC, "Begin", V),
    m(DC, "End", V),
    m(DC, "GetData", H),
    m(DC, "SetPredication", V),
    m(DC, "GSSetShaderResources", V),
    m(DC, "GSSetSamplers", V),
    m(DC, "OMSetRenderTargets", V),
    m(DC, "OMSetRenderTargetsAndUnorderedAccessViews", V),
    m(DC, "OMSetBlendState", V),
    m(DC, "OMSetDepthStencilState", V),
    m(DC, "SOSetTargets", V),
    m(DC, "DrawAuto", V),
    m(DC, "DrawIndexedInstancedIndirect", V),
    m(DC, "DrawInstancedIndirect", V),
    m(DC, "Dispatch", V),
    m(DC, "DispatchIndirect", V),
    m(DC, "RSSetState", V),
    m(DC, "RSSetViewports", V),
    m(DC, "RSSetScissorRects", V),
    m(DC, "CopySubresourceRegion", V),
    m(DC, "CopyResource", V),
    m(DC, "UpdateSubresource", V),
    m(DC, "CopyStructureCount", V),
    m(DC, "ClearRenderTargetView", V),
    m(DC, "ClearUnorderedAccessViewUint", V),
    m(DC, "ClearUnorderedAccessViewFloat", V),
    m(DC, "ClearDepthStencilView", V),
    m(DC, "GenerateMips", V),
    m(DC, "SetResourceMinLOD", V),
    m(DC, "GetResourceMinLOD", RF),
    m(DC, "ResolveSubresource", V),
    m(DC, "ExecuteCommandList", V),
    m(DC, "HSSetShaderResources", V),
    m(DC, "HSSetShader", V),
    m(DC, "HSSetSamplers", V),
    m(DC, "HSSetConstantBuffers", V),
    m(DC, "DSSetShaderResources", V),
    m(DC, "DSSetShader", V),
    m(DC, "DSSetSamplers", V),
    m(DC, "DSSetConstantBuffers", V),
    m(DC, "CSSetShaderResources", V),
    m(DC, "CSSetUnorderedAccessViews", V),
    m(DC, "CSSetShader", V),
    m(DC, "CSSetSamplers", V),
    m(DC, "CSSetConstantBuffers", V),
    m(DC, "VSGetConstantBuffers", V),
    m(DC, "PSGetShaderResources", V),
    m(DC, "PSGetShader", V),
    m(DC, "PSGetSamplers", V),
    m(DC, "VSGetShader", V),
    m(DC, "PSGetConstantBuffers", V),
    m(DC, "IAGetInputLayout", V),
    m(DC, "IAGetVertexBuffers", V),
    m(DC, "IAGetIndexBuffer", V),
    m(DC, "GSGetConstantBuffers", V),
    m(DC, "GSGetShader", V),
    m(DC, "IAGetPrimitiveTopology", V),
    m(DC, "VSGetShaderResources", V),
    m(DC, "VSGetSamplers", V),
    m(DC, "GetPredication", V),
    m(DC, "GSGetShaderResources", V),
    m(DC, "GSGetSamplers", V),
    m(DC, "OMGetRenderTargets", V),
    m(DC, "OMGetRenderTargetsAndUnorderedAccessViews", V),
    m(DC, "OMGetBlendState", V),
    m(DC, "OMGetDepthStencilState", V),
    m(DC, "SOGetTargets", V),
    m(DC, "RSGetState", V),
    m(DC, "RSGetViewports", V),
    m(DC, "RSGetScissorRects", V),
    m(DC, "HSGetShaderResources", V),
    m(DC, "HSGetShader", V),
    m(DC, "HSGetSamplers", V),
    m(DC, "HSGetConstantBuffers", V),
    m(DC, "DSGetShaderResources", V),
    m(DC, "DSGetShader", V),
    m(DC, "DSGetSamplers", V),
    m(DC, "DSGetConstantBuffers", V),
    m(DC, "CSGetShaderResources", V),
    m(DC, "CSGetUnorderedAccessViews", V),
    m(DC, "CSGetShader", V),
    m(DC, "CSGetSamplers", V),
    m(DC, "CSGetConstantBuffers", V),
    m(DC, "ClearState", V),
    m(DC, "Flush", V),
    m(DC, "GetType", RU),
    m(DC, "GetContextFlags", RU),
    m(DC, "FinishCommandList", H),
    m(DC1, "CopySubresourceRegion1", V),
    m(DC1, "UpdateSubresource1", V),
    m(DC1, "DiscardResource", V),
    m(DC1, "DiscardView", V),
    m(DC1, "VSSetConstantBuffers1", V),
    m(DC1, "HSSetConstantBuffers1", V),
    m(DC1, "DSSetConstantBuffers1", V),
    m(DC1, "GSSetConstantBuffers1", V),
    m(DC1, "PSSetConstantBuffers1", V),
    m(DC1, "CSSetConstantBuffers1", V),
    m(DC1, "VSGetConstantBuffers1", V),
    m(DC1, "HSGetConstantBuffers1", V),
    m(DC1, "DSGetConstantBuffers1", V),
    m(DC1, "GSGetConstantBuffers1", V),
    m(DC1, "PSGetConstantBuffers1", V),
    m(DC1, "CSGetConstantBuffers1", V),
    m(DC1, "SwapDeviceContextState", V),
    m(DC1, "ClearView", V),
    m(DC1, "DiscardView1", V),
    m(DC2, "UpdateTileMappings", H),
    m(DC2, "CopyTileMappings", H),
    m(DC2, "CopyTiles", V),
    m(DC2, "UpdateTiles", V),
    m(DC2, "ResizeTilePool", H),
    m(DC2, "TiledResourceBarrier", V),
    m(DC2, "IsAnnotationEnabled", RU),
    m(DC2, "SetMarkerInt", V),
    m(DC2, "BeginEventInt", V),
    m(DC2, "EndEvent", V),
    m(DC3, "Flush1", V),
    m(DC3, "SetHardwareProtectionState", V),
    m(DC3, "GetHardwareProtectionState", V),
    m(DC4, "Signal", H),
    m(DC4, "Wait", H),
];

/// The slot of the method named prefix + rest (e.g. "VS" + "SetShader").
pub fn slot_of(prefix: &str, rest: &str) -> u16 {
    VTABLE
        .iter()
        .position(|m| {
            m.name.len() == prefix.len() + rest.len()
                && m.name.starts_with(prefix)
                && m.name.ends_with(rest)
        })
        .unwrap_or_else(|| panic!("no method {prefix}{rest}")) as u16
}

/// One argument of a call, in the method's parameter order.
#[derive(Clone, Debug, PartialEq)]
pub enum Arg {
    /// A 32-bit value (UINT, INT, BOOL, enums), one word.
    U32(u32),
    /// A FLOAT by value.
    F32(f32),
    /// An object's interface pointer (None: null).
    Obj(Option<usize>),
    /// A pointer to an array of interface pointers.
    ObjArray(Vec<Option<usize>>),
    /// A pointer to these bytes (structs, colours, rects, offsets, upload data, strings).
    Blob(Vec<u8>),
    /// A pointer to these bytes, which the method may update (counts); logged after the call.
    InOut(Vec<u8>),
    /// A pointer to this many writable zeroed bytes; logged after the call.
    Out(u32),
    /// As Out, but the bytes are a clock (TIMESTAMP data): logged only as zero or not.
    OutClock(u32),
    /// A pointer to this many zeroed interface-pointer slots (Get*): each pointer received is
    /// logged as an object index and Released after the call.
    OutObjs(u32),
    /// A pointer to one zeroed interface-pointer slot whose value becomes object k.
    NewObj(usize),
    /// A pointer to a zeroed D3D11_MAPPED_SUBRESOURCE (12 bytes on i686, 16 on x86_64).
    OutMapped,
    /// A null pointer.
    Null,
}

pub struct Call {
    pub ctx: u8,
    pub slot: u16,
    pub args: Vec<Arg>,
}

impl Call {
    pub fn method(&self) -> &'static Method {
        &VTABLE[self.slot as usize]
    }

    /// "ID3D11DeviceContext::DrawIndexed".
    pub fn name(&self) -> String {
        let m = self.method();
        format!("{}::{}", m.iface, m.name)
    }
}

pub enum Op {
    Call(Call),
    /// Write bytes at offset into the preceding Map's pData (skipped if it failed).
    WriteMapped {
        offset: u32,
        bytes: Vec<u8>,
    },
}

/// Shader stages, in D3D10_SB_PROGRAM_TYPE order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Pixel = 0,
    Vertex = 1,
    Geometry = 2,
    Hull = 3,
    Domain = 4,
    Compute = 5,
}

/// One D3D11_INPUT_ELEMENT_DESC.
#[derive(Clone, Debug)]
#[allow(
    dead_code,
    reason = "read by the i686 replay, and by the native one once CreateInputLayout lands"
)]
pub struct Elem {
    pub semantic: &'static str,
    pub index: u32,
    pub format: u32,
    pub slot: u32,
    pub offset: u32,
    pub per_instance: bool,
    pub step: u32,
}

/// How an object is created (descriptors as the i686 struct's bytes or words).
pub enum Create {
    /// CreateBuffer: D3D11_BUFFER_DESC, and initial data (SysMemPitch 0).
    Buffer {
        desc: [u32; 6],
        init: Option<Vec<u8>>,
    },
    /// CreateTexture2D: D3D11_TEXTURE2D_DESC, no initial data.
    Texture2D { desc: [u32; 11] },
    /// CreateShaderResourceView: D3D11_SHADER_RESOURCE_VIEW_DESC (None: a null desc).
    Srv { res: usize, desc: Option<[u32; 6]> },
    /// CreateRenderTargetView: D3D11_RENDER_TARGET_VIEW_DESC.
    Rtv { res: usize, desc: Option<[u32; 5]> },
    /// CreateDepthStencilView: D3D11_DEPTH_STENCIL_VIEW_DESC.
    Dsv { res: usize, desc: Option<[u32; 6]> },
    /// CreateUnorderedAccessView: D3D11_UNORDERED_ACCESS_VIEW_DESC.
    Uav { res: usize, desc: Option<[u32; 5]> },
    /// Create<stage>Shader, no class linkage.
    Shader { stage: Stage, code: Vec<u8> },
    /// CreateInputLayout against shader object vs's bytecode.
    InputLayout { elems: Vec<Elem>, vs: usize },
    /// CreateBlendState: D3D11_BLEND_DESC (264 bytes).
    Blend(Vec<u8>),
    /// CreateRasterizerState: D3D11_RASTERIZER_DESC (40 bytes).
    Rasterizer(Vec<u8>),
    /// CreateDepthStencilState: D3D11_DEPTH_STENCIL_DESC (52 bytes).
    DepthStencil(Vec<u8>),
    /// CreateSamplerState: D3D11_SAMPLER_DESC (52 bytes).
    Sampler(Vec<u8>),
    /// CreateQuery: D3D11_QUERY_DESC.
    Query { query: u32, misc: u32 },
    /// CreatePredicate: D3D11_QUERY_DESC.
    Predicate { query: u32, misc: u32 },
    /// CreateDeferredContext(0).
    Deferred,
    /// ID3D11Device1::CreateDeviceContextState(0, [11_0], D3D11_SDK_VERSION 7, IID_ID3D11Device).
    ContextState,
    /// Null until an Arg::NewObj fills it.
    Slot,
}

impl Create {
    pub fn kind(&self) -> &'static str {
        match self {
            Create::Buffer { .. } => "Buffer",
            Create::Texture2D { .. } => "Texture2D",
            Create::Srv { .. } => "Srv",
            Create::Rtv { .. } => "Rtv",
            Create::Dsv { .. } => "Dsv",
            Create::Uav { .. } => "Uav",
            Create::Shader { .. } => "Shader",
            Create::InputLayout { .. } => "InputLayout",
            Create::Blend(_) => "Blend",
            Create::Rasterizer(_) => "Rasterizer",
            Create::DepthStencil(_) => "DepthStencil",
            Create::Sampler(_) => "Sampler",
            Create::Query { .. } => "Query",
            Create::Predicate { .. } => "Predicate",
            Create::Deferred => "Deferred",
            Create::ContextState => "ContextState",
            Create::Slot => "Slot",
        }
    }
}

pub struct Program {
    pub seed: u64,
    pub objects: Vec<Create>,
    pub ops: Vec<Op>,
}

impl Program {
    /// The object indices of the deferred contexts (ctx k is element k - 1).
    pub fn deferred(&self) -> Vec<usize> {
        (0..self.objects.len())
            .filter(|&i| matches!(self.objects[i], Create::Deferred))
            .collect()
    }

    /// A stable text form, one line per object and op (for reading a mismatch).
    pub fn render(&self) -> String {
        let mut s = format!(
            "diffprog v{VERSION} seed {} objects {} ops {}\n",
            self.seed,
            self.objects.len(),
            self.ops.len()
        );
        for (i, o) in self.objects.iter().enumerate() {
            let _ = write!(s, "obj {i} {}", o.kind());
            match o {
                Create::Buffer { desc, init } => {
                    let _ = write!(s, " {desc:?}");
                    if let Some(b) = init {
                        let _ = write!(s, " init {}", blob(b));
                    }
                }
                Create::Texture2D { desc } => {
                    let _ = write!(s, " {desc:?}");
                }
                Create::Srv { res, desc } | Create::Dsv { res, desc } => {
                    let _ = write!(s, " of {res} {desc:?}");
                }
                Create::Rtv { res, desc } | Create::Uav { res, desc } => {
                    let _ = write!(s, " of {res} {desc:?}");
                }
                Create::Shader { stage, code } => {
                    let _ = write!(s, " {stage:?} {}", blob(code));
                }
                Create::InputLayout { elems, vs } => {
                    let _ = write!(s, " vs {vs} {elems:?}");
                }
                Create::Blend(b)
                | Create::Rasterizer(b)
                | Create::DepthStencil(b)
                | Create::Sampler(b) => {
                    let _ = write!(s, " {}", blob(b));
                }
                Create::Query { query, misc } | Create::Predicate { query, misc } => {
                    let _ = write!(s, " query {query} misc {misc}");
                }
                Create::Deferred | Create::ContextState | Create::Slot => {}
            }
            s.push('\n');
        }
        for (i, op) in self.ops.iter().enumerate() {
            match op {
                Op::Call(c) => {
                    let args: Vec<String> = c.args.iter().map(arg_text).collect();
                    let _ = writeln!(
                        s,
                        "op {i} ctx {} {}#{}({})",
                        c.ctx,
                        c.name(),
                        c.slot,
                        args.join(", ")
                    );
                }
                Op::WriteMapped { offset, bytes } => {
                    let _ = writeln!(s, "op {i} write-mapped +{offset} {}", blob(bytes));
                }
            }
        }
        s
    }
}

/// FNV-1a 64 (the recorder's dump_hash).
pub fn fnv(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, x| {
        (h ^ u64::from(*x)).wrapping_mul(0x100_0000_01b3)
    })
}

fn blob(b: &[u8]) -> String {
    if b.len() > 32 {
        return format!("[{} bytes fnv {:016x}]", b.len(), fnv(b));
    }
    let mut s = String::from("[");
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s.push(']');
    s
}

fn arg_text(a: &Arg) -> String {
    let obj = |o: &Option<usize>| o.map_or("null".to_string(), |i| format!("#{i}"));
    match a {
        Arg::U32(v) => format!("{v:#x}"),
        Arg::F32(v) => format!("f{:#010x}", v.to_bits()),
        Arg::Obj(o) => obj(o),
        Arg::ObjArray(v) => format!("[{}]", v.iter().map(obj).collect::<Vec<_>>().join(" ")),
        Arg::Blob(b) => format!("blob{}", blob(b)),
        Arg::InOut(b) => format!("inout{}", blob(b)),
        Arg::Out(n) => format!("out{n}"),
        Arg::OutClock(n) => format!("outclock{n}"),
        Arg::OutObjs(n) => format!("outobjs{n}"),
        Arg::NewObj(k) => format!("new#{k}"),
        Arg::OutMapped => "outmapped".to_string(),
        Arg::Null => "NULL".to_string(),
    }
}

/// A DXBC container holding empty ISGN and OSGN chunks and a shader model 5.0 SHEX program for
/// stage with body before its ret (D3D11 creation reads only the container and the version
/// token; nothing here runs).
pub fn dxbc(stage: Stage, body: &[u32]) -> Vec<u8> {
    let mut shex = vec![((stage as u32) << 16) | 0x50, 0];
    shex.extend_from_slice(body);
    shex.push(0x0100_003e);
    shex[1] = shex.len() as u32;
    let sig = vec![0u32, 8];
    let chunks: [(&[u8; 4], Vec<u32>); 3] =
        [(b"ISGN", sig.clone()), (b"OSGN", sig), (b"SHEX", shex)];
    let header = 32 + 4 * chunks.len();
    let mut offs = Vec::new();
    let mut data = Vec::new();
    for (tag, words) in &chunks {
        offs.push((header + data.len()) as u32);
        data.extend_from_slice(*tag);
        data.extend_from_slice(&((words.len() * 4) as u32).to_le_bytes());
        data.extend(le(words));
    }
    let mut out = b"DXBC".to_vec();
    out.extend_from_slice(&[0; 16]);
    out.extend(le(&[1, (header + data.len()) as u32, chunks.len() as u32]));
    out.extend(le(&offs));
    out.extend(data);
    out
}

fn le(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn f(v: f32) -> u32 {
    v.to_bits()
}

// D3D11 constants the generator uses.
const RGBA8: u32 = 28;
const RGBA16F: u32 = 10;
const D24S8: u32 = 45;
const R32_TYPELESS: u32 = 39;
const D32F: u32 = 40;
const R32F: u32 = 41;
const R32U: u32 = 42;
const R16U: u32 = 57;
const DEFAULT: u32 = 0;
const DYNAMIC: u32 = 2;
const STAGING: u32 = 3;
const VB: u32 = 1;
const IB: u32 = 2;
const CB: u32 = 4;
const SRV: u32 = 8;
const SO: u32 = 0x10;
const RT: u32 = 0x20;
const DS: u32 = 0x40;
const UAV: u32 = 0x80;
const CPU_W: u32 = 0x10000;
const CPU_R: u32 = 0x20000;
const GEN_MIPS: u32 = 1;
const INDIRECT_ARGS: u32 = 0x10;
const RAW: u32 = 0x20;
const STRUCTURED: u32 = 0x40;
const DO_NOT_WAIT: u32 = 0x10_0000;
const DONOTFLUSH: u32 = 1;

/// What the generator knows of a resource.
#[derive(Clone, Copy)]
enum Res {
    Buf {
        bytes: u32,
        usage: u32,
        cpu: u32,
        cb: bool,
    },
    Tex {
        w: u32,
        h: u32,
        mips: u32,
        array: u32,
        bpp: u32,
        usage: u32,
        cpu: u32,
        samples: u32,
    },
}

impl Res {
    fn usage_cpu(self) -> (u32, u32) {
        match self {
            Res::Buf { usage, cpu, .. } | Res::Tex { usage, cpu, .. } => (usage, cpu),
        }
    }

    fn subresources(self) -> u32 {
        match self {
            Res::Buf { .. } => 1,
            Res::Tex { mips, array, .. } => mips * array,
        }
    }

    /// (width, height) of subresource sub (bytes for a buffer).
    fn extent(self, sub: u32) -> (u32, u32) {
        match self {
            Res::Buf { bytes, .. } => (bytes, 1),
            Res::Tex { w, h, mips, .. } => {
                let mip = sub % mips;
                ((w >> mip).max(1), (h >> mip).max(1))
            }
        }
    }

    fn bpp(self) -> u32 {
        match self {
            Res::Buf { .. } => 1,
            Res::Tex { bpp, .. } => bpp,
        }
    }
}

/// Object roles the calls draw from.
#[derive(Default)]
struct Pool {
    res: Vec<(usize, Res)>,
    vbs: Vec<usize>,
    ibs: Vec<usize>,
    cbs: Vec<usize>,
    dyn_cbs: Vec<usize>,
    so: Vec<usize>,
    indirect: Vec<usize>,
    srvs: Vec<usize>,
    mip_srvs: Vec<usize>,
    rtvs: Vec<usize>,
    dsvs: Vec<usize>,
    uavs: Vec<usize>,
    counter_uavs: Vec<usize>,
    shaders: [Vec<usize>; 6],
    layouts: Vec<usize>,
    blends: Vec<usize>,
    rasters: Vec<usize>,
    depths: Vec<usize>,
    samplers: Vec<usize>,
    queries: Vec<(usize, u32)>,
    predicates: Vec<usize>,
    lists: Vec<usize>,
    states: Vec<usize>,
    prev_state: usize,
    msaa: usize,
    resolve_dst: usize,
}

struct Gen {
    rng: Rng,
    objs: Vec<Create>,
    p: Pool,
    ops: Vec<Op>,
    deferred: u32,
    /// Open Maps: (ctx, resource, subresource).
    mapped: Vec<(u8, usize, u32)>,
}

/// The stage prefixes, indexed like Pool::shaders (D3D10_SB_PROGRAM_TYPE order).
const STAGES: [&str; 6] = ["PS", "VS", "GS", "HS", "DS", "CS"];

/// D3D11_TEXTURE2D_DESC fields the setup varies.
struct Tex2d {
    w: u32,
    h: u32,
    mips: u32,
    array: u32,
    format: u32,
    samples: u32,
    usage: u32,
    bind: u32,
    cpu: u32,
    misc: u32,
}

impl Gen {
    fn add(&mut self, c: Create) -> usize {
        self.objs.push(c);
        self.objs.len() - 1
    }

    /// A buffer of D3D11_BUFFER_DESC [bytes, usage, bind, cpu, misc, stride].
    fn buffer(&mut self, desc: [u32; 6]) -> usize {
        let [bytes, usage, bind, cpu, misc, _] = desc;
        let init = if usage != DEFAULT {
            None
        } else if misc == INDIRECT_ARGS {
            let args = [3, 1, 0, 0, 6, 2, 0, 0, 0, 1, 1, 1];
            Some(le(&args
                .iter()
                .copied()
                .cycle()
                .take(bytes as usize / 4)
                .collect::<Vec<_>>()))
        } else if bind & IB != 0 {
            Some(
                (0..bytes / 2)
                    .flat_map(|i| ((i % 64) as u16).to_le_bytes())
                    .collect(),
            )
        } else if self.rng.chance(50) {
            Some(self.rng.bytes(bytes as usize))
        } else {
            None
        };
        let i = self.add(Create::Buffer { desc, init });
        let cb = bind & CB != 0;
        self.p.res.push((
            i,
            Res::Buf {
                bytes,
                usage,
                cpu,
                cb,
            },
        ));
        i
    }

    fn texture(&mut self, t: Tex2d) -> usize {
        let i = self.add(Create::Texture2D {
            desc: [
                t.w, t.h, t.mips, t.array, t.format, t.samples, 0, t.usage, t.bind, t.cpu, t.misc,
            ],
        });
        let bpp = if t.format == RGBA16F { 8 } else { 4 };
        let (w, h, mips, array, usage, cpu, samples) =
            (t.w, t.h, t.mips, t.array, t.usage, t.cpu, t.samples);
        self.p.res.push((
            i,
            Res::Tex {
                w,
                h,
                mips,
                array,
                bpp,
                usage,
                cpu,
                samples,
            },
        ));
        i
    }

    fn setup(&mut self) {
        let vb_size = 4096 << self.rng.below(2);
        let vb = self.buffer([vb_size, DEFAULT, VB, 0, 0, 0]);
        let vb_dyn = self.buffer([16384, DYNAMIC, VB, CPU_W, 0, 0]);
        let ib = self.buffer([2048, DEFAULT, IB, 0, 0, 0]);
        let ib_dyn = self.buffer([1024, DYNAMIC, IB, CPU_W, 0, 0]);
        let cb = self.buffer([256, DEFAULT, CB, 0, 0, 0]);
        let cb_dyn = self.buffer([4096, DYNAMIC, CB, CPU_W, 0, 0]);
        let cb_dyn2 = self.buffer([1024, DYNAMIC, CB, CPU_W, 0, 0]);
        let structured = self.buffer([4096, DEFAULT, SRV | UAV, 0, STRUCTURED, 16]);
        let raw = self.buffer([4096, DEFAULT, SRV | UAV, 0, RAW, 0]);
        let indirect = self.buffer([256, DEFAULT, 0, 0, INDIRECT_ARGS, 0]);
        self.buffer([4096, STAGING, 0, CPU_R | CPU_W, 0, 0]);
        let so = self.buffer([4096, DEFAULT, SO | VB, 0, 0, 0]);
        let typed = self.buffer([1024, DEFAULT, SRV | UAV, 0, 0, 0]);
        let t = |w, mips, array, format, usage, bind, cpu, misc| Tex2d {
            w,
            h: w,
            mips,
            array,
            format,
            samples: 1,
            usage,
            bind,
            cpu,
            misc,
        };
        let rt0 = self.texture(t(64, 1, 1, RGBA8, DEFAULT, RT | SRV, 0, 0));
        let rt1 = self.texture(t(64, 4, 2, RGBA8, DEFAULT, RT | SRV | UAV, 0, GEN_MIPS));
        let depth = self.texture(t(64, 1, 1, D24S8, DEFAULT, DS, 0, 0));
        let depth32 = self.texture(t(64, 1, 1, R32_TYPELESS, DEFAULT, DS | SRV, 0, 0));
        let uavtex = self.texture(t(32, 1, 2, R32F, DEFAULT, UAV | SRV, 0, 0));
        self.texture(t(32, 2, 1, RGBA8, STAGING, 0, CPU_R | CPU_W, 0));
        let dtex = self.texture(t(32, 1, 1, RGBA8, DYNAMIC, SRV, CPU_W, 0));
        let msaa = self.texture(Tex2d {
            samples: 4,
            ..t(64, 1, 1, RGBA8, DEFAULT, RT, 0, 0)
        });
        let resolved = self.texture(t(64, 1, 1, RGBA8, DEFAULT, SRV, 0, 0));
        let f16 = self.texture(t(32, 6, 1, RGBA16F, DEFAULT, RT | SRV, 0, GEN_MIPS));
        self.p.msaa = msaa;
        self.p.resolve_dst = resolved;
        self.p.vbs = vec![vb, vb_dyn, so];
        self.p.ibs = vec![ib, ib_dyn];
        self.p.cbs = vec![cb, cb_dyn, cb_dyn2];
        self.p.dyn_cbs = vec![cb_dyn, cb_dyn2];
        self.p.so = vec![so, vb];
        self.p.indirect = vec![indirect];

        let srvs: [(usize, Option<[u32; 6]>); 12] = [
            (rt0, None),
            (rt1, None),
            (rt1, Some([RGBA8, 5, 1, 2, 1, 1])),
            (rt1, Some([RGBA8, 5, 0, 1, 0, 2])),
            (structured, Some([0, 1, 0, 256, 0, 0])),
            (raw, Some([R32_TYPELESS, 11, 0, 1024, 1, 0])),
            (depth32, Some([R32F, 4, 0, 1, 0, 0])),
            (uavtex, None),
            (dtex, None),
            (resolved, None),
            (f16, None),
            (typed, Some([R32U, 1, 0, 256, 0, 0])),
        ];
        self.p.srvs = srvs
            .into_iter()
            .map(|(res, desc)| self.add(Create::Srv { res, desc }))
            .collect();
        let s = &self.p.srvs;
        self.p.mip_srvs = vec![s[1], s[10], s[2], s[0]];
        let rtvs: [(usize, Option<[u32; 5]>); 5] = [
            (rt0, None),
            (rt1, Some([RGBA8, 5, 0, 0, 1])),
            (rt1, Some([RGBA8, 5, 1, 1, 1])),
            (msaa, None),
            (f16, Some([RGBA16F, 4, 0, 0, 0])),
        ];
        self.p.rtvs = rtvs
            .into_iter()
            .map(|(res, desc)| self.add(Create::Rtv { res, desc }))
            .collect();
        let dsvs: [(usize, Option<[u32; 6]>); 3] = [
            (depth, None),
            (depth32, Some([D32F, 3, 0, 0, 0, 0])),
            (depth32, Some([D32F, 3, 1, 0, 0, 0])),
        ];
        self.p.dsvs = dsvs
            .into_iter()
            .map(|(res, desc)| self.add(Create::Dsv { res, desc }))
            .collect();
        let uavs: [(usize, Option<[u32; 5]>); 6] = [
            (structured, Some([0, 1, 0, 256, 0])),
            (structured, Some([0, 1, 0, 256, 2])),
            (raw, Some([R32_TYPELESS, 1, 0, 1024, 1])),
            (uavtex, Some([R32F, 5, 0, 0, 2])),
            (rt1, Some([RGBA8, 5, 2, 0, 2])),
            (typed, Some([R32U, 1, 0, 256, 0])),
        ];
        self.p.uavs = uavs
            .into_iter()
            .map(|(res, desc)| self.add(Create::Uav { res, desc }))
            .collect();
        self.p.counter_uavs = vec![self.p.uavs[1], self.p.uavs[0]];

        let stages = [
            Stage::Pixel,
            Stage::Vertex,
            Stage::Geometry,
            Stage::Hull,
            Stage::Domain,
            Stage::Compute,
        ];
        for (i, st) in stages.into_iter().enumerate() {
            let body: &[u32] = if st == Stage::Compute {
                &[0x0400_009b, 8, 1, 1]
            } else {
                &[]
            };
            let a = self.add(Create::Shader {
                stage: st,
                code: dxbc(st, body),
            });
            self.p.shaders[i].push(a);
            if matches!(st, Stage::Vertex | Stage::Pixel | Stage::Compute) {
                let mut body2 = vec![0x0100_086a];
                body2.extend_from_slice(body);
                let b = self.add(Create::Shader {
                    stage: st,
                    code: dxbc(st, &body2),
                });
                self.p.shaders[i].push(b);
            }
        }
        let vs = self.p.shaders[Stage::Vertex as usize][0];
        let e = |semantic, format, slot, offset, per_instance| Elem {
            semantic,
            index: 0,
            format,
            slot,
            offset,
            per_instance,
            step: u32::from(per_instance),
        };
        let elems = vec![
            e("POSITION", 6, 0, 0, false),
            e("TEXCOORD", 16, 1, 0xffff_ffff, false),
            e("COLOR", RGBA8, 2, 0, true),
        ];
        let il = self.add(Create::InputLayout {
            elems: elems[..1].to_vec(),
            vs,
        });
        let il2 = self.add(Create::InputLayout { elems, vs });
        self.p.layouts = vec![il, il2];

        for alpha in [false, true] {
            let mut b = le(&[0, u32::from(alpha)]);
            for rt in 0..8 {
                b.extend(le(&[u32::from(alpha && rt % 2 == 0), 5, 6, 1, 2, 1, 1]));
                b.extend([0xf, 0, 0, 0]);
            }
            let i = self.add(Create::Blend(b));
            self.p.blends.push(i);
        }
        for (fill, cull, scissor) in [(3, 3, 0), (2, 1, 1)] {
            let i = self.add(Create::Rasterizer(le(&[
                fill, cull, 0, 0, 0, 0, 1, scissor, 0, 0,
            ])));
            self.p.rasters.push(i);
        }
        for stencil in [0, 1] {
            let mut b = le(&[1, 1, 2, stencil]);
            b.extend([0xff, 0xff, 0, 0]);
            b.extend(le(&[1, 1, 1 + 2 * stencil, 8, 1, 1, 1, 8]));
            let i = self.add(Create::DepthStencil(b));
            self.p.depths.push(i);
        }
        for (filter, addr, cmp) in [(0x15, 1, 1), (0x95, 3, 2), (0, 3, 1)] {
            let desc = [
                filter,
                addr,
                addr,
                addr,
                0,
                1,
                cmp,
                0,
                0,
                0,
                0,
                0,
                f(f32::MAX),
            ];
            let i = self.add(Create::Sampler(le(&desc)));
            self.p.samplers.push(i);
        }
        for query in [0, 1, 1, 2, 2, 3, 4, 6] {
            let i = self.add(Create::Query { query, misc: 0 });
            self.p.queries.push((i, query));
        }
        for query in [5, 7] {
            let i = self.add(Create::Predicate { query, misc: 0 });
            self.p.predicates.push(i);
        }
        self.deferred = 1 + self.rng.below(2);
        for _ in 0..self.deferred {
            self.add(Create::Deferred);
        }
        let st = self.add(Create::ContextState);
        self.p.states = vec![st];
        self.p.prev_state = self.add(Create::Slot);
        self.p.lists = (0..3).map(|_| self.add(Create::Slot)).collect();
    }

    fn call(&mut self, ctx: u8, slot: u16, args: Vec<Arg>) {
        self.ops.push(Op::Call(Call { ctx, slot, args }));
    }

    fn maybe(&mut self, xs: &[usize]) -> Option<usize> {
        if xs.is_empty() || self.rng.chance(10) {
            None
        } else {
            Some(self.rng.pick(xs))
        }
    }

    fn obj(&mut self, xs: &[usize]) -> Arg {
        Arg::Obj(self.maybe(xs))
    }

    /// (start, count) of a slot range below limit: mostly small and valid, sometimes past the
    /// limit or empty.
    fn range(&mut self, limit: u32) -> (u32, u32) {
        if self.rng.chance(8) {
            return match self.rng.below(5) {
                0 => (limit - 1, 3),
                1 => (limit, 1),
                2 => (0, limit + 1),
                3 => (0, 0),
                _ => (self.rng.range(limit, 300), 2),
            };
        }
        let start = self.rng.below(limit.min(5));
        let count = self.rng.range(1, (limit - start).min(4));
        (start, count)
    }

    /// An array of n objects (a few null), or now and then a NULL pointer with that count.
    fn array(&mut self, xs: &[usize], n: u32) -> Arg {
        if n > 0 && self.rng.chance(5) {
            return Arg::Null;
        }
        Arg::ObjArray((0..n.min(320)).map(|_| self.maybe(xs)).collect())
    }

    /// An out array of n interface pointers, or now and then NULL.
    fn out_objs(&mut self, n: u32) -> Arg {
        if self.rng.chance(4) {
            Arg::Null
        } else {
            Arg::OutObjs(n.min(320))
        }
    }

    fn u32s(&mut self, n: u32, f: impl Fn(&mut Rng) -> u32) -> Vec<u8> {
        let v: Vec<u32> = (0..n.min(320)).map(|_| f(&mut self.rng)).collect();
        le(&v)
    }

    fn colour(&mut self) -> Vec<u8> {
        self.u32s(4, |r| f(r.below(5) as f32 * 0.25))
    }

    fn stage_call(&mut self, ctx: u8) {
        let s = self.rng.below(6) as usize;
        let pre = STAGES[s];
        match self.rng.below(14) {
            0..=2 => {
                let (a, n) = self.range(128);
                let views = self.p.srvs.clone();
                let arr = self.array(&views, n);
                self.call(
                    ctx,
                    slot_of(pre, "SetShaderResources"),
                    vec![Arg::U32(a), Arg::U32(n), arr],
                );
            }
            3 | 4 => {
                let sh = self.p.shaders[s].clone();
                let o = self.obj(&sh);
                let n = u32::from(self.rng.chance(5));
                self.call(
                    ctx,
                    slot_of(pre, "SetShader"),
                    vec![o, Arg::Null, Arg::U32(n)],
                );
            }
            5 => {
                let (a, n) = self.range(16);
                let ss = self.p.samplers.clone();
                let arr = self.array(&ss, n);
                self.call(
                    ctx,
                    slot_of(pre, "SetSamplers"),
                    vec![Arg::U32(a), Arg::U32(n), arr],
                );
            }
            6 | 7 => {
                let (a, n) = self.range(14);
                let cbs = self.p.cbs.clone();
                let arr = self.array(&cbs, n);
                self.call(
                    ctx,
                    slot_of(pre, "SetConstantBuffers"),
                    vec![Arg::U32(a), Arg::U32(n), arr],
                );
            }
            8 => {
                let (a, n) = self.range(14);
                let cbs = self.p.dyn_cbs.clone();
                let arr = self.array(&cbs, n);
                let (first, num) = if self.rng.chance(15) {
                    (Arg::Null, Arg::Null)
                } else {
                    let first = self.u32s(n, |r| r.below(14) * 16);
                    let num = self.u32s(n, |r| r.pick(&[16, 32, 64, 4096, 15]));
                    (Arg::Blob(first), Arg::Blob(num))
                };
                let args = vec![Arg::U32(a), Arg::U32(n), arr, first, num];
                self.call(ctx, slot_of(pre, "SetConstantBuffers1"), args);
            }
            9 if s == 5 => {
                let (a, n) = self.range(8);
                let uavs = self.p.uavs.clone();
                let arr = self.array(&uavs, n);
                let counts = if self.rng.chance(50) {
                    Arg::Null
                } else {
                    Arg::Blob(self.u32s(n, |r| r.pick(&[0, 5, 0xffff_ffff])))
                };
                let args = vec![Arg::U32(a), Arg::U32(n), arr, counts];
                self.call(ctx, slot_of(pre, "SetUnorderedAccessViews"), args);
            }
            _ => self.stage_get(ctx, s),
        }
    }

    fn stage_get(&mut self, ctx: u8, s: usize) {
        let pre = STAGES[s];
        match self.rng.below(if s == 5 { 6 } else { 5 }) {
            0 => {
                let (a, n) = self.range(128);
                let o = self.out_objs(n);
                self.call(
                    ctx,
                    slot_of(pre, "GetShaderResources"),
                    vec![Arg::U32(a), Arg::U32(n), o],
                );
            }
            1 => {
                let o = self.out_objs(1);
                let (ci, num) = if self.rng.chance(50) {
                    (Arg::Null, Arg::Null)
                } else {
                    (Arg::OutObjs(2), Arg::InOut(le(&[2])))
                };
                self.call(ctx, slot_of(pre, "GetShader"), vec![o, ci, num]);
            }
            2 => {
                let (a, n) = self.range(16);
                let o = self.out_objs(n);
                self.call(
                    ctx,
                    slot_of(pre, "GetSamplers"),
                    vec![Arg::U32(a), Arg::U32(n), o],
                );
            }
            3 => {
                let (a, n) = self.range(14);
                let o = self.out_objs(n);
                self.call(
                    ctx,
                    slot_of(pre, "GetConstantBuffers"),
                    vec![Arg::U32(a), Arg::U32(n), o],
                );
            }
            4 => {
                let (a, n) = self.range(14);
                let o = self.out_objs(n);
                let (first, num) = if self.rng.chance(30) {
                    (Arg::Null, Arg::Null)
                } else {
                    (Arg::Out(4 * n.min(320)), Arg::Out(4 * n.min(320)))
                };
                let args = vec![Arg::U32(a), Arg::U32(n), o, first, num];
                self.call(ctx, slot_of(pre, "GetConstantBuffers1"), args);
            }
            _ => {
                let (a, n) = self.range(8);
                let o = self.out_objs(n);
                let args = vec![Arg::U32(a), Arg::U32(n), o];
                self.call(ctx, slot_of(pre, "GetUnorderedAccessViews"), args);
            }
        }
    }

    fn ia_call(&mut self, ctx: u8) {
        match self.rng.below(9) {
            0 => {
                let ls = self.p.layouts.clone();
                let o = self.obj(&ls);
                self.call(ctx, slot_of("", "IASetInputLayout"), vec![o]);
            }
            1..=3 => {
                let (a, n) = self.range(32);
                let vbs = self.p.vbs.clone();
                let arr = self.array(&vbs, n);
                let (strides, offsets) = if self.rng.chance(5) {
                    (Arg::Null, Arg::Null)
                } else {
                    let s = self.u32s(n, |r| r.pick(&[12, 16, 20, 32, 0]));
                    let o = self.u32s(n, |r| r.pick(&[0, 0, 64, 256, 4096]));
                    (Arg::Blob(s), Arg::Blob(o))
                };
                let args = vec![Arg::U32(a), Arg::U32(n), arr, strides, offsets];
                self.call(ctx, slot_of("", "IASetVertexBuffers"), args);
            }
            4 | 5 => {
                let ibs = self.p.ibs.clone();
                let o = self.obj(&ibs);
                let fmt = self.rng.pick(&[R16U, R16U, R32U, 0]);
                let off = self.rng.pick(&[0, 0, 128, 3]);
                self.call(
                    ctx,
                    slot_of("", "IASetIndexBuffer"),
                    vec![o, Arg::U32(fmt), Arg::U32(off)],
                );
            }
            6 => {
                let t = self.rng.pick(&[4, 4, 5, 1, 2, 3, 33, 0, 64]);
                self.call(
                    ctx,
                    slot_of("", "IASetPrimitiveTopology"),
                    vec![Arg::U32(t)],
                );
            }
            7 => match self.rng.below(3) {
                0 => {
                    let o = self.out_objs(1);
                    self.call(ctx, slot_of("", "IAGetInputLayout"), vec![o]);
                }
                1 => {
                    let (a, n) = self.range(32);
                    let o = self.out_objs(n);
                    let (s, f) = (Arg::Out(4 * n.min(320)), Arg::Out(4 * n.min(320)));
                    let args = vec![Arg::U32(a), Arg::U32(n), o, s, f];
                    self.call(ctx, slot_of("", "IAGetVertexBuffers"), args);
                }
                _ => {
                    let o = self.out_objs(1);
                    let args = vec![o, Arg::Out(4), Arg::Out(4)];
                    self.call(ctx, slot_of("", "IAGetIndexBuffer"), args);
                }
            },
            _ => self.call(
                ctx,
                slot_of("", "IAGetPrimitiveTopology"),
                vec![Arg::Out(4)],
            ),
        }
    }

    fn rs_om_call(&mut self, ctx: u8) {
        match self.rng.below(16) {
            0 => {
                let rs = self.p.rasters.clone();
                let o = self.obj(&rs);
                self.call(ctx, slot_of("", "RSSetState"), vec![o]);
            }
            1 | 2 => {
                let n = if self.rng.chance(8) {
                    self.rng.pick(&[0, 17, 40])
                } else {
                    self.rng.range(1, 3)
                };
                let vp = if self.rng.chance(5) {
                    Arg::Null
                } else {
                    let mut b = Vec::new();
                    for _ in 0..n {
                        let w = self.rng.pick(&[64.0, 32.0, 0.0, -8.0]);
                        let y = self.rng.below(8) as f32;
                        b.extend(le(&[f(0.0), f(y), f(w), f(64.0), f(0.0), f(1.0)]));
                    }
                    Arg::Blob(b)
                };
                self.call(ctx, slot_of("", "RSSetViewports"), vec![Arg::U32(n), vp]);
            }
            3 => {
                let n = if self.rng.chance(8) {
                    self.rng.pick(&[0, 17])
                } else {
                    self.rng.range(1, 2)
                };
                let rects = self.u32s(4 * n, |r| r.below(80));
                let rects = if self.rng.chance(5) {
                    Arg::Null
                } else {
                    Arg::Blob(rects)
                };
                self.call(
                    ctx,
                    slot_of("", "RSSetScissorRects"),
                    vec![Arg::U32(n), rects],
                );
            }
            4..=6 => {
                let n = if self.rng.chance(8) {
                    self.rng.pick(&[9, 0])
                } else {
                    self.rng.range(1, 2)
                };
                let rtvs = self.p.rtvs.clone();
                let arr = self.array(&rtvs, n);
                let dsvs = self.p.dsvs.clone();
                let d = self.obj(&dsvs);
                self.call(
                    ctx,
                    slot_of("", "OMSetRenderTargets"),
                    vec![Arg::U32(n), arr, d],
                );
            }
            7 => {
                let keep = self.rng.chance(15);
                let n = if keep {
                    0xffff_ffff
                } else {
                    self.rng.range(0, 2)
                };
                let rtvs = self.p.rtvs.clone();
                let arr = if keep {
                    Arg::Null
                } else {
                    self.array(&rtvs, n)
                };
                let dsvs = self.p.dsvs.clone();
                let d = self.obj(&dsvs);
                let ukeep = self.rng.chance(15);
                let (us, un) = if ukeep {
                    (0, 0xffff_ffff)
                } else {
                    (self.rng.range(n.min(2), 4), self.rng.range(0, 3))
                };
                let uavs = self.p.uavs.clone();
                let uarr = if ukeep {
                    Arg::Null
                } else {
                    self.array(&uavs, un)
                };
                let counts = if ukeep || self.rng.chance(50) {
                    Arg::Null
                } else {
                    Arg::Blob(self.u32s(un, |r| r.pick(&[0, 0xffff_ffff])))
                };
                let args = vec![
                    Arg::U32(n),
                    arr,
                    d,
                    Arg::U32(us),
                    Arg::U32(un),
                    uarr,
                    counts,
                ];
                self.call(
                    ctx,
                    slot_of("", "OMSetRenderTargetsAndUnorderedAccessViews"),
                    args,
                );
            }
            8 => {
                let bs = self.p.blends.clone();
                let o = self.obj(&bs);
                let factor = if self.rng.chance(30) {
                    Arg::Null
                } else {
                    Arg::Blob(self.colour())
                };
                let mask = self.rng.pick(&[0xffff_ffff, 0xf, 0]);
                self.call(
                    ctx,
                    slot_of("", "OMSetBlendState"),
                    vec![o, factor, Arg::U32(mask)],
                );
            }
            9 => {
                let ds = self.p.depths.clone();
                let o = self.obj(&ds);
                let r = self.rng.below(256);
                self.call(
                    ctx,
                    slot_of("", "OMSetDepthStencilState"),
                    vec![o, Arg::U32(r)],
                );
            }
            10 => {
                let n = if self.rng.chance(8) {
                    5
                } else {
                    self.rng.range(0, 2)
                };
                let so = self.p.so.clone();
                let arr = self.array(&so, n);
                let offs = if self.rng.chance(30) {
                    Arg::Null
                } else {
                    Arg::Blob(self.u32s(n, |r| r.pick(&[0, 64, 0xffff_ffff])))
                };
                self.call(
                    ctx,
                    slot_of("", "SOSetTargets"),
                    vec![Arg::U32(n), arr, offs],
                );
            }
            11 => {
                let n = self.rng.range(0, 9);
                let r = self.out_objs(n);
                let d = self.out_objs(1);
                self.call(
                    ctx,
                    slot_of("", "OMGetRenderTargets"),
                    vec![Arg::U32(n), r, d],
                );
            }
            12 => {
                let n = self.rng.range(0, 3);
                let r = self.out_objs(n);
                let d = self.out_objs(1);
                let (us, un) = (self.rng.range(0, 7), self.rng.range(0, 3));
                let u = self.out_objs(un);
                let args = vec![Arg::U32(n), r, d, Arg::U32(us), Arg::U32(un), u];
                self.call(
                    ctx,
                    slot_of("", "OMGetRenderTargetsAndUnorderedAccessViews"),
                    args,
                );
            }
            13 => {
                let o = self.out_objs(1);
                let fac = if self.rng.chance(30) {
                    Arg::Null
                } else {
                    Arg::Out(16)
                };
                self.call(
                    ctx,
                    slot_of("", "OMGetBlendState"),
                    vec![o, fac, Arg::Out(4)],
                );
                let o = self.out_objs(1);
                self.call(
                    ctx,
                    slot_of("", "OMGetDepthStencilState"),
                    vec![o, Arg::Out(4)],
                );
            }
            14 => {
                let n = self.rng.range(0, 4);
                let o = self.out_objs(n);
                self.call(ctx, slot_of("", "SOGetTargets"), vec![Arg::U32(n), o]);
                let o = self.out_objs(1);
                self.call(ctx, slot_of("", "RSGetState"), vec![o]);
            }
            _ => {
                let n = self.rng.range(0, 17);
                let out = if self.rng.chance(30) {
                    Arg::Null
                } else {
                    Arg::Out(24 * n)
                };
                self.call(
                    ctx,
                    slot_of("", "RSGetViewports"),
                    vec![Arg::InOut(le(&[n])), out],
                );
                let n = self.rng.range(0, 17);
                let out = if self.rng.chance(30) {
                    Arg::Null
                } else {
                    Arg::Out(16 * n)
                };
                self.call(
                    ctx,
                    slot_of("", "RSGetScissorRects"),
                    vec![Arg::InOut(le(&[n])), out],
                );
            }
        }
    }

    fn draw_call(&mut self, ctx: u8) {
        let r = &mut self.rng;
        let count = r.pick(&[0, 3, 6, 36, 192]);
        let (name, words) = match r.below(10) {
            0 | 1 => ("Draw", vec![count, r.below(64)]),
            2 | 3 => (
                "DrawIndexed",
                vec![count, r.below(512), r.pick(&[0, 4, 0xffff_fffc])],
            ),
            4 => ("DrawInstanced", vec![count, r.range(0, 4), 0, r.below(3)]),
            5 => (
                "DrawIndexedInstanced",
                vec![count, r.range(0, 4), r.below(64), 0, r.below(3)],
            ),
            6 => ("DrawAuto", vec![]),
            7 => ("Dispatch", vec![r.range(0, 4), r.range(1, 2), 1]),
            _ => {
                let names = [
                    "DrawInstancedIndirect",
                    "DrawIndexedInstancedIndirect",
                    "DispatchIndirect",
                ];
                let name = r.pick(&names);
                let off = r.pick(&[0, 4, 16, 20, 240, 256, 3]);
                let wrong = r.chance(8);
                let bufs = self.p.indirect.clone();
                let o = if wrong {
                    Arg::Obj(Some(self.p.vbs[0]))
                } else {
                    self.obj(&bufs)
                };
                self.call(ctx, slot_of("", name), vec![o, Arg::U32(off)]);
                return;
            }
        };
        self.call(
            ctx,
            slot_of("", name),
            words.into_iter().map(Arg::U32).collect(),
        );
    }

    fn res_info(&self, i: usize) -> Res {
        self.p
            .res
            .iter()
            .find(|(j, _)| *j == i)
            .map(|(_, r)| *r)
            .expect("a resource")
    }

    fn any_res(&mut self) -> usize {
        let i = self.rng.below(self.p.res.len() as u32) as usize;
        self.p.res[i].0
    }

    /// A D3D11_BOX inside subresource sub of r, now and then empty or past its edge.
    fn box_for(&mut self, r: Res, sub: u32) -> [u32; 6] {
        let (w, h) = r.extent(sub);
        let x = self.rng.below(w.min(16));
        let y = self.rng.below(h.min(8));
        let right = (x + self.rng.range(1, 16)).min(w);
        let bottom = (y + self.rng.range(1, 4)).min(h);
        let mut bx = [x, y, 0, right, bottom, 1];
        if self.rng.chance(6) {
            bx[3] = bx[0];
        }
        if self.rng.chance(4) {
            bx[3] = w + 8;
        }
        bx
    }

    fn copy_pairs(&self) -> Vec<(usize, usize)> {
        let bufs: Vec<usize> = self
            .p
            .res
            .iter()
            .filter(|(_, r)| matches!(r, Res::Buf { bytes: 4096, .. }))
            .map(|(i, _)| *i)
            .collect();
        let texs: Vec<usize> = self
            .p
            .res
            .iter()
            .filter(|(_, r)| {
                matches!(
                    r,
                    Res::Tex {
                        w: 64,
                        mips: 1,
                        array: 1,
                        bpp: 4,
                        samples: 1,
                        ..
                    }
                )
            })
            .map(|(i, _)| *i)
            .collect();
        let mut v = Vec::new();
        for group in [&bufs, &texs] {
            for a in group {
                for b in group {
                    v.push((*a, *b));
                }
            }
        }
        v
    }

    fn copy_call(&mut self, ctx: u8) {
        let pairs = self.copy_pairs();
        match self.rng.below(8) {
            0 | 1 => {
                let (d, s) = if self.rng.chance(10) {
                    (self.any_res(), self.any_res())
                } else {
                    self.rng.pick(&pairs)
                };
                self.call(
                    ctx,
                    slot_of("", "CopyResource"),
                    vec![Arg::Obj(Some(d)), Arg::Obj(Some(s))],
                );
            }
            2 | 3 => {
                let (d, s) = if self.rng.chance(60) {
                    self.rng.pick(&pairs)
                } else {
                    (self.any_res(), self.any_res())
                };
                let (dr, sr) = (self.res_info(d), self.res_info(s));
                let dsub = if self.rng.chance(5) {
                    99
                } else {
                    self.rng.below(dr.subresources())
                };
                let ssub = self.rng.below(sr.subresources());
                let bx = if self.rng.chance(40) {
                    Arg::Null
                } else {
                    Arg::Blob(le(&self.box_for(sr, ssub)))
                };
                let x = self.rng.pick(&[0, 4, 16, 63]);
                let y = if matches!(dr, Res::Buf { .. }) {
                    0
                } else {
                    self.rng.pick(&[0, 2, 60])
                };
                let mut args = vec![
                    Arg::Obj(Some(d)),
                    Arg::U32(dsub),
                    Arg::U32(x),
                    Arg::U32(y),
                    Arg::U32(0),
                    Arg::Obj(Some(s)),
                    Arg::U32(ssub),
                    bx,
                ];
                let name = if self.rng.chance(30) {
                    args.push(Arg::U32(self.rng.pick(&[0, 1, 2])));
                    "CopySubresourceRegion1"
                } else {
                    "CopySubresourceRegion"
                };
                self.call(ctx, slot_of("", name), args);
            }
            4..=6 => self.update_call(ctx),
            _ => {
                let dst = self.p.indirect[0];
                let uavs = self.p.counter_uavs.clone();
                let u = self.obj(&uavs);
                let off = self.rng.pick(&[0, 4, 3, 252]);
                self.call(
                    ctx,
                    slot_of("", "CopyStructureCount"),
                    vec![Arg::Obj(Some(dst)), Arg::U32(off), u],
                );
            }
        }
    }

    fn update_call(&mut self, ctx: u8) {
        let targets: Vec<usize> = self
            .p
            .res
            .iter()
            .filter(|(_, r)| {
                r.usage_cpu().0 == DEFAULT && !matches!(r, Res::Tex { samples: 4, .. })
            })
            .map(|(i, _)| *i)
            .collect();
        let d = if self.rng.chance(6) {
            self.any_res()
        } else {
            self.rng.pick(&targets)
        };
        let r = self.res_info(d);
        let sub = if self.rng.chance(4) {
            50
        } else {
            self.rng.below(r.subresources())
        };
        let cb = matches!(r, Res::Buf { cb: true, .. });
        let (bx, w, h) = if !cb && self.rng.chance(60) {
            let b = self.box_for(r, sub);
            (
                Arg::Blob(le(&b)),
                b[3].saturating_sub(b[0]),
                b[4].saturating_sub(b[1]),
            )
        } else {
            let (w, h) = r.extent(sub);
            (Arg::Null, w, h)
        };
        let pitch = (w * r.bpp()).max(4);
        let rows = h.max(1);
        let data = if self.rng.chance(3) {
            Arg::Null
        } else {
            Arg::Blob(self.rng.bytes((pitch * rows) as usize))
        };
        let mut args = vec![
            Arg::Obj(Some(d)),
            Arg::U32(sub),
            bx,
            data,
            Arg::U32(pitch),
            Arg::U32(pitch * rows),
        ];
        let name = if self.rng.chance(30) {
            args.push(Arg::U32(self.rng.pick(&[0, 1, 2])));
            "UpdateSubresource1"
        } else {
            "UpdateSubresource"
        };
        self.call(ctx, slot_of("", name), args);
    }

    fn clear_call(&mut self, ctx: u8) {
        match self.rng.below(9) {
            0 | 1 => {
                let rtvs = self.p.rtvs.clone();
                let o = self.obj(&rtvs);
                let c = self.colour();
                self.call(
                    ctx,
                    slot_of("", "ClearRenderTargetView"),
                    vec![o, Arg::Blob(c)],
                );
            }
            2 => {
                let dsvs = self.p.dsvs.clone();
                let o = self.obj(&dsvs);
                let flags = self.rng.pick(&[1, 2, 3, 0]);
                let depth = self.rng.pick(&[0.0, 0.5, 1.0, 2.0]);
                let stencil = self.rng.below(300);
                let args = vec![o, Arg::U32(flags), Arg::F32(depth), Arg::U32(stencil)];
                self.call(ctx, slot_of("", "ClearDepthStencilView"), args);
            }
            3 => {
                let uavs = self.p.uavs.clone();
                let o = self.obj(&uavs);
                let v = self.u32s(4, |r| r.below(1000));
                self.call(
                    ctx,
                    slot_of("", "ClearUnorderedAccessViewUint"),
                    vec![o, Arg::Blob(v)],
                );
            }
            4 => {
                let uavs = self.p.uavs.clone();
                let o = self.obj(&uavs);
                let c = self.colour();
                self.call(
                    ctx,
                    slot_of("", "ClearUnorderedAccessViewFloat"),
                    vec![o, Arg::Blob(c)],
                );
            }
            5 => {
                let mut views = self.p.rtvs.clone();
                views.extend(self.p.uavs.iter().copied());
                let o = self.obj(&views);
                let c = self.colour();
                let n = self.rng.range(0, 2);
                let rects = if n == 0 && self.rng.chance(50) {
                    Arg::Null
                } else {
                    Arg::Blob(self.u32s(4 * n, |r| r.below(70)))
                };
                self.call(
                    ctx,
                    slot_of("", "ClearView"),
                    vec![o, Arg::Blob(c), rects, Arg::U32(n)],
                );
            }
            6 => {
                let srvs = self.p.mip_srvs.clone();
                let o = self.obj(&srvs);
                self.call(ctx, slot_of("", "GenerateMips"), vec![o]);
            }
            7 => {
                let src = if self.rng.chance(10) {
                    self.p.resolve_dst
                } else {
                    self.p.msaa
                };
                let fmt = self.rng.pick(&[RGBA8, RGBA8, R32F]);
                let dst = Arg::Obj(Some(self.p.resolve_dst));
                let args = vec![
                    dst,
                    Arg::U32(0),
                    Arg::Obj(Some(src)),
                    Arg::U32(0),
                    Arg::U32(fmt),
                ];
                self.call(ctx, slot_of("", "ResolveSubresource"), args);
            }
            _ => self.discard_call(ctx),
        }
    }

    fn discard_call(&mut self, ctx: u8) {
        match self.rng.below(4) {
            0 => {
                let r = self.any_res();
                self.call(ctx, slot_of("", "DiscardResource"), vec![Arg::Obj(Some(r))]);
            }
            1 => {
                let mut views = self.p.rtvs.clone();
                views.extend(
                    self.p
                        .srvs
                        .iter()
                        .chain(&self.p.uavs)
                        .chain(&self.p.dsvs)
                        .copied(),
                );
                let o = self.obj(&views);
                self.call(ctx, slot_of("", "DiscardView"), vec![o]);
            }
            2 => {
                let rtvs = self.p.rtvs.clone();
                let o = self.obj(&rtvs);
                let n = self.rng.range(0, 2);
                let rects = if n == 0 {
                    Arg::Null
                } else {
                    Arg::Blob(self.u32s(4 * n, |r| r.below(70)))
                };
                self.call(
                    ctx,
                    slot_of("", "DiscardView1"),
                    vec![o, rects, Arg::U32(n)],
                );
            }
            _ => {
                let r = self.any_res();
                let lod = self.rng.pick(&[0.0, 1.0, 2.5, 100.0]);
                self.call(
                    ctx,
                    slot_of("", "SetResourceMinLOD"),
                    vec![Arg::Obj(Some(r)), Arg::F32(lod)],
                );
            }
        }
    }

    fn map_call(&mut self, ctx: u8) {
        if !self.mapped.is_empty() && self.rng.chance(50) {
            let k = self.rng.below(self.mapped.len() as u32) as usize;
            let (c, r, s) = self.mapped.remove(k);
            self.call(
                c,
                slot_of("", "Unmap"),
                vec![Arg::Obj(Some(r)), Arg::U32(s)],
            );
            return;
        }
        let mappable: Vec<usize> = self
            .p
            .res
            .iter()
            .filter(|(_, r)| r.usage_cpu().1 != 0)
            .map(|(i, _)| *i)
            .collect();
        let res = if self.rng.chance(6) {
            self.any_res()
        } else {
            self.rng.pick(&mappable)
        };
        let r = self.res_info(res);
        let (usage, cpu) = r.usage_cpu();
        let sub = if self.rng.chance(4) {
            r.subresources()
        } else {
            self.rng.below(r.subresources())
        };
        let ty = if self.rng.chance(8) {
            self.rng.range(0, 6)
        } else if usage == DYNAMIC {
            if matches!(r, Res::Buf { .. }) && self.rng.chance(40) {
                5
            } else {
                4
            }
        } else if cpu & CPU_R != 0 {
            self.rng.pick(&[1, 2, 3])
        } else {
            2
        };
        let flags = if self.rng.chance(20) { DO_NOT_WAIT } else { 0 };
        let out = if self.rng.chance(3) {
            Arg::Null
        } else {
            Arg::OutMapped
        };
        let writes = out == Arg::OutMapped && ty != 1 && cpu & CPU_W != 0 && sub < r.subresources();
        let args = vec![
            Arg::Obj(Some(res)),
            Arg::U32(sub),
            Arg::U32(ty),
            Arg::U32(flags),
            out,
        ];
        self.call(ctx, slot_of("", "Map"), args);
        if writes {
            let (w, _) = r.extent(sub);
            let room = w * r.bpp();
            for _ in 0..self.rng.range(0, 3) {
                let len = self.rng.range(1, room.min(64));
                let offset = self.rng.below(room - len + 1);
                let bytes = self.rng.bytes(len as usize);
                self.ops.push(Op::WriteMapped { offset, bytes });
            }
        }
        if self.rng.chance(75) {
            self.call(
                ctx,
                slot_of("", "Unmap"),
                vec![Arg::Obj(Some(res)), Arg::U32(sub)],
            );
        } else {
            self.mapped.push((ctx, res, sub));
        }
    }

    fn query_call(&mut self, ctx: u8) {
        let (q, kind) = self.rng.pick(&self.p.queries);
        let preds = self.p.predicates.clone();
        match self.rng.below(9) {
            0..=3 => {
                let o = if self.rng.chance(20) {
                    self.obj(&preds)
                } else {
                    Arg::Obj(Some(q))
                };
                let name = if self.rng.chance(50) { "Begin" } else { "End" };
                self.call(ctx, slot_of("", name), vec![o]);
            }
            4..=6 => {
                let size = match kind {
                    0 => 4,
                    1 | 2 => 8,
                    3 | 6 => 16,
                    _ => 88,
                };
                let flags = if self.rng.chance(40) { DONOTFLUSH } else { 0 };
                let (o, data, size) = if self.rng.chance(15) {
                    (self.obj(&preds), Arg::Out(4), 4)
                } else if self.rng.chance(10) {
                    (Arg::Obj(Some(q)), Arg::Null, 0)
                } else if self.rng.chance(6) {
                    (Arg::Obj(Some(q)), Arg::Out(size + 4), size + 4)
                } else if kind == 2 {
                    (Arg::Obj(Some(q)), Arg::OutClock(size), size)
                } else {
                    (Arg::Obj(Some(q)), Arg::Out(size), size)
                };
                self.call(
                    ctx,
                    slot_of("", "GetData"),
                    vec![o, data, Arg::U32(size), Arg::U32(flags)],
                );
            }
            7 => {
                let o = self.obj(&preds);
                let v = self.rng.below(2);
                self.call(ctx, slot_of("", "SetPredication"), vec![o, Arg::U32(v)]);
            }
            _ => {
                let o = self.out_objs(1);
                let v = if self.rng.chance(30) {
                    Arg::Null
                } else {
                    Arg::Out(4)
                };
                self.call(ctx, slot_of("", "GetPredication"), vec![o, v]);
            }
        }
    }

    fn misc_call(&mut self, ctx: u8) {
        match self.rng.below(14) {
            0 => self.call(ctx, slot_of("", "ClearState"), vec![]),
            1 | 2 => self.call(ctx, slot_of("", "Flush"), vec![]),
            3 => {
                let ty = self.rng.below(2);
                self.call(ctx, slot_of("", "Flush1"), vec![Arg::U32(ty), Arg::U32(0)]);
            }
            4 => {
                self.call(ctx, slot_of("", "GetType"), vec![]);
                self.call(ctx, slot_of("", "GetContextFlags"), vec![]);
            }
            5 => {
                let o = self.out_objs(1);
                self.call(ctx, slot_of("", "GetDevice"), vec![o]);
            }
            6 => {
                let guid = le(&[0x1234_5678, 0x9abc_def0, 0x0f1e_2d3c, 0x4b5a_6978]);
                if self.rng.chance(50) {
                    let data = self.rng.bytes(8);
                    let args = vec![Arg::Blob(guid), Arg::U32(8), Arg::Blob(data)];
                    self.call(ctx, slot_of("", "SetPrivateData"), args);
                } else {
                    let n = self.rng.pick(&[8, 4, 0]);
                    let args = vec![Arg::Blob(guid), Arg::InOut(le(&[n])), Arg::Out(8)];
                    self.call(ctx, slot_of("", "GetPrivateData"), args);
                }
            }
            7 => {
                let name: Vec<u8> = "w64diff\0"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect();
                match self.rng.below(4) {
                    0 => self.call(
                        ctx,
                        slot_of("", "SetMarkerInt"),
                        vec![Arg::Blob(name), Arg::U32(7)],
                    ),
                    1 => self.call(
                        ctx,
                        slot_of("", "BeginEventInt"),
                        vec![Arg::Blob(name), Arg::U32(3)],
                    ),
                    2 => self.call(ctx, slot_of("", "EndEvent"), vec![]),
                    _ => self.call(ctx, slot_of("", "IsAnnotationEnabled"), vec![]),
                }
            }
            8 => {
                if self.rng.chance(50) {
                    let v = self.rng.below(2);
                    self.call(
                        ctx,
                        slot_of("", "SetHardwareProtectionState"),
                        vec![Arg::U32(v)],
                    );
                } else {
                    self.call(
                        ctx,
                        slot_of("", "GetHardwareProtectionState"),
                        vec![Arg::Out(4)],
                    );
                }
            }
            9 if ctx == 0 => {
                let prev = self.p.prev_state;
                let (state, out) = if self.rng.chance(50) {
                    let s = self.p.states.clone();
                    (self.obj(&s), Arg::NewObj(prev))
                } else {
                    let out = if self.rng.chance(20) {
                        Arg::Null
                    } else {
                        Arg::NewObj(prev)
                    };
                    (Arg::Obj(Some(prev)), out)
                };
                self.call(ctx, slot_of("", "SwapDeviceContextState"), vec![state, out]);
            }
            _ => self.list_call(ctx),
        }
    }

    fn list_call(&mut self, ctx: u8) {
        let lists = self.p.lists.clone();
        let restore = self.rng.below(2);
        let l = self.rng.pick(&lists);
        if ctx == 0 || self.rng.chance(15) {
            let o = if self.rng.chance(5) {
                Arg::Obj(None)
            } else {
                Arg::Obj(Some(l))
            };
            self.call(
                ctx,
                slot_of("", "ExecuteCommandList"),
                vec![o, Arg::U32(restore)],
            );
        } else {
            let out = if self.rng.chance(4) {
                Arg::Null
            } else {
                Arg::NewObj(l)
            };
            self.call(
                ctx,
                slot_of("", "FinishCommandList"),
                vec![Arg::U32(restore), out],
            );
        }
    }

    fn op(&mut self) {
        let ctx = if self.rng.chance(25) {
            self.rng.range(1, self.deferred) as u8
        } else {
            0
        };
        match self.rng.below(100) {
            0..=21 => self.stage_call(ctx),
            22..=31 => self.ia_call(ctx),
            32..=45 => self.rs_om_call(ctx),
            46..=59 => self.draw_call(ctx),
            60..=67 => self.copy_call(ctx),
            68..=76 => self.clear_call(ctx),
            77..=84 => self.map_call(ctx),
            85..=91 => self.query_call(ctx),
            _ => self.misc_call(ctx),
        }
    }
}

/// The program of seed with at least ops operations (open Maps are closed at the end).
pub fn generate(seed: u64, ops: usize) -> Program {
    let mut g = Gen {
        rng: Rng::new(seed),
        objs: Vec::new(),
        p: Pool::default(),
        ops: Vec::new(),
        deferred: 0,
        mapped: Vec::new(),
    };
    g.setup();
    while g.ops.len() < ops {
        g.op();
    }
    for (c, r, s) in std::mem::take(&mut g.mapped) {
        g.call(
            c,
            slot_of("", "Unmap"),
            vec![Arg::Obj(Some(r)), Arg::U32(s)],
        );
    }
    Program {
        seed,
        objects: g.objs,
        ops: g.ops,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_deterministic_per_seed() {
        let a = generate(7, 4000).render();
        assert_eq!(a, generate(7, 4000).render());
        assert_ne!(a, generate(8, 4000).render());
    }

    #[test]
    fn slots_match_the_vtable() {
        assert_eq!(slot_of("", "VSSetConstantBuffers"), 7);
        assert_eq!(slot_of("", "Draw"), 13);
        assert_eq!(slot_of("", "FinishCommandList"), 114);
        assert_eq!(slot_of("", "DiscardView1"), 133);
        assert_eq!(slot_of("", "EndEvent"), 143);
        assert_eq!(slot_of("", "Wait"), 148);
        assert_eq!(slot_of("CS", "SetConstantBuffers1"), 124);
    }

    #[test]
    fn every_context_method_but_the_listed_ones_is_generated() {
        let p = generate(1, 4000);
        let mut seen = [false; 149];
        for op in &p.ops {
            if let Op::Call(c) = op {
                seen[c.slot as usize] = true;
            }
        }
        let never: Vec<&str> = VTABLE
            .iter()
            .zip(seen)
            .filter(|(_, s)| !s)
            .map(|(m, _)| m.name)
            .collect();
        let expected = [
            "QueryInterface",
            "AddRef",
            "Release",
            "SetPrivateDataInterface",
            "GetResourceMinLOD",
            "UpdateTileMappings",
            "CopyTileMappings",
            "CopyTiles",
            "UpdateTiles",
            "ResizeTilePool",
            "TiledResourceBarrier",
            "Signal",
            "Wait",
        ];
        assert_eq!(never, expected);
    }

    #[test]
    fn shaders_have_the_container_shape_d3d11_checks() {
        let c = dxbc(Stage::Hull, &[]);
        assert_eq!(&c[..4], b"DXBC");
        assert_eq!(
            u32::from_le_bytes(c[24..28].try_into().unwrap()) as usize,
            c.len()
        );
        let shex = c.windows(4).position(|w| w == b"SHEX").unwrap();
        assert_eq!(
            u32::from_le_bytes(c[shex + 8..shex + 12].try_into().unwrap()),
            0x0003_0050
        );
    }
}
