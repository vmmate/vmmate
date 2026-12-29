//! State objects and input layouts (W3b helper): CreateBlendState{,1}, CreateDepthStencilState,
//! CreateRasterizerState{,1,2}, CreateSamplerState, CreateInputLayout, and the states' GetDesc /
//! GetDesc1 / GetDesc2, from 32-bit guest arguments in the call phases of design item 6 (as
//! resource.rs). The behaviour reference is com.rs's create_*_state and create_input_layout: the
//! same normalisation, validity rules, wire descriptions and recorder calls.
//!
//! Descriptions are i686 u32 words (BOOLs, enums and floats are 4 bytes; the u8 masks sit in the
//! low bytes of their word, padding zeroed). objects::State.desc keeps the normalised description
//! (blend: D3D11_BLEND_DESC1, rasterizer: D3D11_RASTERIZER_DESC1) as GetDesc1 returns it.
//!
//! Dedupe (com.rs StateCache): per device, an identical normalised description of the same kind
//! returns the live object with a native AddRef; at 4096 entries an insert first drops the entries
//! whose object is gone.

use std::collections::HashMap;

use vmmate_gpucmd::cmd::{self as gc};

use crate::call::{Res, Stop, hr};
use crate::device::{add_child, expose, lock_of, parts};
use crate::guest::{Fault, Guest};
use crate::objects::{InputLayout, Obj, State};
use crate::recorder::Recorder;
use crate::resource::{probe_out, put_out};
use crate::table::{Handle, Kind, Table};

/// A device's state objects by (kind, normalised description).
#[derive(Default)]
pub struct Cache(pub HashMap<(Kind, Box<[u8]>), Handle>);

/// The entries at which an insert first drops the dead ones (com.rs StateCache::put).
pub const CACHE_CAP: usize = 4096;

/// The i686 description sizes in words.
pub const BLEND_WORDS: usize = 2 + 8 * 8;
pub const BLEND1_WORDS: usize = 2 + 8 * 10;
pub const DEPTH_WORDS: usize = 13;
pub const RASTER_WORDS: usize = 10;
pub const RASTER1_WORDS: usize = 11;
pub const RASTER2_WORDS: usize = 12;
pub const SAMPLER_WORDS: usize = 13;
/// D3D11_INPUT_ELEMENT_DESC on i686.
pub const ELEMENT_BYTES: u32 = 28;

const BLEND_ZERO: u32 = 1;
const BLEND_ONE: u32 = 2;
const BLEND_OP_ADD: u32 = 1;
const LOGIC_OP_NOOP: u32 = 4;
const STENCIL_OP_KEEP: u32 = 1;
const COMPARISON_NEVER: u32 = 1;
const COMPARISON_LESS: u32 = 2;
const COMPARISON_ALWAYS: u32 = 8;
const ADDRESS_BORDER: u32 = 4;

fn read_words(g: &impl Guest, at: u32, n: usize) -> Result<Vec<u32>, Fault> {
    let mut b = vec![0u8; 4 * n];
    g.read(at, &mut b)?;
    Ok(b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect())
}

fn bytes(w: &[u32]) -> Box<[u8]> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// The dedupe key: the normalised words, NaN floats as one NaN (com.rs keys by the Debug text,
/// which prints every NaN alike).
fn key(kind: Kind, w: &[u32], floats: &[usize]) -> (Kind, Box<[u8]>) {
    let mut k = w.to_vec();
    for &i in floats {
        if f32::from_bits(k[i]).is_nan() {
            k[i] = f32::NAN.to_bits();
        }
    }
    (kind, bytes(&k))
}

