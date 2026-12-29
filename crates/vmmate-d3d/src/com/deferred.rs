//! Deferred contexts and command lists (ID3D11Device::CreateDeferredContext).
//!
//! A deferred context records each call as an operation on "some context" (with the app's
//! arrays and data copied at record time) and keeps the pipeline state it describes in a
//! [`Snapshot`] for its Get* methods. FinishCommandList hands the operations to a command
//! list; ExecuteCommandList replays them on the immediate context (starting from the
//! cleared state, restoring or clearing the context's own state afterwards, as D3D11
//! specifies) or records them into another deferred context.

use super::*;

pub(crate) mod par;

/// One recorded call, replayed on the context that executes the command list.
pub(super) type Op = Box<dyn Fn(&ID3D11DeviceContext1)>;

/// A command list's operations and the references it keeps the objects they capture with
/// (`refs::ListHolds`, given back after the operations: field order).
pub struct Ops(
    pub(super) Vec<Op>,
    #[expect(
        dead_code,
        reason = "held for its Drop: the references go after the operations"
    )]
    pub(super) refs::ListHolds,
);

// SAFETY: D3D11 command lists and the objects their operations reference are
// free-threaded; an operation only calls context methods with the references it owns.
unsafe impl Send for Ops {}
// SAFETY: as above (operations are only read).
unsafe impl Sync for Ops {}

#[implement(ID3D11CommandList)]
pub struct CommandList {
    pub(super) device: ID3D11Device,
    /// `VMMATE_D3D11_DEFERRED_PAR`: the list as recorded into a chunk, spliced at execution
    /// (None: replayed from `ops`). Its steps' references are the app's kind, like the
    /// operations': they go before `ops` gives back the list's own (`Drop`).
    pub(super) par: Option<par::ParOut>,
    pub(super) ops: Arc<Ops>,
    pub(super) private: Private,
}

impl Drop for CommandList {
    fn drop(&mut self) {
        // the chunk's references first: released after the list's own, they reached a freed
        // object (the DEFERRED_PAR=2 hang); not left to field order
        drop(self.par.take());
    }
}

impl CommandList_Impl {
    pub(crate) fn get_device(&self, out: OutRef<ID3D11Device>) {
        let _ = out.write(Some(self.device.clone()));
    }
    pub(crate) fn get_context_flags(&self) -> u32 {
        0
    }
}

#[implement(ID3D11DeviceContext4, ID3DUserDefinedAnnotation)]
pub struct Deferred {
    pub(super) device: ID3D11Device,
    /// `VMMATE_D3D11_DEFERRED_PAR`: the chunk this context's calls also record into (None:
    /// the switch is off). Its steps' references go before `state` gives back the list's own
    /// (`Drop`).
    pub(super) par: Option<Mutex<par::Par>>,
    pub(super) state: Mutex<DeferredState>,
    pub(super) private: Private,
}

impl Drop for Deferred {
    fn drop(&mut self) {
        // as CommandList's: the chunk's references before the list's own
        drop(self.par.take());
    }
}

/// (resource pointer, subresource, map type, the app's bytes, their row pitch).
type PendingMap = (usize, u32, D3D11_MAP, Box<[u8]>, u32);

pub struct DeferredState {
    ops: Vec<Op>,
    snap: Snapshot,
    /// Mapped subresources (resource pointer, subresource) -> the bytes the app writes.
    maps: Vec<PendingMap>,
    /// The bytes this list's last Unmap of each buffer (resource pointer, subresource) left,
    /// which a NO_OVERWRITE map starts from (a ring's earlier slots), whatever the switch.
    last: Vec<(usize, u32, Box<[u8]>)>,
    /// The references this list keeps its operations' objects with (`VMMATE_D3D11_LIST_REFS`),
    /// given back after the operations and the snapshot (field order).
    holds: refs::ListHolds,
}

impl DeferredState {
    pub(super) fn new() -> DeferredState {
        DeferredState {
            ops: Vec::new(),
            snap: Snapshot::cleared(),
            maps: Vec::new(),
            last: Vec::new(),
            holds: refs::ListHolds::default(),
        }
    }
}

const CB: usize = D3D11_COMMONSHADER_CONSTANT_BUFFER_API_SLOT_COUNT as usize;
const SRV: usize = D3D11_COMMONSHADER_INPUT_RESOURCE_SLOT_COUNT as usize;
const SAM: usize = D3D11_COMMONSHADER_SAMPLER_SLOT_COUNT as usize;
const VB: usize = D3D11_IA_VERTEX_INPUT_RESOURCE_SLOT_COUNT as usize;
const UAV: usize = D3D11_1_UAV_SLOT_COUNT as usize;
const RT: usize = D3D11_SIMULTANEOUS_RENDER_TARGET_COUNT as usize;

impl Snapshot {
    /// The state of a context after ClearState.
    pub(super) fn cleared() -> Snapshot {
        let mut s = Snapshot {
            vbs: vec![None; VB],
            strides: vec![0; VB],
            offsets: vec![0; VB],
            cs_uavs: vec![None; UAV],
            rtvs: vec![None; RT],
            ps_uavs: vec![None; UAV],
            so: vec![None; 4],
            blend_factor: [1.0; 4],
            sample_mask: u32::MAX,
            ..Default::default()
        };
        for i in 0..6 {
            s.cbs[i] = vec![None; CB];
            s.cb_first[i] = vec![0; CB];
            s.cb_num[i] = vec![0; CB];
            s.srvs[i] = vec![None; SRV];
            s.samplers[i] = vec![None; SAM];
        }
        s
    }
}

/// `n` items of an app array (none when null).
///
/// # Safety
/// `p` is null or points to `n` readable items.
unsafe fn items<T: Clone>(p: *const T, n: u32) -> Vec<T> {
    if p.is_null() || n == 0 {
        Vec::new()
    } else {
        // SAFETY: per the contract.
        unsafe { std::slice::from_raw_parts(p, n as usize) }.to_vec()
    }
}

/// Writes `src[start..start + n]` into the app's array (None past the end).
///
/// # Safety
/// `out` is null or points to `n` writable slots.
unsafe fn write_out<T: Clone>(out: *mut Option<T>, src: &[Option<T>], start: u32, n: u32) {
    if out.is_null() {
        return;
    }
    for i in 0..n as usize {
        let v = src.get(start as usize + i).cloned().flatten();
        // SAFETY: per the contract (each slot overwritten without reading).
        unsafe { out.add(i).write(v) };
    }
}

/// The four values at `p` (a clear color or UAV value), or None for a null pointer.
///
/// # Safety
/// `p` is null or points to four readable values.
unsafe fn four<T: Copy>(p: *const T) -> Option<[T; 4]> {
    // SAFETY: per the contract (read unaligned: the app's array of four).
    (!p.is_null()).then(|| unsafe { p.cast::<[T; 4]>().read_unaligned() })
}

/// The CPU can map `r` (staging, dynamic, or default with CPU access): its shadow and
/// read-aheads change with the calls that write it.
fn cpu_visible(r: &ID3D11Resource) -> bool {
    resource_info(r).cpu != 0
}

fn put<T: Clone>(dst: &mut [T], start: u32, src: &[T]) {
    for (i, v) in src.iter().enumerate() {
        if let Some(d) = dst.get_mut(start as usize + i) {
            *d = v.clone();
        }
    }
}

/// Bytes of one subresource of `res` as UpdateSubresource reads them (rows of `row`
/// bytes, slices `depth` bytes apart) for box `b` (None: the whole subresource).
fn update_len(
    res: &ID3D11Resource,
    sub: u32,
    b: Option<&D3D11_BOX>,
    row: u32,
    depth: u32,
) -> usize {
    let info = resource_info(res);
    let box6 = b.map(|b| [b.left, b.top, b.front, b.right, b.bottom, b.back]);
    if info.dim == D3D11_RESOURCE_DIMENSION_BUFFER {
        return crate::format::update_buffer_range(info.byte_width, box6).map_or(0, |(l, r)| r - l);
    }
    let Some(shape) = info.shape else { return 0 };
    if sub >= shape.subresources() {
        return 0;
    }
    if info.chroma != 0 {
        // NV12 / P010: the box's luma rows, then its chroma rows, at `row` (crate::planar)
        let Some(p) = crate::planar::planes(info.format.0 as u32) else {
            return 0;
        };
        if let Some(b) = b
            && (b.front >= b.back
                || b.back > 1
                || b.left >= b.right
                || b.top >= b.bottom
                || b.right > shape.w
                || b.bottom > shape.h
                || crate::planar::plane_boxes([b.left, b.top, b.right, b.bottom]).is_none())
        {
            return 0;
        }
        let (w, h) = b.map_or((shape.w, shape.h), |b| (b.right - b.left, b.bottom - b.top));
        let luma = w as usize * p.bytes[0] as usize;
        let pitch = if row == 0 { luma } else { row as usize };
        let rows = h as usize + h as usize / 2;
        if rows == 0 || w == 0 {
            return 0;
        }
        let last = if h >= 2 {
            (w / 2) as usize * p.bytes[1] as usize
        } else {
            luma
        };
        return (rows - 1) * pitch + last;
    }
    let g = shape.sub(sub);
    let three_d = info.dim == D3D11_RESOURCE_DIMENSION_TEXTURE3D;
    crate::format::update_box_footprint(
        info.format.0 as u32,
        [g.extent.right, g.extent.bottom, g.extent.back],
        three_d,
        box6,
        row,
        depth,
    )
}

