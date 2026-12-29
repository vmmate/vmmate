//! Root signatures as [`RootLayout`]s: the serialized `RTS0` part (versions 1.0, 1.1, 1.2), and
//! a synthesized layout covering a shader's own resources (for tests and tools).
//!
//! Argument-buffer packing (agreed with d3d12-p1): parameters in order, each 8-byte aligned;
//! root constants 4 bytes each; root descriptors 8 bytes (a GPU address); tables 8 bytes (a
//! u32 heap index). Static samplers take Metal sampler slots 0.. in order.

use crate::Error;
use crate::meta::{ResClass, ShaderInfo};
use crate::msl::{RootLayout, RootParam, RootRange, SamplerDesc, StaticSampler};

const OFFSET_APPEND: u32 = u32::MAX;
const MAX_PARAMS: usize = 64;
const MAX_RANGES: usize = 1024;
const MAX_STATIC_SAMPLERS: usize = 16;

fn err(m: impl Into<String>) -> Error {
    Error::Malformed(format!("root signature: {}", m.into()))
}

fn u32_at(b: &[u8], off: usize) -> Result<u32, Error> {
    let s = off
        .checked_add(4)
        .and_then(|e| b.get(off..e))
        .ok_or_else(|| err("truncated"))?;
    let s: [u8; 4] = s.try_into().map_err(|_| err("truncated"))?;
    Ok(u32::from_le_bytes(s))
}

fn range_class(t: u32) -> Result<ResClass, Error> {
    Ok(match t {
        0 => ResClass::Srv,
        1 => ResClass::Uav,
        2 => ResClass::Cbv,
        3 => ResClass::Sampler,
        _ => return Err(err(format!("range type {t}"))),
    })
}