/// The shared tail of every Create*State: lock, dedupe, record, add, cache, out.
#[allow(
    clippy::too_many_arguments,
    reason = "one call's guest arguments plus its normalised description"
)]
fn create_state(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    kind: Kind,
    desc: &[u32],
    floats: &[usize],
    out: u32,
    record: impl FnOnce(&mut Recorder) -> u32,
) -> Res {
    probe_out(g, out)?;
    let k = key(kind, desc, floats);
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some((st, mut objs)) = parts(&mut guard) else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    if objs.kind(dev) != Some(Kind::Device) {
        return Ok(hr::E_INVALIDARG);
    }
    if let Some(&h) = st.states.0.get(&k)
        && objs.kind(h) == Some(kind)
    {
        expose(&mut objs, h, dev);
        let face = objs.body(h).map_or(0, |(_, b)| b.faces.first);
        put_out(g, out, face);
        return Ok(hr::S_OK);
    }
    let Some(r) = st.recorder.as_mut() else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let id = record(r);
    let obj = Obj::State(State {
        id,
        desc: bytes(desc),
    });
    let (h, faces) = match add_child(g, &mut guard, kind, obj, id) {
        Ok(x) => x,
        Err(e) => return Ok(e),
    };
    if let Some((st, objs)) = parts(&mut guard) {
        let cache = &mut st.states.0;
        if cache.len() >= CACHE_CAP {
            cache.retain(|(k, _), h| objs.kind(*h) == Some(*k));
        }
        cache.insert(k, h);
    }
    put_out(g, out, faces.first);
    Ok(hr::S_OK)
}

// ---- blend

/// A D3D11_BLEND_DESC as a D3D11_BLEND_DESC1 (com.rs blend_desc1).
fn blend_desc1(d: &[u32]) -> Vec<u32> {
    let mut n = vec![0u32; BLEND1_WORDS];
    n[..2].copy_from_slice(&d[..2]);
    for i in 0..8 {
        let s = &d[2 + 8 * i..2 + 8 * (i + 1)];
        let t = &mut n[2 + 10 * i..2 + 10 * (i + 1)];
        t[0] = s[0];
        t[1] = 0;
        t[2..8].copy_from_slice(&s[1..7]);
        t[8] = LOGIC_OP_NOOP;
        t[9] = s[7] & 0xff;
    }
    n
}

/// A D3D11_BLEND_DESC1 as a D3D11_BLEND_DESC (com.rs blend_desc0).
fn blend_desc0(d: &[u32]) -> Vec<u32> {
    let mut n = vec![0u32; BLEND_WORDS];
    n[..2].copy_from_slice(&d[..2]);
    for i in 0..8 {
        let s = &d[2 + 10 * i..2 + 10 * (i + 1)];
        let t = &mut n[2 + 8 * i..2 + 8 * (i + 1)];
        t[0] = s[0];
        t[1..7].copy_from_slice(&s[2..8]);
        t[7] = s[9];
    }
    n
}

/// com.rs norm_blend, on D3D11_BLEND_DESC1 words.
fn norm_blend(d: &mut [u32]) {
    for i in 0..8 {
        d[2 + 10 * i + 9] &= 0xff;
    }
    if d[1] == 0 {
        let first: Vec<u32> = d[2..12].to_vec();
        for i in 1..8 {
            d[2 + 10 * i..2 + 10 * (i + 1)].copy_from_slice(&first);
        }
    }
    for i in 0..8 {
        let t = &mut d[2 + 10 * i..2 + 10 * (i + 1)];
        if t[0] == 0 {
            t[2..8].copy_from_slice(&[
                BLEND_ONE,
                BLEND_ZERO,
                BLEND_OP_ADD,
                BLEND_ONE,
                BLEND_ZERO,
                BLEND_OP_ADD,
            ]);
        }
        if t[1] == 0 {
            t[8] = LOGIC_OP_NOOP;
        }
    }
}

/// com.rs blend_ok.
fn blend_ok(d: &[u32]) -> bool {
    let factor = |b: u32| (1..=19).contains(&b) && b != 12 && b != 13;
    let op = |o: u32| (1..=5).contains(&o);
    (0..8).all(|i| {
        let t = &d[2 + 10 * i..2 + 10 * (i + 1)];
        (t[0] == 0
            || (factor(t[2])
                && factor(t[3])
                && op(t[4])
                && factor(t[5])
                && factor(t[6])
                && op(t[7])))
            && t[9] <= 0xf
    })
}

/// com.rs wire_blend(blend_desc0(d)).
fn wire_blend(d: &[u32]) -> gc::BlendDesc {
    let mut b = gc::BlendDesc {
        alpha_to_coverage: d[0] != 0,
        independent_blend: d[1] != 0,
        targets: Default::default(),
    };
    for (i, t) in b.targets.iter_mut().enumerate() {
        let s = &d[2 + 10 * i..2 + 10 * (i + 1)];
        *t = gc::RtBlend {
            enable: s[0] != 0,
            src: s[2] as u8,
            dst: s[3] as u8,
            op: s[4] as u8,
            src_alpha: s[5] as u8,
            dst_alpha: s[6] as u8,
            op_alpha: s[7] as u8,
            write_mask: s[9] as u8,
        };
    }
    b
}

