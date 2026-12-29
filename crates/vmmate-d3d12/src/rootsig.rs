//! Root signatures: the model, and the serialized form (`RTS0` chunk in a DXBC container).
//!
//! Binary layout (little-endian u32 words; offsets are from the start of the `RTS0` payload),
//! as `D3D12SerializeRootSignature` produces it and `CreateRootSignature` reads it:
//! - header: version (1 = 1.0, 2 = 1.1, 3 = 1.2), parameter count, parameter offset, static
//!   sampler count, static sampler offset, flags;
//! - per parameter (12 bytes): type, shader visibility, payload offset;
//! - payloads: descriptor table = range count, range offset; ranges = type, count, base register,
//!   space, [flags in 1.1+], offset in table; 32-bit constants = register, space, value count;
//!   root CBV/SRV/UAV = register, space, [flags in 1.1+];
//! - static samplers: filter, address U/V/W, mip LOD bias (f32), max anisotropy, comparison,
//!   border colour, min LOD (f32), max LOD (f32), register, space, visibility, [flags in 1.2].

/// D3D12_DESCRIPTOR_RANGE_TYPE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RangeKind {
    Srv,
    Uav,
    Cbv,
    Sampler,
}

impl RangeKind {
    pub fn from_raw(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::Srv,
            1 => Self::Uav,
            2 => Self::Cbv,
            3 => Self::Sampler,
            _ => return None,
        })
    }
    pub fn raw(self) -> u32 {
        match self {
            Self::Srv => 0,
            Self::Uav => 1,
            Self::Cbv => 2,
            Self::Sampler => 3,
        }
    }
}

/// `D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND`: the range follows the previous one in the table.
pub const OFFSET_APPEND: u32 = u32::MAX;
/// A range count of `u32::MAX`: unbounded (to the end of the heap).
pub const UNBOUNDED: u32 = u32::MAX;

/// One descriptor range of a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub kind: RangeKind,
    pub count: u32,
    pub base: u32,
    pub space: u32,
    /// D3D12_DESCRIPTOR_RANGE_FLAGS (1.1+; 0 in 1.0).
    pub flags: u32,
    /// Offset in the table in descriptors, or [`OFFSET_APPEND`].
    pub offset: u32,
}

/// Root descriptor kinds (D3D12_ROOT_PARAMETER_TYPE_CBV / SRV / UAV).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViewKind {
    Cbv,
    Srv,
    Uav,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Param {
    Table(Vec<Range>),
    Constants {
        reg: u32,
        space: u32,
        num: u32,
    },
    View {
        kind: ViewKind,
        reg: u32,
        space: u32,
        flags: u32,
    },
}

/// D3D12_SHADER_VISIBILITY.
pub mod vis {
    pub const ALL: u32 = 0;
    pub const VERTEX: u32 = 1;
    pub const HULL: u32 = 2;
    pub const DOMAIN: u32 = 3;
    pub const GEOMETRY: u32 = 4;
    pub const PIXEL: u32 = 5;
    pub const AMPLIFICATION: u32 = 6;
    pub const MESH: u32 = 7;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootParam {
    pub param: Param,
    pub visibility: u32,
}

/// D3D12_STATIC_SAMPLER_DESC(1), floats kept as bits so the model compares exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StaticSampler {
    pub filter: u32,
    pub address: [u32; 3],
    pub mip_lod_bias: u32,
    pub max_anisotropy: u32,
    pub comparison: u32,
    pub border: u32,
    pub min_lod: u32,
    pub max_lod: u32,
    pub reg: u32,
    pub space: u32,
    pub visibility: u32,
    /// D3D12_SAMPLER_FLAGS (1.2; 0 before).
    pub flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RootSignature {
    /// 1 = 1.0, 2 = 1.1, 3 = 1.2 (D3D_ROOT_SIGNATURE_VERSION).
    pub version: u32,
    pub flags: u32,
    pub params: Vec<RootParam>,
    pub samplers: Vec<StaticSampler>,
}

/// Why a blob is not a root signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Neither a DXBC container with an `RTS0` chunk nor a bare `RTS0` payload.
    NoRootSignature,
    Truncated,
    BadVersion(u32),
    BadParamType(u32),
    BadRangeType(u32),
    /// The size of the D3D12 root signature exceeds 64 DWORDs (D3D12 rule).
    TooLarge,
}

