//! Compile lookahead (`VMMATE_COMPILE_LOOKAHEAD=1`, docs/designs/compile-lookahead.md): the state of the
//! draws queued in the ring ahead of the executor, so their pipelines can be built on worker threads
//! before the executor reaches them.
//!
//! [`Scan`] is the pure part: a shadow of the few bindings a pipeline key reads, fed the queued
//! commands in order. Passes are self-contained (BeginPass resets every binding, the recorder's
//! contract), so the shadow is the pass's attachment ids, the last `SetState`, the vertex-buffer
//! strides and the geometry and tessellation shader ids. A draw with a state not seen yet comes out
//! as a [`Candidate`] of object ids; the executor resolves it against its own objects.
//!
//! Everything it reads is a hint. An id destroyed inside the window may be created again as another
//! object before the draw, so a candidate that names one is [`Found::Unresolved`], never looked up.
//! An id created inside the window is simply not in the executor's table yet. Bounded: both sets are
//! fixed tables made once; a full id set fails closed (every candidate unresolved until
//! [`Scan::start`]), a full state set only forgets what it saw.

use crate::cmd::{Any, Cmd, Ext, PipelineState, op};
use alloc::boxed::Box;

/// Colour attachments of a pass.
pub const COLORS: usize = 8;
/// Vertex-buffer slots.
pub const VERTEX_SLOTS: usize = 16;
/// Distinct queued states remembered (so a state drawn thousands of times is looked at once).
pub const MAX_SEEN: usize = 1024;
/// Ids destroyed inside the window remembered; one more and every candidate is unresolved.
pub const MAX_GONE: usize = 2048;

/// The state of one queued draw, as the ids and values the commands carried.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    /// Render-target view of colour attachment i (0 = none).
    pub rtv: [u32; COLORS],
    /// Depth-stencil view (0 = none).
    pub dsv: u32,
    pub state: PipelineState,
    /// Strides of the bound vertex buffers (all 0 with dynamic strides, where they are no part of
    /// a pipeline key).
    pub strides: [u32; VERTEX_SLOTS],
    /// Geometry shader or stream-output object (0 = none).
    pub gs: u32,
    /// Hull and domain shaders (0 = none).
    pub hs: u32,
    pub ds: u32,
}

impl Candidate {
    fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        let s = &self.state;
        self.rtv.iter().copied().chain([
            self.dsv,
            s.vs,
            s.ps,
            s.input_layout,
            s.blend,
            s.rasterizer,
            self.gs,
            self.hs,
            self.ds,
        ])
    }

    /// FNV-1a over every field a pipeline key can depend on.
    fn hash(&self) -> u64 {
        let mut h = Fnv::new(1);
        let s = &self.state;
        self.rtv.iter().for_each(|&v| h.u32(v));
        for v in [
            self.dsv,
            s.vs,
            s.ps,
            s.input_layout,
            s.blend,
            s.rasterizer,
            s.topology,
            s.sample_mask,
            self.gs,
            self.hs,
            self.ds,
        ] {
            h.u32(v);
        }
        self.strides.iter().for_each(|&v| h.u32(v));
        h.0
    }
}

/// The executor's own bindings where a scan starts (it may start in the middle of a pass).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Live {
    /// The open pass's views (colour, depth); None outside a pass.
    pub pass: Option<([u32; COLORS], u32)>,
    pub state: Option<PipelineState>,
    pub strides: [u32; VERTEX_SLOTS],
    pub gs: u32,
    /// Hull and domain shaders (0 = none).
    pub hs: u32,
    pub ds: u32,
}

/// What a queued command told the scan.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Found {
    /// A draw with a state not seen in this window. [`Scan::remember`] once it has a job or needs
    /// none; a candidate not remembered comes out again at its next draw.
    Draw(Candidate),
    /// A compute shader bound for dispatches (its id), not seen in this window.
    Compute(u32),
    /// A draw or compute shader that names an id destroyed inside the window (or the id set is
    /// full): nothing to look up.
    Unresolved,
}

struct Fnv(u64);

