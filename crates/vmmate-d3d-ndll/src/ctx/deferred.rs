//! Deferred contexts and command lists (ID3D11Device::CreateDeferredContext): a port of vmmate-d3d's
//! com/deferred.rs serial path (VMMATE_D3D11_DEFERRED_PAR=0).
//!
//! A deferred context records each call as an operation on "some immediate context", with the app's
//! arrays and data copied at record time, and keeps the pipeline state the calls describe in a
//! [Snapshot] for its Get* methods. FinishCommandList hands the operations to a [List];
//! ExecuteCommandList replays them on the immediate context ([execute]: from the cleared state, then
//! the context's own state again or the cleared state, as D3D11 specifies) or records them into
//! another deferred context ([Def::execute]). The objects an operation uses are held for the list's
//! life (one hold per object per list, com/refs.rs ListHolds) and given back when the list or the
//! context is destroyed (device::destroy).

use std::collections::HashSet;
use std::sync::Arc;

use vmmate_gpucmd::cmd::{self as gc, ShaderStage, limits};

use super::hold::{self, stage_slot};
use super::imm::{Imm, Output};
use super::world::World;
use crate::objects::{ContextState, Obj};
use crate::recorder::{Holds, SavedState};
use crate::table::{Handle, Kind};

/// One recorded call, replayed on the context that executes the command list.
pub type Op = Box<dyn Fn(&mut Imm, &mut World<'_>) + Send + Sync>;

const STAGES: usize = 6;
const CB: usize = limits::CONSTANT_BUFFERS as usize;
const VB: usize = limits::VERTEX_BUFFERS as usize;

/// The stages in the order com.rs Snapshot::apply sets them.
const APPLY_ORDER: [ShaderStage; STAGES] = [
    ShaderStage::Vertex,
    ShaderStage::Hull,
    ShaderStage::Domain,
    ShaderStage::Geometry,
    ShaderStage::Pixel,
    ShaderStage::Compute,
];

/// Every piece of state an app can set on a deferred context (com.rs Snapshot): the bound objects
/// in [hold]'s slot layout, as the immediate context keeps them in the recorder's holds, and the
/// values beside them. Its objects are held by the list's operations that bound them.
#[derive(Clone)]
pub struct Snapshot {
    /// hold::COUNT slots.
    pub slots: Vec<Option<Handle>>,
    pub strides: [u32; VB],
    pub offsets: [u32; VB],
    pub ib_format: u32,
    pub ib_offset: u32,
    pub topology: u32,
    /// Per wire stage: *SetConstantBuffers1's first constants and counts (0 when set without).
    pub cb_first: [[u32; CB]; STAGES],
    pub cb_num: [[u32; CB]; STAGES],
    pub viewports: Vec<gc::Viewport>,
    pub scissors: Vec<gc::Rect>,
    pub blend_factor: [f32; 4],
    pub sample_mask: u32,
    pub stencil_ref: u32,
    pub predication: (Option<Handle>, bool),
}

impl Snapshot {
    /// The state of a context after ClearState.
    pub fn cleared() -> Snapshot {
        Snapshot {
            slots: vec![None; hold::COUNT],
            strides: [0; VB],
            offsets: [0; VB],
            ib_format: 0,
            ib_offset: 0,
            topology: 0,
            cb_first: [[0; CB]; STAGES],
            cb_num: [[0; CB]; STAGES],
            viewports: Vec::new(),
            scissors: Vec::new(),
            blend_factor: [1.0; 4],
            sample_mask: u32::MAX,
            stencil_ref: 0,
            predication: (None, false),
        }
    }

    /// Slots base + start + i of a table of limit slots take items (none past the table).
    pub fn put(&mut self, base: usize, limit: u32, start: u32, items: &[Option<Handle>]) {
        for (i, v) in items.iter().enumerate() {
            let at = start as usize + i;
            if at < limit as usize
                && let Some(s) = self.slots.get_mut(base + at)
            {
                *s = *v;
            }
        }
    }

    /// The table of limit slots at base becomes items from slot start on, empty elsewhere.
    pub fn replace(&mut self, base: usize, limit: u32, start: u32, items: &[Option<Handle>]) {
        if let Some(t) = self.slots.get_mut(base..base + limit as usize) {
            t.fill(None);
        }
        self.put(base, limit, start, items);
    }

    pub fn one(&self, slot: usize) -> Option<Handle> {
        self.slots.get(slot).copied().flatten()
    }

    /// The bound objects of slots base + start .. base + start + n, cut at limit (as
    /// [Imm::held_range]).
    pub fn range(&self, base: usize, limit: u32, start: u32, n: u32) -> Vec<Option<Handle>> {
        let live = limit.saturating_sub(start).min(n) as usize;
        (0..live)
            .map(|i| self.one(base + start as usize + i))
            .collect()
    }

    /// Every object the state binds (a restoring operation keeps them all).
    pub fn handles(&self) -> impl Iterator<Item = Handle> + '_ {
        self.slots
            .iter()
            .flatten()
            .copied()
            .chain(self.predication.0)
    }

    /// Sets this state on c from the cleared state (com.rs Snapshot::apply: the same calls in the
    /// same order, only the bound slots of each table).
    pub fn apply(&self, c: &mut Imm, w: &mut World<'_>) {
        let bound = |base: usize, limit: u32| {
            (0..limit as usize)
                .rposition(|i| self.one(base + i).is_some())
                .map_or(0, |i| i + 1)
        };
        let table = |base: usize, n: usize| -> Vec<Option<Handle>> {
            (0..n).map(|i| self.one(base + i)).collect()
        };
        c.clear_state(w);
        c.ia_set_input_layout(w, self.one(hold::LAYOUT));
        let n = bound(hold::VB, limits::VERTEX_BUFFERS);
        if n > 0 {
            c.ia_set_vertex_buffers(
                w,
                0,
                &table(hold::VB, n),
                &self.strides[..n],
                &self.offsets[..n],
            );
        }
        c.ia_set_index_buffer(w, self.one(hold::IB), self.ib_format, self.ib_offset);
        c.ia_set_primitive_topology(w, self.topology);
        for s in APPLY_ORDER {
            c.set_shader(w, s, self.one(hold::SHADER + stage_slot(s)));
        }
        for s in APPLY_ORDER {
            let st = stage_slot(s);
            let base = hold::CB + st * CB;
            let n = bound(base, limits::CONSTANT_BUFFERS);
            if n > 0 {
                let r = (&self.cb_first[st][..n], &self.cb_num[st][..n]);
                c.set_constant_buffers(w, s, 0, &table(base, n), Some(r));
            }
            let base = hold::SRV + st * limits::SHADER_RESOURCES as usize;
            let n = bound(base, limits::SHADER_RESOURCES);
            if n > 0 {
                c.set_shader_resources(w, s, 0, &table(base, n));
            }
            let base = hold::SAMPLER + st * limits::SAMPLERS as usize;
            let n = bound(base, limits::SAMPLERS);
            if n > 0 {
                c.set_samplers(w, s, 0, &table(base, n));
            }
        }
        let n = bound(hold::CS_UAV, limits::UAVS);
        if n > 0 {
            c.cs_set_unordered_access_views(w, 0, &table(hold::CS_UAV, n), None);
        }
        c.rs_set_state(w, self.one(hold::RAST));
        if !self.viewports.is_empty() {
            c.rs_set_viewports(w, &self.viewports);
        }
        if !self.scissors.is_empty() {
            c.rs_set_scissor_rects(w, &self.scissors);
        }
        let n = bound(hold::RTV, limits::RENDER_TARGETS);
        let u = bound(hold::PS_UAV, limits::UAVS).max(n);
        let dsv = self.one(hold::DSV);
        if n > 0 || u > n || dsv.is_some() {
            let uavs: Vec<Option<Handle>> = (n..u).map(|i| self.one(hold::PS_UAV + i)).collect();
            c.om_set_render_targets_and_unordered_access_views(
                w,
                n as u32,
                &table(hold::RTV, n),
                dsv,
                n as u32,
                (u - n) as u32,
                &uavs,
                None,
            );
        }
        c.om_set_blend_state(
            w,
            self.one(hold::BLEND),
            Some(self.blend_factor),
            self.sample_mask,
        );
        c.om_set_depth_stencil_state(w, self.one(hold::DEPTH), self.stencil_ref);
        let n = bound(hold::SO, 4);
        if n > 0 {
            c.so_set_targets(w, &table(hold::SO, n), &[0; 4][..n]);
        }
        if self.predication.0.is_some() {
            c.set_predication(w, self.predication.0, self.predication.1);
        }
    }
}

