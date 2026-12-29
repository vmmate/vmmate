//! ID3D12PipelineLibrary(1) (default on since DF3;
//! `VMMATE_D3D12_PIPELINE_LIBRARY=0`: CreatePipelineLibrary answers DXGI_ERROR_UNSUPPORTED and
//! D3D12_FEATURE_SHADER_CACHE reports no library support, as before).
//!
//! A library maps names to (kind, SHA-256 of the canonical description) and keeps the stored
//! or first-loaded PSO, so a Load hands the same object back (vkd3d-proton's API-test-backed
//! behaviour). A Load whose description has another digest, an unknown name or a kind mismatch
//! is E_INVALIDARG. An entry from a blob without a live PSO is created on its first Load
//! through the device's normal creation path (translation caches, create-time prewarm and the
//! D3D12 prewarm hints included). The library's mutex guards only its map, never a PSO
//! creation: Load creates outside the lock, then keeps the first PSO stored for the name.
//!
//! Blobs (vmmate_d3d12::psolib) are tagged with HMAC-SHA256 under `VMMATE_D3D12_PSOLIB_KEY`
//! (64 hex digits, derived by the controller from the environment's secret). A blob that is
//! not ours under this key (magic, version, tag, or no key) is
//! D3D12_ERROR_DRIVER_VERSION_MISMATCH, after which apps rebuild their library; a malformed
//! blob with a valid tag is E_INVALIDARG.
//!
//! Digests (`graphics_digest`, `compute_digest`) cover the description's content only: shader
//! bytecode by content (a null pointer and a zero length alike are no shader), semantic names
//! as strings, the root signature by the SHA-256 of its serialized blob, every other field by
//! value, Flags included; NodeMask, CachedPSO and pointer values are not, nor the render
//! target formats past NumRenderTargets or blend targets 1-7 without IndependentBlendEnable.
//! CreatePipelineState folds its stream into the same descriptions (stream.rs), so a PSO stored
//! from a stream loads through LoadGraphicsPipeline and the other way round; what folding drops
//! (`stream::Folded`: the depth bounds test, per-face stencil masks, a fractional depth bias) is
//! digested as extra fields, so streams that differ only there never load each other's PSO.

use super::*;

use std::sync::atomic::AtomicU64;
use vmmate_d3d12::psolib::{self, Blob, Canon, Entry, Key, Kind};

#[cfg(test)]
thread_local! {
    /// Tests: the switch and key for this thread (None: the environment's), so tests of both
    /// states run in parallel without touching the process environment.
    pub(crate) static TEST_SWITCH: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    pub(crate) static TEST_KEY: std::cell::Cell<Option<Option<[u8; 32]>>> = const { std::cell::Cell::new(None) };
}

/// Pipeline libraries and the PSO digests they need (default on since DF3;
/// `VMMATE_D3D12_PIPELINE_LIBRARY=0` turns them off).
pub(crate) fn pipeline_library_on() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST_SWITCH.with(std::cell::Cell::get) {
        return v;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VMMATE_D3D12_PIPELINE_LIBRARY").is_ok_and(|v| v == "0"))
}

/// The blob key, read when a library is created or serialized (none: unset or not 64 hex
/// digits).
fn key() -> Option<Key> {
    #[cfg(test)]
    if let Some(k) = TEST_KEY.with(std::cell::Cell::get) {
        return k.map(Key::from_bytes);
    }
    Key::from_hex(&std::env::var("VMMATE_D3D12_PSOLIB_KEY").ok()?)
}

/// The most input elements (D3D12_IA_VERTEX_INPUT_STRUCTURE_ELEMENT_COUNT), stream-output
/// declaration entries and buffer strides (D3D12_SO_BUFFER_SLOT_COUNT) a digested description
/// may have; more makes no digest (the PSO cannot be stored).
const MAX_ELEMENTS: u32 = 32;
const MAX_SO_ENTRIES: u32 = 64;
const MAX_SO_STRIDES: u32 = 4;
/// The longest semantic name read (bytes before the NUL).
const MAX_SEMANTIC: usize = 1024;