/// com.rs blend_state: desc is a D3D11_BLEND_DESC1. A null out returns E_POINTER, as com.rs
/// does (its OutRef::write(None) on a null out).
fn blend_state(t: &Table, g: &impl Guest, dev: Handle, mut desc: Vec<u32>, out: u32) -> Res {
    norm_blend(&mut desc);
    if !blend_ok(&desc) {
        return Ok(hr::E_INVALIDARG);
    }
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    let logic_op = (0..8).any(|i| desc[2 + 10 * i + 1] != 0);
    let wire = wire_blend(&desc);
    create_state(t, g, dev, Kind::BlendState, &desc, &[], out, |r| {
        let id = r.create_blend_state(wire);
        if logic_op && crate::format::a8_as_r8() {
            r.blend_has_logic_op(id);
        }
        id
    })
}

/// ID3D11Device::CreateBlendState(desc, out).
pub fn create_blend_state(t: &Table, g: &impl Guest, dev: Handle, desc: u32, out: u32) -> Res {
    if desc == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let d = read_words(g, desc, BLEND_WORDS)?;
    blend_state(t, g, dev, blend_desc1(&d), out)
}

/// ID3D11Device1::CreateBlendState1(desc, out).
pub fn create_blend_state1(t: &Table, g: &impl Guest, dev: Handle, desc: u32, out: u32) -> Res {
    if desc == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let d = read_words(g, desc, BLEND1_WORDS)?;
    blend_state(t, g, dev, d, out)
}

// ---- depth-stencil

/// com.rs norm_depth.
fn norm_depth(d: &mut [u32]) {
    d[4] &= 0xffff;
    if d[0] == 0 {
        d[1] = 1;
        d[2] = COMPARISON_LESS;
    }
    if d[3] == 0 {
        d[4] = 0xffff;
        let keep = [
            STENCIL_OP_KEEP,
            STENCIL_OP_KEEP,
            STENCIL_OP_KEEP,
            COMPARISON_ALWAYS,
        ];
        d[5..9].copy_from_slice(&keep);
        d[9..13].copy_from_slice(&keep);
    }
}

/// ID3D11Device::CreateDepthStencilState(desc, out). A null out returns S_OK, as com.rs does.
pub fn create_depth_stencil_state(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    desc: u32,
    out: u32,
) -> Res {
    if desc == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let mut d = read_words(g, desc, DEPTH_WORDS)?;
    norm_depth(&mut d);
    let op = |o: u32| (1..=8).contains(&o);
    let cmp = |c: u32| (1..=8).contains(&c);
    let face = |f: &[u32]| op(f[0]) && op(f[1]) && op(f[2]) && cmp(f[3]);
    if !(d[1] == 0 || d[1] == 1) || !cmp(d[2]) || !face(&d[5..9]) || !face(&d[9..13]) {
        return Ok(hr::E_INVALIDARG);
    }
    if out == 0 {
        return Ok(hr::S_OK);
    }
    let sface = |f: &[u32]| gc::StencilFace {
        fail: f[0] as u8,
        depth_fail: f[1] as u8,
        pass: f[2] as u8,
        func: f[3] as u8,
    };
    let wire = gc::DepthStencilDesc {
        depth_enable: d[0] != 0,
        depth_write: d[1] == 1,
        depth_func: d[2] as u8,
        stencil_enable: d[3] != 0,
        stencil_read_mask: d[4] as u8,
        stencil_write_mask: (d[4] >> 8) as u8,
        front: sface(&d[5..9]),
        back: sface(&d[9..13]),
    };
    create_state(t, g, dev, Kind::DepthStencilState, &d, &[], out, |r| {
        r.create_depth_stencil_state(wire)
    })
}

// ---- rasterizer

