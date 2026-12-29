//! D9N §6f S1 (docs/designs/d3d9-wow64-native.md): the native Direct3D 9 device, a second family in
//! the A' provider. One lock domain per device ([DomainState::Device9]) whose lock word is
//! [d9::LOCK] in the device's d9 block (guest memory the i686 side VirtualAllocs before the probe),
//! so the S4 setter thunks and the provider share one word. The device's state is vmmate-d3d's
//! d3d9 [Core] (compiled in by #[path]) with the executor's recorder.
//!
//! Reference counts follow the D3D11 family (crate::device): one public count word per object,
//! native holds beside it, a child the app can see holds one public count on its device. The
//! implicit swap chain is held by the device (one hold, public 0, no count on the device) until a
//! GetSwapChain hands it out (S2).
//!
//! Final Release (§6f S1, rev 2 M1): a Release to 0 that destroys the device (its own, or a child's
//! last Release dropping the device's last count) destroys it natively, the arena drains its FREEs
//! into the d9 block's teardown queue, the DEVICE entry goes in last, the domain's lock word moves
//! off the block ([retire]) and the call ends with a WAKE TEARDOWN naming the block
//! ([crate::d9arena::final_teardown], after which no other thread's call names the block).
//!
//! S1 serves IUnknown, GetDevice and the private DRAIN only ([crate::d9dispatch]); the probe
//! refuses at run time until every Native and Setter row has a handler (S2).

use std::sync::{Arc, Mutex};

use vmmate_d3d_w64abi::d9;
use vmmate_d3d9::format::d3dfmt;

use crate::call::{Res, hr};
use crate::common::{guid, iface_of, read_guid};
use crate::d3d9::core::{
    Buffer9, Core, Decl9, Graveyard, Image, ImageDesc, ImageKind, Shader9, create_image, pool,
    usage,
};
use crate::d3d9::rules9::PresentParams;
use crate::d3d9::stateblock as sb;
use crate::exec::{Executor, Owned};
use crate::faces::{face_for, vtable_index};
use crate::guest::{Fault, Guest};
use crate::objects::Obj;
use crate::recorder::Recorder;
use crate::resource::{probe_out, put_out};
use crate::slab::Slab;
use crate::table::{DomainState, Faces, Guard, Handle, Kind, LockWord, Objs, Table};

/// D3DERR_INVALIDCALL.
pub const D3DERR_INVALIDCALL: u32 = 0x8876_086c;

/// D3DDEVTYPE_HAL, the only device type the probe takes.
pub const DEVTYPE_HAL: u32 = 1;

/// D3DCREATE_* (d3d9.h).
pub mod create {
    pub const FPU_PRESERVE: u32 = 0x2;
    pub const MULTITHREADED: u32 = 0x4;
    pub const PUREDEVICE: u32 = 0x10;
    pub const SOFTWARE_VERTEXPROCESSING: u32 = 0x20;
    pub const HARDWARE_VERTEXPROCESSING: u32 = 0x40;
    pub const MIXED_VERTEXPROCESSING: u32 = 0x80;
    pub const DISABLE_DRIVER_MANAGEMENT: u32 = 0x100;
    pub const ADAPTERGROUP_DEVICE: u32 = 0x200;
    pub const DISABLE_DRIVER_MANAGEMENT_EX: u32 = 0x400;
    pub const NOWINDOWCHANGES: u32 = 0x800;
    pub const DISABLE_PSGP_THREADING: u32 = 0x2000;
    pub const ENABLE_PRESENTSTATS: u32 = 0x4000;
    pub const DISABLE_PRINTSCREEN: u32 = 0x8000;
    pub const SCREENSAVER: u32 = 0x1000_0000;
}

/// The behaviour flags the probe takes: the ones com.rs new_device runs with today. It reads two
/// itself (FPU_PRESERVE for the FPU setup, NOWINDOWCHANGES through Fs9::new, both i686 work in the
/// creation shim) and accepts the rest unread; ADAPTERGROUP_DEVICE and any bit d3d9.h does not
/// define stay with the i686 device.
pub const HANDLED_FLAGS: u32 = create::FPU_PRESERVE
    | create::MULTITHREADED
    | create::PUREDEVICE
    | create::SOFTWARE_VERTEXPROCESSING
    | create::HARDWARE_VERTEXPROCESSING
    | create::MIXED_VERTEXPROCESSING
    | create::DISABLE_DRIVER_MANAGEMENT
    | create::DISABLE_DRIVER_MANAGEMENT_EX
    | create::NOWINDOWCHANGES
    | create::DISABLE_PSGP_THREADING
    | create::ENABLE_PRESENTSTATS
    | create::DISABLE_PRINTSCREEN
    | create::SCREENSAVER;

/// D3DPRESENT_PARAMETERS on i686: 14 u32 words.
pub const PP_WORDS: usize = 14;
/// Back buffers a swap chain may have (com.rs create_back_buffers).
const MAX_BACK_BUFFERS: u32 = 30;