macro_rules! stage_methods {
    ($($i:expr, $sh:ident, $iface:ty,
       $set_shader:ident, $get_shader:ident, $set_cb:ident, $get_cb:ident, $set_cb1:ident, $get_cb1:ident,
       $set_srv:ident, $get_srv:ident, $set_sam:ident, $get_sam:ident,
       $c_set_shader:ident, $c_set_cb1:ident, $c_set_srv:ident, $c_set_sam:ident;)*) => {
        impl Deferred_Impl {$(
            pub(crate) fn $set_shader(&self, s: Ref<$iface>, _ci: *const Option<ID3D11ClassInstance>, _n: u32) {
                let s = s.as_ref().cloned();
                self.with(|st| st.snap.$sh = s.clone());
                // SAFETY: replayed on a live context with our own reference.
                self.op(keep().of(s.as_ref()), move |c| unsafe { c.$c_set_shader(s.as_ref(), None) });
            }
            pub(crate) fn $get_shader(&self, out: OutRef<$iface>, _ci: OutRef<ID3D11ClassInstance>, n: *mut u32) {
                let _ = out.write(self.get(|st| st.snap.$sh.clone()));
                if !n.is_null() {
                    // SAFETY: optional out pointer.
                    unsafe { *n = 0 };
                }
            }
            pub(crate) fn $set_cb(&self, start: u32, n: u32, p: *const Option<ID3D11Buffer>) {
                self.$set_cb1(start, n, p, std::ptr::null(), std::ptr::null());
            }
            pub(crate) fn $get_cb(&self, start: u32, n: u32, out: *mut Option<ID3D11Buffer>) {
                let v = self.get(|st| st.snap.cbs[$i].clone());
                // SAFETY: the app passes `n` slots.
                unsafe { write_out(out, &v, start, n) };
            }
            pub(crate) fn $set_cb1(&self, start: u32, n: u32, p: *const Option<ID3D11Buffer>, first: *const u32, num: *const u32) {
                let n = n.min(CB as u32 - start.min(CB as u32));
                // SAFETY: the app passes `n` entries per non-null array.
                let (b, f, m) = unsafe { (items(p, n), items(first, n), items(num, n)) };
                self.with(|st| {
                    put(&mut st.snap.cbs[$i], start, &b);
                    let ranged = f.len() == b.len() && m.len() == b.len();
                    let zeros = vec![0u32; b.len()];
                    put(&mut st.snap.cb_first[$i], start, if ranged { &f } else { &zeros });
                    put(&mut st.snap.cb_num[$i], start, if ranged { &m } else { &zeros });
                });
                let ranged = !f.is_empty() && !m.is_empty();
                // SAFETY: replayed with our own copies.
                self.op(keep().all(&b), move |c| unsafe {
                    if ranged {
                        c.$c_set_cb1(start, b.len() as u32, Some(b.as_ptr()), Some(f.as_ptr()), Some(m.as_ptr()))
                    } else {
                        c.$c_set_cb1(start, b.len() as u32, Some(b.as_ptr()), None, None)
                    }
                });
            }
            pub(crate) fn $get_cb1(&self, start: u32, n: u32, out: OutRef<ID3D11Buffer>, first: *mut u32, num: *mut u32) {
                // SAFETY: OutRef is the array's base pointer (repr(transparent)).
                let out: *mut Option<ID3D11Buffer> = unsafe { std::mem::transmute_copy(&out) };
                let (b, f, m) = self.get(|st| (st.snap.cbs[$i].clone(), st.snap.cb_first[$i].clone(), st.snap.cb_num[$i].clone()));
                // SAFETY: the app passes `n` slots per non-null array.
                unsafe {
                    write_out(out, &b, start, n);
                    for i in 0..n as usize {
                        let k = start as usize + i;
                        if !first.is_null() {
                            *first.add(i) = f.get(k).copied().unwrap_or(0);
                        }
                        if !num.is_null() {
                            *num.add(i) = m.get(k).copied().unwrap_or(0);
                        }
                    }
                }
            }
            pub(crate) fn $set_srv(&self, start: u32, n: u32, p: *const Option<ID3D11ShaderResourceView>) {
                let n = n.min(SRV as u32 - start.min(SRV as u32));
                // SAFETY: the app passes `n` entries.
                let v = unsafe { viewguard::cloned("deferred SetShaderResources SRV", p, n) };
                self.with(|st| put(&mut st.snap.srvs[$i], start, &v));
                // SAFETY: replayed with our own copies.
                self.op(keep().all(&v), move |c| unsafe { c.$c_set_srv(start, Some(&v)) });
            }
            pub(crate) fn $get_srv(&self, start: u32, n: u32, out: *mut Option<ID3D11ShaderResourceView>) {
                let v = self.get(|st| st.snap.srvs[$i].clone());
                // SAFETY: the app passes `n` slots.
                unsafe { write_out(out, &v, start, n) };
            }
            pub(crate) fn $set_sam(&self, start: u32, n: u32, p: *const Option<ID3D11SamplerState>) {
                let n = n.min(SAM as u32 - start.min(SAM as u32));
                // SAFETY: the app passes `n` entries.
                let v = unsafe { items(p, n) };
                self.with(|st| put(&mut st.snap.samplers[$i], start, &v));
                // SAFETY: replayed with our own copies.
                self.op(keep().all(&v), move |c| unsafe { c.$c_set_sam(start, Some(&v)) });
            }
            pub(crate) fn $get_sam(&self, start: u32, n: u32, out: *mut Option<ID3D11SamplerState>) {
                let v = self.get(|st| st.snap.samplers[$i].clone());
                // SAFETY: the app passes `n` slots.
                unsafe { write_out(out, &v, start, n) };
            }
        )*}
    };
}

stage_methods!(
    0, vs, ID3D11VertexShader, vs_set_shader, vs_get_shader, vs_set_constant_buffers, vs_get_constant_buffers,
        vs_set_constant_buffers1, vs_get_constant_buffers1, vs_set_shader_resources, vs_get_shader_resources,
        vs_set_samplers, vs_get_samplers, VSSetShader, VSSetConstantBuffers1, VSSetShaderResources, VSSetSamplers;
    1, hs, ID3D11HullShader, hs_set_shader, hs_get_shader, hs_set_constant_buffers, hs_get_constant_buffers,
        hs_set_constant_buffers1, hs_get_constant_buffers1, hs_set_shader_resources, hs_get_shader_resources,
        hs_set_samplers, hs_get_samplers, HSSetShader, HSSetConstantBuffers1, HSSetShaderResources, HSSetSamplers;
    2, ds, ID3D11DomainShader, ds_set_shader, ds_get_shader, ds_set_constant_buffers, ds_get_constant_buffers,
        ds_set_constant_buffers1, ds_get_constant_buffers1, ds_set_shader_resources, ds_get_shader_resources,
        ds_set_samplers, ds_get_samplers, DSSetShader, DSSetConstantBuffers1, DSSetShaderResources, DSSetSamplers;
    3, gs, ID3D11GeometryShader, gs_set_shader, gs_get_shader, gs_set_constant_buffers, gs_get_constant_buffers,
        gs_set_constant_buffers1, gs_get_constant_buffers1, gs_set_shader_resources, gs_get_shader_resources,
        gs_set_samplers, gs_get_samplers, GSSetShader, GSSetConstantBuffers1, GSSetShaderResources, GSSetSamplers;
    4, ps, ID3D11PixelShader, ps_set_shader, ps_get_shader, ps_set_constant_buffers, ps_get_constant_buffers,
        ps_set_constant_buffers1, ps_get_constant_buffers1, ps_set_shader_resources, ps_get_shader_resources,
        ps_set_samplers, ps_get_samplers, PSSetShader, PSSetConstantBuffers1, PSSetShaderResources, PSSetSamplers;
    5, cs, ID3D11ComputeShader, cs_set_shader, cs_get_shader, cs_set_constant_buffers, cs_get_constant_buffers,
        cs_set_constant_buffers1, cs_get_constant_buffers1, cs_set_shader_resources, cs_get_shader_resources,
        cs_set_samplers, cs_get_samplers, CSSetShader, CSSetConstantBuffers1, CSSetShaderResources, CSSetSamplers;
);