/// The transfer family's per-list state on a deferred context (com/deferred.rs DeferredState's
/// maps and last).
pub use super::xfer::xfer_def::DefMaps;

/// A deferred context's state (com/deferred.rs DeferredState).
pub struct Def {
    ops: Vec<Op>,
    /// The objects this list's operations use, each held once (in first-use order).
    holds: Vec<Handle>,
    held: HashSet<u32>,
    pub snap: Snapshot,
    pub maps: DefMaps,
}

impl Default for Def {
    fn default() -> Def {
        Def {
            ops: Vec::new(),
            holds: Vec::new(),
            held: HashSet::new(),
            snap: Snapshot::cleared(),
            maps: DefMaps::default(),
        }
    }
}

impl Def {
    /// Records a call; keep: the objects op uses (held for the list's life).
    pub fn record(&mut self, w: &mut World<'_>, keep: impl IntoIterator<Item = Handle>, op: Op) {
        for h in keep {
            if !self.held.contains(&h.0) && w.hold(h) {
                self.held.insert(h.0);
                self.holds.push(h);
            }
        }
        self.ops.push(op);
    }

    /// The objects the operations recorded so far hold.
    pub fn held(&self) -> &[Handle] {
        &self.holds
    }

    pub fn clear_state(&mut self, w: &mut World<'_>) {
        self.snap = Snapshot::cleared();
        self.record(w, [], Box::new(|c, w| c.clear_state(w)));
    }