/// D3DPRESENT_PARAMETERS from guest memory (the i686 side filled and checked them).
pub fn read_present_params(g: &impl Guest, at: u32) -> Result<[u32; PP_WORDS], Fault> {
    g.read_words::<PP_WORDS>(at)
}

/// The fields the portable rules read (rules9).
pub(crate) fn present_params(w: &[u32; PP_WORDS]) -> PresentParams {
    PresentParams {
        width: w[0],
        height: w[1],
        format: w[2],
        count: w[3],
        multisample: w[4],
        multisample_quality: w[5],
        swap_effect: w[6],
        windowed: w[8] != 0,
        auto_depth_stencil: w[9] != 0,
        auto_depth_stencil_format: w[10],
        flags: w[11],
        interval: w[13],
    }
}

/// A native D3D9 device's state (in its lock domain).
pub struct Dev9 {
    pub core: Core,
    /// None only in tests of the table alone.
    pub recorder: Option<Recorder>,
    /// CreateDeviceEx (IDirect3DDevice9Ex semantics; its QueryInterface answers the Ex IIDs).
    pub ex: bool,
    /// Guest address of the device's d9 block ([d9::BLOCK_LEN] bytes).
    pub block: u32,
    /// The i686 companion id for the block's DEVICE teardown entry.
    pub companion: u32,
    /// D3DDEVICE_CREATION_PARAMETERS: adapter, device type, focus window, behaviour flags.
    pub creation: [u32; 4],
    /// The face slab its objects live in (shared by the process's devices and factories).
    pub slab: Arc<Mutex<Slab>>,
    /// A real executor consumes the stream.
    pub executor: bool,
    /// What state blocks capture and apply besides the core's state: textures, streams, indices,
    /// declaration and shaders, each one internal hold (com.rs Bound::binds, counted privately).
    pub(crate) bound: sb::Binds<NHolds>,
    /// Bound render targets and depth stencil: an implicit surface (a back buffer, the automatic
    /// depth stencil) by an internal hold, an app surface by a public count (com.rs SurfHeld).
    pub rts: [Option<Bind9>; 4],
    pub ds: Option<Bind9>,
    /// BeginStateBlock .. EndStateBlock; its holds are internal holds.
    pub(crate) recording: Option<sb::Recording<NHolds>>,
    /// BeginScene .. EndScene.
    pub in_scene: bool,
    /// SetGPUThreadPriority's value (-7..=7).
    pub gpu_priority: i32,
    /// The implicit swap chain (one hold of the device's). Additional swap chains are objects
    /// that hold a public count on the device instead (crate::d9present), as com.rs's do.
    pub swap_chains: Vec<Handle>,
    /// Live state blocks (S2).
    pub state_blocks: Vec<Handle>,
    /// Set/Get/FreePrivateData: (object, GUID, bytes).
    pub private: Vec<(Handle, [u8; 16], Vec<u8>)>,
    /// SetPriority's values, by object (com.rs keeps_priority: only the pools that keep one).
    pub priority: Vec<(Handle, u32)>,
    /// The executor's wait handle (the wait stub's for a FENCE tail).
    pub wait_handle: u64,
    /// The thread whose Reset runs ([crate::d9reset::this_thread]; 0: none) and the nested
    /// Resets it refused, each ended by its own RESET_FAILED.
    pub reset_owner: u64,
    pub reset_nested: u32,
    /// SetGammaRamp's ramp for the implicit swap chain (GR1; only with VMMATE_GAMMA=1).
    pub gamma: Option<Box<crate::gamma::Ramp>>,
    /// The executor attachment this device owns. Last, so it drops after the recorder (as
    /// DeviceState's).
    pub gpu: Option<Owned>,
}

/// A native D3D9 object's payload ([Obj::D9]).
pub enum Obj9 {
    /// The device's own entry; its state is the domain's [Dev9].
    Device,
    SwapChain(Box<SwapChain9>),
    /// Texture9, CubeTexture9 or VolumeTexture9.
    Texture(Box<Tex9>),
    /// Surface9 or Volume9.
    Surface(Box<Surf9>),
    /// VertexBuffer9 or IndexBuffer9.
    Buffer(Arc<Buffer9>),
    /// VertexShader9 or PixelShader9.
    Shader(Arc<Shader9>),
    Decl(Arc<Decl9>),
    StateBlock(Box<StateBlock9>),
    Query(Box<Query9>),
    /// An object known only by what it keeps alive (tests of the table alone).
    Plain {
        held: Vec<Handle>,
    },
}

/// A query (com.rs Query9 without its GPU-counted occlusion and GPU timestamp slots: an occlusion
/// query answers everything visible, timestamps are CPU times).
pub struct Query9 {
    /// D3DQUERYTYPE.
    pub ty: u32,
    /// The work fence of the last Issue(END), 0 before one.
    pub fence: u64,
    /// TIMESTAMP: the time at Issue(END); TIMESTAMPFREQ: the rate; TIMESTAMPDISJOINT: 0.
    pub stamp: u64,
    /// Issue(BEGIN) .. Issue(END).
    pub begun: bool,
}