impl Fnv {
    fn new(tag: u8) -> Fnv {
        let mut h = Fnv(0xcbf2_9ce4_8422_2325);
        h.byte(tag);
        h
    }
    fn byte(&mut self, b: u8) {
        self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    fn u32(&mut self, v: u32) {
        v.to_le_bytes().into_iter().for_each(|b| self.byte(b));
    }
}

/// A fixed open-addressed set of nonzero words (0 marks an empty cell), at most half full.
struct Set {
    cells: Box<[u64]>,
    len: usize,
    max: usize,
}

impl Set {
    fn new(max: usize) -> Set {
        Set {
            cells: alloc::vec![0u64; (max * 2).next_power_of_two()].into_boxed_slice(),
            len: 0,
            max,
        }
    }
    fn clear(&mut self) {
        if self.len != 0 {
            self.cells.fill(0);
            self.len = 0;
        }
    }
    fn full(&self) -> bool {
        self.len >= self.max
    }
    /// The cell holding `v`, or the empty cell where it would go (the table is never full).
    fn cell(&self, v: u64) -> usize {
        let mask = self.cells.len() - 1;
        let mut i = (v.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) as usize & mask;
        while self.cells[i] != 0 && self.cells[i] != v {
            i = (i + 1) & mask;
        }
        i
    }
    fn contains(&self, v: u64) -> bool {
        self.len != 0 && self.cells[self.cell(v.max(1))] != 0
    }
    /// False when it is full and `v` is not in it.
    fn insert(&mut self, v: u64) -> bool {
        let v = v.max(1);
        let i = self.cell(v);
        if self.cells[i] != 0 {
            return true;
        }
        if self.full() {
            return false;
        }
        self.cells[i] = v;
        self.len += 1;
        true
    }
}

/// The shadow of the queued commands' pipeline state. No allocation after [`Scan::new`].
pub struct Scan {
    dynamic_strides: bool,
    pass: Option<([u32; COLORS], u32)>,
    state: Option<PipelineState>,
    strides: [u32; VERTEX_SLOTS],
    gs: u32,
    hs: u32,
    ds: u32,
    /// The shadow changed since the last draw looked at it.
    changed: bool,
    seen: Set,
    gone: Set,
    /// The id set overflowed: every candidate is unresolved until the next start.
    saturated: bool,
    /// `Ext::PersistPass` (minor 1.40): graphics bindings persist across `BeginPass`.
    persist_pass: bool,
}

impl Scan {
    /// `dynamic_strides`: vertex strides are no part of a pipeline key (SetVertexBuffers is then
    /// not looked at).
    pub fn new(dynamic_strides: bool) -> Scan {
        Scan {
            dynamic_strides,
            pass: None,
            state: None,
            strides: [0; VERTEX_SLOTS],
            gs: 0,
            hs: 0,
            ds: 0,
            changed: false,
            seen: Set::new(MAX_SEEN),
            gone: Set::new(MAX_GONE),
            saturated: false,
            persist_pass: false,
        }
    }

    /// Starts a window at the executor's position with its bindings there: forgets every state
    /// seen and every id destroyed (the executor's objects are current at its own position).
    pub fn start(&mut self, live: &Live) {
        self.start_with_persist(live, false);
    }

    /// Like [`Scan::start`], also seeding the executor's current `Ext::PersistPass` mode.
    pub fn start_with_persist(&mut self, live: &Live, persist_pass: bool) {
        self.pass = live.pass;
        self.state = live.state;
        self.strides = if self.dynamic_strides {
            [0; VERTEX_SLOTS]
        } else {
            live.strides
        };
        (self.gs, self.hs, self.ds) = (live.gs, live.hs, live.ds);
        self.persist_pass = persist_pass;
        self.changed = true;
        self.seen.clear();
        self.gone.clear();
        self.saturated = false;
    }

    /// The id set overflowed in this window.
    pub fn saturated(&self) -> bool {
        self.saturated
    }

    /// Whether [`Scan::feed`] reads commands of `opcode`: the caller copies and decodes only those
    /// (all are small records; data-carrying commands are never among them).
    pub fn wants(&self, opcode: u16) -> bool {
        matches!(
            opcode,
            op::BEGIN_PASS
                | op::END_PASS
                | op::SET_STATE
                | op::DESTROY
                | op::DRAW
                | op::DRAW_INDEXED
                | op::DRAW_INDIRECT
                | op::DRAW_INDEXED_INDIRECT
                | op::DRAW_AUTO
                | op::SET_GEOMETRY_SHADER
                | op::SET_TESS_SHADERS
                | op::SET_COMPUTE_SHADER
                | op::PERSIST_PASS
        ) || (opcode == op::SET_VERTEX_BUFFERS && !self.dynamic_strides)
    }