/// com.rs rasterizer_state: desc is a D3D11_RASTERIZER_DESC1. A null out returns E_POINTER, as
/// com.rs does.
fn rasterizer_state(t: &Table, g: &impl Guest, dev: Handle, d: &[u32], out: u32) -> Res {
    if !(2..=3).contains(&d[0]) || !(1..=3).contains(&d[1]) {
        return Ok(hr::E_INVALIDARG);
    }
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    let wire = gc::RasterizerDesc {
        fill: d[0],
        cull: d[1],
        front_ccw: d[2] != 0,
        depth_bias: d[3] as i32,
        depth_bias_clamp: f32::from_bits(d[4]),
        slope_scaled_depth_bias: f32::from_bits(d[5]),
        depth_clip: d[6] != 0,
        scissor: d[7] != 0,
        multisample: d[8] != 0,
        antialiased_line: d[9] != 0,
    };
    create_state(t, g, dev, Kind::RasterizerState, d, &[4, 5], out, |r| {
        r.create_rasterizer_state(wire)
    })
}

/// ID3D11Device::CreateRasterizerState(desc, out).
pub fn create_rasterizer_state(t: &Table, g: &impl Guest, dev: Handle, desc: u32, out: u32) -> Res {
    if desc == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let mut d = read_words(g, desc, RASTER_WORDS)?;
    d.push(0);
    rasterizer_state(t, g, dev, &d, out)
}

/// ID3D11Device1::CreateRasterizerState1(desc, out).
pub fn create_rasterizer_state1(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    desc: u32,
    out: u32,
) -> Res {
    if desc == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let d = read_words(g, desc, RASTER1_WORDS)?;
    rasterizer_state(t, g, dev, &d, out)
}

/// ID3D11Device3::CreateRasterizerState2(desc, out): conservative rasterization is tier 0.
pub fn create_rasterizer_state2(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    desc: u32,
    out: u32,
) -> Res {
    if desc == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let d = read_words(g, desc, RASTER2_WORDS)?;
    if d[11] != 0 {
        return Ok(hr::E_INVALIDARG);
    }
    rasterizer_state(t, g, dev, &d[..RASTER1_WORDS], out)
}

// ---- sampler

/// com.rs norm_sampler.
fn norm_sampler(d: &mut [u32]) {
    let f = d[0];
    if f & 0x40 == 0 {
        d[5] = 0;
    }
    if f & 0x180 != 0x80 {
        d[6] = COMPARISON_NEVER;
    }
    if !d[1..4].contains(&ADDRESS_BORDER) {
        d[7..11].fill(0);
    }
}

/// com.rs sampler_ok.
fn sampler_ok(d: &[u32]) -> bool {
    let addr = |a: u32| (1..=5).contains(&a);
    let f = d[0];
    let filter = (f & !0x1d5) == 0 && (f & 0x40 == 0 || f & 0x15 == 0x15);
    addr(d[1]) && addr(d[2]) && addr(d[3]) && d[5] <= 16 && filter
}

/// ID3D11Device::CreateSamplerState(desc, out). A null out returns S_OK, as com.rs does.
pub fn create_sampler_state(t: &Table, g: &impl Guest, dev: Handle, desc: u32, out: u32) -> Res {
    if desc == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let mut d = read_words(g, desc, SAMPLER_WORDS)?;
    norm_sampler(&mut d);
    if !sampler_ok(&d) {
        return Ok(hr::E_INVALIDARG);
    }
    if out == 0 {
        return Ok(hr::S_OK);
    }
    let fl = |i: usize| f32::from_bits(d[i]);
    let wire = gc::SamplerDesc {
        filter: d[0],
        address: [d[1], d[2], d[3]],
        mip_lod_bias: fl(4),
        max_anisotropy: d[5],
        comparison: d[6],
        border: [fl(7), fl(8), fl(9), fl(10)],
        min_lod: fl(11),
        max_lod: fl(12),
    };
    create_state(
        t,
        g,
        dev,
        Kind::SamplerState,
        &d,
        &[4, 7, 8, 9, 10, 11, 12],
        out,
        |r| r.create_sampler(wire),
    )
}