impl Query9 {
    pub fn new(ty: u32) -> Query9 {
        Query9 {
            ty,
            fence: 0,
            stamp: 0,
            begun: false,
        }
    }
}

/// A state block's contents (stateblock.rs over the native holds).
pub struct StateBlock9 {
    pub(crate) block: sb::Block<NHolds>,
}

pub struct Tex9 {
    pub img: Arc<Image>,
    /// SetPriority's value.
    pub priority: u32,
    /// SetAutoGenFilterType's value.
    pub filter: u32,
    /// The level surfaces (volumes) handed out so far, by subresource: each held by the texture,
    /// its faces counting on the texture's public count word (D3D9: a level forwards AddRef and
    /// Release to its container).
    pub subs: Vec<Option<Handle>>,
}

impl Tex9 {
    pub fn new(img: Arc<Image>) -> Tex9 {
        let filter = img
            .autogen_filter
            .load(std::sync::atomic::Ordering::Relaxed);
        Tex9 {
            img,
            priority: 0,
            filter,
            subs: Vec::new(),
        }
    }
}

pub struct Surf9 {
    pub img: Arc<Image>,
    pub sub: u32,
    /// A back buffer or the automatic depth stencil (com.rs Surface9::public): bound by an
    /// internal hold.
    pub implicit: bool,
    /// A texture level or cube face: its texture, whose count word the surface's faces share
    /// (a Release to 0 through the surface is the texture's). A back buffer: its swap chain (not
    /// counted). None: standalone (the device is the container).
    pub container: Option<Handle>,
}

impl Surf9 {
    pub fn new(img: Arc<Image>, sub: u32, implicit: bool) -> Surf9 {
        Surf9 {
            img,
            sub,
            implicit,
            container: None,
        }
    }
}

/// A hold of the device or of a state block on a bound object: its handle. The hold's count is
/// the object's [crate::table::Body::holds]; [crate::d9state] keeps the two in step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NHold(pub Handle);

impl sb::Hold for NHold {
    fn id(&self) -> usize {
        self.0.0 as usize
    }
}

/// The native device's holds (stateblock.rs's hold trait).
pub struct NHolds;

impl sb::Holds for NHolds {
    type Tex = NHold;
    type Vb = NHold;
    type Ib = NHold;
    type Decl = NHold;
    type Shader = NHold;
}

/// A bound render target or depth stencil: by a public count (an app surface) or an internal hold
/// (an implicit one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bind9 {
    pub h: Handle,
    pub public: bool,
}

/// The handle a state value holds.
pub(crate) fn val_hold(v: &sb::Val<NHolds>) -> Option<Handle> {
    use sb::Val;
    match v {
        Val::Texture(h, _)
        | Val::Stream(h, _)
        | Val::Indices(h, _)
        | Val::Decl(h, _)
        | Val::Vs(h, _)
        | Val::Ps(h, _) => h.map(|h| h.0),
        _ => None,
    }
}

/// The handles a set of bindings holds, one per hold.
pub(crate) fn binds_holds(b: &sb::Binds<NHolds>, out: &mut Vec<Handle>) {
    let one = |x: &Option<NHold>| x.map(|h| h.0);
    out.extend(b.textures.iter().filter_map(one));
    out.extend(b.streams.iter().filter_map(one));
    out.extend(
        [&b.indices, &b.decl, &b.vs, &b.ps]
            .into_iter()
            .filter_map(one),
    );
}

/// The internal holds a device keeps itself (bindings, implicit targets, the recording).
pub fn device_holds(d: &Dev9) -> Vec<Handle> {
    let mut v = Vec::new();
    binds_holds(&d.bound, &mut v);
    v.extend(
        d.rts
            .iter()
            .chain(std::iter::once(&d.ds))
            .flatten()
            .filter(|b| !b.public)
            .map(|b| b.h),
    );
    if let Some(r) = &d.recording {
        v.extend(r.states.iter().filter_map(|(_, v)| val_hold(v)));
    }
    v
}

/// The internal holds an object keeps on others (a state block's values).
pub fn obj_holds(o: &Obj9) -> Vec<Handle> {
    match o {
        Obj9::Plain { held } => held.clone(),
        Obj9::Texture(t) => t.subs.iter().flatten().copied().collect(),
        Obj9::SwapChain(s) => s.surfaces.iter().chain(&s.ds).copied().collect(),
        Obj9::StateBlock(b) => b
            .block
            .states
            .iter()
            .filter_map(|(_, v)| val_hold(v))
            .collect(),
        _ => Vec::new(),
    }
}

pub struct SwapChain9 {
    /// D3DPRESENT_PARAMETERS as the i686 side filled them (GetPresentParameters).
    pub params: [u32; PP_WORDS],
    pub buffers: Vec<Arc<Image>>,
    pub auto_ds: Option<Arc<Image>>,
    pub implicit: bool,
    /// The back buffers' surface objects (implicit, each held by the swap chain).
    pub surfaces: Vec<Handle>,
    /// The automatic depth stencil's surface object (implicit, held by the swap chain).
    pub ds: Option<Handle>,
}

