//! Root-record packing for the root-signature binding model (docs/designs/d3d12-mtl4.md
//! §5.1/§5.5): where each root parameter's argument sits in the `buffer(0)` root record the
//! executor writes and the root-mode shader translators read (vmmate-dxil `msl/root.rs`).
//!
//! Packing (the translators' contract): parameters in root-signature order, each at an
//! 8-byte-aligned offset; root constants 4 bytes each (rounded up to 8); root CBV/SRV/UAV a u64
//! GPU address; descriptor tables a u32 heap index (the table's first descriptor) in an 8-byte
//! slot. D3D12's 64-DWORD limit keeps a record within 512 bytes ([`MAX_RECORD`]).
//!
//! Each parameter carries the stages it is visible to ([`stage_mask`]), and each table its
//! ranges with D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND resolved. Static samplers are kept as the
//! model has them (the executor turns them into `constexpr` samplers or sampler slots).

use crate::rootsig::{
    OFFSET_APPEND, Param, RangeKind, RootSignature, StaticSampler, ViewKind, vis,
};

/// Largest root record: 64 parameters in 8-byte slots.
pub const MAX_RECORD: u32 = 512;

/// Stage bits of [`Packed::stages`], by D3D12_SHADER_VISIBILITY (bit `1 << vis::VERTEX`, ...).
/// Compute sees every parameter whatever its visibility; `ALL` is every graphics stage.
pub const STAGES_ALL: u8 = 0b1111_1110;

/// The stage bits a D3D12_SHADER_VISIBILITY value covers (0 for an unknown value).
pub fn stage_mask(visibility: u32) -> u8 {
    match visibility {
        vis::ALL => STAGES_ALL,
        v @ vis::VERTEX..=vis::MESH => 1 << v,
        _ => 0,
    }
}

/// What one root parameter is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackedKind {
    Constants {
        reg: u32,
        space: u32,
        num: u32,
    },
    View {
        kind: ViewKind,
        reg: u32,
        space: u32,
    },
    /// Ranges `first..first + count` of [`RootPack::ranges`].
    Table {
        first: u32,
        count: u32,
    },
}

/// One root parameter in the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packed {
    pub kind: PackedKind,
    /// Byte offset in the root record (8-aligned).
    pub offset: u32,
    /// Bytes it takes there (a multiple of 8).
    pub bytes: u32,
    /// D3D12_SHADER_VISIBILITY.
    pub visibility: u32,
    /// [`stage_mask`] of `visibility`.
    pub stages: u8,
}

/// A table's descriptor range with its offset in the table resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackedRange {
    pub kind: RangeKind,
    pub base: u32,
    /// [`crate::rootsig::UNBOUNDED`] = to the end of the heap.
    pub count: u32,
    pub space: u32,
    /// Descriptors from the table start.
    pub table_offset: u32,
    /// D3D12_DESCRIPTOR_RANGE_FLAGS.
    pub flags: u32,
}

/// A root signature packed for root-mode binding.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RootPack {
    /// D3D12_ROOT_SIGNATURE_FLAGS.
    pub flags: u32,
    /// Root record bytes (a multiple of 8).
    pub size: u32,
    pub params: Vec<Packed>,
    pub ranges: Vec<PackedRange>,
    pub samplers: Vec<StaticSampler>,
}

impl RootPack {
    /// Packs `sig`; None when its record would exceed [`MAX_RECORD`] (a signature D3D12's
    /// validation refuses: over 64 DWORDs).
    pub fn new(sig: &RootSignature) -> Option<RootPack> {
        let mut p = RootPack {
            flags: sig.flags,
            samplers: sig.samplers.clone(),
            ..RootPack::default()
        };
        let mut at = 0u32;
        for rp in &sig.params {
            let (kind, bytes) = match rp.param {
                Param::Constants { reg, space, num } => (
                    PackedKind::Constants { reg, space, num },
                    num.checked_mul(4)?.checked_next_multiple_of(8)?,
                ),
                Param::View {
                    kind, reg, space, ..
                } => (PackedKind::View { kind, reg, space }, 8),
                Param::Table(ref ranges) => {
                    let first = u32::try_from(p.ranges.len()).ok()?;
                    let mut next = 0u32;
                    for r in ranges {
                        let table_offset = if r.offset == OFFSET_APPEND {
                            next
                        } else {
                            r.offset
                        };
                        next = if r.count == u32::MAX {
                            table_offset
                        } else {
                            table_offset.saturating_add(r.count)
                        };
                        p.ranges.push(PackedRange {
                            kind: r.kind,
                            base: r.base,
                            count: r.count,
                            space: r.space,
                            table_offset,
                            flags: r.flags,
                        });
                    }
                    let count = u32::try_from(ranges.len()).ok()?;
                    (PackedKind::Table { first, count }, 8)
                }
            };
            p.params.push(Packed {
                kind,
                offset: at,
                bytes,
                visibility: rp.visibility,
                stages: stage_mask(rp.visibility),
            });
            at = at.checked_add(bytes)?;
        }
        if at > MAX_RECORD {
            return None;
        }
        p.size = at;
        Some(p)
    }

    /// The ranges of table parameter `i` (empty for other parameters or an index out of range).
    pub fn table(&self, i: usize) -> &[PackedRange] {
        match self.params.get(i).map(|p| p.kind) {
            Some(PackedKind::Table { first, count }) => self
                .ranges
                .get(first as usize..first as usize + count as usize)
                .unwrap_or_default(),
            _ => &[],
        }
    }