fn rd(b: &[u8], off: usize) -> Result<u32, Error> {
    let s = b
        .get(off..off.checked_add(4).ok_or(Error::Truncated)?)
        .ok_or(Error::Truncated)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// The `RTS0` payload of a container (checksum not verified: the runtime accepts what the
/// app's compiler wrote) or the bytes themselves when they are a bare payload.
pub fn rts0_payload(blob: &[u8]) -> Result<&[u8], Error> {
    if blob.len() >= 32 && &blob[0..4] == b"DXBC" {
        let count = rd(blob, 28)? as usize;
        for i in 0..count.min(blob.len() / 4) {
            let off = rd(blob, 32 + i * 4)? as usize;
            let size = rd(blob, off.checked_add(4).ok_or(Error::Truncated)?)? as usize;
            let body = off.checked_add(8).ok_or(Error::Truncated)?;
            if blob.get(off..body - 4) == Some(b"RTS0") {
                return blob
                    .get(body..body.checked_add(size).ok_or(Error::Truncated)?)
                    .ok_or(Error::Truncated);
            }
        }
        return Err(Error::NoRootSignature);
    }
    if blob.len() >= 24 && matches!(rd(blob, 0)?, 1..=3) {
        return Ok(blob);
    }
    Err(Error::NoRootSignature)
}

/// `base + k`, or Truncated on overflow.
fn at(base: usize, k: usize) -> Result<usize, Error> {
    base.checked_add(k).ok_or(Error::Truncated)
}

/// `base + i * stride`, or Truncated on overflow.
fn nth(base: usize, i: usize, stride: usize) -> Result<usize, Error> {
    at(base, i.checked_mul(stride).ok_or(Error::Truncated)?)
}

/// D3D12's limits on what a root signature can hold: 64 DWORDs of parameters (so at most 64
/// parameters), 2032 static samplers (D3D12_MAX_ROOT_COST and the sampler heap). Descriptor
/// ranges are capped in total over all tables (shared range arrays would otherwise make the
/// parsed size quadratic in the blob's).
pub const MAX_PARAMS: u32 = 64;
pub const MAX_STATIC_SAMPLERS: u32 = 2032;
pub const MAX_RANGES: usize = 4096;

impl RootSignature {
    /// Parses a serialized root signature (container or bare payload). Every offset is
    /// checked; signatures beyond D3D12's limits are `TooLarge`.
    pub fn parse(blob: &[u8]) -> Result<Self, Error> {
        let b = rts0_payload(blob)?;
        let version = rd(b, 0)?;
        if !(1..=3).contains(&version) {
            return Err(Error::BadVersion(version));
        }
        let (np, po, ns, so, flags) = (rd(b, 4)?, rd(b, 8)?, rd(b, 12)?, rd(b, 16)?, rd(b, 20)?);
        if np > MAX_PARAMS || ns > MAX_STATIC_SAMPLERS {
            return Err(Error::TooLarge);
        }
        let mut params = Vec::with_capacity(np as usize);
        let mut total_ranges = 0usize;
        for i in 0..np as usize {
            let h = nth(po as usize, i, 12)?;
            let (ty, visibility, off) = (rd(b, h)?, rd(b, at(h, 4)?)?, rd(b, at(h, 8)?)? as usize);
            let param = match ty {
                0 => {
                    let (nr, ro) = (rd(b, off)? as usize, rd(b, at(off, 4)?)? as usize);
                    total_ranges = total_ranges.checked_add(nr).ok_or(Error::TooLarge)?;
                    if total_ranges > MAX_RANGES {
                        return Err(Error::TooLarge);
                    }
                    let stride = if version == 1 { 20 } else { 24 };
                    let mut ranges = Vec::with_capacity(nr);
                    for r in 0..nr {
                        let o = nth(ro, r, stride)?;
                        let w = |k: usize| rd(b, at(o, 4 * k)?);
                        let kind = w(0)?;
                        let kind = RangeKind::from_raw(kind).ok_or(Error::BadRangeType(kind))?;
                        let (flags, offset) = if version == 1 {
                            (0, w(4)?)
                        } else {
                            (w(4)?, w(5)?)
                        };
                        ranges.push(Range {
                            kind,
                            count: w(1)?,
                            base: w(2)?,
                            space: w(3)?,
                            flags,
                            offset,
                        });
                    }
                    Param::Table(ranges)
                }
                1 => Param::Constants {
                    reg: rd(b, off)?,
                    space: rd(b, at(off, 4)?)?,
                    num: rd(b, at(off, 8)?)?,
                },
                2..=4 => Param::View {
                    kind: [ViewKind::Cbv, ViewKind::Srv, ViewKind::Uav][ty as usize - 2],
                    reg: rd(b, off)?,
                    space: rd(b, at(off, 4)?)?,
                    flags: if version == 1 { 0 } else { rd(b, at(off, 8)?)? },
                },
                t => return Err(Error::BadParamType(t)),
            };
            params.push(RootParam { param, visibility });
        }
        let sstride = if version >= 3 { 56 } else { 52 };
        let mut samplers = Vec::with_capacity(ns as usize);
        for i in 0..ns as usize {
            let o = nth(so as usize, i, sstride)?;
            let w = |k: usize| rd(b, at(o, 4 * k)?);
            samplers.push(StaticSampler {
                filter: w(0)?,
                address: [w(1)?, w(2)?, w(3)?],
                mip_lod_bias: w(4)?,
                max_anisotropy: w(5)?,
                comparison: w(6)?,
                border: w(7)?,
                min_lod: w(8)?,
                max_lod: w(9)?,
                reg: w(10)?,
                space: w(11)?,
                visibility: w(12)?,
                flags: if version >= 3 { w(13)? } else { 0 },
            });
        }
        let sig = Self {
            version,
            flags,
            params,
            samplers,
        };
        if sig.dwords().is_none_or(|d| d > 64) {
            return Err(Error::TooLarge);
        }
        Ok(sig)
    }

    /// The root signature's cost in DWORDs (tables 1, constants their count, root
    /// descriptors 2), which D3D12 limits to 64; None on overflow.
    pub fn dwords(&self) -> Option<u32> {
        self.params.iter().try_fold(0u32, |acc, p| {
            acc.checked_add(match p.param {
                Param::Table(_) => 1,
                Param::Constants { num, .. } => num,
                Param::View { .. } => 2,
            })
        })
    }

    /// The `RTS0` payload.
    pub fn to_rts0(&self) -> Vec<u8> {
        let v = self.version.clamp(1, 3);
        let mut out = vec![0u32; 6];
        out[0] = v;
        out[1] = self.params.len() as u32;
        out[2] = 24;
        out[5] = self.flags;
        // parameter headers, then payloads
        let headers = out.len();
        out.resize(headers + 3 * self.params.len(), 0);
        for (i, p) in self.params.iter().enumerate() {
            let at = (out.len() * 4) as u32;
            let ty = match &p.param {
                Param::Table(ranges) => {
                    out.push(ranges.len() as u32);
                    out.push(at + 8);
                    for r in ranges {
                        out.extend([r.kind.raw(), r.count, r.base, r.space]);
                        if v >= 2 {
                            out.push(r.flags);
                        }
                        out.push(r.offset);
                    }
                    0
                }
                Param::Constants { reg, space, num } => {
                    out.extend([*reg, *space, *num]);
                    1
                }
                Param::View {
                    kind,
                    reg,
                    space,
                    flags,
                } => {
                    out.extend([*reg, *space]);
                    if v >= 2 {
                        out.push(*flags);
                    }
                    match kind {
                        ViewKind::Cbv => 2,
                        ViewKind::Srv => 3,
                        ViewKind::Uav => 4,
                    }
                }
            };
            out[headers + 3 * i] = ty;
            out[headers + 3 * i + 1] = p.visibility;
            out[headers + 3 * i + 2] = at;
        }
        out[3] = self.samplers.len() as u32;
        out[4] = (out.len() * 4) as u32;
        for s in &self.samplers {
            out.extend([
                s.filter,
                s.address[0],
                s.address[1],
                s.address[2],
                s.mip_lod_bias,
                s.max_anisotropy,
                s.comparison,
                s.border,
                s.min_lod,
                s.max_lod,
                s.reg,
                s.space,
                s.visibility,
            ]);
            if v >= 3 {
                out.push(s.flags);
            }
        }
        out.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// `D3D12SerializeRootSignature`'s blob: a DXBC container holding one `RTS0` chunk.
    pub fn serialize(&self) -> Result<Vec<u8>, Error> {
        if self.dwords().is_none_or(|d| d > 64)
            || self.params.len() > MAX_PARAMS as usize
            || self.samplers.len() > MAX_STATIC_SAMPLERS as usize
            || self
                .params
                .iter()
                .map(|p| match &p.param {
                    Param::Table(r) => r.len(),
                    _ => 0,
                })
                .sum::<usize>()
                > MAX_RANGES
        {
            return Err(Error::TooLarge);
        }
        Ok(container(&[(*b"RTS0", self.to_rts0())]))
    }
}

/// Why a parsed root signature is invalid (`RootSignature::validate`, VMMATE_D3D12_VALIDATE=1;
/// docs/designs/d3d12-validate.md rules RS1-RS5, each pinned by vkd3d tests/d3d12.c
/// test_create_root_signature, asserted without `todo`, so the answer Windows gives).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalid {
    /// RS1: a descriptor range with no descriptors.
    EmptyRange,
    /// RS2: a bounded range past register 2^32 - 1.
    RangeOverflow,
    /// RS3: an APPEND range after an unbounded one in the same table.
    AppendAfterUnbounded,
    /// RS4: sampler ranges with CBV/SRV/UAV ranges in one table.
    MixedSamplerTable,
    /// RS5: two bindings of one class and space overlap under visibilities sharing a stage.
    Overlap,
    /// RS6: a bounded range whose explicit table offset plus count passes 2^32.
    OffsetOverflow,
}

impl Invalid {
    /// The rule's id in d3d12-validate.md.
    pub fn id(self) -> &'static str {
        match self {
            Self::EmptyRange => "RS1",
            Self::RangeOverflow => "RS2",
            Self::AppendAfterUnbounded => "RS3",
            Self::MixedSamplerTable => "RS4",
            Self::Overlap => "RS5",
            Self::OffsetOverflow => "RS6",
        }
    }
    /// The refused12 reason.
    pub fn reason(self) -> &'static str {
        match self {
            Self::EmptyRange => "a descriptor range with no descriptors",
            Self::RangeOverflow => "a descriptor range past the last register",
            Self::AppendAfterUnbounded => "an appended range after an unbounded one",
            Self::MixedSamplerTable => "samplers and views in one descriptor table",
            Self::Overlap => "overlapping shader registers",
            Self::OffsetOverflow => "a descriptor range past the end of its table",
        }
    }
}