/// A device's state and objects from its lock (None: not a D3D9 device, or destroyed).
pub fn parts<'g>(g: &'g mut Guard<'_>) -> Option<(&'g mut Dev9, Objs<'g>)> {
    match g.split() {
        (DomainState::Device9(d), o) => Some((d, o)),
        _ => None,
    }
}

/// The per-domain drain, run at every lock take of a D3D9 device ([crate::table::Domain::set_drain]):
/// S4's setter ring drain. Empty until S4.
pub fn drain_ring(_g: &mut Guard<'_>) {}

/// What the probe hands [create_device].
pub struct Create9 {
    pub block: u32,
    pub companion: u32,
    pub ex: bool,
    pub creation: [u32; 4],
    pub params: [u32; PP_WORDS],
    pub gpu: Option<Owned>,
}

/// A new device: its handle and its face.
#[derive(Clone, Copy, Debug)]
pub struct Created9 {
    pub device: Handle,
    pub face: u32,
    pub swap_chain: Handle,
}

/// What creation needs that can fail for want of resources, taken before the probe decides
/// NATIVE (880 row 548 L2): a failure here refuses and the app gets today's i686 device.
pub struct Prepared {
    recorder: Recorder,
    faces: Faces,
    word: LockWord,
}

impl Prepared {
    /// Give the reserved faces back (the probe refused after all).
    pub fn cancel(self, g: &impl Guest, slab: &Arc<Mutex<Slab>>) {
        slab.lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(g, &self.faces);
    }
}

/// The d9 block's lock word cleared, the recorder from exec and the device's faces reserved.
pub fn prepare(
    g: &impl Guest,
    slab: &Arc<Mutex<Slab>>,
    exec: &dyn Executor,
    block: u32,
) -> Result<Prepared, u32> {
    let lock = block.checked_add(d9::LOCK).ok_or(hr::E_INVALIDARG)?;
    g.write_u32(lock, 0).map_err(|_| hr::E_OUTOFMEMORY)?;
    // SAFETY: d9::LOCK of the device's block, which the i686 side keeps committed until the WAKE
    // TEARDOWN of the device's final Release; the word moves off it before then (retire).
    let word = unsafe { LockWord::at(g.host(lock)) }.ok_or(hr::E_INVALIDARG)?;
    let recorder = exec.recorder().ok_or(hr::E_OUTOFMEMORY)?;
    let faces = slab
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reserve(g, Kind::Device9)
        .ok_or(hr::E_OUTOFMEMORY)?;
    Ok(Prepared {
        recorder,
        faces,
        word,
    })
}

/// A device, its Core and its implicit swap chain, faces in slab, recorder from exec. Nothing is
/// left behind on an error (the domain is dead and its word moved off the block).
pub fn create_device(
    t: &'static Table,
    g: &impl Guest,
    slab: &Arc<Mutex<Slab>>,
    exec: &dyn Executor,
    a: Create9,
) -> Result<Created9, u32> {
    let p = prepare(g, slab, exec, a.block)?;
    create_prepared(t, g, slab, exec, p, a)
}

/// [create_device] from what [prepare] took.
pub fn create_prepared(
    t: &'static Table,
    g: &impl Guest,
    slab: &Arc<Mutex<Slab>>,
    exec: &dyn Executor,
    p: Prepared,
    a: Create9,
) -> Result<Created9, u32> {
    let pp = present_params(&a.params);
    let Prepared {
        recorder,
        faces,
        word,
    } = p;
    let st = Dev9 {
        core: Core::new(
            Arc::new(Graveyard::default()),
            pp.width,
            pp.height,
            pp.auto_depth_stencil,
        ),
        recorder: Some(recorder),
        ex: a.ex,
        block: a.block,
        companion: a.companion,
        creation: a.creation,
        slab: slab.clone(),
        executor: exec.real(),
        bound: sb::Binds::default(),
        rts: [None; 4],
        ds: None,
        recording: None,
        in_scene: false,
        gpu_priority: 0,
        swap_chains: Vec::new(),
        state_blocks: Vec::new(),
        private: Vec::new(),
        priority: Vec::new(),
        wait_handle: exec.wait_handle(),
        reset_owner: 0,
        reset_nested: 0,
        gamma: None,
        gpu: a.gpu,
    };
    let Some((h, mut guard)) = t.create_domain(
        word,
        Kind::Device9,
        DomainState::Device9(Box::new(st)),
        Obj::D9(Obj9::Device),
        faces,
    ) else {
        slab.lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(g, &faces);
        return Err(hr::E_OUTOFMEMORY);
    };
    guard.domain().set_drain(drain_ring);
    let fail = |guard: &mut Guard<'_>, e: u32| {
        destroy_device(g, guard);
        retire(g, guard, slab);
        crate::d9arena::forget_block(a.block);
        e
    };
    if slab
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .write(g, &faces, Kind::Device9, h, 1)
        .is_err()
    {
        return Err(fail(&mut guard, hr::E_OUTOFMEMORY));
    }
    let swap_chain = match implicit_swap_chain(g, &mut guard, a.params) {
        Ok(s) => s,
        Err(e) => return Err(fail(&mut guard, e)),
    };
    Ok(Created9 {
        device: h,
        face: faces.first,
        swap_chain,
    })
}