/// Parse a serialized root signature (the `RTS0` container part or a standalone blob).
pub fn parse_rts0(b: &[u8]) -> Result<RootLayout, Error> {
    let version = u32_at(b, 0)?;
    if !(1..=3).contains(&version) {
        return Err(err(format!("version {version}")));
    }
    let nparams = u32_at(b, 4)? as usize;
    let poff = u32_at(b, 8)? as usize;
    let nsamplers = u32_at(b, 12)? as usize;
    let soff = u32_at(b, 16)? as usize;
    if nparams > MAX_PARAMS || nsamplers > 2048 {
        return Err(err("too many parameters"));
    }
    let mut l = RootLayout {
        arg_buffer_index: vmmate_dxbc::msl::bindidx::ROOT_ARGS,
        heaps_index: vmmate_dxbc::msl::bindidx::ROOT_HEAPS,
        ..RootLayout::default()
    };
    let mut at = 0u32;
    for i in 0..nparams {
        let base = poff
            .checked_add(i.saturating_mul(12))
            .ok_or_else(|| err("offset"))?;
        let ty = u32_at(b, base)?;
        let visibility = u32_at(b, base.saturating_add(4))?;
        let off = u32_at(b, base.saturating_add(8))? as usize;
        let offset = at;
        let p = match ty {
            0 => {
                let n = u32_at(b, off)? as usize;
                let roff = u32_at(b, off.saturating_add(4))? as usize;
                if n > MAX_RANGES {
                    return Err(err("too many ranges"));
                }
                let stride = if version == 1 { 20 } else { 24 };
                let mut ranges = Vec::with_capacity(n);
                let mut next = 0u32;
                for k in 0..n {
                    let r = roff
                        .checked_add(k.saturating_mul(stride))
                        .ok_or_else(|| err("offset"))?;
                    let class = range_class(u32_at(b, r)?)?;
                    let count = u32_at(b, r.saturating_add(4))?;
                    let base_reg = u32_at(b, r.saturating_add(8))?;
                    let space = u32_at(b, r.saturating_add(12))?;
                    let toff = u32_at(b, r.saturating_add(if version == 1 { 16 } else { 20 }))?;
                    let table_offset = if toff == OFFSET_APPEND { next } else { toff };
                    next = if count == u32::MAX {
                        table_offset
                    } else {
                        table_offset.saturating_add(count)
                    };
                    ranges.push(RootRange {
                        class,
                        base: base_reg,
                        count,
                        space,
                        table_offset,
                    });
                }
                at = at.saturating_add(8);
                RootParam::Table {
                    offset,
                    ranges,
                    visibility,
                }
            }
            1 => {
                let reg = u32_at(b, off)?;
                let space = u32_at(b, off.saturating_add(4))?;
                let num = u32_at(b, off.saturating_add(8))?;
                if num == 0 || num > 64 {
                    return Err(err("root constant count"));
                }
                at = at.saturating_add(num.saturating_mul(4).div_ceil(8).saturating_mul(8));
                RootParam::Constants {
                    offset,
                    reg,
                    space,
                    num,
                    visibility,
                }
            }
            2..=4 => {
                let reg = u32_at(b, off)?;
                let space = u32_at(b, off.saturating_add(4))?;
                at = at.saturating_add(8);
                RootParam::View {
                    offset,
                    class: match ty {
                        2 => ResClass::Cbv,
                        3 => ResClass::Srv,
                        _ => ResClass::Uav,
                    },
                    reg,
                    space,
                    visibility,
                }
            }
            t => return Err(err(format!("parameter type {t}"))),
        };
        l.params.push(p);
    }
    if nsamplers > MAX_STATIC_SAMPLERS {
        return Err(Error::Unsupported(format!(
            "{nsamplers} static samplers (Metal has 16 slots)"
        )));
    }
    let sstride = if version == 3 { 56 } else { 52 };
    for i in 0..nsamplers {
        let s = soff
            .checked_add(i.saturating_mul(sstride))
            .ok_or_else(|| err("offset"))?;
        let w = |k: usize| u32_at(b, s.saturating_add(k.saturating_mul(4)));
        l.static_samplers.push(StaticSampler {
            reg: w(10)?,
            space: w(11)?,
            slot: vmmate_dxbc::msl::bindidx::ROOT_STATIC_SAMPLER_BASE + i as u32,
            visibility: w(12)?,
            desc: Some(SamplerDesc {
                filter: w(0)?,
                address: [w(1)?, w(2)?, w(3)?],
                mip_lod_bias: w(4)?,
                max_anisotropy: w(5)?,
                comparison: w(6)?,
                border: w(7)?,
                min_lod: w(8)?,
                max_lod: w(9)?,
                flags: if version == 3 { w(13)? } else { 0 },
            }),
        });
    }
    Ok(l)
}