impl RootSignature {
    /// The checks the D3D12 runtime makes on a root signature beyond its layout (RS1-RS5).
    /// Register overlap is exact: every binding (table range, root constants as a CBV, root
    /// descriptor, static sampler) is a [base, end) interval per register class and space, an
    /// unbounded range ending at 2^32; two overlap when their intervals do and their
    /// visibilities share a stage (equal, or either ALL). O(B log B) for B bindings.
    pub fn validate(&self) -> Result<(), Invalid> {
        // (class, space, base, end, visibility)
        let mut binds: Vec<(u32, u32, u64, u64, u32)> = Vec::new();
        for p in &self.params {
            let v = p.visibility;
            match &p.param {
                Param::Table(ranges) => {
                    let (mut unbounded, mut sampler, mut view) = (false, false, false);
                    for r in ranges {
                        if r.count == 0 {
                            return Err(Invalid::EmptyRange);
                        }
                        let end = if r.count == UNBOUNDED {
                            1u64 << 32
                        } else {
                            u64::from(r.base) + u64::from(r.count)
                        };
                        if end > 1 << 32 {
                            return Err(Invalid::RangeOverflow);
                        }
                        if r.count != UNBOUNDED
                            && r.offset != OFFSET_APPEND
                            && u64::from(r.offset) + u64::from(r.count) > 1 << 32
                        {
                            return Err(Invalid::OffsetOverflow);
                        }
                        if unbounded && r.offset == OFFSET_APPEND {
                            return Err(Invalid::AppendAfterUnbounded);
                        }
                        unbounded |= r.count == UNBOUNDED;
                        if r.kind == RangeKind::Sampler {
                            sampler = true;
                        } else {
                            view = true;
                        }
                        binds.push((r.kind.raw(), r.space, u64::from(r.base), end, v));
                    }
                    if sampler && view {
                        return Err(Invalid::MixedSamplerTable);
                    }
                }
                Param::Constants { reg, space, .. } => binds.push((
                    RangeKind::Cbv.raw(),
                    *space,
                    u64::from(*reg),
                    u64::from(*reg) + 1,
                    v,
                )),
                Param::View {
                    kind, reg, space, ..
                } => {
                    let class = match kind {
                        ViewKind::Cbv => RangeKind::Cbv,
                        ViewKind::Srv => RangeKind::Srv,
                        ViewKind::Uav => RangeKind::Uav,
                    };
                    binds.push((class.raw(), *space, u64::from(*reg), u64::from(*reg) + 1, v));
                }
            }
        }
        for s in &self.samplers {
            let reg = u64::from(s.reg);
            binds.push((
                RangeKind::Sampler.raw(),
                s.space,
                reg,
                reg + 1,
                s.visibility,
            ));
        }
        binds.sort_unstable();
        // one sweep per stage: the bindings that stage sees, in (class, space, base) order
        for stage in vis::VERTEX..=vis::MESH {
            let mut open: Option<(u32, u32, u64)> = None;
            for &(class, space, base, end, v) in &binds {
                if v != vis::ALL && v != stage {
                    continue;
                }
                match open {
                    Some((c, s, e)) if c == class && s == space => {
                        if base < e {
                            return Err(Invalid::Overlap);
                        }
                        open = Some((c, s, e.max(end)));
                    }
                    _ => open = Some((class, space, end)),
                }
            }
        }
        Ok(())
    }
}