// (annotation hooks: com.rs annotation_hooks!)
impl Deferred_Impl {
    pub(crate) fn with(&self, f: impl FnOnce(&mut DeferredState)) {
        if let Ok(mut st) = self.state.lock() {
            f(&mut st);
        }
    }
    fn get<R: Default>(&self, f: impl FnOnce(&DeferredState) -> R) -> R {
        self.state.lock().map(|st| f(&st)).unwrap_or_default()
    }
    /// Records a call: replayed from the list, and run on the chunk's context now.
    /// `keep`: the objects `f` captures (the list's hidden references, `refs::ListHolds`).
    pub(crate) fn op(&self, keep: Keep, f: impl Fn(&ID3D11DeviceContext1) + 'static) {
        let f: Op = Box::new(f);
        if self.par.is_some() {
            self.par_run(&f);
        }
        self.with(|st| {
            st.holds.add(keep.iter());
            st.ops.push(f);
        });
    }
    /// Records a call that never runs on the chunk's context (a step at the splice, see
    /// [`par`]): its index in the list.
    fn op_at(&self, keep: Keep, f: impl Fn(&ID3D11DeviceContext1) + 'static) -> usize {
        let mut at = 0;
        self.with(|st| {
            st.holds.add(keep.iter());
            at = st.ops.len();
            st.ops.push(Box::new(f));
        });
        at
    }
    /// A call that writes CPU-visible resources (their shadows and read-aheads change at
    /// execution): a step at the splice when `cpu`, an ordinary call otherwise.
    fn op_cpu(
        &self,
        cpu: bool,
        why: par::Cut,
        keep: Keep,
        f: impl Fn(&ID3D11DeviceContext1) + 'static,
    ) {
        if cpu && self.par.is_some() {
            let at = self.op_at(keep, f);
            self.par_step(at, Some(why));
        } else {
            self.op(keep, f);
        }
    }

    pub(crate) fn get_device(&self, out: OutRef<ID3D11Device>) {
        let _ = out.write(Some(self.device.clone()));
    }
    pub(crate) fn get_type(&self) -> D3D11_DEVICE_CONTEXT_TYPE {
        D3D11_DEVICE_CONTEXT_DEFERRED
    }
    pub(crate) fn get_context_flags(&self) -> u32 {
        0
    }
    pub(crate) fn flush(&self) {}

    // ---- input assembler
    pub(crate) fn ia_set_input_layout(&self, l: Ref<ID3D11InputLayout>) {
        let l = l.as_ref().cloned();
        self.with(|st| st.snap.layout = l.clone());
        // SAFETY: replayed with our own reference.
        self.op(keep().of(l.as_ref()), move |c| unsafe {
            c.IASetInputLayout(l.as_ref())
        });
    }
    pub(crate) fn ia_get_input_layout(&self, out: OutRef<ID3D11InputLayout>) {
        let _ = out.write(self.get(|st| st.snap.layout.clone()));
    }
    pub(crate) fn ia_set_vertex_buffers(
        &self,
        start: u32,
        n: u32,
        b: *const Option<ID3D11Buffer>,
        s: *const u32,
        o: *const u32,
    ) {
        let n = n.min(VB as u32 - start.min(VB as u32));
        // SAFETY: the app passes `n` entries per array.
        let (b, s, o) = unsafe { (items(b, n), items(s, n), items(o, n)) };
        if s.len() != b.len() || o.len() != b.len() {
            return;
        }
        self.with(|st| {
            put(&mut st.snap.vbs, start, &b);
            put(&mut st.snap.strides, start, &s);
            put(&mut st.snap.offsets, start, &o);
        });
        // SAFETY: replayed with our own copies.
        self.op(keep().all(&b), move |c| unsafe {
            c.IASetVertexBuffers(
                start,
                b.len() as u32,
                Some(b.as_ptr()),
                Some(s.as_ptr()),
                Some(o.as_ptr()),
            )
        });
    }
    pub(crate) fn ia_get_vertex_buffers(
        &self,
        start: u32,
        n: u32,
        out: OutRef<ID3D11Buffer>,
        s: *mut u32,
        o: *mut u32,
    ) {
        // SAFETY: OutRef is the array's base pointer (repr(transparent)).
        let out: *mut Option<ID3D11Buffer> = unsafe { std::mem::transmute_copy(&out) };
        let (b, ss, oo) = self.get(|st| {
            (
                st.snap.vbs.clone(),
                st.snap.strides.clone(),
                st.snap.offsets.clone(),
            )
        });
        // SAFETY: the app passes `n` slots per non-null array.
        unsafe {
            write_out(out, &b, start, n);
            for i in 0..n as usize {
                let k = start as usize + i;
                if !s.is_null() {
                    *s.add(i) = ss.get(k).copied().unwrap_or(0);
                }
                if !o.is_null() {
                    *o.add(i) = oo.get(k).copied().unwrap_or(0);
                }
            }
        }
    }
    pub(crate) fn ia_set_index_buffer(&self, b: Ref<ID3D11Buffer>, f: DXGI_FORMAT, o: u32) {
        let b = b.as_ref().cloned();
        self.with(|st| {
            st.snap.ib = b.clone();
            st.snap.ib_format = f;
            st.snap.ib_offset = o;
        });
        // SAFETY: replayed with our own reference.
        self.op(keep().of(b.as_ref()), move |c| unsafe {
            c.IASetIndexBuffer(b.as_ref(), f, o)
        });
    }
    pub(crate) fn ia_get_index_buffer(
        &self,
        out: OutRef<ID3D11Buffer>,
        f: *mut DXGI_FORMAT,
        o: *mut u32,
    ) {
        let (b, ff, oo) = self.get(|st| (st.snap.ib.clone(), st.snap.ib_format, st.snap.ib_offset));
        let _ = out.write(b);
        // SAFETY: optional out pointers.
        unsafe {
            if !f.is_null() {
                *f = ff;
            }
            if !o.is_null() {
                *o = oo;
            }
        }
    }
    pub(crate) fn ia_set_primitive_topology(&self, t: D3D_PRIMITIVE_TOPOLOGY) {
        self.with(|st| st.snap.topology = t);
        // SAFETY: replayed on a live context.
        self.op(Keep::default(), move |c| unsafe {
            c.IASetPrimitiveTopology(t)
        });
    }
    pub(crate) fn ia_get_primitive_topology(&self, t: *mut D3D_PRIMITIVE_TOPOLOGY) {
        if !t.is_null() {
            // SAFETY: optional out pointer.
            unsafe { *t = self.get(|st| st.snap.topology) };
        }
    }

    // ---- compute UAVs
    pub(crate) fn cs_set_unordered_access_views(
        &self,
        start: u32,
        n: u32,
        p: *const Option<ID3D11UnorderedAccessView>,
        counts: *const u32,
    ) {
        let n = n.min(UAV as u32 - start.min(UAV as u32));
        // SAFETY: the app passes `n` entries per non-null array.
        let (v, k) = unsafe { (items(p, n), items(counts, n)) };
        self.with(|st| put(&mut st.snap.cs_uavs, start, &v));
        // SAFETY: replayed with our own copies.
        self.op(keep().all(&v), move |c| unsafe {
            c.CSSetUnorderedAccessViews(
                start,
                v.len() as u32,
                Some(v.as_ptr()),
                (!k.is_empty()).then_some(k.as_ptr()),
            )
        });
    }
    pub(crate) fn cs_get_unordered_access_views(
        &self,
        start: u32,
        n: u32,
        out: *mut Option<ID3D11UnorderedAccessView>,
    ) {
        let v = self.get(|st| st.snap.cs_uavs.clone());
        // SAFETY: the app passes `n` slots.
        unsafe { write_out(out, &v, start, n) };
    }

