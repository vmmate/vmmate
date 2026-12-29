//! Per-kind payloads of the object table (W3b). Raw D3D11 values, no windows-rs: descriptions are
//! vmmate-d3d's resdesc / viewdesc structs; the fields contexts mutate are W3a's types in ctx.

use vmmate_gpucmd::cmd::ShaderStage;

use crate::ctx;
use crate::recorder::Recorder;
use crate::resdesc::{Buf, Tex};
use crate::table::Handle;
use crate::viewdesc;

/// An object's payload. Its [crate::table::Kind] is in the table entry; several kinds share a
/// variant (Texture for 1D/2D/3D, View for the four views, Shader for the six stages, State for the
/// four state objects, Query for queries and predicates, Context for immediate and deferred).
pub enum Obj {
    Factory(Factory),
    Adapter(Adapter),
    Output(Output),
    SwapChain(Box<SwapChain>),
    /// The device's own entry; its state is the domain's [DeviceState].
    Device,
    Context(Box<ctx::Context>),
    CommandList(Box<ctx::List>),
    Buffer(Box<Buffer>),
    Texture(Box<Texture>),
    View(View),
    Shader(Shader),
    InputLayout(InputLayout),
    State(State),
    Query(Query),
    ContextState(ContextState),
    Fence(Fence),
    /// D9N: a native Direct3D 9 object (its kind is one of the OBJECTS9 kinds).
    D9(crate::d9dev::Obj9),
}

pub struct Buffer {
    /// The recorder's object id.
    pub id: u32,
    pub desc: Buf,
    /// CPU copy (STAGING, and what Map(READ) reads back into).
    pub shadow: Vec<u8>,
    /// Map, DynMem and pool state (W3a).
    pub ctx: ctx::ResState,
}

pub struct Texture {
    pub id: u32,
    /// dims 1, 2 or 3; 1D: height 1; 3D: array 1 and depth.
    pub desc: Tex,
    /// Row pitch of mip 0 (Map's RowPitch).
    pub pitch: u32,
    /// A swap chain buffer (DXGI's back buffer cast rules apply to its views).
    pub backbuffer: bool,
    pub shadow: Vec<u8>,
    pub ctx: ctx::ResState,
}

/// The subresources a view covers: mips [a, b), array slices [a, b), planes (1 colour or depth,
/// 2 stencil, 3 both).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sub {
    pub mips: (u32, u32),
    pub slices: (u32, u32),
    pub planes: u8,
}

pub struct View {
    pub id: u32,
    pub kind: viewdesc::Kind,
    /// The viewed resource (held: the view keeps it alive).
    pub resource: Handle,
    /// The resolved description (format, dimension, ranges).
    pub view: viewdesc::View,
    pub sub: Sub,
    pub samples: u32,
    /// The D3D11 *_VIEW_DESC words as GetDesc returns them.
    pub desc: [u32; 6],
}

pub struct Shader {
    pub id: u32,
    pub stage: ShaderStage,
    /// The shader cache key (bytecode hash).
    pub key: u64,
}

pub struct InputLayout {
    pub id: u32,
}

/// Blend, rasterizer, depth-stencil and sampler states.
pub struct State {
    pub id: u32,
    /// The D3D11 *_DESC bytes as GetDesc returns them (no pointers in these descriptions).
    pub desc: Box<[u8]>,
}

pub struct Query {
    /// D3D11_QUERY.
    pub query: u32,
    pub misc: u32,
    /// Begin/End/GetData state (W3a).
    pub ctx: ctx::QueryState,
}

pub struct ContextState {
    pub level: u32,
    /// The emulated interface's IID (zeros: the immediate context's initial state).
    pub iid: [u8; 16],
    /// The context state while this object is not the active one (W3a, SwapDeviceContextState).
    /// None: never active (activating it gives the cleared state), or active now.
    pub parked: Option<Box<ctx::deferred::Parked>>,
}

pub struct Fence {
    pub id: u32,
    pub flags: u32,
}

#[derive(Default)]
pub struct Factory {
    /// CreateDXGIFactory2's flags.
    pub flags: u32,
    /// MakeWindowAssociation's window and flags.
    pub window: u32,
    pub window_flags: u32,
}

pub struct Adapter {
    pub index: u32,
    /// The output EnumOutputs(0) handed out while it lives (weak: the output holds a count on
    /// its adapter), so EnumOutputs and GetContainingOutput return the same one, as com.rs does.
    pub output: Handle,
}

pub struct Output {
    pub adapter: Handle,
    pub index: u32,
}