/// A DXBC container of `chunks`, with its checksum.
pub fn container(chunks: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let head = 32 + 4 * chunks.len();
    let total = head + chunks.iter().map(|(_, d)| 8 + d.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"DXBC");
    out.extend_from_slice(&[0; 16]);
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    let mut off = head;
    for (_, d) in chunks {
        out.extend_from_slice(&(off as u32).to_le_bytes());
        off += 8 + d.len();
    }
    for (tag, d) in chunks {
        out.extend_from_slice(tag);
        out.extend_from_slice(&(d.len() as u32).to_le_bytes());
        out.extend_from_slice(d);
    }
    let sum = vmmate_dxbc::checksum::dxbc(&out[20..]);
    out[4..20].copy_from_slice(&sum);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(version: u32) -> RootSignature {
        RootSignature {
            version,
            flags: 1, // ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT
            params: vec![
                RootParam {
                    param: Param::Table(vec![
                        Range {
                            kind: RangeKind::Srv,
                            count: 1,
                            base: 0,
                            space: 0,
                            flags: if version >= 2 { 4 } else { 0 },
                            offset: OFFSET_APPEND,
                        },
                        Range {
                            kind: RangeKind::Cbv,
                            count: 2,
                            base: 1,
                            space: 0,
                            flags: 0,
                            offset: 5,
                        },
                    ]),
                    visibility: vis::PIXEL,
                },
                RootParam {
                    param: Param::Constants {
                        reg: 3,
                        space: 0,
                        num: 4,
                    },
                    visibility: vis::ALL,
                },
                RootParam {
                    param: Param::View {
                        kind: ViewKind::Uav,
                        reg: 2,
                        space: 1,
                        flags: if version >= 2 { 2 } else { 0 },
                    },
                    visibility: vis::VERTEX,
                },
            ],
            samplers: vec![StaticSampler {
                filter: 0x15,
                address: [1, 2, 3],
                max_anisotropy: 16,
                max_lod: f32::MAX.to_bits(),
                reg: 0,
                visibility: vis::PIXEL,
                flags: if version >= 3 { 1 } else { 0 },
                ..Default::default()
            }],
        }
    }

    #[test]
    fn round_trip_every_version() {
        for v in 1..=3 {
            let rs = sample(v);
            let blob = rs.serialize().unwrap();
            // a valid container: vmmate-dxbc's parser checks the checksum
            let c = vmmate_dxbc::Container::parse(&blob).unwrap();
            assert!(c.chunk(b"RTS0").is_some());
            assert_eq!(RootSignature::parse(&blob).unwrap(), rs, "version {v}");
            // the bare payload parses too
            assert_eq!(RootSignature::parse(&rs.to_rts0()).unwrap(), rs);
        }
    }

    /// HelloTriangle's empty 1.1 root signature, as d3dx12's serializer on Windows writes it
    /// (header only: no parameters, no samplers, flags ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT).
    #[test]
    fn empty_signature_layout() {
        let rs = RootSignature {
            version: 2,
            flags: 1,
            ..Default::default()
        };
        let p = rs.to_rts0();
        let w: Vec<u32> = p
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!(w, [2, 0, 24, 0, 24, 1]);
        assert_eq!(rs.serialize().unwrap().len(), 32 + 4 + 8 + 24);
    }

    #[test]
    fn too_large_and_garbage() {
        let rs = RootSignature {
            version: 1,
            params: vec![
                RootParam {
                    param: Param::Constants {
                        reg: 0,
                        space: 0,
                        num: 65,
                    },
                    visibility: 0,
                };
                1
            ],
            ..Default::default()
        };
        assert_eq!(rs.serialize(), Err(Error::TooLarge));
        assert_eq!(RootSignature::parse(b"hello"), Err(Error::NoRootSignature));
        // truncated payloads fail instead of panicking
        let blob = sample(2).to_rts0();
        for n in 0..blob.len() {
            let _ = RootSignature::parse(&blob[..n]);
        }
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn hostile_payloads_are_refused_without_panics_or_huge_allocations() {
        // offsets near the end of the address space: checked, never wrapped
        let hdr = |np: u32, po: u32, ns: u32, so: u32| words(&[2, np, po, ns, so, 0]);
        assert_eq!(
            RootSignature::parse(&hdr(1, u32::MAX - 3, 0, 24)),
            Err(Error::Truncated)
        );
        assert_eq!(
            RootSignature::parse(&hdr(0, 24, 1, u32::MAX - 3)),
            Err(Error::Truncated)
        );
        // more parameters or samplers than D3D12 allows
        assert_eq!(
            RootSignature::parse(&hdr(65, 24, 0, 24)),
            Err(Error::TooLarge)
        );
        assert_eq!(
            RootSignature::parse(&hdr(0, 24, 5000, 24)),
            Err(Error::TooLarge)
        );
        // 64 tables sharing one range array of 100 ranges: 6400 ranges in total, over the cap
        let mut w = vec![2, 64, 24, 0, 0, 0];
        let payload = 24 + 64 * 12;
        for _ in 0..64 {
            w.extend([0, 0, payload]);
        }
        w.extend([100, payload + 8]);
        for i in 0..100 {
            w.extend([0, 1, i, 0, 0, i]);
        }
        let n = w.len() as u32 * 4;
        w[4] = n;
        assert_eq!(RootSignature::parse(&words(&w)), Err(Error::TooLarge));
        // constants over 64 DWORDs in a parsed blob, and a count that would overflow the sum
        let c = |num: u32| words(&[2, 2, 24, 0, 48, 0, 1, 0, 48, 1, 0, 48, 0, 0, num]);
        assert_eq!(RootSignature::parse(&c(33)), Err(Error::TooLarge));
        assert_eq!(RootSignature::parse(&c(u32::MAX)), Err(Error::TooLarge));
        assert!(RootSignature::parse(&c(32)).is_ok());
        // a container whose chunk offset is at the end of the address space
        let mut cont = vec![0u8; 36];
        cont[..4].copy_from_slice(b"DXBC");
        cont[28..32].copy_from_slice(&1u32.to_le_bytes());
        cont[32..36].copy_from_slice(&(u32::MAX - 2).to_le_bytes());
        assert!(RootSignature::parse(&cont).is_err());
    }
}

/// RS1-RS5 (`RootSignature::validate`): the cases of vkd3d tests/d3d12.c
/// test_create_root_signature in its order (d3d12-validate.md §2), intent only. The case values
/// are facts from vkd3d's LGPL tests (tests/d3d12.c).
#[cfg(test)]
mod validate_tests {
    use super::*;

    fn range(kind: RangeKind, count: u32, base: u32, space: u32, offset: u32) -> Range {
        Range {
            kind,
            count,
            base,
            space,
            flags: 0,
            offset,
        }
    }

    fn table(ranges: Vec<Range>, visibility: u32) -> RootParam {
        RootParam {
            param: Param::Table(ranges),
            visibility,
        }
    }

    fn sig(params: Vec<RootParam>, samplers: Vec<StaticSampler>) -> RootSignature {
        RootSignature {
            version: 2,
            flags: 0,
            params,
            samplers,
        }
    }

    fn consts(reg: u32, num: u32, visibility: u32) -> RootParam {
        RootParam {
            param: Param::Constants { reg, space: 0, num },
            visibility,
        }
    }

    fn view(kind: ViewKind, reg: u32, visibility: u32) -> RootParam {
        RootParam {
            param: Param::View {
                kind,
                reg,
                space: 0,
                flags: 0,
            },
            visibility,
        }
    }

    use RangeKind::{Cbv, Sampler, Srv};

    #[test]
    fn table_ranges() {
        let t = |r: Vec<Range>| sig(vec![table(r, vis::ALL)], vec![]).validate();
        assert_eq!(t(vec![range(Srv, 1, 0, 0, 0)]), Ok(()));
        // t0-t7 at 0, t8-t9 at 7: the table offsets overlap, the registers do not
        assert_eq!(
            t(vec![range(Srv, 8, 0, 0, 0), range(Srv, 2, 8, 0, 7)]),
            Ok(())
        );
        // t0-t7 and t7-t8: register t7 twice
        assert_eq!(
            t(vec![range(Srv, 8, 0, 0, 0), range(Srv, 2, 7, 0, 8)]),
            Err(Invalid::Overlap)
        );
        // identical registers, another type
        assert_eq!(
            t(vec![range(Srv, 8, 0, 0, 0), range(Cbv, 8, 0, 0, 0)]),
            Ok(())
        );
        // a sampler range and an SRV range in one table
        assert_eq!(
            t(vec![range(Srv, 8, 0, 0, 0), range(Sampler, 1, 2, 0, 10)]),
            Err(Invalid::MixedSamplerTable)
        );
        // an empty range
        assert_eq!(t(vec![range(Srv, 0, 0, 0, 0)]), Err(Invalid::EmptyRange));
        // past register 2^32 - 1; exactly to 2^32 varies on Windows: accepted
        assert_eq!(
            t(vec![range(Srv, 0x1000, 0xffff_f001, 0, 0)]),
            Err(Invalid::RangeOverflow)
        );
        assert_eq!(t(vec![range(Srv, 0x1000, 0xffff_f000, 0, 0)]), Ok(()));
        // RS6: vkd3d test_root_signature_limits, a table offset past 2^32
        assert_eq!(
            t(vec![range(Srv, 0x1001, 0, 0, 0xffff_f000)]),
            Err(Invalid::OffsetOverflow)
        );
        assert_eq!(t(vec![range(Srv, 0x1000, 0, 0, 0xffff_f000)]), Ok(()));
        assert_eq!(t(vec![range(Srv, UNBOUNDED, 0, 0, 44)]), Ok(()));
    }

    #[test]
    fn root_constants_and_descriptors() {
        let s = |a: u32, b: u32| sig(vec![consts(0, 4, a), consts(0, 8, b)], vec![]).validate();
        assert_eq!(s(vis::ALL, vis::VERTEX), Err(Invalid::Overlap));
        assert_eq!(s(vis::PIXEL, vis::VERTEX), Ok(()));
        let mut three = sig(
            vec![
                consts(0, 4, vis::PIXEL),
                consts(0, 8, vis::VERTEX),
                consts(1, 3, vis::ALL),
            ],
            vec![],
        );
        assert_eq!(three.validate(), Ok(()));
        three.params[2] = consts(0, 3, vis::ALL);
        assert_eq!(three.validate(), Err(Invalid::Overlap));
        let u = |a: u32| {
            sig(
                vec![
                    view(ViewKind::Uav, 0, a),
                    view(ViewKind::Uav, 0, vis::PIXEL),
                ],
                vec![],
            )
            .validate()
        };
        assert_eq!(u(vis::ALL), Err(Invalid::Overlap));
        assert_eq!(u(vis::GEOMETRY), Ok(()));
    }

    #[test]
    fn register_conflicts_across_parameters() {
        let t0 = || table(vec![range(Srv, 1, 0, 0, 0)], vis::ALL);
        // two tables
        assert_eq!(
            sig(vec![t0(), t0()], vec![]).validate(),
            Err(Invalid::Overlap)
        );
        // a table and a root descriptor
        assert_eq!(
            sig(vec![t0(), view(ViewKind::Srv, 0, vis::ALL)], vec![]).validate(),
            Err(Invalid::Overlap)
        );
        // a CBV table and root constants
        let c0 = table(vec![range(Cbv, 1, 0, 0, 0)], vis::ALL);
        assert_eq!(
            sig(vec![c0, consts(0, 1, vis::ALL)], vec![]).validate(),
            Err(Invalid::Overlap)
        );
        // a sampler table and a static sampler
        let s0 = table(vec![range(Sampler, 1, 0, 0, 0)], vis::ALL);
        let ss = StaticSampler {
            reg: 0,
            visibility: vis::ALL,
            ..Default::default()
        };
        assert_eq!(sig(vec![s0], vec![ss]).validate(), Err(Invalid::Overlap));
        // static samplers alone
        let mut ss2 = ss;
        ss2.reg = 1;
        assert_eq!(sig(vec![], vec![ss, ss2]).validate(), Ok(()));
        assert_eq!(sig(vec![], vec![ss, ss]).validate(), Err(Invalid::Overlap));
    }

    #[test]
    fn unbounded_ranges() {
        let t = |r: Vec<Range>| sig(vec![table(r, vis::ALL)], vec![]).validate();
        let all = range(Srv, UNBOUNDED, 0, 0, 0);
        // a bounded range in another space
        assert_eq!(t(vec![all, range(Srv, 1, 16, 1, 16)]), Ok(()));
        // ... appended after the unbounded one
        assert_eq!(
            t(vec![all, range(Srv, 1, 16, 1, OFFSET_APPEND)]),
            Err(Invalid::AppendAfterUnbounded)
        );
        // the same space and type
        assert_eq!(
            t(vec![all, range(Srv, 1, 16, 0, 16)]),
            Err(Invalid::Overlap)
        );
        // the same space, another type
        assert_eq!(t(vec![all, range(Cbv, 1, 16, 0, 16)]), Ok(()));
        // two unbounded ranges
        assert_eq!(
            t(vec![all, range(Srv, UNBOUNDED, 16, 0, 16)]),
            Err(Invalid::Overlap)
        );
        // an unbounded range over a bounded one
        assert_eq!(
            t(vec![
                range(Srv, 16, 0, 0, 0),
                range(Srv, UNBOUNDED, 0, 0, 15)
            ]),
            Err(Invalid::Overlap)
        );
        // an unbounded range after a bounded one in the same space: no overlap
        assert_eq!(
            t(vec![
                range(Srv, 16, 0, 0, 0),
                range(Srv, UNBOUNDED, 16, 0, 16)
            ]),
            Ok(())
        );
    }

    /// The sweep against the pairwise definition on generated signatures.
    #[test]
    fn overlap_sweep_matches_pairwise() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: u32| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % u64::from(n)) as u32
        };
        for _ in 0..4000 {
            let mut binds = Vec::new();
            let mut params = Vec::new();
            for _ in 0..1 + next(5) {
                let kind = RangeKind::from_raw(next(3)).unwrap();
                let count = if next(6) == 0 { UNBOUNDED } else { 1 + next(4) };
                let (base, space, v) = (next(12), next(2), next(8));
                let end = if count == UNBOUNDED {
                    1u64 << 32
                } else {
                    u64::from(base + count)
                };
                binds.push((kind, space, u64::from(base), end, v));
                params.push(table(vec![range(kind, count, base, space, 0)], v));
            }
            let pairwise = binds.iter().enumerate().any(|(i, a)| {
                binds[i + 1..].iter().any(|b| {
                    a.0 == b.0
                        && a.1 == b.1
                        && a.2 < b.3
                        && b.2 < a.3
                        && (a.4 == vis::ALL || b.4 == vis::ALL || a.4 == b.4)
                })
            });
            let got = sig(params, vec![]).validate();
            assert_eq!(got == Err(Invalid::Overlap), pairwise, "{binds:?}");
        }
    }
}