/// The sample count and (type, quality) of a swap chain surface in format f (com.rs
/// swap_chain_ms): one sample unless VMMATE_D3D9_MSAA is on.
fn samples(pp: &PresentParams, f: u32) -> Result<(u32, (u32, u32)), u32> {
    if !crate::d3d9::msaa_on() {
        return Ok((1, (0, 0)));
    }
    let ms = (pp.multisample, pp.multisample_quality);
    let n = vmmate_d3d9::msaa::swap_chain_samples(f, ms.0, ms.1, pp.flags, pp.swap_effect)
        .map_err(|e| e as u32)?;
    Ok((n, if n > 1 { ms } else { (0, 0) }))
}

/// The implicit swap chain at creation (com.rs reset_swapchain's first run): its back buffers and
/// automatic depth stencil in the Core's targets, the object held by the device.
fn implicit_swap_chain(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    params: [u32; PP_WORDS],
) -> Result<Handle, u32> {
    let Some((dev, mut objs)) = parts(guard) else {
        return Err(hr::E_OUTOFMEMORY);
    };
    let (buffers, auto_ds) = chain_images(dev, &params)?;
    let slab = dev.slab.clone();
    let sc = Obj9::SwapChain(Box::new(SwapChain9 {
        params,
        buffers: buffers.clone(),
        auto_ds: auto_ds.clone(),
        implicit: true,
        surfaces: Vec::new(),
        ds: None,
    }));
    let h = new_held(g, &slab, &mut objs, Kind::SwapChain9, sc, None)?;
    dev.swap_chains.push(h);
    let (surfaces, ds) = chain_surfaces(g, &slab, &mut objs, h, &buffers, auto_ds.as_ref())?;
    if let Some(Obj::D9(Obj9::SwapChain(sc))) = objs.get_mut(h, Kind::SwapChain9) {
        sc.surfaces = surfaces.clone();
        sc.ds = ds;
    }
    dev.core.set_render_target(0, Some((buffers[0].clone(), 0)));
    dev.core
        .set_depth_stencil(auto_ds.as_ref().map(|i| (i.clone(), 0)));
    dev.rts[0] = Some(Bind9 {
        h: surfaces[0],
        public: false,
    });
    objs.hold(surfaces[0]);
    if let Some(d) = ds {
        dev.ds = Some(Bind9 {
            h: d,
            public: false,
        });
        objs.hold(d);
    }
    Ok(h)
}

/// A swap chain's back buffers and automatic depth stencil.
pub(crate) type ChainImages = (Vec<Arc<Image>>, Option<Arc<Image>>);

/// A swap chain's back buffer and automatic depth stencil images for params (com.rs
/// create_back_buffers and reset_swapchain's depth stencil).
pub(crate) fn chain_images(dev: &mut Dev9, params: &[u32; PP_WORDS]) -> Result<ChainImages, u32> {
    let pp = present_params(params);
    let n = pp.count.max(1);
    if n > MAX_BACK_BUFFERS {
        return Err(D3DERR_INVALIDCALL);
    }
    let fmt = if pp.format == d3dfmt::A8R8G8B8 {
        d3dfmt::A8R8G8B8
    } else {
        d3dfmt::X8R8G8B8
    };
    let ms = samples(&pp, fmt)?;
    let ds_ms = if pp.auto_depth_stencil {
        Some(samples(&pp, pp.auto_depth_stencil_format)?)
    } else {
        None
    };
    let desc = ImageDesc {
        kind: ImageKind::RenderTarget,
        d3dfmt: fmt,
        width: pp.width,
        height: pp.height,
        depth: 1,
        levels: 1,
        usage: usage::RENDERTARGET,
        pool: pool::DEFAULT,
        samples: ms.0,
        lockable: true,
    };
    let mut image = |d: ImageDesc, ms: (u32, u32)| -> Result<Arc<Image>, u32> {
        let mut img =
            create_image(dev.recorder.as_mut(), &dev.core.graveyard, d).map_err(|e| e as u32)?;
        img.ms = ms;
        Ok(Arc::new(img))
    };
    let buffers = (0..n)
        .map(|_| image(desc, ms.1))
        .collect::<Result<Vec<_>, _>>()?;
    let auto_ds = match ds_ms {
        Some(m) => Some(image(
            ImageDesc {
                kind: ImageKind::DepthStencil,
                d3dfmt: pp.auto_depth_stencil_format,
                usage: usage::DEPTHSTENCIL,
                samples: m.0,
                ..desc
            },
            m.1,
        )?),
        None => None,
    };
    Ok((buffers, auto_ds))
}