pub struct SwapChain {
    pub device: Handle,
    pub factory: Handle,
    /// The host address of the factory's public count word: the swap chain holds one count on
    /// its factory (another lock domain), given back without the factory's lock (swapchain.rs).
    pub factory_count: u64,
    pub window: u32,
    /// The back buffers (Texture2D handles, held): index 0 is the back buffer, 1.. the read-only
    /// buffers of sequential swap chains; Handle(0) where none was created yet.
    pub buffers: Vec<Handle>,
    /// DXGI_SWAP_CHAIN_DESC1 as words (width, height, format, stereo, sample count, quality,
    /// usage, buffer count, scaling, swap effect, alpha mode, flags).
    pub desc: [u32; 12],
    /// DXGI_SWAP_CHAIN_FULLSCREEN_DESC as words (refresh numerator, denominator, scanline order,
    /// scaling, windowed).
    pub full: [u32; 5],
    /// SetFullscreenState's state (updated by the i686 shim after it changed the window) and its
    /// target output (a factory-domain handle, not held).
    pub fullscreen: bool,
    pub target: Handle,
    /// IDXGISwapChain1::SetBackgroundColor (DXGI_RGBA as 4 words).
    pub background: [u32; 4],
    /// IDXGISwapChain2::SetSourceSize ((0, 0): the whole buffer).
    pub source: (u32, u32),
    /// A FRAME_LATENCY_WAITABLE_OBJECT swap chain's maximum frame latency (SetMaximumFrameLatency).
    pub waitable_latency: Option<u32>,
    /// Presents recorded (GetLastPresentCount) and the vblank count at the last one.
    pub presents: u32,
    pub present_vblank: u64,
    /// Dirty rectangles presented and buffers 1.. handed out: the Presents' buffer model besides
    /// the description, kept as com.rs keeps it (present_flags::Turns).
    pub turns: vmmate_gpucmd::cmd::present_flags::Turns,
}

/// SetPrivateData values: bytes, or an interface pointer (a native face, held).
#[derive(Default)]
pub struct Private(pub Vec<([u8; 16], PrivateValue)>);

pub enum PrivateValue {
    Bytes(Box<[u8]>),
    Native(Handle),
}

/// A device's state (in its lock domain).
pub struct DeviceState {
    /// None only before the recorder is attached (tests of the table alone).
    pub recorder: Option<Recorder>,
    /// The face slab its objects live in (shared by the process's devices and factories).
    pub slab: std::sync::Arc<std::sync::Mutex<crate::slab::Slab>>,
    /// A real executor consumes the stream (retire2's shadow policy).
    pub executor: bool,
    /// SetExceptionMode's flags.
    pub exception_mode: u32,
    pub pool: Option<crate::dynpool::Pool>,
    /// D3D_FEATURE_LEVEL.
    pub level: u32,
    /// D3D11_CREATE_DEVICE_* flags.
    pub flags: u32,
    pub immediate: Handle,
    /// The device's adapter (a factory-domain handle, or Handle(0) until GetAdapter creates a
    /// hidden factory for a NULL-adapter device).
    pub adapter: Handle,
    /// The host address of the adapter's public count word: the device holds one count on its
    /// adapter across domains, given back lock-free at device destruction (dxgi::give_back).
    pub adapter_count: u64,
    /// DXGI_ERROR_DEVICE_REMOVED's reason once removed (a pad landing), else 0.
    pub removed: u32,
    /// The contexts' per-device state (W3a).
    pub ctx: ctx::DeviceCtx,
    /// State objects by description (dedupe, crate::states).
    pub states: crate::states::Cache,
    /// IDXGIDevice1::SetMaximumFrameLatency (0: the default, 3).
    pub max_latency: u32,
    /// Rev 2.9: the executor attachment this device owns (the Mac's). Last, so it drops after the
    /// recorder: its drop detaches the executor and retires the regions.
    pub gpu: Option<crate::exec::Owned>,
}

impl DeviceState {
    pub fn new(
        level: u32,
        flags: u32,
        slab: std::sync::Arc<std::sync::Mutex<crate::slab::Slab>>,
    ) -> DeviceState {
        DeviceState {
            recorder: None,
            slab,
            executor: false,
            exception_mode: 0,
            pool: None,
            level,
            flags,
            immediate: Handle(0),
            adapter: Handle(0),
            adapter_count: 0,
            removed: 0,
            ctx: ctx::DeviceCtx::default(),
            states: crate::states::Cache::default(),
            max_latency: 0,
            gpu: None,
        }
    }
}

/// A factory's state (in its lock domain).
#[derive(Default)]
pub struct FactoryState {
    /// The adapters created so far (weak: pruned of dead handles when one is added).
    pub adapters: Vec<Handle>,
    /// The face slab the factory's objects live in (None only in tests of the table alone).
    pub slab: Option<std::sync::Arc<std::sync::Mutex<crate::slab::Slab>>>,
}