/// `n` elements at `p` (None: a null pointer with a non-zero count).
///
/// # Safety
/// A non-null `p` points to `n` readable elements (the API contract; the caller bounds `n`).
unsafe fn elems<'a, T>(p: *const T, n: u32) -> Option<&'a [T]> {
    match (p.is_null(), n) {
        (_, 0) => Some(&[]),
        (true, _) => None,
        // SAFETY: per the function's contract.
        (false, n) => Some(unsafe { std::slice::from_raw_parts(p, n as usize) }),
    }
}

/// A C string as a text field (absent when null); None: longer than MAX_SEMANTIC.
fn text(c: &mut Canon, field: u16, s: windows_core::PCSTR) -> Option<()> {
    if s.is_null() {
        c.absent(field);
        return Some(());
    }
    let mut n = 0;
    // SAFETY: the app passes NUL-terminated strings; the scan stops at the NUL or the cap.
    while unsafe { *s.0.add(n) } != 0 {
        n += 1;
        if n > MAX_SEMANTIC {
            return None;
        }
    }
    // SAFETY: the n bytes before the NUL just read.
    c.text(field, unsafe { std::slice::from_raw_parts(s.0, n) });
    Some(())
}

/// The root signature field: absent without one, its blob's digest when ours and digested;
/// None (no digest) for another implementation's or one created with the switch off.
fn root_sig(c: &mut Canon, r: &Option<ID3D12RootSignature>) -> Option<()> {
    match r {
        None => c.absent(1),
        Some(r) => c.bytes(1, &r.cast_object_ref::<D12RootSig>().ok()?.digest?),
    }
    Some(())
}

fn flag(b: BOOL) -> u32 {
    u32::from(b.as_bool())
}