/// A layout with one descriptor table per resource class (all visibility), each resource at
/// heap index = its position in the class's table: what a test harness binds.
pub fn synthesize(info: &ShaderInfo) -> RootLayout {
    let mut l = RootLayout {
        arg_buffer_index: vmmate_dxbc::msl::bindidx::ROOT_ARGS,
        heaps_index: vmmate_dxbc::msl::bindidx::ROOT_HEAPS,
        ..RootLayout::default()
    };
    let mut offset = 0u32;
    for class in [
        ResClass::Cbv,
        ResClass::Srv,
        ResClass::Uav,
        ResClass::Sampler,
    ] {
        let list = info.resources.list(class);
        if list.is_empty() {
            continue;
        }
        let mut ranges = Vec::new();
        let mut next = 0u32;
        for r in list {
            let count = r.size;
            ranges.push(RootRange {
                class,
                base: r.lower,
                count,
                space: r.space,
                table_offset: next,
            });
            next = next.saturating_add(count);
        }
        l.params.push(RootParam::Table {
            offset,
            ranges,
            visibility: 0,
        });
        offset = offset.saturating_add(8);
    }
    l
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(v: &mut Vec<u8>, x: u32) {
        v.extend_from_slice(&x.to_le_bytes());
    }

    #[test]
    fn parses_v1_1_table_constants_and_static_sampler() {
        let mut b = Vec::new();
        // header
        w(&mut b, 2); // 1.1
        w(&mut b, 2); // params
        w(&mut b, 24); // params offset
        w(&mut b, 1); // static samplers
        w(&mut b, 0); // patched below
        w(&mut b, 0); // flags
        // params at 24: table, constants
        w(&mut b, 0);
        w(&mut b, 5);
        w(&mut b, 48);
        w(&mut b, 1);
        w(&mut b, 0);
        w(&mut b, 56);
        // table at 48: 1 range at 68
        w(&mut b, 1);
        w(&mut b, 68);
        // constants at 56: b1 space 0, 3 values
        w(&mut b, 1);
        w(&mut b, 0);
        w(&mut b, 3);
        // range at 68: SRV, 2 descriptors at t3 space 0, flags, append
        for x in [0, 2, 3, 0, 0, u32::MAX] {
            w(&mut b, x);
        }
        let soff = b.len() as u32;
        b[16..20].copy_from_slice(&soff.to_le_bytes());
        for k in 0..13 {
            w(&mut b, if k == 10 { 2 } else { 0 });
        }
        let l = parse_rts0(&b).unwrap();
        assert_eq!(l.params.len(), 2);
        match &l.params[1] {
            RootParam::Constants {
                offset, num, reg, ..
            } => {
                assert_eq!((*offset, *num, *reg), (8, 3, 1));
            }
            p => panic!("{p:?}"),
        }
        match &l.params[0] {
            RootParam::Table { ranges, .. } => {
                assert_eq!(ranges[0].base, 3);
                assert_eq!(ranges[0].table_offset, 0);
            }
            p => panic!("{p:?}"),
        }
        assert_eq!(l.static_samplers[0].reg, 2);
    }

    #[test]
    fn hostile_root_signatures_fail_cleanly() {
        for n in 0..64 {
            let mut b = vec![0u8; n];
            if n >= 4 {
                b[0] = 2;
            }
            if n >= 8 {
                b[4] = 0xff;
            }
            let _ = parse_rts0(&b);
        }
    }
}

/// A [`RootLayout`] from the d3d12 front end's packed root signature (`vmmate_d3d12::rootpack`):
/// the record offsets the executor writes for native lists, with static samplers at
/// Metal sampler slots 0.. in order (as [`parse_rts0`] gives them).
pub fn from_pack(p: &vmmate_d3d12::rootpack::RootPack) -> Result<RootLayout, Error> {
    use vmmate_d3d12::rootpack::PackedKind;
    use vmmate_d3d12::rootsig::{RangeKind, ViewKind};
    if p.samplers.len() > MAX_STATIC_SAMPLERS {
        return Err(Error::Unsupported(format!(
            "{} static samplers (Metal has 16 slots)",
            p.samplers.len()
        )));
    }
    let class = |k| match k {
        RangeKind::Srv => ResClass::Srv,
        RangeKind::Uav => ResClass::Uav,
        RangeKind::Cbv => ResClass::Cbv,
        RangeKind::Sampler => ResClass::Sampler,
    };
    let params = p
        .params
        .iter()
        .enumerate()
        .map(|(i, q)| {
            let (offset, visibility) = (q.offset, q.visibility);
            match q.kind {
                PackedKind::Constants { reg, space, num } => RootParam::Constants {
                    offset,
                    reg,
                    space,
                    num,
                    visibility,
                },
                PackedKind::View { kind, reg, space } => RootParam::View {
                    offset,
                    class: match kind {
                        ViewKind::Cbv => ResClass::Cbv,
                        ViewKind::Srv => ResClass::Srv,
                        ViewKind::Uav => ResClass::Uav,
                    },
                    reg,
                    space,
                    visibility,
                },
                PackedKind::Table { .. } => RootParam::Table {
                    offset,
                    ranges: p
                        .table(i)
                        .iter()
                        .map(|r| RootRange {
                            class: class(r.kind),
                            base: r.base,
                            count: r.count,
                            space: r.space,
                            table_offset: r.table_offset,
                        })
                        .collect(),
                    visibility,
                },
            }
        })
        .collect();
    Ok(RootLayout {
        params,
        arg_buffer_index: 0,
        heaps_index: 1,
        static_samplers: p
            .samplers
            .iter()
            .zip(0u32..)
            .map(|(s, i)| StaticSampler {
                reg: s.reg,
                space: s.space,
                slot: vmmate_dxbc::msl::bindidx::ROOT_STATIC_SAMPLER_BASE + i,
                visibility: s.visibility,
                desc: Some(SamplerDesc {
                    filter: s.filter,
                    address: s.address,
                    mip_lod_bias: s.mip_lod_bias,
                    max_anisotropy: s.max_anisotropy,
                    comparison: s.comparison,
                    border: s.border,
                    min_lod: s.min_lod,
                    max_lod: s.max_lod,
                    flags: s.flags,
                }),
            })
            .collect(),
    })
}