    /// The next queued command, in ring order.
    pub fn feed(&mut self, cmd: &Any<'_>) -> Option<Found> {
        match cmd {
            Any::Core(Cmd::BeginPass { colors, depth }) => {
                let mut rtv = [0u32; COLORS];
                for (slot, c) in rtv.iter_mut().zip(colors.iter()) {
                    *slot = c.rtv;
                }
                self.pass = Some((rtv, depth.dsv));
                if !self.persist_pass {
                    self.state = None;
                    self.strides = [0; VERTEX_SLOTS];
                    (self.gs, self.hs, self.ds) = (0, 0, 0);
                }
                self.changed = true;
            }
            Any::Ext(Ext::PersistPass { persist }) => {
                self.persist_pass = *persist;
                self.state = None;
                self.strides = [0; VERTEX_SLOTS];
                (self.gs, self.hs, self.ds) = (0, 0, 0);
                self.changed = true;
            }
            Any::Core(Cmd::EndPass) => self.pass = None,
            Any::Core(Cmd::SetState { state }) => {
                self.state = Some(*state);
                self.changed = true;
            }
            Any::Core(Cmd::SetVertexBuffers {
                start_slot,
                buffers,
            }) if !self.dynamic_strides => {
                for (i, vb) in buffers.iter().enumerate() {
                    let stride = if vb.buffer == 0 { 0 } else { vb.stride };
                    if let Some(s) = (*start_slot as usize)
                        .checked_add(i)
                        .and_then(|slot| self.strides.get_mut(slot))
                        && *s != stride
                    {
                        *s = stride;
                        self.changed = true;
                    }
                }
            }
            Any::Core(Cmd::Destroy { id }) => {
                if !self.gone.insert(u64::from(*id)) {
                    self.saturated = true;
                }
            }
            Any::Ext(Ext::SetGeometryShader { shader }) => {
                self.gs = *shader;
                self.changed = true;
            }
            Any::Ext(Ext::SetTessShaders { hs, ds }) => {
                (self.hs, self.ds) = (*hs, *ds);
                self.changed = true;
            }
            Any::Ext(Ext::SetComputeShader { shader }) if *shader != 0 => {
                if self.saturated || self.gone.contains(u64::from(*shader)) {
                    return Some(Found::Unresolved);
                }
                return (!self.seen.contains(compute_hash(*shader)))
                    .then_some(Found::Compute(*shader));
            }
            Any::Core(Cmd::Draw { .. } | Cmd::DrawIndexed { .. })
            | Any::Ext(
                Ext::DrawIndirect { .. } | Ext::DrawIndexedIndirect { .. } | Ext::DrawAuto,
            ) => return self.draw(),
            _ => {}
        }
        None
    }

    fn draw(&mut self) -> Option<Found> {
        if !core::mem::take(&mut self.changed) {
            return None;
        }
        let (Some((rtv, dsv)), Some(state)) = (self.pass, self.state) else {
            return None;
        };
        let c = Candidate {
            rtv,
            dsv,
            state,
            strides: self.strides,
            gs: self.gs,
            hs: self.hs,
            ds: self.ds,
        };
        if self.saturated
            || c.ids()
                .any(|id| id != 0 && self.gone.contains(u64::from(id)))
        {
            return Some(Found::Unresolved);
        }
        (!self.seen.contains(c.hash())).then_some(Found::Draw(c))
    }

    /// `found` needs no second look in this window (it has a job, or its pipeline exists). When the
    /// set is full it is emptied first: states then come out again once, which costs a lookup each.
    pub fn remember(&mut self, found: &Found) {
        let h = match found {
            Found::Draw(c) => c.hash(),
            Found::Compute(id) => compute_hash(*id),
            Found::Unresolved => return,
        };
        if self.seen.full() {
            self.seen.clear();
        }
        self.seen.insert(h);
    }
}

/// Whether a record of `opcode` creates or destroys an object a [`Candidate`] can name (a view, a
/// shader, an input layout, a blend, rasterizer or depth-stencil state, a stream-output object),
/// told from the record's header alone: no create record is ever copied or decoded (they carry
/// bytecode and initial data). An unresolved candidate that came after one may resolve once the
/// executor has taken that record, which is when the executor's scan starts over.
pub fn changes_objects(opcode: u16) -> bool {
    matches!(
        opcode,
        op::CREATE_VIEW
            | op::CREATE_SHADER
            | op::CREATE_INPUT_LAYOUT
            | op::CREATE_BLEND_STATE
            | op::CREATE_RASTERIZER_STATE
            | op::CREATE_DEPTH_STENCIL_STATE
            | op::CREATE_STREAM_OUTPUT
            | op::DESTROY
    )
}

/// The ids a record of `opcode` creates that no state create or stream-output object owns: a
/// buffer, a texture, a view, a sampler, an unordered-access view, a heap, a tile pool, a
/// descriptor heap, a reserved texture, an imported surface (two). `head` is the record's first
/// 8 payload bytes (`PeekRing::payload_head`): every one of these keeps its id first, an import its
/// second id next. [None, None] for any other record.
pub fn created_ids(opcode: u16, head: [u8; 8]) -> [Option<u32>; 2] {
    let word = |i: usize| u32::from_le_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
    match opcode {
        op::IMPORT_SURFACE => [Some(word(0)), Some(word(4))],
        op::CREATE_BUFFER
        | op::CREATE_TEXTURE1D
        | op::CREATE_TEXTURE2D
        | op::CREATE_TEXTURE3D
        | op::CREATE_VIEW
        | op::CREATE_SAMPLER
        | op::CREATE_UAV
        | op::CREATE_HEAP
        | op::TILE_POOL
        | op::DESCRIPTOR_HEAP
        | op::RESERVE_TEXTURE => [Some(word(0)), None],
        _ => [None, None],
    }
}

fn compute_hash(shader: u32) -> u64 {
    let mut h = Fnv::new(2);
    h.u32(shader);
    h.0
}