    // ---- rasterizer
    pub(crate) fn rs_set_state(&self, s: Ref<ID3D11RasterizerState>) {
        let s = s.as_ref().cloned();
        self.with(|st| st.snap.rs = s.clone());
        // SAFETY: replayed with our own reference.
        self.op(keep().of(s.as_ref()), move |c| unsafe {
            c.RSSetState(s.as_ref())
        });
    }
    pub(crate) fn rs_get_state(&self, out: OutRef<ID3D11RasterizerState>) {
        let _ = out.write(self.get(|st| st.snap.rs.clone()));
    }
    pub(crate) fn rs_set_viewports(&self, n: u32, v: *const D3D11_VIEWPORT) {
        // SAFETY: the app passes `n` viewports.
        let v = unsafe { items(v, n.min(16)) };
        self.with(|st| st.snap.viewports = v.clone());
        // SAFETY: replayed with our own copy.
        self.op(Keep::default(), move |c| unsafe {
            c.RSSetViewports(Some(&v))
        });
    }
    pub(crate) fn rs_get_viewports(&self, count: *mut u32, out: *mut D3D11_VIEWPORT) {
        if count.is_null() {
            return;
        }
        let v = self.get(|st| st.snap.viewports.clone());
        // SAFETY: `count` non-null; `out` holds *count entries when non-null.
        unsafe {
            if out.is_null() {
                *count = v.len() as u32;
                return;
            }
            for i in 0..*count as usize {
                *out.add(i) = v.get(i).copied().unwrap_or_default();
            }
            *count = (*count).min(v.len() as u32);
        }
    }
    pub(crate) fn rs_set_scissor_rects(&self, n: u32, r: *const RECT) {
        // SAFETY: the app passes `n` rectangles.
        let r = unsafe { items(r, n.min(16)) };
        self.with(|st| st.snap.scissors = r.clone());
        // SAFETY: replayed with our own copy.
        self.op(Keep::default(), move |c| unsafe {
            c.RSSetScissorRects(Some(&r))
        });
    }
    pub(crate) fn rs_get_scissor_rects(&self, count: *mut u32, out: *mut RECT) {
        if count.is_null() {
            return;
        }
        let r = self.get(|st| st.snap.scissors.clone());
        // SAFETY: as for viewports.
        unsafe {
            if out.is_null() {
                *count = r.len() as u32;
                return;
            }
            for i in 0..*count as usize {
                *out.add(i) = r.get(i).copied().unwrap_or_default();
            }
            *count = (*count).min(r.len() as u32);
        }
    }

