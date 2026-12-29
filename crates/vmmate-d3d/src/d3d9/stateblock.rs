//! Direct3D 9 state blocks (IDirect3DStateBlock9): which states a block holds, recording
//! (BeginStateBlock .. EndStateBlock), Capture and Apply.
//!
//! Written from docs/specs/d3d9-tables.md section A. The disputed states
//! of A.3 follow Windows (SB-D; WIN, runs 3 and 4): `D3DTSS_CONSTANT` is in no block type, and
//! sampler state `DMAPOFFSET` of samplers 0 to 15 is in ALL blocks only (SB-3a). Rules that
//! section F lists as unconfirmed keep the values it states: `DMAPOFFSET` of the vertex texture
//! samplers stays vertex state (SB-3a), the displacement map sampler is not held (SB-6), every
//! transform of SB-7, all 256 world matrices included, is in ALL blocks only (SB-7a, TODAY),
//! the device does not change while recording (SB-13), Capture keeps a created block's stream offsets (SB-15) and
//! Apply leaves the declaration alone for a captured NULL one (SB-16). SB-1, SB-14 and SB-17
//! keep today's answers from the callers in com.rs, unconfirmed: CreateStateBlock refuses other
//! types with D3DERR_INVALIDCALL (SB-1); MultiplyTransform, SetRenderTarget's viewport and
//! scissor reset and DrawPrimitiveUP's stream reset change the device and are not recorded
//! (SB-14); BeginStateBlock while recording and EndStateBlock while not recording or with a
//! NULL out pointer give D3DERR_INVALIDCALL and leave the recording as it was, and Reset ends
//! a recording (SB-17).

use std::collections::HashMap;
use std::sync::Arc;

use crate::d3d9::core::{self as c, Core, Image, Light9, Material9, Matrix, Stream, Viewport9};

/// A reference a device or a state block keeps on a bound object, compared by identity.
pub(crate) trait Hold: Clone {
    /// The object's identity (its interface pointer; the native device's handle).
    fn id(&self) -> usize;
}

/// The holds a device keeps on what it binds (D9N W0c, docs/designs/d3d9-wow64-native.md item 9):
/// com.rs's `Bound` (COM references, counted privately), the native device's own. The state
/// block rules are written once over them.
pub(crate) trait Holds {
    /// On a texture (by sampler slot).
    type Tex: Hold;
    /// On a vertex buffer (a stream).
    type Vb: Hold;
    /// On an index buffer.
    type Ib: Hold;
    /// On a vertex declaration.
    type Decl: Hold;
    /// On a vertex or pixel shader.
    type Shader: Hold;
}

/// A device's holds on its bound textures, streams, indices, declaration and shaders: what a
/// state block captures and applies besides the core's state.
pub(crate) struct Binds<H: Holds> {
    pub(crate) textures: [Option<H::Tex>; c::SAMPLERS],
    pub(crate) streams: [Option<H::Vb>; STREAMS as usize],
    pub(crate) indices: Option<H::Ib>,
    pub(crate) decl: Option<H::Decl>,
    pub(crate) vs: Option<H::Shader>,
    pub(crate) ps: Option<H::Shader>,
}

impl<H: Holds> Default for Binds<H> {
    fn default() -> Self {
        Binds {
            textures: std::array::from_fn(|_| None),
            streams: std::array::from_fn(|_| None),
            indices: None,
            decl: None,
            vs: None,
            ps: None,
        }
    }
}

impl<H: Holds> Clone for Binds<H> {
    fn clone(&self) -> Self {
        Binds {
            textures: self.textures.clone(),
            streams: self.streams.clone(),
            indices: self.indices.clone(),
            decl: self.decl.clone(),
            vs: self.vs.clone(),
            ps: self.ps.clone(),
        }
    }
}

/// Whether two optional holds are on the same object.
fn same_hold<T: Hold>(a: &Option<T>, b: &Option<T>) -> bool {
    a.as_ref().map(Hold::id) == b.as_ref().map(Hold::id)
}

/// One state of a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    Rs(u32),
    Tss(u32, u32),
    /// Sampler slot (0..20, see `c::sampler_slot`) and type.
    Ss(u32, u32),
    Transform(u32),
    Material,
    Light(u32),
    LightEnable(u32),
    Viewport,
    Scissor,
    VsF(u32),
    PsF(u32),
    VsI(u32),
    PsI(u32),
    VsB(u32),
    PsB(u32),
    /// Sampler slot.
    Texture(u32),
    Stream(u32),
    StreamFreq(u32),
    Indices,
    Decl,
    Vs,
    Ps,
    ClipPlane(u32),
    Palette,
}

/// A captured value.
pub(crate) enum Val<H: Holds> {
    U(u32),
    F([f32; 4]),
    I([i32; 4]),
    M(Matrix),
    Material(Material9),
    Light(Option<Light9>),
    Viewport(Viewport9),
    Rect([i32; 4]),
    Texture(Option<H::Tex>, Option<Arc<Image>>),
    Stream(Option<H::Vb>, Stream),
    Indices(Option<H::Ib>, Option<Arc<c::Buffer9>>),
    Decl(Option<H::Decl>, Option<Arc<c::Decl9>>),
    Vs(Option<H::Shader>, Option<Arc<c::Shader9>>),
    Ps(Option<H::Shader>, Option<Arc<c::Shader9>>),
}

/// A state block's contents.
pub(crate) struct Block<H: Holds> {
    pub(crate) states: Vec<(Key, Val<H>)>,
    /// Made by CreateStateBlock (SB-15).
    pub(crate) keep_stream_offsets: bool,
}

/// An app recording (BeginStateBlock .. EndStateBlock, section A.4): the states set so far, in
/// the order first set, each with its last value (SB-9).
pub(crate) struct Recording<H: Holds> {
    pub(crate) states: Vec<(Key, Val<H>)>,
    at: HashMap<Key, usize>,
}

impl<H: Holds> Default for Recording<H> {
    fn default() -> Self {
        Recording {
            states: Vec::new(),
            at: HashMap::new(),
        }
    }
}

/// The states SetFVF(`code`) sets, which a recording block takes (SB-9): the declaration.
/// FV-3a: while a block records, SetFVF(0) records nothing (and the device sets nothing for it),
/// so the block neither captures the current declaration nor changes it when applied (that the
/// declaration stays as it was: NEEDS-SOURCE, retained).
pub(crate) fn set_fvf_keys(code: u32) -> Vec<Key> {
    if code == 0 {
        Vec::new()
    } else {
        vec![Key::Decl]
    }
}

/// FV-3a: whether SetFVF(`code`) sets anything on a device whose recording is `rec`. While a
/// block records, SetFVF(0) returns D3D_OK and neither records nor sets anything.
pub(crate) fn set_fvf_sets<H: Holds>(code: u32, rec: &Option<Recording<H>>) -> bool {
    code != 0 || rec.is_none()
}

impl<H: Holds> Recording<H> {
    /// After a set of `k` while recording: the new value goes to the recording and `old`, the
    /// value just before the set, back to the device (SB-13). `side`: the set changes `k` only
    /// as a side effect (the light LightEnable creates, SB-12); that value is recorded only
    /// when the set created the light and the recording has no value for it yet.
    pub(crate) fn settle(
        &mut self,
        k: Key,
        old: &Val<H>,
        side: bool,
        core: &mut Core,
        bound: &mut Binds<H>,
    ) {
        if !holds(k, core) {
            return;
        }
        let keep = side && (self.at.contains_key(&k) || matches!(old, Val::Light(Some(_))));
        if !keep {
            let v = capture(k, core, bound);
            match self.at.get(&k) {
                Some(&i) => self.states[i].1 = v,
                None => {
                    self.at.insert(k, self.states.len());
                    self.states.push((k, v));
                }
            }
        }
        apply(k, old, core, bound);
    }