/// The digest of a graphics description (None: a count past the D3D12 limits, a null array
/// with a count, an over-long semantic name, or a root signature without a digest).
pub(crate) fn graphics_digest(
    d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    folded: &super::stream::Folded,
) -> Option<[u8; 32]> {
    let mut c = Canon::new();
    root_sig(&mut c, &d.pRootSignature)?;
    for (f, s) in [(2, &d.VS), (3, &d.PS), (4, &d.DS), (5, &d.HS), (6, &d.GS)] {
        c.opt_bytes(f, bytecode(s));
    }
    let so = &d.StreamOutput;
    if so.NumEntries > MAX_SO_ENTRIES || so.NumStrides > MAX_SO_STRIDES {
        return None;
    }
    // SAFETY: NumEntries declarations and NumStrides strides per the API (counts bounded).
    let (entries, strides) = unsafe {
        (
            elems(so.pSODeclaration, so.NumEntries)?,
            elems(so.pBufferStrides, so.NumStrides)?,
        )
    };
    c.u32(10, so.NumEntries);
    for e in entries {
        c.u32(11, e.Stream);
        text(&mut c, 12, e.SemanticName)?;
        c.u32(13, e.SemanticIndex);
        c.u32(14, e.StartComponent.into());
        c.u32(15, e.ComponentCount.into());
        c.u32(16, e.OutputSlot.into());
    }
    c.u32(17, so.NumStrides);
    for s in strides {
        c.u32(18, *s);
    }
    c.u32(19, so.RasterizedStream);
    let b = &d.BlendState;
    c.u32(20, flag(b.AlphaToCoverageEnable));
    c.u32(21, flag(b.IndependentBlendEnable));
    let targets = if b.IndependentBlendEnable.as_bool() {
        &b.RenderTarget[..]
    } else {
        &b.RenderTarget[..1]
    };
    for t in targets {
        c.u32(22, flag(t.BlendEnable));
        c.u32(23, flag(t.LogicOpEnable));
        c.u32(24, t.SrcBlend.0 as u32);
        c.u32(25, t.DestBlend.0 as u32);
        c.u32(26, t.BlendOp.0 as u32);
        c.u32(27, t.SrcBlendAlpha.0 as u32);
        c.u32(28, t.DestBlendAlpha.0 as u32);
        c.u32(29, t.BlendOpAlpha.0 as u32);
        c.u32(30, t.LogicOp.0 as u32);
        c.u32(31, t.RenderTargetWriteMask.into());
    }
    c.u32(32, d.SampleMask);
    let r = &d.RasterizerState;
    c.u32(33, r.FillMode.0 as u32);
    c.u32(34, r.CullMode.0 as u32);
    c.u32(35, flag(r.FrontCounterClockwise));
    c.u32(36, r.DepthBias as u32);
    c.u32(37, r.DepthBiasClamp.to_bits());
    c.u32(38, r.SlopeScaledDepthBias.to_bits());
    c.u32(39, flag(r.DepthClipEnable));
    c.u32(40, flag(r.MultisampleEnable));
    c.u32(41, flag(r.AntialiasedLineEnable));
    c.u32(42, r.ForcedSampleCount);
    c.u32(43, r.ConservativeRaster.0 as u32);
    let z = &d.DepthStencilState;
    c.u32(44, flag(z.DepthEnable));
    c.u32(45, z.DepthWriteMask.0 as u32);
    c.u32(46, z.DepthFunc.0 as u32);
    c.u32(47, flag(z.StencilEnable));
    c.u32(48, z.StencilReadMask.into());
    c.u32(49, z.StencilWriteMask.into());
    for f in [&z.FrontFace, &z.BackFace] {
        c.u32(50, f.StencilFailOp.0 as u32);
        c.u32(51, f.StencilDepthFailOp.0 as u32);
        c.u32(52, f.StencilPassOp.0 as u32);
        c.u32(53, f.StencilFunc.0 as u32);
    }
    let il = &d.InputLayout;
    if il.NumElements > MAX_ELEMENTS {
        return None;
    }
    // SAFETY: NumElements descriptions per the API (count bounded).
    let elements = unsafe { elems(il.pInputElementDescs, il.NumElements)? };
    c.u32(54, il.NumElements);
    for e in elements {
        text(&mut c, 55, e.SemanticName)?;
        c.u32(56, e.SemanticIndex);
        c.u32(57, e.Format.0 as u32);
        c.u32(58, e.InputSlot);
        c.u32(59, e.AlignedByteOffset);
        c.u32(60, e.InputSlotClass.0 as u32);
        c.u32(61, e.InstanceDataStepRate);
    }
    c.u32(62, d.IBStripCutValue.0 as u32);
    c.u32(63, d.PrimitiveTopologyType.0 as u32);
    c.u32(64, d.NumRenderTargets);
    for f in &d.RTVFormats[..(d.NumRenderTargets as usize).min(d.RTVFormats.len())] {
        c.u32(65, f.0 as u32);
    }
    c.u32(66, d.DSVFormat.0 as u32);
    c.u32(67, d.SampleDesc.Count);
    c.u32(68, d.SampleDesc.Quality);
    c.u32(69, d.Flags.0 as u32);
    if folded.depth_bounds {
        c.u32(70, 1);
    }
    if let Some([read, write]) = folded.back_stencil_masks {
        c.u32(71, read.into());
        c.u32(72, write.into());
    }
    if let Some(bias) = folded.depth_bias {
        c.u32(73, bias.to_bits());
    }
    Some(psolib::digest(Kind::Graphics, &c))
}

/// The digest of a compute description (None: a root signature without a digest).
pub(crate) fn compute_digest(d: &D3D12_COMPUTE_PIPELINE_STATE_DESC) -> Option<[u8; 32]> {
    let mut c = Canon::new();
    root_sig(&mut c, &d.pRootSignature)?;
    c.opt_bytes(7, bytecode(&d.CS));
    c.u32(69, d.Flags.0 as u32);
    Some(psolib::digest(Kind::Compute, &c))
}

/// A name's UTF-16 units without the NUL (None: null, empty, or longer than a blob holds).
fn wide(name: &PCWSTR) -> Option<Vec<u16>> {
    if name.is_null() {
        return None;
    }
    let mut v = Vec::new();
    loop {
        // SAFETY: the app passes a NUL-terminated string; the scan stops at the NUL or the cap.
        let u = unsafe { *name.0.add(v.len()) };
        if u == 0 {
            break;
        }
        if v.len() == psolib::MAX_NAME {
            return None;
        }
        v.push(u);
    }
    (!v.is_empty()).then_some(v)
}