    // ---- output merger
    pub(crate) fn om_set_render_targets(
        &self,
        n: u32,
        v: *const Option<ID3D11RenderTargetView>,
        d: Ref<ID3D11DepthStencilView>,
    ) {
        // SAFETY: the app passes `n` views.
        let v =
            unsafe { viewguard::cloned("deferred OMSetRenderTargets RTV", v, n.min(RT as u32)) };
        let d = viewguard::cloned_one("deferred OMSetRenderTargets DSV", d.as_ref());
        self.with(|st| {
            let mut all = vec![None; RT];
            put(&mut all, 0, &v);
            st.snap.rtvs = all;
            st.snap.dsv = d.clone();
        });
        // SAFETY: replayed with our own copies.
        self.op(keep().all(&v).of(d.as_ref()), move |c| unsafe {
            c.OMSetRenderTargets(Some(&v), d.as_ref())
        });
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors ID3D11DeviceContext::OMSetRenderTargetsAndUnorderedAccessViews's parameter list"
    )]
    pub(crate) fn om_set_render_targets_and_unordered_access_views(
        &self,
        n: u32,
        v: *const Option<ID3D11RenderTargetView>,
        d: Ref<ID3D11DepthStencilView>,
        start: u32,
        nu: u32,
        u: *const Option<ID3D11UnorderedAccessView>,
        counts: *const u32,
    ) {
        let keep_rt = n == D3D11_KEEP_RENDER_TARGETS_AND_DEPTH_STENCIL;
        let keep_uav = nu == D3D11_KEEP_UNORDERED_ACCESS_VIEWS;
        // SAFETY: the app passes the counts it names.
        let (v, u, k) = unsafe {
            (
                if keep_rt {
                    Vec::new()
                } else {
                    viewguard::cloned(
                        "deferred OMSetRenderTargetsAndUnorderedAccessViews RTV",
                        v,
                        n.min(RT as u32),
                    )
                },
                if keep_uav {
                    Vec::new()
                } else {
                    items(u, nu.min(UAV as u32))
                },
                if keep_uav {
                    Vec::new()
                } else {
                    items(counts, nu.min(UAV as u32))
                },
            )
        };
        let d = viewguard::cloned_one(
            "deferred OMSetRenderTargetsAndUnorderedAccessViews DSV",
            d.as_ref(),
        );
        self.with(|st| {
            if !keep_rt {
                let mut all = vec![None; RT];
                put(&mut all, 0, &v);
                st.snap.rtvs = all;
                st.snap.dsv = d.clone();
            }
            if !keep_uav {
                let mut all = vec![None; UAV];
                put(&mut all, start, &u);
                st.snap.ps_uavs = all;
            }
        });
        let nu = if keep_uav {
            D3D11_KEEP_UNORDERED_ACCESS_VIEWS
        } else {
            nu.min(UAV as u32)
        };
        // the raw slot: windows-rs' wrapper derives NumRTVs from a slice and cannot pass
        // D3D11_KEEP_RENDER_TARGETS_AND_DEPTH_STENCIL (it sent 0, unbinding the targets), and
        // the count goes as the app gave it so a NULL view array keeps its initial counts
        // SAFETY: replayed with our own copies; a null array stands for an empty one.
        self.op(keep().all(&v).of(d.as_ref()).all(&u), move |c| unsafe {
            (Interface::vtable(c)
                .base__
                .OMSetRenderTargetsAndUnorderedAccessViews)(
                Interface::as_raw(c),
                if keep_rt {
                    D3D11_KEEP_RENDER_TARGETS_AND_DEPTH_STENCIL
                } else {
                    v.len() as u32
                },
                if v.is_empty() {
                    std::ptr::null()
                } else {
                    v.as_ptr().cast()
                },
                d.as_ref().map_or(std::ptr::null_mut(), Interface::as_raw),
                start,
                nu,
                if u.is_empty() {
                    std::ptr::null()
                } else {
                    u.as_ptr().cast()
                },
                if k.is_empty() {
                    std::ptr::null()
                } else {
                    k.as_ptr()
                },
            )
        });
    }
    pub(crate) fn om_get_render_targets(
        &self,
        n: u32,
        out: *mut Option<ID3D11RenderTargetView>,
        d: OutRef<ID3D11DepthStencilView>,
    ) {
        let (v, dd) = self.get(|st| (st.snap.rtvs.clone(), st.snap.dsv.clone()));
        // SAFETY: the app passes `n` slots.
        unsafe { write_out(out, &v, 0, n) };
        let _ = d.write(dd);
    }
    pub(crate) fn om_get_render_targets_and_unordered_access_views(
        &self,
        n: u32,
        out: *mut Option<ID3D11RenderTargetView>,
        d: OutRef<ID3D11DepthStencilView>,
        start: u32,
        nu: u32,
        u: *mut Option<ID3D11UnorderedAccessView>,
    ) {
        let (v, dd, uu) = self.get(|st| {
            (
                st.snap.rtvs.clone(),
                st.snap.dsv.clone(),
                st.snap.ps_uavs.clone(),
            )
        });
        // SAFETY: the app passes the counts it names.
        unsafe {
            write_out(out, &v, 0, n);
            write_out(u, &uu, start, nu);
        }
        let _ = d.write(dd);
    }
    pub(crate) fn om_set_blend_state(&self, b: Ref<ID3D11BlendState>, f: *const f32, mask: u32) {
        let b = b.as_ref().cloned();
        let f = if f.is_null() {
            [1.0; 4]
        } else {
            // SAFETY: four floats.
            unsafe { [*f, *f.add(1), *f.add(2), *f.add(3)] }
        };
        self.with(|st| {
            st.snap.blend = b.clone();
            st.snap.blend_factor = f;
            st.snap.sample_mask = mask;
        });
        // SAFETY: replayed with our own copies.
        self.op(keep().of(b.as_ref()), move |c| unsafe {
            c.OMSetBlendState(b.as_ref(), Some(&f), mask)
        });
    }
    pub(crate) fn om_get_blend_state(
        &self,
        out: OutRef<ID3D11BlendState>,
        f: *mut f32,
        mask: *mut u32,
    ) {
        let (b, ff, m) = self.get(|st| {
            (
                st.snap.blend.clone(),
                st.snap.blend_factor,
                st.snap.sample_mask,
            )
        });
        let _ = out.write(b);
        // SAFETY: optional out pointers (four floats).
        unsafe {
            if !f.is_null() {
                std::ptr::copy_nonoverlapping(ff.as_ptr(), f, 4);
            }
            if !mask.is_null() {
                *mask = m;
            }
        }
    }
    pub(crate) fn om_set_depth_stencil_state(&self, d: Ref<ID3D11DepthStencilState>, r: u32) {
        let d = d.as_ref().cloned();
        self.with(|st| {
            st.snap.depth = d.clone();
            st.snap.stencil_ref = r;
        });
        // SAFETY: replayed with our own reference.
        self.op(keep().of(d.as_ref()), move |c| unsafe {
            c.OMSetDepthStencilState(d.as_ref(), r)
        });
    }
    pub(crate) fn om_get_depth_stencil_state(
        &self,
        out: OutRef<ID3D11DepthStencilState>,
        r: *mut u32,
    ) {
        let (d, rr) = self.get(|st| (st.snap.depth.clone(), st.snap.stencil_ref));
        let _ = out.write(d);
        if !r.is_null() {
            // SAFETY: optional out pointer.
            unsafe { *r = rr };
        }
    }
    pub(crate) fn so_set_targets(&self, n: u32, b: *const Option<ID3D11Buffer>, o: *const u32) {
        // SAFETY: the app passes `n` entries per non-null array.
        let (b, o) = unsafe { (items(b, n.min(4)), items(o, n.min(4))) };
        self.with(|st| {
            let mut all = vec![None; 4];
            put(&mut all, 0, &b);
            st.snap.so = all;
        });
        // targets bound by the list outlast it on the consumer (and DrawAuto reads their
        // filled sizes): the closures bind them on the immediate context's recorder
        if b.iter().any(Option::is_some) {
            self.par_serial(par::Why::StreamOutput);
        }
        // SAFETY: replayed with our own copies.
        self.op(keep().all(&b), move |c| unsafe {
            c.SOSetTargets(
                b.len() as u32,
                Some(b.as_ptr()),
                (!o.is_empty()).then_some(o.as_ptr()),
            )
        });
    }
    pub(crate) fn so_get_targets(&self, n: u32, out: *mut Option<ID3D11Buffer>) {
        let v = self.get(|st| st.snap.so.clone());
        // SAFETY: the app passes `n` slots.
        unsafe { write_out(out, &v, 0, n) };
    }
    pub(crate) fn set_predication(&self, p: Ref<ID3D11Predicate>, v: BOOL) {
        let p = p.as_ref().cloned();
        self.with(|st| {
            st.snap.predicate = p.clone();
            st.snap.predicate_value = v;
        });
        if self.par.is_some() {
            self.par_serial(par::Why::Predication);
        }
        // SAFETY: replayed with our own reference.
        self.op(keep().of(p.as_ref()), move |c| unsafe {
            c.SetPredication(p.as_ref(), v.as_bool())
        });
    }
    pub(crate) fn get_predication(&self, out: OutRef<ID3D11Predicate>, v: *mut BOOL) {
        let (p, vv) = self.get(|st| (st.snap.predicate.clone(), st.snap.predicate_value));
        let _ = out.write(p);
        if !v.is_null() {
            // SAFETY: optional out pointer.
            unsafe { *v = vv };
        }
    }
    pub(crate) fn clear_state(&self) {
        self.with(|st| st.snap = Snapshot::cleared());
        // SAFETY: replayed on a live context.
        self.op(Keep::default(), |c| unsafe { c.ClearState() });
    }

    // ---- work
    pub(crate) fn draw(&self, n: u32, s: u32) {
        // SAFETY: replayed on a live context.
        self.op(Keep::default(), move |c| unsafe { c.Draw(n, s) });
    }
    pub(crate) fn draw_indexed(&self, n: u32, s: u32, b: i32) {
        // SAFETY: as above.
        self.op(Keep::default(), move |c| unsafe { c.DrawIndexed(n, s, b) });
    }
    pub(crate) fn draw_instanced(&self, n: u32, i: u32, s: u32, si: u32) {
        // SAFETY: as above.
        self.op(Keep::default(), move |c| unsafe {
            c.DrawInstanced(n, i, s, si)
        });
    }
    pub(crate) fn draw_indexed_instanced(&self, n: u32, i: u32, s: u32, b: i32, si: u32) {
        // SAFETY: as above.
        self.op(Keep::default(), move |c| unsafe {
            c.DrawIndexedInstanced(n, i, s, b, si)
        });
    }
    pub(crate) fn draw_auto(&self) {
        // SAFETY: as above.
        self.op(Keep::default(), |c| unsafe { c.DrawAuto() });
    }
    pub(crate) fn draw_instanced_indirect(&self, b: Ref<ID3D11Buffer>, o: u32) {
        let b = b.as_ref().cloned();
        // SAFETY: replayed with our own reference.
        self.op(keep().of(b.as_ref()), move |c| unsafe {
            if let Some(b) = &b {
                c.DrawInstancedIndirect(b, o)
            }
        });
    }
    pub(crate) fn draw_indexed_instanced_indirect(&self, b: Ref<ID3D11Buffer>, o: u32) {
        let b = b.as_ref().cloned();
        // SAFETY: as above.
        self.op(keep().of(b.as_ref()), move |c| unsafe {
            if let Some(b) = &b {
                c.DrawIndexedInstancedIndirect(b, o)
            }
        });
    }
    pub(crate) fn dispatch(&self, x: u32, y: u32, z: u32) {
        // SAFETY: replayed on a live context.
        self.op(Keep::default(), move |c| unsafe { c.Dispatch(x, y, z) });
    }
    pub(crate) fn dispatch_indirect(&self, b: Ref<ID3D11Buffer>, o: u32) {
        let b = b.as_ref().cloned();
        // SAFETY: replayed with our own reference.
        self.op(keep().of(b.as_ref()), move |c| unsafe {
            if let Some(b) = &b {
                c.DispatchIndirect(b, o)
            }
        });
    }
    pub(crate) fn clear_render_target_view(
        &self,
        v: Ref<ID3D11RenderTargetView>,
        rgba: *const f32,
    ) {
        // a null view or color is ignored, as on the immediate context
        // SAFETY: `rgba`, when non-null, holds four floats (the API's contract).
        let (Some(v), Some(f)) = (v.as_ref().cloned(), unsafe { four(rgba) }) else {
            return;
        };
        // SAFETY: replayed with our own copies.
        self.op(keep().of(Some(&v)), move |c| unsafe {
            c.ClearRenderTargetView(&v, &f)
        });
    }
    pub(crate) fn clear_depth_stencil_view(
        &self,
        v: Ref<ID3D11DepthStencilView>,
        flags: u32,
        d: f32,
        s: u8,
    ) {
        let Some(v) = v.as_ref().cloned() else { return };
        // SAFETY: as above.
        self.op(keep().of(Some(&v)), move |c| unsafe {
            c.ClearDepthStencilView(&v, flags, d, s)
        });
    }
    pub(crate) fn clear_unordered_access_view_uint(
        &self,
        v: Ref<ID3D11UnorderedAccessView>,
        x: *const u32,
    ) {
        // SAFETY: `x`, when non-null, holds four values (the API's contract).
        let (Some(v), Some(x)) = (v.as_ref().cloned(), unsafe { four(x) }) else {
            return;
        };
        // SAFETY: as above.
        self.op(keep().of(Some(&v)), move |c| unsafe {
            c.ClearUnorderedAccessViewUint(&v, &x)
        });
    }
    pub(crate) fn clear_unordered_access_view_float(
        &self,
        v: Ref<ID3D11UnorderedAccessView>,
        x: *const f32,
    ) {
        // SAFETY: `x`, when non-null, holds four values (the API's contract).
        let (Some(v), Some(x)) = (v.as_ref().cloned(), unsafe { four(x) }) else {
            return;
        };
        // SAFETY: as above.
        self.op(keep().of(Some(&v)), move |c| unsafe {
            c.ClearUnorderedAccessViewFloat(&v, &x)
        });
    }
    pub(crate) fn copy_resource(&self, d: Ref<ID3D11Resource>, s: Ref<ID3D11Resource>) {
        let (Some(d), Some(s)) = (d.as_ref().cloned(), s.as_ref().cloned()) else {
            return;
        };
        let cpu = cpu_visible(&d) || cpu_visible(&s);
        // SAFETY: as above.
        self.op_cpu(
            cpu,
            par::Cut::Copy,
            keep().of(Some(&d)).of(Some(&s)),
            move |c| unsafe { c.CopyResource(&d, &s) },
        );
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors ID3D11DeviceContext::CopySubresourceRegion's parameter list"
    )]
    pub(crate) fn copy_subresource_region(
        &self,
        d: Ref<ID3D11Resource>,
        ds: u32,
        x: u32,
        y: u32,
        z: u32,
        s: Ref<ID3D11Resource>,
        ss: u32,
        b: *const D3D11_BOX,
    ) {
        self.copy_subresource_region1(d, ds, x, y, z, s, ss, b, 0)
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors ID3D11DeviceContext1::CopySubresourceRegion1's parameter list"
    )]
    pub(crate) fn copy_subresource_region1(
        &self,
        d: Ref<ID3D11Resource>,
        ds: u32,
        x: u32,
        y: u32,
        z: u32,
        s: Ref<ID3D11Resource>,
        ss: u32,
        b: *const D3D11_BOX,
        flags: u32,
    ) {
        let (Some(d), Some(s)) = (d.as_ref().cloned(), s.as_ref().cloned()) else {
            return;
        };
        // SAFETY: optional box.
        let b = unsafe { b.as_ref() }.copied();
        let cpu = cpu_visible(&d) || cpu_visible(&s);
        // SAFETY: replayed with our own copies.
        self.op_cpu(
            cpu,
            par::Cut::Copy,
            keep().of(Some(&d)).of(Some(&s)),
            move |c| unsafe {
                c.CopySubresourceRegion1(
                    &d,
                    ds,
                    x,
                    y,
                    z,
                    &s,
                    ss,
                    b.as_ref().map(|b| b as *const _),
                    flags,
                )
            },
        );
    }
    pub(crate) fn update_subresource(
        &self,
        d: Ref<ID3D11Resource>,
        sub: u32,
        b: *const D3D11_BOX,
        data: *const c_void,
        row: u32,
        depth: u32,
    ) {
        self.update_subresource1(d, sub, b, data, row, depth, 0)
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors ID3D11DeviceContext1::UpdateSubresource1's parameter list"
    )]
    pub(crate) fn update_subresource1(
        &self,
        d: Ref<ID3D11Resource>,
        sub: u32,
        b: *const D3D11_BOX,
        data: *const c_void,
        row: u32,
        depth: u32,
        flags: u32,
    ) {
        let Some(d) = d.as_ref().cloned() else { return };
        if data.is_null() {
            return;
        }
        // SAFETY: optional box.
        let bx = unsafe { b.as_ref() }.copied();
        let len = update_len(&d, sub, bx.as_ref(), row, depth);
        if len == 0 {
            return;
        }
        // SAFETY: the app passes the bytes the box (or subresource) covers.
        let bytes: Box<[u8]> = unsafe { std::slice::from_raw_parts(data as *const u8, len) }.into();
        // a buffer's bytes as the immediate context writes them: [left, min(right, size))
        let info = resource_info(&d);
        let range = (info.dim == D3D11_RESOURCE_DIMENSION_BUFFER).then(|| {
            let box6 = bx.map(|b| [b.left, b.top, b.front, b.right, b.bottom, b.back]);
            crate::format::update_buffer_range(info.byte_width, box6).unwrap_or((0, 0))
        });
        // a small GPU-only texture upload is recorded into the chunk (no CPU state changes at
        // execution, no heap staging at the splice); a buffer's, a CPU-visible texture's or a
        // large one is a step
        let in_chunk = self.par.is_some()
            && range.is_none()
            && bytes.len() <= crate::recorder::INLINE_MAX
            && !cpu_visible(&d);
        let copy = (self.par.is_some() && !in_chunk).then(|| (d.clone(), bytes.clone()));
        let k = keep().of(Some(&d));
        // SAFETY: replayed with our own copies.
        let f = move |c: &ID3D11DeviceContext1| unsafe {
            c.UpdateSubresource1(
                &d,
                sub,
                bx.as_ref().map(|b| b as *const _),
                bytes.as_ptr().cast(),
                row,
                depth,
                flags,
            )
        };
        if in_chunk {
            self.op(k, f);
            return;
        }
        let at = self.op_at(k, f);
        if let Some((d, bytes)) = copy {
            match range {
                Some((l, r)) if l < r && bytes.len() >= r - l => {
                    let part: Box<[u8]> = bytes[..r - l].into();
                    let whole = (l == 0 && r == info.byte_width as usize).then_some(&part[..]);
                    self.par_write(&d, whole, || vec![(l as u32, part.clone())], None, at);
                }
                // nothing written (an empty box)
                Some(_) => {}
                None => self.par_write(&d, None, Vec::new, None, at),
            }
        }
    }
    pub(crate) fn copy_structure_count(
        &self,
        d: Ref<ID3D11Buffer>,
        o: u32,
        v: Ref<ID3D11UnorderedAccessView>,
    ) {
        let (Some(d), Some(v)) = (d.as_ref().cloned(), v.as_ref().cloned()) else {
            return;
        };
        let cpu = cpu_visible((&d).into());
        // SAFETY: replayed with our own copies.
        self.op_cpu(
            cpu,
            par::Cut::Copy,
            keep().of(Some(&d)).of(Some(&v)),
            move |c| unsafe { c.CopyStructureCount(&d, o, &v) },
        );
    }
    pub(crate) fn resolve_subresource(
        &self,
        d: Ref<ID3D11Resource>,
        ds: u32,
        s: Ref<ID3D11Resource>,
        ss: u32,
        f: DXGI_FORMAT,
    ) {
        let (Some(d), Some(s)) = (d.as_ref().cloned(), s.as_ref().cloned()) else {
            return;
        };
        let cpu = cpu_visible(&d) || cpu_visible(&s);
        // SAFETY: as above.
        self.op_cpu(
            cpu,
            par::Cut::Copy,
            keep().of(Some(&d)).of(Some(&s)),
            move |c| unsafe { c.ResolveSubresource(&d, ds, &s, ss, f) },
        );
    }
    pub(crate) fn generate_mips(&self, v: Ref<ID3D11ShaderResourceView>) {
        let Some(v) = v.as_ref().cloned() else { return };
        // SAFETY: as above.
        self.op(keep().of(Some(&v)), move |c| unsafe { c.GenerateMips(&v) });
    }
    // Discards (`VMMATE_D3D11_CAPS=next`, DiscardAPIsSeenByDriver; dropped as before
    // otherwise): replayed like every other call, so the executor's DontCare loads and stores
    // reach multithreaded titles too.
    pub(crate) fn discard_resource(&self, r: Ref<ID3D11Resource>) {
        let Some(r) = r.as_ref().cloned() else { return };
        if !super::caps11_next(&self.device) {
            return;
        }
        // SAFETY: as above.
        self.op(keep().of(Some(&r)), move |c| unsafe {
            c.DiscardResource(&r)
        });
    }
    pub(crate) fn discard_view(&self, v: Ref<ID3D11View>) {
        let Some(v) = v.as_ref().cloned() else { return };
        if !super::caps11_next(&self.device) {
            return;
        }
        // SAFETY: as above.
        self.op(keep().of(Some(&v)), move |c| unsafe { c.DiscardView(&v) });
    }
    pub(crate) fn discard_view1(&self, v: Ref<ID3D11View>, r: *const RECT, n: u32) {
        let Some(v) = v.as_ref().cloned() else { return };
        if !super::caps11_next(&self.device) {
            return;
        }
        // SAFETY: `n` rectangles at a non-null `r` (the API's contract).
        let rects = (!r.is_null() && n > 0)
            .then(|| unsafe { std::slice::from_raw_parts(r, n as usize) }.to_vec());
        // SAFETY: as above.
        self.op(keep().of(Some(&v)), move |c| unsafe {
            c.DiscardView1(&v, rects.as_deref())
        });
    }
    pub(crate) fn begin(&self, a: Ref<ID3D11Asynchronous>) {
        let Some(a) = a.as_ref().cloned() else { return };
        self.par_query(&a);
        // SAFETY: as above.
        let at = self.op_at(keep().of(Some(&a)), move |c| unsafe { c.Begin(&a) });
        if self.par.is_some() {
            self.par_step(at, None);
        }
    }
    pub(crate) fn end(&self, a: Ref<ID3D11Asynchronous>) {
        let Some(a) = a.as_ref().cloned() else { return };
        self.par_query(&a);
        // SAFETY: as above.
        let at = self.op_at(keep().of(Some(&a)), move |c| unsafe { c.End(&a) });
        if self.par.is_some() {
            self.par_step(at, None);
        }
    }
    /// Queries run on the immediate context at the splice (steps), except the ones that count
    /// the list's draws on the producer side (pipeline and stream-output statistics): those
    /// make the list replay from its closures.
    fn par_query(&self, a: &ID3D11Asynchronous) {
        if self.par.is_none() {
            return;
        }
        let counts = query_core(a).is_some_and(|q| {
            matches!(
                q.desc.Query,
                D3D11_QUERY_PIPELINE_STATISTICS
                    | D3D11_QUERY_SO_STATISTICS
                    | D3D11_QUERY_SO_STATISTICS_STREAM0
                    | D3D11_QUERY_SO_STATISTICS_STREAM1
                    | D3D11_QUERY_SO_STATISTICS_STREAM2
                    | D3D11_QUERY_SO_STATISTICS_STREAM3
                    | D3D11_QUERY_SO_OVERFLOW_PREDICATE
                    | D3D11_QUERY_SO_OVERFLOW_PREDICATE_STREAM0
                    | D3D11_QUERY_SO_OVERFLOW_PREDICATE_STREAM1
                    | D3D11_QUERY_SO_OVERFLOW_PREDICATE_STREAM2
                    | D3D11_QUERY_SO_OVERFLOW_PREDICATE_STREAM3
            )
        });
        if counts {
            self.par_serial(par::Why::Counters);
        }
    }
    /// Queries are read on the immediate context only.
    pub(crate) fn get_data(
        &self,
        _a: Ref<ID3D11Asynchronous>,
        _d: *mut c_void,
        _n: u32,
        _f: u32,
    ) -> Result<()> {
        Err(DXGI_ERROR_INVALID_CALL.into())
    }

    /// Deferred maps: WRITE_DISCARD (and NO_OVERWRITE after it) of dynamic resources; the
    /// app writes into memory of ours, copied in at execution (a WRITE_DISCARD there).
    pub(crate) fn map(
        &self,
        r: Ref<ID3D11Resource>,
        sub: u32,
        ty: D3D11_MAP,
        _flags: u32,
        out: *mut D3D11_MAPPED_SUBRESOURCE,
    ) -> Result<()> {
        let r = r.ok()?;
        if out.is_null() || !matches!(ty, D3D11_MAP_WRITE_DISCARD | D3D11_MAP_WRITE_NO_OVERWRITE) {
            return Err(E_INVALIDARG.into());
        }
        let info = resource_info(r);
        if info.usage != crate::resdesc::USAGE_DYNAMIC {
            return Err(E_INVALIDARG.into());
        }
        let (len, row, slice) = if info.dim == D3D11_RESOURCE_DIMENSION_BUFFER {
            (info.byte_width as usize, info.byte_width, info.byte_width)
        } else {
            let Some(shape) = info.shape else {
                return Err(E_INVALIDARG.into());
            };
            let g = shape.sub(sub);
            let slice = g.row_bytes * g.rows;
            (slice * g.slices, g.row_bytes as u32, slice as u32)
        };
        let key = r.as_raw() as usize;
        // NO_OVERWRITE on a buffer starts from what this list's last Unmap left, and needs
        // an earlier DISCARD in the list (D3D11's rule for deferred contexts), whatever
        // VMMATE_D3D11_CAPS says: zeros there corrupted vertex, index and constant rings.
        // NO_OVERWRITE on a texture: refused under next, zeros as before otherwise.
        let buffer = info.dim == D3D11_RESOURCE_DIMENSION_BUFFER;
        if ty == D3D11_MAP_WRITE_NO_OVERWRITE && !buffer && super::caps11_next(&self.device) {
            return Err(E_INVALIDARG.into());
        }
        let mut mem = if ty == D3D11_MAP_WRITE_NO_OVERWRITE && buffer {
            let mut found = None;
            self.with(|st| {
                found = st
                    .last
                    .iter()
                    .find(|l| (l.0, l.1) == (key, sub))
                    .map(|l| l.2.clone());
            });
            found
                .filter(|m| m.len() == len)
                .ok_or(Error::from(E_INVALIDARG))?
        } else {
            vec![0u8; len].into_boxed_slice()
        };
        let p = mem.as_mut_ptr();
        self.with(|st| {
            st.maps.retain(|m| (m.0, m.1) != (key, sub));
            st.maps.push((key, sub, ty, mem, row));
        });
        // SAFETY: checked non-null; the memory lives until Unmap.
        unsafe {
            *out = D3D11_MAPPED_SUBRESOURCE {
                pData: p.cast(),
                RowPitch: row,
                DepthPitch: slice,
            }
        };
        Ok(())
    }
    pub(crate) fn unmap(&self, r: Ref<ID3D11Resource>, sub: u32) {
        let Some(r) = r.as_ref().cloned() else { return };
        let key = r.as_raw() as usize;
        let mut taken = None;
        self.with(|st| {
            if let Some(i) = st.maps.iter().position(|m| (m.0, m.1) == (key, sub)) {
                taken = Some(st.maps.swap_remove(i));
            }
        });
        let Some((_, _, ty, mem, row)) = taken else {
            return;
        };
        let mut mem = mem;
        if resource_info(&r).dim == D3D11_RESOURCE_DIMENSION_BUFFER {
            // (buffers only: textures never map NO_OVERWRITE) the list's bytes become this
            // map's; a NO_OVERWRITE replays only the 64-byte granules it changed, so the
            // slots the GPU may still read stay untouched and the list keeps only those
            let len = mem.len();
            let mut parts: Option<Vec<(usize, Box<[u8]>)>> = None;
            let mut rest = Some(mem);
            // the list's whole view of the buffer after this map (VMMATE_D3D11_DEFERRED_PAR)
            let mut full: Option<Box<[u8]>> = None;
            let par = self.par.is_some();
            self.with(|st| {
                let Some(new) = rest.take() else { return };
                match st.last.iter_mut().find(|l| (l.0, l.1) == (key, sub)) {
                    Some(l) if ty == D3D11_MAP_WRITE_NO_OVERWRITE => {
                        parts = Some(
                            crate::d3d11caps::changed_ranges(&l.2, &new)
                                .into_iter()
                                .map(|rg| (rg.start, new[rg].into()))
                                .collect(),
                        );
                        if par {
                            full = Some(new.clone());
                        }
                        l.2 = new;
                    }
                    Some(l) => {
                        l.2.clone_from(&new);
                        rest = Some(new);
                    }
                    None => {
                        st.last.push((key, sub, new.clone()));
                        rest = Some(new);
                    }
                }
            });
            if let Some(parts) = parts {
                let copy: Option<par::Parts> =
                    par.then(|| parts.iter().map(|(o, b)| (*o as u32, b.clone())).collect());
                let res: ID3D11Resource = r.clone();
                // SAFETY: replayed on a live context: NO_OVERWRITE maps the same buffer's
                // current memory there, checked to hold its ByteWidth (`len`) bytes; every
                // part lies inside them (changed_ranges of two `len`-byte copies).
                let at = self.op_at(keep().of(Some(&r)), move |c| unsafe {
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    if c.Map(&r, sub, ty, 0, Some(&mut m)).is_err() || m.pData.is_null() {
                        return;
                    }
                    if (m.RowPitch as usize) >= len {
                        let dst = m.pData as *mut u8;
                        for (off, bytes) in &parts {
                            std::ptr::copy_nonoverlapping(
                                bytes.as_ptr(),
                                dst.add(*off),
                                bytes.len(),
                            );
                        }
                    }
                    c.Unmap(&r, sub);
                });
                if let Some(copy) = copy {
                    self.par_write(&res, full.as_deref(), || copy, Some(false), at);
                }
                return;
            }
            let Some(m) = rest else { return };
            mem = m;
        }
        let res: ID3D11Resource = r.clone();
        let copy = self.par.is_some().then(|| mem.clone());
        // SAFETY: replayed on a live context: map the same subresource there and copy
        // our bytes in, row by row (the target's pitch may differ).
        let at = self.op_at(keep().of(Some(&r)), move |c| unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if c.Map(&r, sub, ty, 0, Some(&mut m)).is_err() || m.pData.is_null() {
                return;
            }
            let rows = mem.len() / row.max(1) as usize;
            let dst = m.pData as *mut u8;
            if m.RowPitch == row {
                std::ptr::copy_nonoverlapping(mem.as_ptr(), dst, mem.len());
            } else {
                let n = row.min(m.RowPitch) as usize;
                for y in 0..rows {
                    std::ptr::copy_nonoverlapping(
                        mem.as_ptr().add(y * row as usize),
                        dst.add(y * m.RowPitch as usize),
                        n,
                    );
                }
            }
            c.Unmap(&r, sub);
        });
        if let Some(mem) = copy {
            let buffer = resource_info(&res).dim == D3D11_RESOURCE_DIMENSION_BUFFER;
            let whole = buffer.then_some(&mem[..]);
            let discard = ty == D3D11_MAP_WRITE_DISCARD;
            self.par_write(&res, whole, || vec![(0, mem.clone())], Some(discard), at);
        }
    }

    pub(crate) fn finish_command_list(
        &self,
        restore: BOOL,
        out: OutRef<ID3D11CommandList>,
    ) -> Result<()> {
        let mut ops = Vec::new();
        let mut holds = refs::ListHolds::default();
        let mut next = None;
        self.with(|st| {
            ops = std::mem::take(&mut st.ops);
            holds = std::mem::take(&mut st.holds);
            // the next list's first map of each resource is a DISCARD again, and a map
            // still open does not carry into it
            st.last.clear();
            st.maps.clear();
            if restore.as_bool() {
                // the next list starts from the state this one ended in
                next = Some(st.snap.clone_state());
            } else {
                st.snap = Snapshot::cleared();
            }
        });
        let par = if self.par.is_some() {
            self.par_finish()
        } else {
            None
        };
        if let Some(snap) = next {
            // the next list starts with this one's stream-output targets or predicate bound:
            // it replays, as a list binding them itself does
            if snap.so.iter().any(Option::is_some) {
                self.par_serial(par::Why::StreamOutput);
            } else if snap.predicate.is_some() {
                self.par_serial(par::Why::Predication);
            }
            // SAFETY: replayed on a live context.
            self.op(snap.keep(), move |c| unsafe { snap.apply(c) });
        }
        out.write(Some(
            CommandList {
                device: self.device.clone(),
                ops: Arc::new(Ops(ops, holds)),
                par,
                private: Private::default(),
            }
            .into(),
        ))
    }
    /// Recording another command list: its operations run here at execution; the state
    /// afterwards is this context's (restore) or the cleared one.
    pub(crate) fn execute_command_list(&self, l: Ref<ID3D11CommandList>, restore: BOOL) {
        let Some(list) = l
            .as_ref()
            .and_then(|l| l.cast_object_ref::<CommandList>().ok())
        else {
            return;
        };
        if self.par.is_some() {
            self.par_serial(par::Why::NestedList);
        }
        // the nested list may DISCARD what this one maps NO_OVERWRITE next: start over
        self.with(|st| st.last.clear());
        let ops = list.ops.clone();
        let keep = l.as_ref().cloned();
        let snap = self.get(|st| Some(st.snap.clone_state()));
        let restore = restore.as_bool();
        // the nested list keeps its own objects (its `Ops`, shared); the restored state's here
        let k = snap.as_ref().map_or_else(Keep::default, Snapshot::keep);
        // SAFETY: replayed on a live context with our own references.
        self.op(k, move |c| unsafe {
            let _keep = &keep;
            c.ClearState();
            for op in &ops.0 {
                op(c);
            }
            match (&snap, restore) {
                (Some(s), true) => s.apply(c),
                _ => c.ClearState(),
            }
        });
        if !restore {
            self.with(|st| st.snap = Snapshot::cleared());
        }
    }
    /// A deferred context has no state object of its own: the state is reset and no
    /// previous state is returned.
    pub(crate) fn swap_device_context_state(
        &self,
        s: Ref<ID3DDeviceContextState>,
        prev: OutRef<ID3DDeviceContextState>,
    ) {
        let _ = prev.write(None);
        if s.as_ref().is_some() {
            self.clear_state();
        }
    }
    pub(crate) fn set_resource_min_lod(&self, _r: Ref<ID3D11Resource>, _lod: f32) {}
    pub(crate) fn get_resource_min_lod(&self, _r: Ref<ID3D11Resource>) -> f32 {
        0.0
    }
    /// ClearView (`VMMATE_D3D11_CAPS=next`; dropped as before otherwise): replayed with the
    /// colour and rectangles copied. A non-zero count with no rectangles is dropped, as the
    /// immediate context drops it.
    pub(crate) fn clear_view(&self, v: Ref<ID3D11View>, c: *const f32, r: *const RECT, n: u32) {
        if !super::caps11_next(&self.device) || (n > 0 && r.is_null()) {
            return;
        }
        // SAFETY: `c`, when non-null, holds four floats (the API's contract).
        let (Some(v), Some(c)) = (v.as_ref().cloned(), unsafe { four(c) }) else {
            return;
        };
        // SAFETY: `n` rectangles at `r` (non-null when n > 0, checked).
        let rects = (n > 0).then(|| unsafe { std::slice::from_raw_parts(r, n as usize) }.to_vec());
        // SAFETY: a live view.
        let cpu = self.par.is_some() && unsafe { v.GetResource() }.is_ok_and(|r| cpu_visible(&r));
        // SAFETY: as above.
        self.op_cpu(
            cpu,
            par::Cut::ClearView,
            keep().of(Some(&v)),
            move |ctx| unsafe { ctx.ClearView(&v, &c, rects.as_deref()) },
        );
    }
}