/// The surface objects of swap chain sc's images: implicit, each held by sc, the back buffers
/// naming sc as their container.
pub(crate) fn chain_surfaces(
    g: &impl Guest,
    slab: &Arc<Mutex<Slab>>,
    objs: &mut Objs<'_>,
    sc: Handle,
    buffers: &[Arc<Image>],
    auto_ds: Option<&Arc<Image>>,
) -> Result<(Vec<Handle>, Option<Handle>), u32> {
    let mut surfaces = Vec::with_capacity(buffers.len());
    for b in buffers {
        let mut s = Surf9::new(b.clone(), 0, true);
        s.container = Some(sc);
        surfaces.push(new_held(
            g,
            slab,
            objs,
            Kind::Surface9,
            Obj9::Surface(Box::new(s)),
            None,
        )?);
    }
    let ds = match auto_ds {
        Some(i) => Some(new_held(
            g,
            slab,
            objs,
            Kind::Surface9,
            Obj9::Surface(Box::new(Surf9::new(i.clone(), 0, true))),
            None,
        )?),
        None => None,
    };
    Ok((surfaces, ds))
}

/// A new object of kind held once (by its owner, the device or a container) with public count 0
/// and no count on the device: its handle. shared: the count word the faces use instead of their
/// own (a texture level's: its texture's, as (guest address, host address)). Nothing is left
/// behind on an error.
pub fn new_held(
    g: &impl Guest,
    slab: &Arc<Mutex<Slab>>,
    objs: &mut Objs<'_>,
    kind: Kind,
    obj: Obj9,
    shared: Option<(u32, u64)>,
) -> Result<Handle, u32> {
    let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
    let mut faces = s.reserve(g, kind).ok_or(hr::E_OUTOFMEMORY)?;
    let own = faces;
    if let Some((_, host)) = shared {
        faces.count = host;
    }
    let Some(h) = objs.alloc(kind, Obj::D9(obj), faces) else {
        s.release(g, &own);
        return Err(hr::E_OUTOFMEMORY);
    };
    let written = match shared {
        Some((at, _)) => s.write_faces(g, &faces, kind, h, at),
        None => s.write(g, &faces, kind, h, 0),
    };
    if written.is_err() {
        objs.free(h);
        s.release(g, &own);
        return Err(hr::E_OUTOFMEMORY);
    }
    if let Some((_, b)) = objs.body_mut(h) {
        b.holds = 1;
        b.dom_ref = false;
    }
    Ok(h)
}

/// A new object of kind in the device dom with public count 1 and its count on the device: its
/// handle and first face. Nothing is left behind on an error.
pub fn new_object(
    g: &impl Guest,
    slab: &Arc<Mutex<Slab>>,
    objs: &mut Objs<'_>,
    dom: Handle,
    kind: Kind,
    obj: Obj9,
) -> Result<(Handle, u32), u32> {
    let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
    let faces = s.reserve(g, kind).ok_or(hr::E_OUTOFMEMORY)?;
    let Some(h) = objs.alloc(kind, Obj::D9(obj), faces) else {
        s.release(g, &faces);
        return Err(hr::E_OUTOFMEMORY);
    };
    if s.write(g, &faces, kind, h, 1).is_err() {
        objs.free(h);
        s.release(g, &faces);
        return Err(hr::E_OUTOFMEMORY);
    }
    objs.add_ref(dom);
    Ok((h, faces.first))
}

/// IUnknown::QueryInterface(riid, ppv): base IIDs answer the object's face; a device or swap chain
/// of a non-Ex device refuses IDirect3DDevice9Ex and IDirect3DSwapChain9Ex (com.rs device_is_ex,
/// sc_is_ex); an IID the object does not know is E_NOINTERFACE with *ppv = NULL (Appendix A: a
/// downcast of a face fails safely).
pub fn query_interface(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    this: Handle,
    riid: u32,
    out: u32,
) -> Res {
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    probe_out(g, out)?;
    if riid == 0 {
        return Ok(hr::E_POINTER);
    }
    let iid = guid(&read_guid(g, riid)?);
    let dom = guard.handle();
    let Some((dev, mut objs)) = parts(guard) else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some(kind) = objs.kind(this) else {
        return Ok(hr::E_INVALIDARG);
    };
    let face = match iface_of(iid) {
        Some("IUnknown") => objs.body(this).and_then(|(_, b)| b.faces.face(0)),
        Some("IDirect3DDevice9Ex" | "IDirect3DSwapChain9Ex") if !dev.ex => None,
        Some(name) => vtable_index(name)
            .filter(|&v| face_for(kind, v).is_some())
            .and_then(|v| objs.face(this, v)),
        None => None,
    };
    let Some(face) = face else {
        return Ok(hr::E_NOINTERFACE);
    };
    expose(&mut objs, this, dom);
    put_out(g, out, face);
    Ok(hr::S_OK)
}

