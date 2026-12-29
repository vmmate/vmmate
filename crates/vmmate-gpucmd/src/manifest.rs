//! Pipeline manifests: which render and compute pipelines an app built,
//! as identifiers and bound-state keys only (shader bytecode hashes and lengths, input
//! layout element descriptions, attachment formats, blend state, variant flags). No
//! code, no compiled binaries, nothing that is executed.
//!
//! The executor records one per process (`VMMATE_PIPELINES`); the controller merges them
//! into a per-app manifest outside the environment and hands it back at the next launch,
//! where the executor compiles the listed pipelines in the background as soon as the app
//! has created their shaders, before the first draw needs them.
//!
//! A manifest is written by a guest-influenced process, so both readers (the controller,
//! which runs unconfined, and the executor) treat it as untrusted: [`Manifest::parse`]
//! bounds every count and length before it allocates, checks every field's range, and
//! rejects trailing or missing bytes; [`Manifest::encode`] writes only what parsed (the
//! controller never copies a file it did not parse). What an entry may *mean* (a pixel
//! format Metal knows, a supported sample count) is checked again by the executor before
//! it is used, and entries only ever select which of the app's *own* shaders are compiled
//! early: a manifest cannot introduce a shader, and a wrong entry costs one wasted compile.
//!
//! Format (little-endian), version [`VERSION`]:
//!
//! ```text
//! magic "VMMPIPE\0", version u32, layouts u32, pipelines u32, computes u32
//! layouts:   count u8 (1..=32), then per element: name_len u8 (1..=64), name
//!            ([A-Z0-9_]), semantic index u32, DXGI format u32 (< 256), slot u8 (< 16),
//!            offset u32 (<= 4096), step u32 (instance step rate, 0 = per vertex)
//! pipelines: vs, ps, gs shader refs (hash u64, len u32; len 0 = none; vs required),
//!            layout u32 (index into layouts, u32::MAX = none), strides 16 x u32
//!            (<= 2048), colors 8 x u16, depth u16 (MTLPixelFormat, 0 = none),
//!            8 x blend (on u8, src, dst, op, src_alpha, dst_alpha, op_alpha u8,
//!            write_mask u8 (MTLColorWriteMask, bit 4 `cmd::blend_ext::ALPHA_TO_RED`), alpha_to_coverage u8, points u8, zbias u8, samples u8
//!            (1, 2, 4, 8), sample_mask u32, layer_class u8 (<= 3), gs_topology u8 (< 64)
//! computes:  shader ref
//! ```
//!
//! Version 2 (written only when some entry is a tessellation pipeline, so a version 1 reader
//! keeps every other app's manifest): each pipeline's gs ref is followed by hs and ds refs, and
//! gs_topology may be a patch list (33..=64, which needs hs and ds, and no gs).
//!
//! Version 3 (written only when some entry has a first-use ordinal, i.e. only by an executor
//! recording for the pre-launch shader replay, `VMMATE_SHADER_REPLAY=1`; docs/designs/
//! shader-replay.md): version 2's records, each pipeline and compute record followed by its
//! first-use ordinal u32 (the order the process first built it; `u32::MAX` = none).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub const MAGIC: &[u8; 8] = b"VMMPIPE\0";
/// Bumped whenever a field's meaning changes (an old manifest is then ignored).
pub const VERSION: u32 = 1;
/// The version with hull and domain shaders; [`Manifest::parse`] reads both.
pub const VERSION_TESS: u32 = 2;
/// The version with first-use ordinals (and version 2's records); [`Manifest::parse`] reads it.
pub const VERSION_ORDER: u32 = 3;
/// An ordinal field with no ordinal.
const NO_ORDINAL: u32 = u32::MAX;
/// Largest manifest file read.
pub const MAX_BYTES: usize = 8 << 20;
pub const MAX_LAYOUTS: usize = 2048;
pub const MAX_PIPELINES: usize = 16384;
pub const MAX_COMPUTES: usize = 4096;
pub const MAX_ELEMENTS: usize = 32;
pub const MAX_SEMANTIC: usize = 64;
pub const MAX_OFFSET: u32 = 4096;
pub const MAX_STRIDE: u32 = 2048;
pub const VERTEX_SLOTS: usize = 16;
pub const COLOR_SLOTS: usize = 8;
/// Largest shader bytecode a reference may name (the executor's shaders are smaller).
pub const MAX_SHADER_LEN: u32 = 16 << 20;
/// Highest blend factor (MTLBlendFactor) and operation (MTLBlendOperation) values.
pub const MAX_BLEND_FACTOR: u8 = 18;
pub const MAX_BLEND_OP: u8 = 4;