/// The objects an operation captures, for the list's hidden references (`refs::ListHolds`):
/// collected only with `VMMATE_D3D11_LIST_REFS=1` (off: nothing, no allocation).
#[derive(Default)]
pub(crate) struct Keep(Option<refs::Few>);

/// An empty `Keep` that collects when the switch is on.
fn keep() -> Keep {
    Keep(refs::list_refs_on().then(refs::Few::default))
}

impl Keep {
    fn of<I: Interface>(mut self, i: Option<&I>) -> Keep {
        if let (Some(f), Some(i)) = (&mut self.0, i) {
            f.push(i.as_raw() as usize);
        }
        self
    }
    fn all<I: Interface>(mut self, v: &[Option<I>]) -> Keep {
        if let Some(f) = &mut self.0 {
            for i in v.iter().flatten() {
                f.push(i.as_raw() as usize);
            }
        }
        self
    }
    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().flat_map(|f| f.iter())
    }
}

impl Snapshot {
    /// Every object the state binds (a restoring operation captures them all).
    fn keep(&self) -> Keep {
        let mut k = keep()
            .of(self.layout.as_ref())
            .all(&self.vbs)
            .of(self.ib.as_ref())
            .of(self.vs.as_ref())
            .of(self.hs.as_ref())
            .of(self.ds.as_ref())
            .of(self.gs.as_ref())
            .of(self.ps.as_ref())
            .of(self.cs.as_ref())
            .all(&self.cs_uavs)
            .of(self.rs.as_ref())
            .all(&self.rtvs)
            .of(self.dsv.as_ref())
            .all(&self.ps_uavs)
            .of(self.blend.as_ref())
            .of(self.depth.as_ref())
            .all(&self.so)
            .of(self.predicate.as_ref());
        for i in 0..6 {
            k = k
                .all(&self.cbs[i])
                .all(&self.srvs[i])
                .all(&self.samplers[i]);
        }
        k
    }