/// IUnknown::AddRef through the crossing (the thunk does it inline): a native AddRef.
pub fn add_ref(guard: &mut Guard<'_>, this: Handle) -> u32 {
    let dom = guard.handle();
    let mut objs = guard.objs();
    if objs.kind(this).is_none() {
        return 0;
    }
    expose(&mut objs, this, dom)
}

/// GetDevice(ppDevice) of every child: the device's face with a native AddRef; a NULL out is
/// D3DERR_INVALIDCALL (com.rs's retval guards).
pub fn get_device(g: &impl Guest, guard: &mut Guard<'_>, this: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    probe_out(g, out)?;
    let dom = guard.handle();
    let mut objs = guard.objs();
    if objs.kind(this).is_none() {
        return Ok(D3DERR_INVALIDCALL);
    }
    let Some(face) = vtable_index("IDirect3DDevice9").and_then(|v| objs.face(dom, v)) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    objs.add_ref(dom);
    put_out(g, out, face);
    Ok(hr::S_OK)
}

/// A Release that took h's public count to 0 in the thunk (the count is re-checked here: a native
/// AddRef may have raised it meanwhile). Destroys h when nothing holds it, gives its count on the
/// device back, and destroys the device when that was the device's last count. Returns the count
/// Release reports.
pub fn release_locked(g: &impl Guest, guard: &mut Guard<'_>, h: Handle) -> u32 {
    let dom = guard.handle();
    let (kind, public, holds, container) = {
        let objs = guard.objs();
        let Some((k, b)) = objs.body(h) else {
            return 0;
        };
        (
            k,
            objs.public(h).unwrap_or(0),
            b.holds,
            level_container(&objs, h),
        )
    };
    if let Some(c) = container {
        return release_locked(g, guard, c);
    }
    if kind == Kind::Device9 && public != 0 {
        return break_cycle(g, guard, public);
    }
    if public != 0 {
        return public;
    }
    if kind == Kind::Device9 {
        destroy_device(g, guard);
        return 0;
    }
    let left = {
        let mut objs = guard.objs();
        let gave = objs
            .body_mut(h)
            .is_some_and(|(_, b)| std::mem::replace(&mut b.dom_ref, false));
        if gave { objs.release(dom) } else { None }
    };
    if holds == 0 {
        destroy(g, guard, h);
    }
    if left == Some(0) && guard.objs().kind(dom) == Some(Kind::Device9) {
        destroy_device(g, guard);
    }
    0
}

/// The texture whose count word h's faces share (h a texture level or cube face).
pub(crate) fn level_container(objs: &Objs<'_>, h: Handle) -> Option<Handle> {
    let c = match objs.get(h, objs.kind(h)?) {
        Some(Obj::D9(Obj9::Surface(s))) => s.container?,
        _ => return None,
    };
    matches!(
        objs.kind(c),
        Some(Kind::Texture9 | Kind::CubeTexture9 | Kind::VolumeTexture9)
    )
    .then_some(c)
}

/// [crate::device::expose] routed to a texture level's container so dom_ref stays on the texture
/// whose count word the level shares and whose [release_locked] clears it.
pub(crate) fn expose(objs: &mut Objs<'_>, h: Handle, dom: Handle) -> u32 {
    let target = level_container(objs, h).unwrap_or(h);
    crate::device::expose(objs, target, dom)
}

/// The app surfaces bound as render target or depth stencil, by the object whose public count
/// they hold (a level's texture), with the number of bindings of each.
fn bound_app(guard: &mut Guard<'_>) -> Vec<(Handle, u32)> {
    let Some((d, objs)) = parts(guard) else {
        return Vec::new();
    };
    let mut by: Vec<(Handle, u32)> = Vec::new();
    for h in d
        .rts
        .iter()
        .chain(std::iter::once(&d.ds))
        .flatten()
        .filter(|b| b.public)
        .map(|b| b.h)
    {
        let k = level_container(&objs, h).unwrap_or(h);
        match by.iter_mut().find(|(x, _)| *x == k) {
            Some((_, n)) => *n += 1,
            None => by.push((k, 1)),
        }
    }
    by
}

/// The device is lost for good: the d9 block's REMOVED word, with a release store outside the
/// FsBlock seqlock (§6f rev 2 M2), for the i686 TestCooperativeLevel and CheckDeviceState.
pub fn mark_removed(g: &impl Guest, block: u32) {
    store_release(g, block.wrapping_add(d9::REMOVED), 1);
}

/// A release store of v into the guest word at at (the d9 block's or the slab's, both committed
/// while the device lives); an unaligned address is ignored.
pub(crate) fn store_release(g: &impl Guest, at: u32, v: u32) {
    if let Some(w) = guest_word(g, at) {
        w.store(v, std::sync::atomic::Ordering::Release);
    }
}

/// The guest word at at as an atomic (a d9 block's or the slab's word, both committed while the
/// device lives); None when unaligned.
pub(crate) fn guest_word(g: &impl Guest, at: u32) -> Option<&std::sync::atomic::AtomicU32> {
    if !at.is_multiple_of(4) {
        return None;
    }
    // SAFETY: a 4-byte aligned guest word (Guest::host), accessed atomically only.
    unsafe { (g.host(at) as *const std::sync::atomic::AtomicU32).as_ref() }
}