    /// The recorded block (EndStateBlock): exactly the states set while recording (SB-9).
    pub(crate) fn finish(self) -> Block<H> {
        Block {
            states: self.states,
            keep_stream_offsets: false,
        }
    }
}

/// D3DSTATEBLOCKTYPE.
pub(crate) const ALL: i32 = 1;
pub(crate) const PIXELSTATE: i32 = 2;
pub(crate) const VERTEXSTATE: i32 = 3;

/// Render states of pixel state: table A.2's column P, A.3's disputed rows by Windows (SB-D).
const PIXEL_RS: &[u32] = &[
    7, 8, 9, 14, 15, 16, 19, 20, 23, 24, 25, 26, 27, 36, 37, 38, 52, 53, 54, 55, 56, 57, 58, 59,
    60, 128, 129, 130, 131, 132, 133, 134, 135, 168, 171, 174, 175, 176, 185, 186, 187, 188, 189,
    190, 191, 192, 193, 194, 195, 198, 199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 209,
];

/// Render states of vertex state: table A.2's column V, A.3's disputed rows by Windows (SB-D).
const VERTEX_RS: &[u32] = &[
    9, 22, 28, 29, 34, 35, 36, 37, 38, 48, 136, 137, 139, 140, 141, 142, 143, 145, 146, 147, 148,
    151, 152, 154, 155, 156, 157, 158, 159, 160, 161, 162, 163, 166, 167, 170, 172, 173, 178, 179,
    180, 181, 182, 183, 184,
];

/// Texture stage states of pixel state (SB-2). `D3DTSS_CONSTANT` (32) is in no block type
/// (SB-D; WIN, runs 3 and 4, stage 0; stages 1 to 7 assumed the same).
const PIXEL_TSS: &[u32] = &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 22, 23, 24, 26, 27, 28];
/// Texture stage states of vertex state (SB-3).
const VERTEX_TSS: &[u32] = &[11, 24];
/// Sampler states of pixel state: ADDRESSU (1) to ELEMENTINDEX (12) (SB-2).
const PIXEL_SS: std::ops::RangeInclusive<u32> = 1..=12;
/// DMAPOFFSET (13): in ALL blocks only for samplers 0 to 15 (SB-3a; WIN, runs 3 and 4, sampler 0;
/// 1 to 15 assumed the same), vertex state for the vertex texture samplers (SB-3a, unconfirmed,
/// value retained).
const DMAPOFFSET: u32 = 13;
/// Slots below this are samplers 0 to 15 (`c::sampler_slot`).
const PIXEL_SAMPLERS: u32 = 16;

/// Vertex streams, user clip planes and the integer and boolean constants of each shader type.
const STREAMS: u32 = 16;
const CLIP_PLANES: u32 = 6;
const INT_BOOL_CONSTANTS: u32 = 16;
/// Lights a device can hold (`Core::set_light`'s bound).
const MAX_LIGHT: u32 = 4096;

/// The D3D9 sampler index of sampler slot `slot` (`c::sampler_slot` reversed).
fn sampler_of(slot: u32) -> u32 {
    if slot < 16 { slot } else { slot - 16 + 257 }
}

/// The states a `CreateStateBlock(ty)` block contains (sections A.1 to A.3): pixel state
/// (SB-2), vertex state (SB-3) with the lights defined now, or all state (SB-5).
pub(crate) fn keys_of(ty: i32, core: &Core) -> Vec<Key> {
    let (pixel, vertex, all) = (ty != VERTEXSTATE, ty != PIXELSTATE, ty == ALL);
    let mut k = Vec::new();
    // render states in Microsoft's order, each once
    for s in 0..=209 {
        if (pixel && PIXEL_RS.contains(&s)) || (vertex && VERTEX_RS.contains(&s)) {
            k.push(Key::Rs(s));
        }
    }
    for stage in 0..8 {
        for t in 0..=32 {
            if (pixel && PIXEL_TSS.contains(&t)) || (vertex && VERTEX_TSS.contains(&t)) {
                k.push(Key::Tss(stage, t));
            }
        }
    }
    for slot in 0..c::SAMPLERS as u32 {
        if pixel {
            k.extend(PIXEL_SS.map(|t| Key::Ss(slot, t)));
        }
        if vertex && (all || slot >= PIXEL_SAMPLERS) {
            k.push(Key::Ss(slot, DMAPOFFSET));
        }
    }
    if pixel {
        k.push(Key::Ps);
        k.extend((0..core.ps_f.len() as u32).map(Key::PsF));
        k.extend((0..INT_BOOL_CONSTANTS).map(Key::PsI));
        k.extend((0..INT_BOOL_CONSTANTS).map(Key::PsB));
    }
    if vertex {
        for (i, l) in core.lights.iter().enumerate() {
            if l.is_some() {
                k.extend([Key::Light(i as u32), Key::LightEnable(i as u32)]);
            }
        }
        k.push(Key::Vs);
        k.extend((0..core.vs_f.len() as u32).map(Key::VsF));
        k.extend((0..INT_BOOL_CONSTANTS).map(Key::VsI));
        k.extend((0..INT_BOOL_CONSTANTS).map(Key::VsB));
        k.extend((0..STREAMS).map(Key::StreamFreq));
        k.push(Key::Decl);
    }
    if all {
        k.extend((0..c::SAMPLERS as u32).map(Key::Texture));
        k.push(Key::Palette);
        k.extend((0..STREAMS).map(Key::Stream));
        k.push(Key::Indices);
        k.extend([Key::Viewport, Key::Scissor]);
        k.extend([c::ts::VIEW, c::ts::PROJECTION].map(Key::Transform));
        k.extend((c::ts::TEXTURE0..c::ts::TEXTURE0 + 8).map(Key::Transform));
        k.extend((256..512).map(Key::Transform));
        k.extend((0..CLIP_PLANES).map(Key::ClipPlane));
        k.push(Key::Material);
    }
    k
}

/// Whether `k` names a state the device holds (app-controlled indices out of range do not).
fn holds(k: Key, core: &Core) -> bool {
    match k {
        Key::Rs(s) => (s as usize) < core.rs.len(),
        Key::Tss(stage, t) => (stage as usize) < core.tss.len() && (t as usize) < core.tss[0].len(),
        Key::Ss(slot, t) => (slot as usize) < core.ss.len() && (t as usize) < core.ss[0].len(),
        Key::Transform(t) => matches!(t, c::ts::VIEW | c::ts::PROJECTION | 16..=23 | 256..=511),
        Key::Light(i) | Key::LightEnable(i) => i <= MAX_LIGHT,
        Key::VsF(i) => (i as usize) < core.vs_f.len(),
        Key::PsF(i) => (i as usize) < core.ps_f.len(),
        Key::VsI(i) | Key::PsI(i) | Key::VsB(i) | Key::PsB(i) => i < INT_BOOL_CONSTANTS,
        Key::Texture(slot) => (slot as usize) < core.textures.len(),
        Key::Stream(i) | Key::StreamFreq(i) => i < STREAMS,
        Key::ClipPlane(i) => (i as usize) < core.clip_planes.len(),
        Key::Material
        | Key::Viewport
        | Key::Scissor
        | Key::Indices
        | Key::Decl
        | Key::Vs
        | Key::Ps
        | Key::Palette => true,
    }
}