/// ID3D12Device1::CreatePipelineLibrary.
pub(crate) fn create_library(
    device: ID3D12Device,
    data: *const c_void,
    len: usize,
    riid: *const GUID,
    pp: *mut *mut c_void,
) -> Result<()> {
    if !pipeline_library_on() {
        // the documented "no pipeline libraries" answer: apps create their PSOs directly
        return Err(DXGI_ERROR_UNSUPPORTED.into());
    }
    if data.is_null() && len != 0 {
        log12(&format!(
            "CreatePipelineLibrary: a null blob of {len} bytes refused"
        ));
        return Err(E_INVALIDARG.into());
    }
    let blob = if len == 0 {
        Blob::new()
    } else {
        let bytes = if len > psolib::MAX_BLOB {
            &[][..]
        } else {
            // SAFETY: the app passes len readable bytes (bounded above); parse copies them out.
            unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) }
        };
        Blob::parse(bytes, key().as_ref()).map_err(|e| {
            log12(&format!(
                "CreatePipelineLibrary: blob of {len} bytes refused: {e:?}"
            ));
            Error::from(if e.foreign() {
                D3D12_ERROR_DRIVER_VERSION_MISMATCH
            } else {
                E_INVALIDARG
            })
        })?
    };
    if pp.is_null() {
        return Err(S_FALSE.into());
    }
    let psos = vec![None; blob.entries().len()];
    let l = ID3D12PipelineLibrary1::from(D12PipelineLibrary {
        device,
        lib: Mutex::new(Lib { blob, psos }),
        stores: AtomicU64::new(0),
        loads: AtomicU64::new(0),
        hits: AtomicU64::new(0),
        misses: AtomicU64::new(0),
        private: Private::default(),
    });
    parent(&l, riid, pp)
}

/// The entries and, per entry, its PSO once stored or loaded.
struct Lib {
    blob: Blob,
    psos: Vec<Option<ID3D12PipelineState>>,
}

#[implement(ID3D12PipelineLibrary1)]
pub(crate) struct D12PipelineLibrary {
    device: ID3D12Device,
    lib: Mutex<Lib>,
    stores: AtomicU64,
    loads: AtomicU64,
    /// Loads that returned an existing PSO / created one.
    hits: AtomicU64,
    misses: AtomicU64,
    private: Private,
}

super::objects::child12_hooks!(D12PipelineLibrary_Impl);

#[cfg(test)]
impl D12PipelineLibrary {
    /// (loads that found a kept PSO, loads that created one)
    pub(crate) fn load_counts(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }
}

// SAFETY: as Core (the PSOs are our own objects, used from any thread).
unsafe impl Send for D12PipelineLibrary {}
// SAFETY: as above.
unsafe impl Sync for D12PipelineLibrary {}

impl Drop for D12PipelineLibrary {
    fn drop(&mut self) {
        let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
        log12(&format!(
            "pipeline library released: pipelib_stores={} pipelib_loads={} pipelib_hits={} \
             pipelib_misses={}",
            n(&self.stores),
            n(&self.loads),
            n(&self.hits),
            n(&self.misses)
        ));
    }
}

impl D12PipelineLibrary {
    fn lock(&self) -> std::sync::MutexGuard<'_, Lib> {
        self.lib
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A Load: the entry named `name` of `kind` and `digest` (else E_INVALIDARG); its PSO, or
    /// one `create`d outside the lock and kept unless another thread kept one first.
    fn load(
        &self,
        name: &PCWSTR,
        kind: Kind,
        digest: Option<[u8; 32]>,
        create: impl FnOnce() -> Result<ID3D12PipelineState>,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        let name = wide(name).ok_or(Error::from(E_INVALIDARG))?;
        if pp.is_null() {
            return Err(E_POINTER.into());
        }
        self.loads.fetch_add(1, Ordering::Relaxed);
        let i = {
            let l = self.lock();
            let i = l.blob.find(&name).ok_or(Error::from(E_INVALIDARG))?;
            let e = &l.blob.entries()[i];
            if e.kind != kind || Some(e.digest) != digest {
                return Err(E_INVALIDARG.into());
            }
            if let Some(p) = l.psos[i].clone() {
                drop(l);
                self.hits.fetch_add(1, Ordering::Relaxed);
                return parent(&p, riid, pp);
            }
            i
        };
        self.misses.fetch_add(1, Ordering::Relaxed);
        let created = create()?;
        let p = self.lock().psos[i].get_or_insert(created).clone();
        parent(&p, riid, pp)
    }
}