/// The guest word the device face's Release thunk compares the new count with (it crosses at or
/// below it): [d9::CROSS_AT] past the device's count word, the second word of its count cell,
/// which Slab::write zeroed when it placed the device.
fn cross_at_addr(guard: &mut Guard<'_>) -> Option<u32> {
    let dom = guard.handle();
    let objs = guard.objs();
    let (_, b) = objs.body(dom)?;
    (b.faces.first + b.faces.n * 16).checked_add(d9::CROSS_AT)
}

/// Publish the number of app surfaces bound as render target or depth stencil (each keeps one
/// count on the device through its own), so the device Release that leaves only those counts
/// crosses ([break_cycle]). A release store: the thunk reads it before its decrement.
pub fn publish_cross_at(g: &impl Guest, guard: &mut Guard<'_>) {
    let n = bound_app(guard).len() as u32;
    let Some(at) = cross_at_addr(guard) else {
        return;
    };
    store_release(g, at, n);
}

/// A device Release that left public references: when every one left is the device count of an
/// app surface only its binding still holds (the app released the device and the surfaces), the
/// bindings go and the device with them (com.rs device_release: D3D9 frees a device when its app
/// references are gone, bound objects or not). Returns the count Release reports.
fn break_cycle(g: &impl Guest, guard: &mut Guard<'_>, public: u32) -> u32 {
    let by = bound_app(guard);
    let only = by
        .iter()
        .filter(|&&(k, n)| guard.objs().public(k) == Some(n))
        .count() as u32;
    if only == 0 || only != public || only != by.len() as u32 {
        return public;
    }
    let Some((d, _)) = parts(guard) else {
        return public;
    };
    let mut gone = Vec::new();
    for (i, b) in d.rts.iter_mut().enumerate() {
        if let Some(x) = b.take_if(|x| x.public) {
            d.core.set_render_target(i, None);
            gone.push(x.h);
        }
    }
    if let Some(x) = d.ds.take_if(|x| x.public) {
        d.core.set_depth_stencil(None);
        gone.push(x.h);
    }
    for h in gone {
        if guard.objs().kind(h).is_some() && guard.objs().release(h) == Some(0) {
            release_locked(g, guard, h);
        }
    }
    publish_cross_at(g, guard);
    let dom = guard.handle();
    guard.objs().public(dom).unwrap_or(0)
}

/// Destroy h and, in turn, what only h kept (each when unused, [Objs::unused]).
pub fn destroy(g: &impl Guest, guard: &mut Guard<'_>, h: Handle) {
    let Some((dev, mut objs)) = parts(guard) else {
        return;
    };
    let slab = dev.slab.clone();
    let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
    let mut work = vec![h];
    while let Some(h) = work.pop() {
        let Some(body) = objs.free(h) else {
            continue;
        };
        s.release(g, &body.faces);
        dev.swap_chains.retain(|&x| x != h);
        dev.state_blocks.retain(|&x| x != h);
        dev.private.retain(|p| p.0 != h);
        dev.priority.retain(|p| p.0 != h);
        let held = match &body.obj {
            Obj::D9(o) => obj_holds(o),
            _ => Vec::new(),
        };
        for o in held {
            if objs.unhold(o) == Some(0) && objs.unused(o) {
                work.push(o);
            }
        }
    }
}

/// Destroy the device and everything it still holds; the domain is dead afterwards. The caller
/// moves the lock word off the block ([retire]) before the block can be freed.
pub fn destroy_device(g: &impl Guest, guard: &mut Guard<'_>) {
    let dom = guard.handle();
    let Some((dev, mut objs)) = parts(guard) else {
        return;
    };
    crate::d9reset::abandoned(g, dev);
    let slab = dev.slab.clone();
    let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
    for (h, _) in objs.handles() {
        if h != dom
            && let Some(b) = objs.free(h)
        {
            s.release(g, &b.faces);
        }
    }
    if let Some(b) = objs.free(dom) {
        s.release(g, &b.faces);
    }
    drop(s);
    drop(guard.kill());
}

/// Move a dead device's lock word off its d9 block onto a slab cell that lives for the process
/// (a host word when the slab is full), so a lock take through a handle that went stale meanwhile
/// never touches the freed block.
pub fn retire(g: &impl Guest, guard: &mut Guard<'_>, slab: &Arc<Mutex<Slab>>) {
    let cell = slab.lock().unwrap_or_else(|e| e.into_inner()).lock_word(g);
    // SAFETY: a slab lock-word cell, handed out once and never freed.
    let word = cell
        .and_then(|(_, host)| unsafe { LockWord::at(host) })
        .unwrap_or_else(LockWord::host);
    guard.retire_word(word);
}

#[cfg(test)]
#[path = "d9dev_tests.rs"]
pub(crate) mod tests;