/// The current value of `k` (`U(0)` for a state the device does not hold).
pub(crate) fn capture<H: Holds>(k: Key, core: &Core, bound: &Binds<H>) -> Val<H> {
    if !holds(k, core) {
        return Val::U(0);
    }
    match k {
        Key::Rs(s) => Val::U(core.rs[s as usize]),
        Key::Tss(stage, t) => Val::U(core.tss[stage as usize][t as usize]),
        Key::Ss(slot, t) => Val::U(core.ss[slot as usize][t as usize]),
        Key::Transform(t) => Val::M(core.transform(t).unwrap_or(c::IDENTITY)),
        Key::Material => Val::Material(core.material),
        Key::Light(i) => Val::Light(core.lights.get(i as usize).copied().flatten()),
        Key::LightEnable(i) => Val::U(u32::from(
            core.light_enabled.get(i as usize).copied().unwrap_or(false),
        )),
        Key::Viewport => Val::Viewport(core.viewport),
        Key::Scissor => Val::Rect(core.scissor),
        Key::VsF(i) => Val::F(core.vs_f[i as usize]),
        Key::PsF(i) => Val::F(core.ps_f[i as usize]),
        Key::VsI(i) => Val::I(core.vs_i[i as usize]),
        Key::PsI(i) => Val::I(core.ps_i[i as usize]),
        Key::VsB(i) => Val::U(core.vs_b[i as usize]),
        Key::PsB(i) => Val::U(core.ps_b[i as usize]),
        Key::Texture(slot) => Val::Texture(
            bound.textures[slot as usize].clone(),
            core.textures[slot as usize].clone(),
        ),
        Key::Stream(i) => Val::Stream(
            bound.streams[i as usize].clone(),
            core.streams[i as usize].clone(),
        ),
        Key::StreamFreq(i) => Val::U(core.stream_freq[i as usize]),
        Key::Indices => Val::Indices(bound.indices.clone(), core.indices.clone()),
        Key::Decl => Val::Decl(bound.decl.clone(), core.decl.clone()),
        Key::Vs => Val::Vs(bound.vs.clone(), core.vs.clone()),
        Key::Ps => Val::Ps(bound.ps.clone(), core.ps.clone()),
        Key::ClipPlane(i) => Val::F(core.clip_planes[i as usize]),
        Key::Palette => Val::U(core.palette),
    }
}