    /// A copy of every binding (new references).
    pub(super) fn clone_state(&self) -> Snapshot {
        Snapshot {
            layout: self.layout.clone(),
            vbs: self.vbs.clone(),
            strides: self.strides.clone(),
            offsets: self.offsets.clone(),
            ib: self.ib.clone(),
            ib_format: self.ib_format,
            ib_offset: self.ib_offset,
            topology: self.topology,
            vs: self.vs.clone(),
            hs: self.hs.clone(),
            ds: self.ds.clone(),
            gs: self.gs.clone(),
            ps: self.ps.clone(),
            cs: self.cs.clone(),
            cbs: self.cbs.clone(),
            cb_first: self.cb_first.clone(),
            cb_num: self.cb_num.clone(),
            srvs: self.srvs.clone(),
            samplers: self.samplers.clone(),
            cs_uavs: self.cs_uavs.clone(),
            rs: self.rs.clone(),
            viewports: self.viewports.clone(),
            scissors: self.scissors.clone(),
            rtvs: self.rtvs.clone(),
            dsv: self.dsv.clone(),
            ps_uavs: self.ps_uavs.clone(),
            blend: self.blend.clone(),
            blend_factor: self.blend_factor,
            sample_mask: self.sample_mask,
            depth: self.depth.clone(),
            stencil_ref: self.stencil_ref,
            so: self.so.clone(),
            predicate: self.predicate.clone(),
            predicate_value: self.predicate_value,
        }
    }
}