impl D12PipelineLibrary_Impl {
    pub(crate) fn store_pipeline(
        &self,
        name: &PCWSTR,
        pso: Ref<ID3D12PipelineState>,
    ) -> Result<()> {
        let name = wide(name).ok_or(Error::from(E_INVALIDARG))?;
        let pso = pso.as_ref().ok_or(Error::from(E_INVALIDARG))?;
        let Ok(ours) = pso.cast_object_ref::<D12Pso>() else {
            once12("StorePipeline: a pipeline state of another implementation: refused");
            return Err(E_INVALIDARG.into());
        };
        let Some(digest) = ours.digest else {
            once12("StorePipeline: a pipeline state without a digest: refused");
            return Err(E_INVALIDARG.into());
        };
        let kind = if ours.inner.compute {
            Kind::Compute
        } else {
            Kind::Graphics
        };
        let mut l = self.lock();
        l.blob
            .push(Entry { name, kind, digest })
            .map_err(|e| match e {
                psolib::PushError::Full => Error::from(E_OUTOFMEMORY),
                _ => Error::from(E_INVALIDARG),
            })?;
        l.psos.push(Some(pso.clone()));
        drop(l);
        self.stores.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    pub(crate) fn load_graphics_pipeline(
        &self,
        name: &PCWSTR,
        desc: *const D3D12_GRAPHICS_PIPELINE_STATE_DESC,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let d = unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        self.load(
            name,
            Kind::Graphics,
            graphics_digest(d, &super::stream::Folded::default()),
            // SAFETY: the app's description, valid for the call.
            || unsafe { self.device.CreateGraphicsPipelineState(d) },
            riid,
            pp,
        )
    }
    pub(crate) fn load_compute_pipeline(
        &self,
        name: &PCWSTR,
        desc: *const D3D12_COMPUTE_PIPELINE_STATE_DESC,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let d = unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        self.load(
            name,
            Kind::Compute,
            compute_digest(d),
            // SAFETY: the app's description, valid for the call.
            || unsafe { self.device.CreateComputePipelineState(d) },
            riid,
            pp,
        )
    }
    pub(crate) fn load_pipeline(
        &self,
        name: &PCWSTR,
        desc: *const D3D12_PIPELINE_STATE_STREAM_DESC,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let Some(d) = (unsafe { desc.as_ref() }).filter(|d| {
            !d.pPipelineStateSubobjectStream.is_null()
                && d.SizeInBytes != 0
                && d.SizeInBytes <= super::stream::MAX_STREAM
        }) else {
            return Err(E_INVALIDARG.into());
        };
        // SAFETY: the app's stream is SizeInBytes readable bytes (checked non-null, capped).
        let bytes = unsafe {
            std::slice::from_raw_parts(d.pPipelineStateSubobjectStream.cast::<u8>(), d.SizeInBytes)
        };
        // mesh streams are not library pipelines (CreatePipelineState makes them)
        match super::stream::parse(bytes, false)? {
            super::stream::StreamPso::Graphics(g, folded) => self.load(
                name,
                Kind::Graphics,
                graphics_digest(&g, &folded),
                // SAFETY: the folded description borrows the app's stream, valid for the call.
                || unsafe { self.device.CreateGraphicsPipelineState(&*g) },
                riid,
                pp,
            ),
            super::stream::StreamPso::Compute(c) => self.load(
                name,
                Kind::Compute,
                compute_digest(&c),
                // SAFETY: as above.
                || unsafe { self.device.CreateComputePipelineState(&c) },
                riid,
                pp,
            ),
            super::stream::StreamPso::Mesh(_) => Err(E_INVALIDARG.into()),
        }
    }
    pub(crate) fn get_serialized_size(&self) -> usize {
        self.lock().blob.encoded_len()
    }
    pub(crate) fn serialize(&self, data: *mut c_void, size: usize) -> Result<()> {
        let k = key();
        let blob = {
            let l = self.lock();
            if data.is_null() || size < l.blob.encoded_len() {
                return Err(E_INVALIDARG.into());
            }
            l.blob.clone()
        };
        let bytes = blob.encode(k.as_ref());
        if k.is_none() {
            once12(
                "pipeline library serialized without VMMATE_D3D12_PSOLIB_KEY: its blob is refused",
            );
        }
        // SAFETY: the app's buffer holds size >= bytes.len() writable bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), data.cast::<u8>(), bytes.len()) };
        Ok(())
    }
}