/// Floats compared by bit pattern: a held -0.0 over the device's +0.0 is applied (SB-10), and
/// a held NaN equals itself, so it is not set again on every Apply.
fn same_f(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

fn same_light(a: &Light9, b: &Light9) -> bool {
    a.ty == b.ty
        && same_f(&a.diffuse, &b.diffuse)
        && same_f(&a.specular, &b.specular)
        && same_f(&a.ambient, &b.ambient)
        && same_f(&a.position, &b.position)
        && same_f(&a.direction, &b.direction)
        && same_f(&a.attenuation, &b.attenuation)
        && same_f(
            &[a.range, a.falloff, a.theta, a.phi],
            &[b.range, b.falloff, b.theta, b.phi],
        )
}

fn same_material(a: &Material9, b: &Material9) -> bool {
    same_f(
        [a.diffuse, a.ambient, a.specular, a.emissive].as_flattened(),
        [b.diffuse, b.ambient, b.specular, b.emissive].as_flattened(),
    ) && a.power.to_bits() == b.power.to_bits()
}

fn same_viewport(a: &Viewport9, b: &Viewport9) -> bool {
    (a.x, a.y, a.width, a.height) == (b.x, b.y, b.width, b.height)
        && same_f(&[a.min_z, a.max_z], &[b.min_z, b.max_z])
}

fn same<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// Sets `k` to `v` on the device; nothing for a state the device does not hold or a value of
/// another kind. A state already at `v` is left alone (no dirty flag, no reference churn).
/// `Light(None)` forgets the light (a recording putting back a light that did not exist).
pub(crate) fn apply<H: Holds>(k: Key, v: &Val<H>, core: &mut Core, bound: &mut Binds<H>) {
    if !holds(k, core) {
        return;
    }
    match (k, v) {
        (Key::Rs(s), Val::U(x)) => core.set_render_state(s, *x),
        (Key::Tss(stage, t), Val::U(x)) => {
            if core.tss[stage as usize][t as usize] != *x {
                core.set_stage_state(stage, t, *x);
            }
        }
        (Key::Ss(slot, t), Val::U(x)) => core.set_sampler_state(sampler_of(slot), t, *x),
        (Key::Transform(t), Val::M(m)) => {
            if !core
                .transform(t)
                .is_some_and(|c| same_f(c.as_flattened(), m.as_flattened()))
            {
                core.set_transform(t, *m);
            }
        }
        (Key::Material, Val::Material(m)) => {
            if !same_material(&core.material, m) {
                core.set_material(*m);
            }
        }
        (Key::Light(i), Val::Light(l)) => match l {
            Some(l) => {
                if !core
                    .lights
                    .get(i as usize)
                    .copied()
                    .flatten()
                    .is_some_and(|c| same_light(&c, l))
                {
                    let _ = core.set_light(i, *l);
                }
            }
            None => {
                if core.lights.get(i as usize).copied().flatten().is_some() {
                    core.remove_light(i);
                }
            }
        },
        (Key::LightEnable(i), Val::U(on)) => {
            let on = *on != 0;
            let exists = core.lights.get(i as usize).copied().flatten().is_some();
            let enabled = core.light_enabled.get(i as usize).copied().unwrap_or(false);
            // enabling creates a missing light (SB-12); a missing light stays missing when off;
            // an existing light already in that state is left alone (no fixed-function rebuild)
            if (exists && enabled != on) || (!exists && on) {
                let _ = core.light_enable(i, on);
            }
        }
        (Key::Viewport, Val::Viewport(x)) => {
            if !same_viewport(&core.viewport, x) {
                core.set_viewport(*x);
            }
        }
        (Key::Scissor, Val::Rect(r)) => {
            if core.scissor != *r {
                core.set_scissor(*r);
            }
        }
        (Key::VsF(i), Val::F(x)) => {
            if !same_f(&core.vs_f[i as usize], x) {
                let _ = core.set_vs_f(i, &[*x]);
            }
        }
        (Key::PsF(i), Val::F(x)) => {
            if !same_f(&core.ps_f[i as usize], x) {
                let _ = core.set_ps_f(i, &[*x]);
            }
        }
        (Key::VsI(i), Val::I(x)) => {
            if core.vs_i[i as usize] != *x {
                let _ = core.set_vs_i(i, &[*x]);
            }
        }
        (Key::PsI(i), Val::I(x)) => {
            if core.ps_i[i as usize] != *x {
                let _ = core.set_ps_i(i, &[*x]);
            }
        }
        (Key::VsB(i), Val::U(x)) => {
            if core.vs_b[i as usize] != *x {
                let _ = core.set_vs_b(i, &[*x]);
            }
        }
        (Key::PsB(i), Val::U(x)) => {
            if core.ps_b[i as usize] != *x {
                let _ = core.set_ps_b(i, &[*x]);
            }
        }
        (Key::Texture(slot), Val::Texture(held, img)) => {
            let s = slot as usize;
            if !same(&core.textures[s], img) {
                core.set_texture(sampler_of(slot), img.clone());
            }
            if !same_hold(&bound.textures[s], held) {
                bound.textures[s] = held.clone();
            }
        }
        (Key::Stream(i), Val::Stream(bind, st)) => {
            let s = &mut core.streams[i as usize];
            if !same(&s.buffer, &st.buffer) || (s.offset, s.stride) != (st.offset, st.stride) {
                *s = st.clone();
            }
            let b = &mut bound.streams[i as usize];
            if !same_hold(b, bind) {
                *b = bind.clone();
            }
        }
        (Key::StreamFreq(i), Val::U(x)) => core.stream_freq[i as usize] = *x,
        (Key::Indices, Val::Indices(bind, buf)) => {
            if !same(&core.indices, buf) {
                core.indices = buf.clone();
            }
            if !same_hold(&bound.indices, bind) {
                bound.indices = bind.clone();
            }
        }
        (Key::Decl, Val::Decl(bind, d)) => {
            if !same(&core.decl, d) {
                core.set_decl(d.clone());
            }
            if !same_hold(&bound.decl, bind) {
                bound.decl = bind.clone();
            }
        }
        (Key::Vs, Val::Vs(held, sh)) => {
            if !same(&core.vs, sh) {
                core.set_vertex_shader(sh.clone());
            }
            if !same_hold(&bound.vs, held) {
                bound.vs = held.clone();
            }
        }
        (Key::Ps, Val::Ps(held, sh)) => {
            if !same(&core.ps, sh) {
                core.set_pixel_shader(sh.clone());
            }
            if !same_hold(&bound.ps, held) {
                bound.ps = held.clone();
            }
        }
        (Key::ClipPlane(i), Val::F(p)) => {
            if !same_f(&core.clip_planes[i as usize], p) {
                core.clip_planes[i as usize] = *p;
                core.clip_planes_changed();
            }
        }
        (Key::Palette, Val::U(n)) => core.palette = *n,
        _ => {}
    }
}

impl<H: Holds> Block<H> {
    /// A block of `keys` holding their current values.
    pub(crate) fn capture_keys(keys: &[Key], core: &Core, bound: &Binds<H>) -> Block<H> {
        Block {
            states: keys.iter().map(|&k| (k, capture(k, core, bound))).collect(),
            keep_stream_offsets: false,
        }
    }

    /// IDirect3DStateBlock9::Capture: the held states take the device's current values; no
    /// state is added, so lights defined after the block was made stay out (SB-10, SB-11). A
    /// created block keeps its streams' offsets (SB-15).
    pub(crate) fn capture(&mut self, core: &Core, bound: &Binds<H>) {
        let keep_offsets = self.keep_stream_offsets;
        for (k, v) in &mut self.states {
            let mut new = capture(*k, core, bound);
            if keep_offsets && let (Val::Stream(_, st), Val::Stream(_, old)) = (&mut new, &*v) {
                st.offset = old.offset;
            }
            *v = new;
        }
    }

    /// IDirect3DStateBlock9::Apply: sets the held states and no others (SB-10). A held NULL
    /// declaration leaves the device's alone (SB-16), and a light the block holds no
    /// definition of is not removed.
    pub(crate) fn apply_app(&self, core: &mut Core, bound: &mut Binds<H>) {
        for (k, v) in &self.states {
            if matches!(v, Val::Decl(None, None) | Val::Light(None)) {
                continue;
            }
            apply(*k, v, core, bound);
        }
    }
}

/// SB-T1 to SB-T5, SB-T7 and SB-T9 (docs/specs/d3d9-tables.md A.5) on a device's state without
/// a GPU: a set while recording goes through `Recording::settle` as `Device9_Impl::touch`
/// drives it. SB-T6 and SB-T8 need COM objects: stateblock_tests.rs.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::d3d9::core::Graveyard;

    /// Table A.2: (render state, on the pixel page, on the vertex page, status MS).
    const A2: &[(u32, bool, bool, bool)] = &[
        (7, true, false, true),
        (8, true, false, true),
        (9, true, false, false),
        (14, true, false, true),
        (15, true, false, true),
        (16, true, false, true),
        (19, true, false, true),
        (20, true, false, true),
        (22, false, true, true),
        (23, true, false, true),
        (24, true, false, true),
        (25, true, false, true),
        (26, true, false, true),
        (27, true, false, true),
        (28, false, false, false),
        (29, true, false, false),
        (34, false, true, true),
        (35, false, true, true),
        (36, true, true, true),
        (37, true, true, true),
        (38, true, true, true),
        (48, false, true, true),
        (52, true, false, true),
        (53, true, false, true),
        (54, true, false, true),
        (55, true, false, true),
        (56, true, false, true),
        (57, true, false, true),
        (58, true, false, true),
        (59, true, false, true),
        (60, true, false, true),
        (128, true, false, true),
        (129, true, false, true),
        (130, true, false, true),
        (131, true, false, true),
        (132, true, false, true),
        (133, true, false, true),
        (134, true, false, true),
        (135, true, false, true),
        (136, false, true, true),
        (137, false, true, true),
        (139, false, true, true),
        (140, false, true, true),
        (141, false, true, true),
        (142, true, true, false),
        (143, false, false, false),
        (145, true, true, false),
        (146, true, true, false),
        (147, true, true, false),
        (148, true, true, false),
        (151, false, true, true),
        (152, false, true, true),
        (154, false, true, true),
        (155, false, true, true),
        (156, false, true, true),
        (157, false, true, true),
        (158, false, true, true),
        (159, false, true, true),
        (160, false, true, true),
        (161, false, true, true),
        (162, false, true, true),
        (163, false, true, true),
        (165, false, false, true),
        (166, false, true, true),
        (167, false, true, true),
        (168, true, false, true),
        (170, false, true, true),
        (171, true, false, true),
        (172, false, true, true),
        (173, false, true, true),
        (174, true, false, true),
        (175, true, false, true),
        (176, true, false, true),
        (178, false, true, true),
        (179, false, true, true),
        (180, false, true, true),
        (181, false, true, true),
        (182, false, true, true),
        (183, false, true, true),
        (184, false, true, true),
        (185, true, false, true),
        (186, true, false, true),
        (187, true, false, true),
        (188, true, false, true),
        (189, true, false, true),
        (190, true, false, true),
        (191, true, false, true),
        (192, true, false, true),
        (193, true, false, true),
        (194, true, false, true),
        (195, true, false, true),
        (198, true, false, true),
        (199, true, false, true),
        (200, true, false, true),
        (201, true, false, true),
        (202, true, false, true),
        (203, true, false, true),
        (204, true, false, true),
        (205, true, false, true),
        (206, true, false, true),
        (207, true, false, true),
        (208, true, false, true),
        (209, true, false, true),
    ];

    /// A.3's render-state rows by Windows (SB-D; WIN, runs 3 and 4): (state, pixel, vertex).
    const A3_WINDOWS: &[(u32, bool, bool)] = &[
        (9, true, true),
        (28, false, true),
        (29, false, true),
        (142, false, true),
        (143, false, true),
        (145, false, true),
        (146, false, true),
        (147, false, true),
        (148, false, true),
    ];

    /// A hold for host tests: an object's id, and a share of its liveness (`Arc::strong_count`
    /// is the number of holds on it).
    #[derive(Clone)]
    struct FakeHold {
        id: usize,
        _live: Arc<()>,
    }

    impl Hold for FakeHold {
        fn id(&self) -> usize {
            self.id
        }
    }

    /// The holds of the host tests' device.
    struct Fake;

    impl Holds for Fake {
        type Tex = FakeHold;
        type Vb = FakeHold;
        type Ib = FakeHold;
        type Decl = FakeHold;
        type Shader = FakeHold;
    }

    /// A device's state, its bindings and a recording, set the way `Device9_Impl` sets them.
    struct Dev {
        core: Core,
        bound: Binds<Fake>,
        rec: Option<Recording<Fake>>,
    }

    impl Dev {
        fn new() -> Dev {
            Dev {
                core: Core::new(Arc::new(Graveyard::default()), 64, 64, true),
                bound: Binds::default(),
                rec: None,
            }
        }
        /// A set of `keys` by `f`: recorded and put back while recording (`Touched`).
        fn set(&mut self, keys: &[Key], f: impl FnOnce(&mut Core)) {
            let old: Vec<(Key, Val<Fake>, bool)> = match self.rec {
                Some(_) => keys
                    .iter()
                    .map(|&k| {
                        let side =
                            matches!(k, Key::Light(i) if keys.contains(&Key::LightEnable(i)));
                        (k, capture(k, &self.core, &self.bound), side)
                    })
                    .collect(),
                None => Vec::new(),
            };
            f(&mut self.core);
            if let Some(r) = self.rec.as_mut() {
                for (k, o, side) in old.iter().rev() {
                    r.settle(*k, o, *side, &mut self.core, &mut self.bound);
                }
            }
        }
        fn rs(&mut self, s: u32, v: u32) {
            self.set(&[Key::Rs(s)], |c| c.set_render_state(s, v));
        }
        fn light(&mut self, i: u32, l: Light9) {
            self.set(&[Key::Light(i)], |c| c.set_light(i, l).unwrap());
        }
        fn light_enable(&mut self, i: u32, on: bool) {
            self.set(&[Key::Light(i), Key::LightEnable(i)], |c| {
                c.light_enable(i, on).unwrap()
            });
        }
        fn begin(&mut self) {
            self.rec = Some(Recording::default());
        }
        fn end(&mut self) -> Block<Fake> {
            self.rec.take().unwrap().finish()
        }
        fn create(&self, ty: i32) -> Block<Fake> {
            let mut b = Block::capture_keys(&keys_of(ty, &self.core), &self.core, &self.bound);
            b.keep_stream_offsets = true;
            b
        }
        fn capture(&self, b: &mut Block<Fake>) {
            b.capture(&self.core, &self.bound);
        }
        fn apply(&mut self, b: &Block<Fake>) {
            b.apply_app(&mut self.core, &mut self.bound);
        }
        fn light_of(&self, i: u32) -> Option<(Light9, bool)> {
            let l = self.core.lights.get(i as usize).copied().flatten()?;
            Some((l, self.core.light_enabled[i as usize]))
        }
    }

    const DEFAULT_LIGHT: Light9 = Light9 {
        ty: 3,
        diffuse: [1.0, 1.0, 1.0, 0.0],
        specular: [0.0; 4],
        ambient: [0.0; 4],
        position: [0.0; 3],
        direction: [0.0, 0.0, 1.0],
        range: 0.0,
        falloff: 0.0,
        attenuation: [0.0; 3],
        theta: 0.0,
        phi: 0.0,
    };

    fn point_light(range: f32) -> Light9 {
        Light9 {
            ty: 1,
            diffuse: [0.5, 0.25, 0.125, 1.0],
            position: [1.0, 2.0, 3.0],
            range,
            attenuation: [1.0, 0.0, 0.0],
            ..Default::default()
        }
    }

    /// Sets `set` to `y`, applies each of a PIXEL and a VERTEX block made while it was `x`, and
    /// checks `get` after each against the block's membership; then the same for an ALL block.
    fn check_membership(
        name: &str,
        (pixel, vertex, all): (bool, bool, bool),
        set: &dyn Fn(&mut Core, u32),
        get: &dyn Fn(&Core) -> u32,
    ) {
        let (x, y) = (0x1234_0001, 0x5678_0002);
        let mut d = Dev::new();
        set(&mut d.core, x);
        let (p, v) = (d.create(PIXELSTATE), d.create(VERTEXSTATE));
        for (block, member, kind) in [(&p, pixel, "pixel"), (&v, vertex, "vertex")] {
            set(&mut d.core, y);
            d.apply(block);
            assert_eq!(
                get(&d.core),
                if member { x } else { y },
                "{name} in a {kind} block"
            );
        }
        set(&mut d.core, y);
        let a = d.create(ALL);
        set(&mut d.core, x);
        d.apply(&a);
        assert_eq!(
            get(&d.core),
            if all { y } else { x },
            "{name} in an ALL block"
        );
    }

    #[test]
    fn sb_t1_render_state_membership() {
        for &(s, pixel, vertex, ms) in A2 {
            if !ms {
                continue;
            }
            check_membership(
                &format!("render state {s}"),
                (pixel, vertex, pixel || vertex),
                &|c, v| c.set_render_state(s, v),
                &|c| c.rs[s as usize],
            );
        }
    }

    /// SB-T2, with SB-3a: DMAPOFFSET of samplers 0 and 15 only in ALL blocks (WIN, runs 3 and 4),
    /// of sampler 257 in VERTEX and ALL blocks (unconfirmed, value retained).
    #[test]
    fn sb_t2_stage_and_sampler_state_membership() {
        let pixel_tss = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 22, 23, 24, 26, 27, 28];
        for stage in [0u32, 7] {
            for t in pixel_tss {
                let vertex = matches!(t, 11 | 24);
                check_membership(
                    &format!("stage {stage} state {t}"),
                    (true, vertex, true),
                    &|c, v| c.set_stage_state(stage, t, v),
                    &|c| c.tss[stage as usize][t as usize],
                );
            }
        }
        for sampler in [0u32, 15, 257] {
            let slot = c::sampler_slot(sampler).unwrap();
            for t in 1..=13u32 {
                let dmap = t == DMAPOFFSET;
                check_membership(
                    &format!("sampler {sampler} state {t}"),
                    (!dmap, dmap && sampler >= 257, true),
                    &|c, v| c.set_sampler_state(sampler, t, v),
                    &|c| c.ss[slot][t as usize],
                );
            }
        }
    }

    #[test]
    fn sb_t3_capture_takes_the_current_value() {
        let mut d = Dev::new();
        d.rs(7, 0);
        d.begin();
        d.rs(7, 1);
        let mut b = d.end();
        assert_eq!(
            d.core.rs[7], 0,
            "the device does not change while recording (SB-13)"
        );
        d.rs(7, 0);
        d.capture(&mut b);
        d.rs(7, 1);
        d.apply(&b);
        assert_eq!(d.core.rs[7], 0);
        assert_eq!(b.states.len(), 1, "Capture adds no state");
    }

    #[test]
    fn sb_t4_capture_leaves_out_later_lights() {
        let mut d = Dev::new();
        let mut b = d.create(VERTEXSTATE);
        let l = point_light(10.0);
        d.light(5, l);
        d.capture(&mut b);
        d.apply(&b);
        assert_eq!(d.light_of(5), Some((l, false)));
        // the block holds nothing for light 5: a later change survives its Apply
        let l2 = point_light(20.0);
        d.light(5, l2);
        d.light_enable(5, true);
        d.apply(&b);
        assert_eq!(d.light_of(5), Some((l2, true)));
    }

    #[test]
    fn sb_t5_light_enable_records_the_light_it_creates() {
        let mut d = Dev::new();
        d.begin();
        d.light_enable(3, true);
        let b = d.end();
        assert_eq!(
            d.light_of(3),
            None,
            "the device does not change while recording"
        );
        let mut fresh = Dev::new();
        fresh.apply(&b);
        assert_eq!(fresh.light_of(3), Some((DEFAULT_LIGHT, true)));
    }

    /// SB-12: a SetLight later in the same recording replaces the light LightEnable created;
    /// a LightEnable after a recorded SetLight keeps that light.
    #[test]
    fn sb_12_recorded_lights_keep_the_last_definition() {
        let l = point_light(10.0);
        let mut d = Dev::new();
        d.begin();
        d.light_enable(2, true);
        d.light(2, l);
        d.light(4, l);
        d.light_enable(4, true);
        let b = d.end();
        let mut fresh = Dev::new();
        fresh.apply(&b);
        assert_eq!(fresh.light_of(2), Some((l, true)));
        assert_eq!(fresh.light_of(4), Some((l, true)));
        // a light that already existed is not part of a recorded LightEnable
        let mut d = Dev::new();
        d.light(6, l);
        d.begin();
        d.light_enable(6, true);
        let b = d.end();
        assert_eq!(d.light_of(6), Some((l, false)));
        assert!(b.states.iter().all(|(k, _)| *k != Key::Light(6)));
        let mut other = Dev::new();
        other.light(6, point_light(30.0));
        other.apply(&b);
        assert_eq!(other.light_of(6), Some((point_light(30.0), true)));
    }

    #[test]
    fn sb_t7_the_last_recorded_value_counts() {
        let mut d = Dev::new();
        d.begin();
        d.rs(22, 1);
        d.rs(22, 2);
        let b = d.end();
        d.rs(22, 3);
        d.apply(&b);
        assert_eq!(d.core.rs[22], 2);
        assert_eq!(b.states.len(), 1);
    }

    /// SB-T9 (SB-D; WIN, runs 3 and 4): A.3's rows follow the Windows column; D3DTSS_CONSTANT on
    /// stages 0 and 7 and D3DRS_DEBUGMONITORTOKEN are stored but in no block type.
    #[test]
    fn sb_t9_disputed_rows_follow_windows() {
        for &(s, pixel, vertex) in A3_WINDOWS {
            check_membership(
                &format!("render state {s}"),
                (pixel, vertex, true),
                &|c, v| c.set_render_state(s, v),
                &|c| c.rs[s as usize],
            );
        }
        for stage in [0u32, 7] {
            check_membership(
                &format!("D3DTSS_CONSTANT of stage {stage}"),
                (false, false, false),
                &|c, v| c.set_stage_state(stage, 32, v),
                &|c| c.tss[stage as usize][32],
            );
        }
        check_membership(
            "D3DRS_DEBUGMONITORTOKEN",
            (false, false, false),
            &|c, v| c.set_render_state(165, v),
            &|c| c.rs[165],
        );
    }

    /// SB-T11 (SB-D2, unconfirmed, value retained): a recorded block holds a
    /// `D3DTSS_CONSTANT` set while recording (SB-9's general rule), on stages 0 and 7: Apply
    /// sets it and Capture updates it.
    #[test]
    fn sb_t11_recorded_blocks_hold_the_stage_constant() {
        let mut d = Dev::new();
        let set = |d: &mut Dev, v: u32| {
            for stage in [0u32, 7] {
                d.set(&[Key::Tss(stage, 32)], |c| c.set_stage_state(stage, 32, v));
            }
        };
        let get = |d: &Dev| [d.core.tss[0][32], d.core.tss[7][32]];
        d.begin();
        set(&mut d, 0x11);
        let mut b = d.end();
        set(&mut d, 0x22);
        d.apply(&b);
        assert_eq!(get(&d), [0x11; 2], "Apply sets the recorded value");
        set(&mut d, 0x33);
        d.capture(&mut b);
        set(&mut d, 0x22);
        d.apply(&b);
        assert_eq!(get(&d), [0x33; 2], "Capture updates it");
    }

    /// Recorded keys out of the device's range are dropped, not applied (app-controlled
    /// indices); D3DRS_DEBUGMONITORTOKEN is in no created block (A.2).
    #[test]
    fn out_of_range_keys_and_the_debug_token() {
        let mut d = Dev::new();
        d.begin();
        d.rs(255, 7);
        d.set(&[Key::Rs(4000)], |c| c.set_render_state(4000, 1));
        d.set(&[Key::Tss(9, 1)], |c| c.set_stage_state(9, 1, 1));
        d.set(&[Key::Ss(25, 1)], |c| c.set_sampler_state(300, 1, 1));
        d.set(&[Key::VsF(1 << 20)], |_| {});
        d.set(&[Key::Light(5000), Key::LightEnable(5000)], |_| {});
        d.set(
            &[Key::Stream(16), Key::ClipPlane(6), Key::Transform(9)],
            |_| {},
        );
        let b = d.end();
        assert_eq!(b.states.len(), 1, "only render state 255");
        let mut fresh = Dev::new();
        fresh.apply(&b);
        assert_eq!(fresh.core.rs[255], 7);
        for ty in [ALL, PIXELSTATE, VERTEXSTATE] {
            assert!(!keys_of(ty, &d.core).contains(&Key::Rs(165)));
        }
    }

    /// SB-5, SB-6, SB-7 with SB-7a (TODAY) and SB-8: what an ALL and a VERTEX block hold besides
    /// the states SB-T1 and SB-T2 cover; no transform is in a PIXEL or VERTEX block.
    #[test]
    fn block_contents() {
        let mut d = Dev::new();
        d.light(1, point_light(5.0));
        let all = keys_of(ALL, &d.core);
        let vertex = keys_of(VERTEXSTATE, &d.core);
        let pixel = keys_of(PIXELSTATE, &d.core);
        let mut sorted = all.clone();
        sorted.sort_by_key(|k| format!("{k:?}"));
        sorted.dedup();
        assert_eq!(sorted.len(), all.len(), "each state once");
        for k in [
            Key::Texture(0),
            Key::Texture(19),
            Key::Palette,
            Key::Stream(15),
            Key::StreamFreq(15),
            Key::Indices,
            Key::Viewport,
            Key::Scissor,
            Key::Transform(2),
            Key::Transform(3),
            Key::Transform(16),
            Key::Transform(23),
            Key::Transform(256),
            Key::Transform(511),
            Key::ClipPlane(5),
            Key::Material,
            Key::Light(1),
            Key::LightEnable(1),
            Key::Vs,
            Key::Ps,
            Key::Decl,
            Key::VsF(255),
            Key::PsF(223),
            Key::VsI(15),
            Key::PsB(15),
        ] {
            assert!(all.contains(&k), "{k:?} in ALL");
        }
        assert!(!all.contains(&Key::PsF(224)));
        for k in [Key::Light(1), Key::StreamFreq(0), Key::Decl, Key::Vs] {
            assert!(vertex.contains(&k), "{k:?} in VERTEXSTATE");
            assert!(!pixel.contains(&k), "{k:?} not in PIXELSTATE");
        }
        for k in [
            Key::Texture(0),
            Key::Stream(0),
            Key::Indices,
            Key::Viewport,
            Key::Transform(2),
            Key::Transform(256),
            Key::Transform(511),
            Key::Material,
        ] {
            assert!(
                !vertex.contains(&k) && !pixel.contains(&k),
                "{k:?} only in ALL"
            );
        }
        assert!(pixel.contains(&Key::Ps) && pixel.contains(&Key::PsI(0)));
        assert!(!vertex.contains(&Key::Light(2)), "no light 2 defined");
    }

    /// SB-T12 (SB-7a, TODAY: build A's answers to sbprobe, unconfirmed until WP-26): the probe's
    /// cases s1, s2, r0 to r4 and w0 replayed on the block code for VIEW, PROJECTION, TEXTURE0,
    /// TEXTURE7 and WORLDMATRIX(0), (1) and (255), each answer compared with the record's line
    /// (docs/specs/probes/sbtt/records/A-sbprobe.txt, the same for swvp and hwvp). m1 goes
    /// through MultiplyTransform, so its rows are the COM test's (stateblock_tests.rs).
    #[test]
    fn sb_t12_transforms_in_blocks() {
        let record = include_str!("../../../../docs/specs/probes/sbtt/records/A-sbprobe.txt");
        let want: std::collections::HashMap<&str, &str> = record
            .lines()
            .filter_map(|l| l.strip_prefix("swvp "))
            .filter_map(|l| l.rsplit_once(' '))
            .collect();
        let mat = |base: f32| -> Matrix {
            std::array::from_fn(|i| std::array::from_fn(|j| base + (i * 4 + j) as f32 / 16.0))
        };
        let set = |d: &mut Dev, t: u32, base: f32| {
            d.set(&[Key::Transform(t)], |c| c.set_transform(t, mat(base)));
        };
        let which = |d: &Dev, t: u32, a: f32| -> &'static str {
            let g = d.core.transform(t);
            [("A", a), ("B", a + 1.0), ("C", a + 2.0)]
                .into_iter()
                .find(|&(_, v)| g == Some(mat(v)))
                .map_or("other", |(n, _)| n)
        };
        let name = |t: u32| match t {
            2 => "VIEW".to_string(),
            3 => "PROJECTION".to_string(),
            16..=23 => format!("TEXTURE{}", t - 16),
            _ => format!("WORLD{}", t - 256),
        };
        let mut checked = 0;
        let mut check = |case: String, got: &str| {
            assert_eq!(Some(&got), want.get(case.as_str()), "{case}");
            checked += 1;
        };
        let mut d = Dev::new();
        for (x, t) in [2u32, 3, 16, 23, 256, 257, 511].into_iter().enumerate() {
            let a = (10 * (x + 1)) as f32;
            let tn = name(t);
            for (ty, tyn) in [(ALL, "ALL"), (PIXELSTATE, "PIXEL"), (VERTEXSTATE, "VERTEX")] {
                set(&mut d, t, a);
                let mut b = d.create(ty);
                set(&mut d, t, a + 1.0);
                d.apply(&b);
                check(format!("s1-create-apply {tyn} {tn}"), which(&d, t, a));
                set(&mut d, t, a + 2.0);
                d.capture(&mut b);
                set(&mut d, t, a + 1.0);
                d.apply(&b);
                check(format!("s2-capture-apply {tyn} {tn}"), which(&d, t, a));
            }
            set(&mut d, t, a + 2.0);
            d.begin();
            set(&mut d, t, a);
            check(format!("r0-get-while-recording {tn}"), which(&d, t, a));
            let mut r = d.end();
            check(format!("r0-get-after-end {tn}"), which(&d, t, a));
            set(&mut d, t, a + 1.0);
            d.apply(&r);
            check(format!("r1-record-apply {tn}"), which(&d, t, a));
            set(&mut d, t, a + 2.0);
            d.capture(&mut r);
            set(&mut d, t, a + 1.0);
            d.apply(&r);
            check(format!("r2-capture-apply {tn}"), which(&d, t, a));
            d.begin();
            d.rs(7, 1);
            let mut r = d.end();
            set(&mut d, t, a + 2.0);
            d.capture(&mut r);
            set(&mut d, t, a + 1.0);
            d.apply(&r);
            check(format!("r3-other-state {tn}"), which(&d, t, a));
            d.begin();
            d.rs(7, 0);
            let r1 = d.end();
            d.begin();
            set(&mut d, t, a);
            let r2 = d.end();
            set(&mut d, t, a + 1.0);
            d.apply(&r1);
            check(format!("r4-first-of-two {tn}"), which(&d, t, a));
            d.apply(&r2);
            check(format!("r4-second-of-two {tn}"), which(&d, t, a));
        }
        set(&mut d, 256, 90.0);
        check("w0-world-is-worldmatrix0".into(), which(&d, 256, 90.0));
        assert_eq!(checked, 7 * 13 + 1);
    }

    /// SB-15 (retained): Capture keeps a created block's stream offsets, a recorded block
    /// takes the current ones; SB-16 (retained): a captured NULL declaration leaves the
    /// device's alone.
    #[test]
    fn stream_offsets_and_null_declarations() {
        let mut d = Dev::new();
        d.core.streams[2].offset = 16;
        d.core.streams[2].stride = 32;
        let mut created = d.create(ALL);
        d.begin();
        d.set(&[Key::Stream(2)], |c| c.streams[2].offset = 48);
        let mut recorded = d.end();
        d.core.streams[2].offset = 64;
        d.core.streams[2].stride = 12;
        d.capture(&mut created);
        d.capture(&mut recorded);
        d.core.streams[2].offset = 0;
        d.apply(&created);
        assert_eq!(
            (d.core.streams[2].offset, d.core.streams[2].stride),
            (16, 12)
        );
        d.apply(&recorded);
        assert_eq!(d.core.streams[2].offset, 64);
        // NULL declaration captured, then a declaration set: Apply leaves it
        let b = d.create(VERTEXSTATE);
        d.core.set_fvf(0x102);
        d.apply(&b);
        assert!(d.core.decl.is_some());
    }

    /// Applying a block equal to the device marks nothing for the next draw: an enabled light,
    /// a NaN constant and a NaN clip plane do not force a rebuild on every Apply.
    #[test]
    fn apply_of_an_equal_block_marks_nothing() {
        let mut d = Dev::new();
        d.light(1, point_light(10.0));
        d.light_enable(1, true);
        d.light(2, point_light(20.0));
        d.core.set_vs_f(0, &[[f32::NAN, 1.0, 2.0, 3.0]]).unwrap();
        d.core.set_ps_f(0, &[[0.0, f32::NAN, 0.0, 0.0]]).unwrap();
        d.core.clip_planes[0] = [f32::NAN; 4];
        let b = d.create(ALL);
        d.core.take_dirty();
        d.apply(&b);
        assert!(!d.core.take_dirty());
        assert_eq!(d.light_of(1), Some((point_light(10.0), true)));
        assert_eq!(d.light_of(2), Some((point_light(20.0), false)));
    }

    /// Held floats are compared by bit pattern: -0.0 over the device's +0.0 is applied.
    /// FV-3a: SetFVF(0) sets no state, so a block that records it holds no declaration: it
    /// neither captures the current one nor changes it when applied. Any other code is
    /// recorded like every set (SB-9, SB-13).
    #[test]
    fn fv3a_setfvf_0_records_nothing() {
        assert_eq!(set_fvf_keys(0), vec![]);
        for code in [2, 0x4000, 0x4004, 0x8000_0000, u32::MAX] {
            assert_eq!(set_fvf_keys(code), vec![Key::Decl], "{code:#x}");
        }
        let set_fvf = |d: &mut Dev, code: u32| {
            if set_fvf_sets(code, &d.rec) {
                d.set(&set_fvf_keys(code), |c| c.set_fvf(code))
            }
        };
        let fvf = |d: &Dev| d.core.decl.as_ref().map_or(0, |x| x.fvf);
        // a new device: GetFVF 0 and GetVertexDeclaration a null declaration (WIN, run 18)
        let mut d = Dev::new();
        assert!(d.core.decl.is_none(), "a new device has no declaration");
        // SetVertexDeclaration(NULL) after SetFVF(XYZ): GetFVF 0, a null declaration
        set_fvf(&mut d, 0x002);
        d.set(&[Key::Decl], |c| c.set_decl(None));
        assert!(d.core.decl.is_none(), "SetVertexDeclaration(NULL)");
        // the run 18 case: a block of SetFVF(0) alone, applied after SetFVF(XYZ), leaves XYZ's
        // declaration current (GetDeclaration counts 2)
        d.begin();
        set_fvf(&mut d, 0);
        let b = d.end();
        set_fvf(&mut d, 0x002);
        d.apply(&b);
        let decl = d.core.decl.as_ref().expect("XYZ's declaration");
        assert_eq!((decl.fvf, decl.elements.len()), (0x002, 1));
        set_fvf(&mut d, 0x42);
        d.begin();
        set_fvf(&mut d, 0);
        let b = d.end();
        assert_eq!(fvf(&d), 0x42);
        set_fvf(&mut d, 0x44);
        d.apply(&b);
        assert_eq!(fvf(&d), 0x44, "the block holds no declaration");
        d.begin();
        set_fvf(&mut d, 0x42);
        assert_eq!(
            fvf(&d),
            0x44,
            "the device keeps its declaration while recording"
        );
        let b = d.end();
        d.apply(&b);
        assert_eq!(fvf(&d), 0x42);
        // outside a recording SetFVF(0) makes a declaration with no elements current
        set_fvf(&mut d, 0);
        let decl = d.core.decl.as_ref().expect("a declaration");
        assert_eq!((decl.fvf, decl.elements.len()), (0, 0));
    }

    #[test]
    fn apply_compares_floats_by_bit_pattern() {
        let mut d = Dev::new();
        d.core.set_vs_f(4, &[[-0.0, 1.0, 1.0, 1.0]]).unwrap();
        d.core.clip_planes[1] = [-0.0, 0.0, 1.0, 0.0];
        let b = d.create(ALL);
        d.core.set_vs_f(4, &[[0.0, 1.0, 1.0, 1.0]]).unwrap();
        d.core.clip_planes[1] = [0.0, 0.0, 1.0, 0.0];
        d.apply(&b);
        assert_eq!(d.core.vs_f[4][0].to_bits(), (-0.0f32).to_bits());
        assert_eq!(d.core.clip_planes[1][0].to_bits(), (-0.0f32).to_bits());
    }

    fn hold(id: usize, live: &Arc<()>) -> Option<FakeHold> {
        Some(FakeHold {
            id,
            _live: live.clone(),
        })
    }

    /// The ids of what the device holds in texture slot 3, stream 1, indices, declaration and
    /// shaders.
    fn held_ids(d: &Dev) -> [Option<usize>; 6] {
        let b = &d.bound;
        [
            b.textures[3].as_ref().map(Hold::id),
            b.streams[1].as_ref().map(Hold::id),
            b.indices.as_ref().map(Hold::id),
            b.decl.as_ref().map(Hold::id),
            b.vs.as_ref().map(Hold::id),
            b.ps.as_ref().map(Hold::id),
        ]
    }

    /// D9N W0c: an ALL block holds every bound object it captured (texture, stream, indices,
    /// declaration, shaders); Apply puts those holds back on the device, and the block's own
    /// holds go when it does.
    #[test]
    fn w0c_blocks_capture_and_apply_holds() {
        let mut d = Dev::new();
        let objs: Vec<Arc<()>> = (0..6).map(|_| Arc::new(())).collect();
        d.bound.textures[3] = hold(100, &objs[0]);
        d.bound.streams[1] = hold(101, &objs[1]);
        d.bound.indices = hold(102, &objs[2]);
        d.bound.decl = hold(103, &objs[3]);
        d.bound.vs = hold(104, &objs[4]);
        d.bound.ps = hold(105, &objs[5]);
        let counts = |objs: &[Arc<()>]| objs.iter().map(Arc::strong_count).collect::<Vec<_>>();
        let b = d.create(ALL);
        assert_eq!(counts(&objs), [3; 6], "ours, the device's and the block's");
        d.bound = Binds::default();
        assert_eq!(counts(&objs), [2; 6]);
        assert_eq!(held_ids(&d), [None; 6]);
        d.apply(&b);
        assert_eq!(
            held_ids(&d),
            [
                Some(100),
                Some(101),
                Some(102),
                Some(103),
                Some(104),
                Some(105)
            ]
        );
        assert_eq!(counts(&objs), [3; 6]);
        drop(b);
        assert_eq!(counts(&objs), [2; 6], "the device keeps its holds");
    }

    /// D9N W0c: holds are compared by the object's id: Apply over a device that holds the same
    /// objects through other holds leaves the device's holds alone.
    #[test]
    fn w0c_apply_keeps_holds_on_the_same_objects() {
        let mut d = Dev::new();
        let (a, other) = (Arc::new(()), Arc::new(()));
        d.bound.textures[3] = hold(7, &a);
        d.bound.vs = hold(8, &a);
        let b = d.create(ALL);
        d.bound.textures[3] = hold(7, &other);
        d.bound.vs = hold(8, &other);
        d.apply(&b);
        assert_eq!(Arc::strong_count(&other), 3, "the device's holds stay");
        assert_eq!(Arc::strong_count(&a), 3, "ours and the block's two");
    }

    /// D9N W0c, SB-13 with holds: a texture set while recording goes to the recording and the
    /// device keeps the one it had; Apply of the block binds the recorded one and releases the
    /// device's old hold.
    #[test]
    fn w0c_recording_takes_the_new_hold_and_puts_the_old_back() {
        let mut d = Dev::new();
        let (a, b) = (Arc::new(()), Arc::new(()));
        d.bound.textures[3] = hold(1, &a);
        d.begin();
        let k = Key::Texture(3);
        let old = capture(k, &d.core, &d.bound);
        d.bound.textures[3] = hold(2, &b);
        d.rec
            .as_mut()
            .unwrap()
            .settle(k, &old, false, &mut d.core, &mut d.bound);
        drop(old);
        assert_eq!(
            held_ids(&d)[0],
            Some(1),
            "the device keeps its texture (SB-13)"
        );
        assert_eq!(Arc::strong_count(&b), 2, "the recording holds the new one");
        let block = d.end();
        d.apply(&block);
        assert_eq!(held_ids(&d)[0], Some(2));
        assert_eq!(
            Arc::strong_count(&a),
            1,
            "the device's old hold is released"
        );
        assert_eq!(Arc::strong_count(&b), 3);
    }
}