    /// FinishCommandList: the operations and their holds go to the list; the next list starts from
    /// this one's final state (restore: an operation applying it) or the cleared one.
    pub fn finish(&mut self, w: &mut World<'_>, restore: bool) -> List {
        let list = List {
            ops: Arc::new(std::mem::take(&mut self.ops)),
            holds: std::mem::take(&mut self.holds),
        };
        self.held.clear();
        self.maps.list_ended();
        if restore {
            let snap = self.snap.clone();
            let keep: Vec<Handle> = snap.handles().collect();
            self.record(w, keep, Box::new(move |c, w| snap.apply(c, w)));
        } else {
            self.snap = Snapshot::cleared();
        }
        list
    }

    /// ExecuteCommandList on this deferred context: the list (held, so its own holds stay) runs at
    /// execution from the cleared state; afterwards the state is this context's (restore) or the
    /// cleared one.
    pub fn execute(&mut self, w: &mut World<'_>, list: Handle, ops: Arc<Vec<Op>>, restore: bool) {
        self.maps.nested();
        let snap = restore.then(|| self.snap.clone());
        let keep: Vec<Handle> = std::iter::once(list)
            .chain(snap.iter().flat_map(Snapshot::handles))
            .collect();
        self.record(
            w,
            keep,
            Box::new(move |c, w| {
                c.clear_state(w);
                for op in ops.iter() {
                    op(c, w);
                }
                match &snap {
                    Some(s) => s.apply(c, w),
                    None => c.clear_state(w),
                }
            }),
        );
        if !restore {
            self.snap = Snapshot::cleared();
        }
    }
}

/// A command list recorded by a deferred context.
#[derive(Default)]
pub struct List {
    pub ops: Arc<Vec<Op>>,
    /// The objects its operations use, one hold each, given back when the list is destroyed.
    holds: Vec<Handle>,
}

impl List {
    pub fn held(&self) -> &[Handle] {
        &self.holds
    }
}

impl std::fmt::Debug for List {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("List")
            .field("ops", &self.ops.len())
            .field("holds", &self.holds.len())
            .finish()
    }
}

/// An immediate-context state that is not the active one (com.rs Parked): an inactive
/// ID3DDeviceContextState's, or the context's own while a restoring list runs. [exchange] moves it
/// in and out of the recorder and the context; its objects stay held (one hold per bound slot and
/// the predicate's).
pub struct Parked {
    rec: SavedState,
    holds: Holds,
    outputs: Vec<Output>,
    predication: (Option<Handle>, bool),
}

impl Parked {
    /// The cleared state (a state object that was never active).
    pub fn cleared() -> Parked {
        Parked {
            rec: SavedState::cleared(),
            holds: Holds::default(),
            outputs: Vec::new(),
            predication: (None, false),
        }
    }