    /// Stages that see at least one parameter or static sampler (the stages whose root record
    /// a pipeline must bind).
    pub fn stages(&self) -> u8 {
        self.params
            .iter()
            .map(|p| p.stages)
            .chain(self.samplers.iter().map(|s| stage_mask(s.visibility)))
            .fold(0, |a, b| a | b)
    }

    /// Byte offset and size of root constants `first..first + n` of parameter `param` in the
    /// record (None: not a constants parameter, or past its values).
    pub fn constants(&self, param: u32, first: u32, n: u32) -> Option<(u32, u32)> {
        let p = self.params.get(param as usize)?;
        let PackedKind::Constants { num, .. } = p.kind else {
            return None;
        };
        let end = first.checked_add(n)?;
        if n == 0 || end > num {
            return None;
        }
        Some((p.offset + first * 4, n * 4))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rootsig::{Range, RootParam, UNBOUNDED};

    fn range(kind: RangeKind, count: u32, base: u32, offset: u32) -> Range {
        Range {
            kind,
            count,
            base,
            space: 0,
            flags: 0,
            offset,
        }
    }

    fn sig() -> RootSignature {
        RootSignature {
            version: 2,
            flags: 1,
            params: vec![
                RootParam {
                    param: Param::Constants {
                        reg: 0,
                        space: 0,
                        num: 3,
                    },
                    visibility: vis::ALL,
                },
                RootParam {
                    param: Param::View {
                        kind: ViewKind::Cbv,
                        reg: 1,
                        space: 0,
                        flags: 0,
                    },
                    visibility: vis::VERTEX,
                },
                RootParam {
                    param: Param::Table(vec![
                        range(RangeKind::Srv, 4, 0, OFFSET_APPEND),
                        range(RangeKind::Uav, 2, 0, OFFSET_APPEND),
                        range(RangeKind::Cbv, 1, 2, 10),
                        range(RangeKind::Srv, 1, 8, OFFSET_APPEND),
                    ]),
                    visibility: vis::PIXEL,
                },
                RootParam {
                    param: Param::Table(vec![range(RangeKind::Sampler, UNBOUNDED, 0, 0)]),
                    visibility: vis::PIXEL,
                },
                RootParam {
                    param: Param::Constants {
                        reg: 3,
                        space: 1,
                        num: 2,
                    },
                    visibility: vis::MESH,
                },
            ],
            samplers: vec![StaticSampler {
                visibility: vis::GEOMETRY,
                ..StaticSampler::default()
            }],
        }
    }

    #[test]
    fn offsets_follow_the_contract() {
        let p = RootPack::new(&sig()).unwrap();
        let at: Vec<(u32, u32)> = p.params.iter().map(|p| (p.offset, p.bytes)).collect();
        assert_eq!(at, [(0, 16), (16, 8), (24, 8), (32, 8), (40, 8)]);
        assert_eq!(p.size, 48);
        assert!(p.params.iter().all(|p| p.offset % 8 == 0));
        assert_eq!(p.constants(0, 1, 2), Some((4, 8)));
        assert_eq!(p.constants(0, 2, 2), None);
        assert_eq!(p.constants(1, 0, 1), None);
        assert_eq!(p.constants(4, 0, 2), Some((40, 8)));
    }

    #[test]
    fn append_offsets_are_resolved() {
        let p = RootPack::new(&sig()).unwrap();
        let t: Vec<(u32, u32)> = p
            .table(2)
            .iter()
            .map(|r| (r.table_offset, r.count))
            .collect();
        assert_eq!(t, [(0, 4), (4, 2), (10, 1), (11, 1)]);
        assert_eq!(p.table(3)[0].count, UNBOUNDED);
        assert!(p.table(0).is_empty() && p.table(9).is_empty());
        assert_eq!(p.ranges.len(), 5);
    }

    #[test]
    fn stage_visibility() {
        let p = RootPack::new(&sig()).unwrap();
        let m: Vec<u8> = p.params.iter().map(|p| p.stages).collect();
        assert_eq!(
            m,
            [
                STAGES_ALL,
                1 << vis::VERTEX,
                1 << vis::PIXEL,
                1 << vis::PIXEL,
                1 << vis::MESH
            ]
        );
        assert_eq!(p.stages(), STAGES_ALL);
        assert_eq!(stage_mask(8), 0);
        let only_ps = RootSignature {
            params: vec![sig().params[2].clone()],
            samplers: sig().samplers,
            ..sig()
        };
        assert_eq!(
            RootPack::new(&only_ps).unwrap().stages(),
            (1 << vis::PIXEL) | (1 << vis::GEOMETRY)
        );
    }

    #[test]
    fn largest_records() {
        let one = |num| RootParam {
            param: Param::Constants {
                reg: 0,
                space: 0,
                num,
            },
            visibility: vis::ALL,
        };
        let full = RootSignature {
            params: (0..64).map(|_| one(1)).collect(),
            ..RootSignature::default()
        };
        assert_eq!(RootPack::new(&full).unwrap().size, MAX_RECORD);
        let over = RootSignature {
            params: (0..65).map(|_| one(1)).collect(),
            ..RootSignature::default()
        };
        assert_eq!(RootPack::new(&over), None);
        let wide = RootSignature {
            params: vec![one(u32::MAX)],
            ..RootSignature::default()
        };
        assert_eq!(RootPack::new(&wide), None);
        assert_eq!(RootPack::new(&RootSignature::default()).unwrap().size, 0);
    }
}