/// A shader by its bytecode: FNV-1a 64 of the bytes and their length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ShaderRef {
    pub hash: u64,
    pub len: u32,
}

/// FNV-1a 64 of shader bytecode (the [`ShaderRef`] hash).
pub fn bytecode_hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
    })
}

impl ShaderRef {
    pub fn of(bytes: &[u8]) -> ShaderRef {
        ShaderRef {
            hash: bytecode_hash(bytes),
            len: bytes.len() as u32,
        }
    }
}

/// One input-layout element as the app described it (offset already resolved).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Element {
    /// Upper case, [A-Z0-9_].
    pub semantic: String,
    pub index: u32,
    /// DXGI_FORMAT.
    pub format: u32,
    pub slot: u8,
    pub offset: u32,
    /// 0 = per vertex; n = per instance, every n instances.
    pub step: u32,
}

/// One colour attachment's blend state, as MTLBlendFactor / MTLBlendOperation numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Blend {
    pub on: bool,
    /// src, dst, op, src_alpha, dst_alpha, op_alpha (zero when `on` is false).
    pub factors: [u8; 6],
    pub write_mask: u8,
}

/// One render pipeline (the executor's pipeline key, with shaders and the input layout
/// named by content instead of per-run ids).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pipeline {
    pub vs: ShaderRef,
    pub ps: Option<ShaderRef>,
    pub gs: Option<ShaderRef>,
    /// Hull and domain shaders of a tessellation pipeline (both or neither).
    pub hs: Option<ShaderRef>,
    pub ds: Option<ShaderRef>,
    /// Shared between the pipelines that use it (a parsed manifest holds each once).
    pub layout: Option<Arc<Vec<Element>>>,
    pub strides: [u32; VERTEX_SLOTS],
    pub colors: [u16; COLOR_SLOTS],
    pub depth: u16,
    pub blend: [Blend; COLOR_SLOTS],
    pub alpha_to_coverage: bool,
    pub points: bool,
    pub zbias: bool,
    pub samples: u8,
    pub sample_mask: u32,
    pub layer_class: u8,
    pub gs_topology: u8,
}

/// A parsed (validated) manifest. Sets: merging and re-encoding deduplicate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub pipelines: BTreeSet<Pipeline>,
    pub computes: BTreeSet<ShaderRef>,
    /// First-use ordinals of entries in `pipelines` (version 3; an entry may have none).
    pub first_use: BTreeMap<Pipeline, u32>,
    /// First-use ordinals of entries in `computes`.
    pub compute_first_use: BTreeMap<ShaderRef, u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestError {
    TooLarge,
    Magic,
    /// Another format version (not an error to report loudly: ignored).
    Version(u32),
    Truncated,
    Trailing,
    Count(&'static str),
    Field(&'static str),
}

impl core::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ManifestError::TooLarge => write!(f, "manifest larger than {MAX_BYTES} bytes"),
            ManifestError::Magic => write!(f, "not a pipeline manifest"),
            ManifestError::Version(v) => {
                write!(
                    f,
                    "manifest version {v} (want {VERSION} to {VERSION_ORDER})"
                )
            }
            ManifestError::Truncated => write!(f, "manifest truncated"),
            ManifestError::Trailing => write!(f, "bytes after the manifest's last entry"),
            ManifestError::Count(w) => write!(f, "too many {w}"),
            ManifestError::Field(w) => write!(f, "bad {w}"),
        }
    }
}