    /// The objects it holds: the bound slots in order, then the predicate.
    pub fn held(&self) -> Vec<Handle> {
        let slots = self.holds.ptrs.iter().filter(|&&v| v != 0);
        slots
            .map(|&v| Handle(v as u32))
            .chain(self.predication.0)
            .collect()
    }

    /// Gives back what it holds (com.rs Parked::release).
    pub fn release(self, w: &mut World<'_>) {
        for h in self.held() {
            w.release(h);
        }
    }
}

/// Exchanges the immediate context's whole state with p (com.rs exchange_locked): the recorder's
/// binding block, the holds, the outputs and the predicate change owner; nothing is held or given
/// back.
pub fn exchange(c: &mut Imm, w: &mut World<'_>, p: &mut Parked) {
    w.rec.exchange_state(&mut p.rec);
    std::mem::swap(&mut w.rec.holds, &mut p.holds);
    std::mem::swap(&mut c.outputs, &mut p.outputs);
    std::mem::swap(&mut c.predication, &mut p.predication);
    let (pred, value) = c.predication;
    let completed = w.rec.completed_fence();
    c.predicated = super::query::predicate_skips(w, pred, value, completed);
}

/// ExecuteCommandList on the immediate context, serially (com.rs execute_command_list with
/// VMMATE_D3D11_DEFERRED_PAR=0): restore parks the context's state by exchange, runs the list from
/// the cleared state, takes its state back and gives back what the list left bound; otherwise
/// ClearState, the list, ClearState.
pub fn execute(c: &mut Imm, w: &mut World<'_>, ops: &[Op], restore: bool) {
    if !restore {
        c.clear_state(w);
        for op in ops {
            op(c, w);
        }
        c.clear_state(w);
        return;
    }
    let mut parked = Parked::cleared();
    exchange(c, w, &mut parked);
    for op in ops {
        op(c, w);
    }
    exchange(c, w, &mut parked);
    parked.release(w);
}

/// SwapDeviceContextState on the immediate context with state, a ContextState of this device (com.rs
/// swap_device_context_state): state's parked state becomes the context's by exchange and the
/// outgoing one is parked in the object that was active, which is created for the context's initial
/// state on the first swap. The context holds the active object. prev: the vtable of the previous
/// object's face, which is returned with an app reference taken for it (0 for none); without one
/// the outgoing object loses the context's hold (an initial state never handed out is just given
/// back). Reactivating the active object changes nothing and returns it. A reference is taken only
/// once its face is known, so none is ever taken without the face that carries it.
pub fn swap_state(
    c: &mut Imm,
    w: &mut World<'_>,
    g: &impl crate::guest::Guest,
    state: Handle,
    prev: Option<u16>,
) -> u32 {
    let dev = w.objs.domain_handle();
    let face = |w: &World<'_>, h: Handle| prev.and_then(|vt| w.objs.face(h, vt));
    if c.state_object == Some(state) {
        let Some(f) = face(w, state) else { return 0 };
        crate::device::expose(&mut w.objs, state, dev);
        return f;
    }
    let mut p = match w.objs.get_mut(state, Kind::ContextState) {
        Some(Obj::ContextState(s)) => s.parked.take().map_or_else(Parked::cleared, |b| *b),
        _ => return 0,
    };
    exchange(c, w, &mut p);
    w.hold(state);
    let creatable = prev.is_some_and(|vt| crate::faces::face_for(Kind::ContextState, vt).is_some());
    let (old, created) = match c.state_object.replace(state) {
        Some(o) => (o, false),
        None if creatable => {
            let initial = ContextState {
                level: w.level,
                iid: [0; 16],
                parked: None,
            };
            match w.add_child(g, Kind::ContextState, Obj::ContextState(initial)) {
                Ok((h, _)) => (h, true),
                Err(_) => {
                    p.release(w);
                    return 0;
                }
            }
        }
        None => {
            p.release(w);
            return 0;
        }
    };
    if let Some(Obj::ContextState(s)) = w.objs.get_mut(old, Kind::ContextState) {
        s.parked = Some(Box::new(p));
    }
    match face(w, old) {
        // add_child's public count is prev's reference
        Some(f) if created => f,
        Some(f) => {
            // the context's hold becomes the caller's reference
            w.objs.unhold(old);
            crate::device::expose(&mut w.objs, old, dev);
            f
        }
        None => {
            w.release(old);
            0
        }
    }
}