#[cfg(test)]
mod pack_tests {
    use vmmate_d3d12::rootpack::RootPack;
    use vmmate_d3d12::rootsig::{
        OFFSET_APPEND, Param, Range, RangeKind, RootParam, RootSignature, StaticSampler, UNBOUNDED,
        ViewKind, vis,
    };

    use super::{from_pack, parse_rts0};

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

    fn sigs() -> Vec<RootSignature> {
        let hello_texture = RootSignature {
            version: 2,
            flags: 1,
            params: vec![RootParam {
                param: Param::Table(vec![Range {
                    flags: 4,
                    ..range(RangeKind::Srv, 1, 0, 0, OFFSET_APPEND)
                }]),
                visibility: vis::PIXEL,
            }],
            samplers: vec![StaticSampler {
                address: [4, 4, 4],
                max_lod: f32::MAX.to_bits(),
                comparison: 1,
                visibility: vis::PIXEL,
                ..Default::default()
            }],
        };
        let mixed = RootSignature {
            version: 3,
            flags: 0x41,
            params: vec![
                RootParam {
                    param: Param::Constants {
                        reg: 0,
                        space: 0,
                        num: 5,
                    },
                    visibility: vis::ALL,
                },
                RootParam {
                    param: Param::View {
                        kind: ViewKind::Srv,
                        reg: 2,
                        space: 1,
                        flags: 0,
                    },
                    visibility: vis::VERTEX,
                },
                RootParam {
                    param: Param::Table(vec![
                        range(RangeKind::Cbv, 2, 0, 0, OFFSET_APPEND),
                        range(RangeKind::Uav, UNBOUNDED, 0, 3, OFFSET_APPEND),
                        range(RangeKind::Srv, 3, 4, 0, 20),
                    ]),
                    visibility: vis::PIXEL,
                },
                RootParam {
                    param: Param::View {
                        kind: ViewKind::Uav,
                        reg: 1,
                        space: 0,
                        flags: 0,
                    },
                    visibility: vis::ALL,
                },
                RootParam {
                    param: Param::Table(vec![range(RangeKind::Sampler, 8, 0, 0, 0)]),
                    visibility: vis::MESH,
                },
                RootParam {
                    param: Param::Constants {
                        reg: 1,
                        space: 0,
                        num: 1,
                    },
                    visibility: vis::AMPLIFICATION,
                },
            ],
            samplers: (0..3)
                .map(|i| StaticSampler {
                    reg: i,
                    space: 2,
                    visibility: vis::ALL,
                    ..Default::default()
                })
                .collect(),
        };
        let empty = RootSignature {
            version: 1,
            ..RootSignature::default()
        };
        vec![hello_texture, mixed, empty]
    }

    /// The packer and the translator's own RTS0 reader agree on every offset, range and slot.
    #[test]
    fn pack_matches_the_rts0_layout() {
        for (i, rs) in sigs().into_iter().enumerate() {
            let pack = RootPack::new(&rs).unwrap();
            let from = from_pack(&pack).unwrap();
            let parsed = parse_rts0(&rs.to_rts0()).unwrap();
            assert_eq!(from, parsed, "signature {i}");
        }
    }

    #[test]
    fn too_many_static_samplers() {
        let rs = RootSignature {
            samplers: vec![StaticSampler::default(); 17],
            ..RootSignature::default()
        };
        assert!(from_pack(&RootPack::new(&rs).unwrap()).is_err());
    }
}