struct Rd<'a> {
    b: &'a [u8],
}

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ManifestError> {
        if self.b.len() < n {
            return Err(ManifestError::Truncated);
        }
        let (h, t) = self.b.split_at(n);
        self.b = t;
        Ok(h)
    }
    fn u8(&mut self) -> Result<u8, ManifestError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, ManifestError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, ManifestError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64, ManifestError> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }
    fn flag(&mut self, what: &'static str) -> Result<bool, ManifestError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(ManifestError::Field(what)),
        }
    }
    fn shader(&mut self, what: &'static str) -> Result<Option<ShaderRef>, ManifestError> {
        let hash = self.u64()?;
        let len = self.u32()?;
        match len {
            0 if hash == 0 => Ok(None),
            0 => Err(ManifestError::Field(what)),
            l if l > MAX_SHADER_LEN => Err(ManifestError::Field(what)),
            len => Ok(Some(ShaderRef { hash, len })),
        }
    }
}

/// Whether `s` is a semantic name as stored ([A-Z0-9_], 1..=64 bytes).
pub fn valid_semantic(s: &[u8]) -> bool {
    !s.is_empty()
        && s.len() <= MAX_SEMANTIC
        && s.iter()
            .all(|&c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
}

fn valid_element(e: &Element) -> bool {
    valid_semantic(e.semantic.as_bytes())
        && e.format < 256
        && usize::from(e.slot) < VERTEX_SLOTS
        && e.offset <= MAX_OFFSET
}

/// Whether a pipeline's fields are in range (what `parse` accepts; `encode` writes only
/// these).
pub fn valid_pipeline(p: &Pipeline) -> bool {
    let shader_ok = |s: &ShaderRef| s.len > 0 && s.len <= MAX_SHADER_LEN;
    shader_ok(&p.vs)
        && p.ps.as_ref().is_none_or(shader_ok)
        && p.gs.as_ref().is_none_or(shader_ok)
        && p.hs.as_ref().is_none_or(shader_ok)
        && p.ds.as_ref().is_none_or(shader_ok)
        && p.layout
            .as_ref()
            .is_none_or(|l| !l.is_empty() && l.len() <= MAX_ELEMENTS && l.iter().all(valid_element))
        && p.strides.iter().all(|&s| s <= MAX_STRIDE)
        && p.blend.iter().all(|b| {
            b.write_mask <= (0xf | crate::cmd::blend_ext::ALPHA_TO_RED)
                && if b.on {
                    [0, 1, 3, 4]
                        .iter()
                        .all(|&i| b.factors[i] <= MAX_BLEND_FACTOR)
                        && [2, 5].iter().all(|&i| b.factors[i] <= MAX_BLEND_OP)
                } else {
                    b.factors == [0; 6]
                }
        })
        && matches!(p.samples, 1 | 2 | 4 | 8)
        && p.layer_class <= 3
        && match (&p.hs, &p.ds) {
            (None, None) => p.gs_topology < 64,
            (Some(_), Some(_)) => p.gs.is_none() && (33..=64).contains(&p.gs_topology),
            _ => false,
        }
}

impl Manifest {
    pub fn is_empty(&self) -> bool {
        self.pipelines.is_empty() && self.computes.is_empty()
    }

    /// `newer`'s entries first, then this manifest's up to the limits: the latest run is
    /// always kept whole; which older entries fit beside it at the cap follows their sort
    /// order, not their age (entries never age out below the cap).
    pub fn merged_over(&self, newer: &Manifest) -> Manifest {
        let mut m = newer.clone();
        m.merge(self);
        m
    }

    /// Adds `other`'s entries up to the limits (entries already present first). An entry's
    /// ordinal is this manifest's when it has one, else `other`'s.
    pub fn merge(&mut self, other: &Manifest) {
        for p in &other.pipelines {
            if self.pipelines.len() >= MAX_PIPELINES && !self.pipelines.contains(p) {
                break;
            }
            self.pipelines.insert(p.clone());
            if let Some(&o) = other.first_use.get(p) {
                self.first_use.entry(p.clone()).or_insert(o);
            }
        }
        for c in &other.computes {
            if self.computes.len() >= MAX_COMPUTES && !self.computes.contains(c) {
                break;
            }
            self.computes.insert(*c);
            if let Some(&o) = other.compute_first_use.get(c) {
                self.compute_first_use.entry(*c).or_insert(o);
            }
        }
    }

    /// Every shader the manifest names with the lowest first-use ordinal of the entries naming
    /// it (`u32::MAX` when none has one), sorted by that ordinal, then by the shader: the order
    /// a replay creates them in (docs/designs/shader-replay.md).
    pub fn shaders_by_first_use(&self) -> Vec<(ShaderRef, u32)> {
        let mut first: BTreeMap<ShaderRef, u32> = BTreeMap::new();
        let mut note = |s: ShaderRef, o: u32| {
            let e = first.entry(s).or_insert(o);
            *e = (*e).min(o);
        };
        for p in &self.pipelines {
            let o = self.first_use.get(p).copied().unwrap_or(NO_ORDINAL);
            for s in [Some(p.vs), p.ps, p.gs, p.hs, p.ds].into_iter().flatten() {
                note(s, o);
            }
        }
        for c in &self.computes {
            note(
                *c,
                self.compute_first_use.get(c).copied().unwrap_or(NO_ORDINAL),
            );
        }
        let mut v: Vec<(ShaderRef, u32)> = first.into_iter().collect();
        v.sort_by_key(|&(s, o)| (o, s));
        v
    }

    /// Parses and validates `bytes` (see the module docs).
    pub fn parse(bytes: &[u8]) -> Result<Manifest, ManifestError> {
        if bytes.len() > MAX_BYTES {
            return Err(ManifestError::TooLarge);
        }
        let mut r = Rd { b: bytes };
        if r.take(8).map_err(|_| ManifestError::Magic)? != MAGIC {
            return Err(ManifestError::Magic);
        }
        let version = r.u32()?;
        if !(VERSION..=VERSION_ORDER).contains(&version) {
            return Err(ManifestError::Version(version));
        }
        let ordered = version == VERSION_ORDER;
        let (nl, np, nc) = (r.u32()? as usize, r.u32()? as usize, r.u32()? as usize);
        if nl > MAX_LAYOUTS {
            return Err(ManifestError::Count("layouts"));
        }
        if np > MAX_PIPELINES {
            return Err(ManifestError::Count("pipelines"));
        }
        if nc > MAX_COMPUTES {
            return Err(ManifestError::Count("compute shaders"));
        }
        // Every record has a minimum size: the counts cannot ask for more than is there.
        if nl.saturating_mul(1 + 15) + np.saturating_mul(PIPELINE_BYTES) + nc * 12 > r.b.len() {
            return Err(ManifestError::Truncated);
        }
        let mut layouts = Vec::with_capacity(nl);
        for _ in 0..nl {
            let n = usize::from(r.u8()?);
            if n == 0 || n > MAX_ELEMENTS {
                return Err(ManifestError::Field("layout element count"));
            }
            let mut els = Vec::with_capacity(n);
            for _ in 0..n {
                let len = usize::from(r.u8()?);
                let name = r.take(len)?;
                if !valid_semantic(name) {
                    return Err(ManifestError::Field("semantic name"));
                }
                let e = Element {
                    semantic: name.iter().map(|&c| char::from(c)).collect(),
                    index: r.u32()?,
                    format: r.u32()?,
                    slot: r.u8()?,
                    offset: r.u32()?,
                    step: r.u32()?,
                };
                if !valid_element(&e) {
                    return Err(ManifestError::Field("layout element"));
                }
                els.push(e);
            }
            layouts.push(Arc::new(els));
        }
        let mut m = Manifest::default();
        for _ in 0..np {
            let vs = r
                .shader("vertex shader")?
                .ok_or(ManifestError::Field("vertex shader"))?;
            let ps = r.shader("pixel shader")?;
            let gs = r.shader("geometry shader")?;
            let (hs, ds) = if version >= VERSION_TESS {
                (r.shader("hull shader")?, r.shader("domain shader")?)
            } else {
                (None, None)
            };
            let layout = match r.u32()? {
                u32::MAX => None,
                i => Some(
                    layouts
                        .get(i as usize)
                        .ok_or(ManifestError::Field("layout index"))?
                        .clone(),
                ),
            };
            let mut strides = [0u32; VERTEX_SLOTS];
            for s in &mut strides {
                *s = r.u32()?;
            }
            let mut colors = [0u16; COLOR_SLOTS];
            for c in &mut colors {
                *c = r.u16()?;
            }
            let depth = r.u16()?;
            let mut blend = [Blend::default(); COLOR_SLOTS];
            for b in &mut blend {
                b.on = r.flag("blend switch")?;
                for f in &mut b.factors {
                    *f = r.u8()?;
                }
                b.write_mask = r.u8()?;
            }
            let p = Pipeline {
                vs,
                ps,
                gs,
                hs,
                ds,
                layout,
                strides,
                colors,
                depth,
                blend,
                alpha_to_coverage: r.flag("alpha to coverage")?,
                points: r.flag("points")?,
                zbias: r.flag("depth bias")?,
                samples: r.u8()?,
                sample_mask: r.u32()?,
                layer_class: r.u8()?,
                gs_topology: r.u8()?,
            };
            if !valid_pipeline(&p) {
                return Err(ManifestError::Field("pipeline"));
            }
            if ordered {
                match r.u32()? {
                    NO_ORDINAL => {}
                    o => {
                        m.first_use.insert(p.clone(), o);
                    }
                }
            }
            m.pipelines.insert(p);
        }
        for _ in 0..nc {
            let s = r
                .shader("compute shader")?
                .ok_or(ManifestError::Field("compute shader"))?;
            if ordered {
                match r.u32()? {
                    NO_ORDINAL => {}
                    o => {
                        m.compute_first_use.insert(s, o);
                    }
                }
            }
            m.computes.insert(s);
        }
        if !r.b.is_empty() {
            return Err(ManifestError::Trailing);
        }
        Ok(m)
    }

    /// The canonical encoding (entries that fail validation and those over the limits are
    /// left out, so whatever this writes parses).
    pub fn encode(&self) -> Vec<u8> {
        let pipes: Vec<&Pipeline> = self
            .pipelines
            .iter()
            .filter(|p| valid_pipeline(p))
            .take(MAX_PIPELINES)
            .collect();
        let mut layouts: BTreeMap<&Arc<Vec<Element>>, u32> = BTreeMap::new();
        let mut order: Vec<&Arc<Vec<Element>>> = Vec::new();
        let mut pipes_ok = Vec::with_capacity(pipes.len());
        for p in pipes {
            if let Some(l) = &p.layout
                && !layouts.contains_key(l)
            {
                if order.len() >= MAX_LAYOUTS {
                    continue; // no room for its layout: left out
                }
                layouts.insert(l, order.len() as u32);
                order.push(l);
            }
            pipes_ok.push(p);
        }
        let computes: Vec<&ShaderRef> = self
            .computes
            .iter()
            .filter(|c| c.len > 0 && c.len <= MAX_SHADER_LEN)
            .take(MAX_COMPUTES)
            .collect();
        let ordered = pipes_ok.iter().any(|p| self.first_use.contains_key(*p))
            || computes
                .iter()
                .any(|c| self.compute_first_use.contains_key(*c));
        let version = if ordered {
            VERSION_ORDER
        } else if pipes_ok.iter().any(|p| p.hs.is_some()) {
            VERSION_TESS
        } else {
            VERSION
        };
        let mut out = Vec::with_capacity(28 + pipes_ok.len() * PIPELINE_BYTES);
        out.extend_from_slice(MAGIC);
        for v in [
            version,
            order.len() as u32,
            pipes_ok.len() as u32,
            computes.len() as u32,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for l in &order {
            out.push(l.len() as u8);
            for e in l.iter() {
                out.push(e.semantic.len() as u8);
                out.extend_from_slice(e.semantic.as_bytes());
                for v in [e.index, e.format] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out.push(e.slot);
                for v in [e.offset, e.step] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        let shader = |out: &mut Vec<u8>, s: Option<&ShaderRef>| {
            let s = s.copied().unwrap_or_default();
            out.extend_from_slice(&s.hash.to_le_bytes());
            out.extend_from_slice(&s.len.to_le_bytes());
        };
        for p in pipes_ok {
            shader(&mut out, Some(&p.vs));
            shader(&mut out, p.ps.as_ref());
            shader(&mut out, p.gs.as_ref());
            if version >= VERSION_TESS {
                shader(&mut out, p.hs.as_ref());
                shader(&mut out, p.ds.as_ref());
            }
            let li = p.layout.as_ref().map_or(u32::MAX, |l| layouts[l]);
            out.extend_from_slice(&li.to_le_bytes());
            for s in p.strides {
                out.extend_from_slice(&s.to_le_bytes());
            }
            for c in p.colors {
                out.extend_from_slice(&c.to_le_bytes());
            }
            out.extend_from_slice(&p.depth.to_le_bytes());
            for b in p.blend {
                out.push(u8::from(b.on));
                out.extend_from_slice(&b.factors);
                out.push(b.write_mask);
            }
            out.push(u8::from(p.alpha_to_coverage));
            out.push(u8::from(p.points));
            out.push(u8::from(p.zbias));
            out.push(p.samples);
            out.extend_from_slice(&p.sample_mask.to_le_bytes());
            out.push(p.layer_class);
            out.push(p.gs_topology);
            if ordered {
                let o = self.first_use.get(p).copied().unwrap_or(NO_ORDINAL);
                out.extend_from_slice(&o.to_le_bytes());
            }
        }
        for c in computes {
            shader(&mut out, Some(c));
            if ordered {
                let o = self.compute_first_use.get(c).copied().unwrap_or(NO_ORDINAL);
                out.extend_from_slice(&o.to_le_bytes());
            }
        }
        out
    }
}

/// Bytes of one encoded pipeline record.
const PIPELINE_BYTES: usize =
    3 * 12 + 4 + VERTEX_SLOTS * 4 + COLOR_SLOTS * 2 + 2 + COLOR_SLOTS * 8 + 4 + 4 + 2;

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn element(name: &str, slot: u8, offset: u32) -> Element {
        Element {
            semantic: name.into(),
            index: 0,
            format: 16,
            slot,
            offset,
            step: 0,
        }
    }

    fn pipeline(n: u64) -> Pipeline {
        let mut blend = [Blend {
            on: false,
            factors: [0; 6],
            write_mask: 0xf,
        }; COLOR_SLOTS];
        blend[0] = Blend {
            on: true,
            factors: [4, 5, 0, 1, 0, 0],
            write_mask: 0xf,
        };
        Pipeline {
            vs: ShaderRef { hash: n, len: 100 },
            ps: Some(ShaderRef {
                hash: n + 1,
                len: 200,
            }),
            gs: None,
            hs: None,
            ds: None,
            layout: Some(Arc::new(vec![
                element("POSITION", 0, 0),
                element("TEXCOORD", 0, 8),
            ])),
            strides: [0; VERTEX_SLOTS],
            colors: [80, 0, 0, 0, 0, 0, 0, 0],
            depth: 260,
            blend,
            alpha_to_coverage: false,
            points: false,
            zbias: true,
            samples: 4,
            sample_mask: u32::MAX,
            layer_class: 0,
            gs_topology: 0,
        }
    }

    fn sample() -> Manifest {
        let mut m = Manifest::default();
        for n in 0..5 {
            m.pipelines.insert(pipeline(n * 10));
        }
        let mut p = pipeline(99);
        p.layout = None;
        p.ps = None;
        m.pipelines.insert(p);
        m.computes.insert(ShaderRef { hash: 7, len: 64 });
        m
    }

    #[test]
    fn round_trips_and_shares_layouts() {
        let m = sample();
        let b = m.encode();
        assert_eq!(Manifest::parse(&b), Ok(m.clone()));
        // one layout for the five pipelines that use it
        assert_eq!(u32::from_le_bytes(b[12..16].try_into().unwrap()), 1);
        assert_eq!(
            Manifest::parse(&Manifest::default().encode()),
            Ok(Manifest::default())
        );
    }

    #[test]
    fn tessellation_entries_use_version_2_and_others_stay_readable_by_version_1() {
        let plain = sample();
        assert_eq!(plain.encode()[8..12], VERSION.to_le_bytes());
        let mut t = pipeline(70);
        t.hs = Some(ShaderRef { hash: 71, len: 10 });
        t.ds = Some(ShaderRef { hash: 72, len: 10 });
        t.gs_topology = 64;
        let mut m = plain.clone();
        m.pipelines.insert(t.clone());
        let bytes = m.encode();
        assert_eq!(bytes[8..12], VERSION_TESS.to_le_bytes());
        assert_eq!(Manifest::parse(&bytes).unwrap(), m);
        // both or neither, a patch list, no geometry shader
        for bad in [
            Pipeline {
                ds: None,
                ..t.clone()
            },
            Pipeline {
                hs: None,
                ..t.clone()
            },
            Pipeline {
                gs_topology: 4,
                ..t.clone()
            },
            Pipeline {
                gs_topology: 65,
                ..t.clone()
            },
            Pipeline {
                gs: t.hs,
                ..t.clone()
            },
            Pipeline {
                hs: Some(ShaderRef { hash: 1, len: 0 }),
                ..t.clone()
            },
        ] {
            assert!(!valid_pipeline(&bad), "{bad:?}");
        }
        // a patch list without its stages stays refused
        assert!(!valid_pipeline(&Pipeline {
            gs_topology: 64,
            ..pipeline(1)
        }));
        // an unknown later version is still refused (3 is the ordinals' version)
        let mut later = bytes.clone();
        later[8..12].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(Manifest::parse(&later), Err(ManifestError::Version(4)));
    }

    #[test]
    fn every_truncation_and_trailing_byte_is_refused() {
        let b = sample().encode();
        for n in 0..b.len() {
            assert!(Manifest::parse(&b[..n]).is_err(), "prefix {n} parsed");
        }
        let mut t = b.clone();
        t.push(0);
        assert_eq!(Manifest::parse(&t), Err(ManifestError::Trailing));
    }

    #[test]
    fn hostile_counts_fields_and_versions_are_refused() {
        let b = sample().encode();
        let set = |at: usize, v: u32| {
            let mut c = b.clone();
            c[at..at + 4].copy_from_slice(&v.to_le_bytes());
            Manifest::parse(&c)
        };
        assert_eq!(set(8, 4), Err(ManifestError::Version(4)));
        assert_eq!(set(12, u32::MAX), Err(ManifestError::Count("layouts")));
        assert_eq!(set(16, u32::MAX), Err(ManifestError::Count("pipelines")));
        assert_eq!(
            set(20, u32::MAX),
            Err(ManifestError::Count("compute shaders"))
        );
        // counts within the limits but beyond the bytes: refused before allocating
        assert_eq!(set(16, MAX_PIPELINES as u32), Err(ManifestError::Truncated));
        let mut big = vec![0u8; MAX_BYTES + 1];
        big[..8].copy_from_slice(MAGIC);
        assert_eq!(Manifest::parse(&big), Err(ManifestError::TooLarge));
        assert_eq!(Manifest::parse(b"VMMPIPE"), Err(ManifestError::Magic));
        // Every single-byte corruption either parses into valid entries or is refused,
        // and never panics.
        for at in 8..b.len() {
            for v in [0u8, 1, 0x7f, 0xff] {
                let mut c = b.clone();
                c[at] = v;
                if let Ok(m) = Manifest::parse(&c) {
                    assert!(m.pipelines.iter().all(valid_pipeline));
                    assert_eq!(Manifest::parse(&m.encode()), Ok(m));
                }
            }
        }
    }

    #[test]
    fn invalid_entries_are_never_encoded() {
        let mut m = sample();
        let mut bad = pipeline(1000);
        bad.samples = 3;
        m.pipelines.insert(bad);
        let mut bad = pipeline(2000);
        bad.layout = Some(Arc::new(vec![element("pos ition", 0, 0)]));
        m.pipelines.insert(bad);
        let mut bad = pipeline(3000);
        bad.blend[1].factors = [99, 0, 0, 0, 0, 0];
        bad.blend[1].on = true;
        m.pipelines.insert(bad);
        let parsed = Manifest::parse(&m.encode()).unwrap();
        assert_eq!(parsed, sample());
    }

    #[test]
    fn alpha_to_red_write_mask_round_trips_and_higher_bits_are_dropped() {
        let mut m = sample();
        let mut a8 = pipeline(4000);
        a8.blend[0].write_mask = crate::cmd::blend_ext::ALPHA_TO_RED | 8;
        a8.blend[0].factors = [13, 14, 0, 1, 0, 0];
        m.pipelines.insert(a8.clone());
        let parsed = Manifest::parse(&m.encode()).unwrap();
        assert!(parsed.pipelines.contains(&a8));
        let mut bad = pipeline(5000);
        bad.blend[2].write_mask = 0x20;
        let mut with_bad = sample();
        with_bad.pipelines.insert(bad);
        assert_eq!(Manifest::parse(&with_bad.encode()).unwrap(), sample());
    }

    #[test]
    fn merge_is_bounded() {
        let mut a = Manifest::default();
        let mut b = Manifest::default();
        for n in 0..(MAX_COMPUTES as u64 + 10) {
            b.computes.insert(ShaderRef { hash: n, len: 4 });
        }
        a.merge(&b);
        assert_eq!(a.computes.len(), MAX_COMPUTES);
    }

    #[test]
    fn first_use_ordinals_use_version_3_and_round_trip() {
        let mut m = sample();
        let first = pipeline(20);
        m.first_use.insert(first.clone(), 0);
        m.compute_first_use
            .insert(ShaderRef { hash: 7, len: 64 }, 1);
        let bytes = m.encode();
        assert_eq!(bytes[8..12], VERSION_ORDER.to_le_bytes());
        let parsed = Manifest::parse(&bytes).unwrap();
        assert_eq!(parsed, m);
        // entries without an ordinal stay without one
        assert_eq!(parsed.first_use.len(), 1);
        // a manifest with no ordinal is still version 1 (switch off: nothing changes)
        assert_eq!(sample().encode()[8..12], VERSION.to_le_bytes());
        // ordinals of entries that are not encoded do not make it version 3
        let mut stray = sample();
        stray.first_use.insert(pipeline(12345), 3);
        assert_eq!(stray.encode()[8..12], VERSION.to_le_bytes());
        // every truncation of a version 3 manifest is refused
        for n in 0..bytes.len() {
            assert!(Manifest::parse(&bytes[..n]).is_err(), "prefix {n}");
        }
        let mut long = bytes.clone();
        long.push(0);
        assert_eq!(Manifest::parse(&long), Err(ManifestError::Trailing));
        assert_eq!(
            Manifest::parse(&{
                let mut b = bytes.clone();
                b[8..12].copy_from_slice(&4u32.to_le_bytes());
                b
            }),
            Err(ManifestError::Version(4))
        );
    }

    #[test]
    fn merging_keeps_the_newer_ordinal_and_fills_in_older_ones() {
        let mut newer = Manifest::default();
        let mut older = Manifest::default();
        newer.pipelines.insert(pipeline(0));
        newer.first_use.insert(pipeline(0), 5);
        older.pipelines.insert(pipeline(0));
        older.first_use.insert(pipeline(0), 1);
        older.pipelines.insert(pipeline(10));
        older.first_use.insert(pipeline(10), 2);
        let m = older.merged_over(&newer);
        assert_eq!(m.first_use.get(&pipeline(0)), Some(&5));
        assert_eq!(m.first_use.get(&pipeline(10)), Some(&2));
        assert_eq!(Manifest::parse(&m.encode()).unwrap(), m);
    }

    #[test]
    fn shaders_come_in_first_use_order_with_unordered_ones_last() {
        let mut m = Manifest::default();
        let (a, b, c) = (pipeline(0), pipeline(10), pipeline(20));
        for p in [&a, &b, &c] {
            m.pipelines.insert(p.clone());
        }
        m.first_use.insert(c.clone(), 0);
        m.first_use.insert(a.clone(), 1);
        let cs = ShaderRef { hash: 500, len: 8 };
        m.computes.insert(cs);
        m.compute_first_use.insert(cs, 0);
        let order: Vec<ShaderRef> = m
            .shaders_by_first_use()
            .into_iter()
            .map(|(s, _)| s)
            .collect();
        assert_eq!(
            order,
            vec![
                c.vs,
                c.ps.unwrap(),
                cs,
                a.vs,
                a.ps.unwrap(),
                b.vs,
                b.ps.unwrap()
            ]
        );
        // a shader shared by two entries takes the lower ordinal
        let mut shared = pipeline(30);
        shared.vs = b.vs;
        m.pipelines.insert(shared.clone());
        m.first_use.insert(shared, 0);
        assert_eq!(
            m.shaders_by_first_use()
                .iter()
                .find(|(s, _)| *s == b.vs)
                .map(|x| x.1),
            Some(0)
        );
    }
}