/// ID3D11{Blend,DepthStencil,Rasterizer,Sampler}State::GetDesc (level 0), GetDesc1 (1: blend
/// and rasterizer) or GetDesc2 (2: rasterizer). A null out, or a handle that is not a live state,
/// writes nothing.
pub fn get_desc(t: &Table, g: &impl Guest, h: Handle, level: u8, out: u32) -> Result<(), Stop> {
    if out == 0 {
        return Ok(());
    }
    let (kind, d): (Kind, Vec<u32>) = {
        let Some(mut guard) = lock_of(t, h)? else {
            return Ok(());
        };
        let objs = guard.objs();
        match objs.body(h) {
            Some((k, b)) => match &b.obj {
                Obj::State(s) => (
                    k,
                    s.desc
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| u32::from_le_bytes(*c))
                        .collect(),
                ),
                _ => return Ok(()),
            },
            None => return Ok(()),
        }
    };
    let words = match (kind, level) {
        (Kind::BlendState, 0) => blend_desc0(&d),
        (Kind::BlendState, 1) => d,
        (Kind::RasterizerState, 0) => d[..RASTER_WORDS].to_vec(),
        (Kind::RasterizerState, 1) => d,
        (Kind::RasterizerState, 2) => [&d[..], &[0]].concat(),
        (Kind::DepthStencilState | Kind::SamplerState, 0) => d,
        _ => return Ok(()),
    };
    g.write(out, &bytes(&words))?;
    Ok(())
}

// ---- input layouts

/// ID3D11Device::CreateInputLayout(elements, n, code, len, out) (com.rs create_input_layout). A
/// failure leaves 0 in out; a null out validates only (S_FALSE).
#[allow(
    clippy::too_many_arguments,
    reason = "the COM method's guest arguments"
)]
pub fn create_input_layout(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    elements: u32,
    n: u32,
    code: u32,
    len: u32,
    out: u32,
) -> Res {
    probe_out(g, out)?;
    // at most D3D11_IA_VERTEX_INPUT_STRUCTURE_ELEMENT_COUNT (32): never a read past the array
    if n > 32 {
        return Ok(hr::E_INVALIDARG);
    }
    let descs: Vec<[u32; 7]> = if elements == 0 || n == 0 {
        Vec::new()
    } else {
        let w = read_words(g, elements, 7 * n as usize)?;
        w.as_chunks::<7>().0.to_vec()
    };
    let mut offs: Vec<(u32, u32, u32)> = descs.iter().map(|d| (d[3], d[2], d[4])).collect();
    crate::format::resolve_input_offsets(&mut offs);
    let bad = descs.iter().zip(&offs).any(|(d, o)| {
        let f = d[2];
        d[3] >= 32
            || crate::format::format_support(f) & 0x2 == 0
            || !o
                .2
                .is_multiple_of(crate::format::component_bytes(f).clamp(1, 4))
    });
    if bad {
        return Ok(hr::E_INVALIDARG);
    }
    if out == 0 {
        return Ok(hr::S_FALSE);
    }
    let max = gc::limits::SEMANTIC_NAME as usize;
    let mut names = Vec::with_capacity(descs.len());
    for d in &descs {
        names.push(if d[0] == 0 {
            Vec::new()
        } else {
            match g.read_cstr(d[0], max)? {
                Some(s) => s,
                None => {
                    let mut s = vec![0u8; max];
                    g.read(d[0], &mut s)?;
                    s
                }
            }
        });
    }
    let sig = if code == 0 || len == 0 {
        Vec::new()
    } else {
        if u64::from(code) + u64::from(len) > 1 << 32 {
            return Ok(hr::E_INVALIDARG);
        }
        let mut s = vec![0u8; len as usize];
        g.read(code, &mut s)?;
        s
    };
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some((st, objs)) = parts(&mut guard) else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    if objs.kind(dev) != Some(Kind::Device) {
        return Ok(hr::E_INVALIDARG);
    }
    let elems: Vec<gc::InputElement<'_>> = descs
        .iter()
        .zip(&offs)
        .zip(&names)
        .map(|((d, o), name)| gc::InputElement {
            semantic: name,
            semantic_index: d[1],
            format: d[2],
            input_slot: d[3],
            aligned_byte_offset: o.2,
            per_instance: d[5] == 1,
            instance_step_rate: d[6],
        })
        .collect();
    let Some(r) = st.recorder.as_mut() else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let id = r.create_input_layout(&elems, &sig);
    drop(elems);
    match add_child(
        g,
        &mut guard,
        Kind::InputLayout,
        Obj::InputLayout(InputLayout { id }),
        id,
    ) {
        Ok((_, faces)) => {
            put_out(g, out, faces.first);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

#[cfg(test)]
#[path = "states_tests.rs"]
mod tests;
