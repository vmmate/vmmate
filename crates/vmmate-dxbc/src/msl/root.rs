//! The D3D12 root signature as the shader translators see it (`RootLayout`), shared by
//! vmmate-dxbc's and vmmate-dxil's root binding models and by the d3d12 front end that builds
//! it (vmmate-dxil re-exports these types from `vmmate_dxil::msl`), and the static sampler
//! mapping to MSL `constexpr sampler`s.
//!
//! Argument buffer contract (vmmate-dxil `msl/root.rs` documents the executor's side):
//! parameters in root-signature order at `RootParam` byte offsets, each 8-byte aligned; root
//! constants 4 bytes each; root CBV / SRV / UAV a u64 GPU address; descriptor tables a u32 heap
//! index in an 8-byte slot. Indices: [`super::bindidx`].

use std::fmt::Write as _;

use super::bindidx;

/// A resource class (`DXIL::ResourceClass`, D3D12_DESCRIPTOR_RANGE_TYPE order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResClass {
    Srv,
    Uav,
    Cbv,
    Sampler,
}

impl ResClass {
    pub fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::Srv,
            1 => Self::Uav,
            2 => Self::Cbv,
            3 => Self::Sampler,
            _ => return None,
        })
    }
}

/// D3D12_SHADER_VISIBILITY.
pub mod visibility {
    pub const ALL: u32 = 0;
    pub const VERTEX: u32 = 1;
    pub const HULL: u32 = 2;
    pub const DOMAIN: u32 = 3;
    pub const GEOMETRY: u32 = 4;
    pub const PIXEL: u32 = 5;
    pub const AMPLIFICATION: u32 = 6;
    pub const MESH: u32 = 7;
}

/// A D3D12 root signature as the translators need it (the d3d12 front end converts its parsed
/// RTS0 to this). Argument buffer: parameters in order, each 8-byte aligned; root constants 4
/// bytes each; root descriptors a u64 GPU address; tables a u32 heap index in an 8-byte slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootLayout {
    pub params: Vec<RootParam>,
    /// Metal buffer index of the root argument buffer ([`bindidx::ROOT_ARGS`]).
    pub arg_buffer_index: u32,
    /// Metal buffer index of the heaps record `VmmHeaps` ([`bindidx::ROOT_HEAPS`]).
    pub heaps_index: u32,
    pub static_samplers: Vec<StaticSampler>,
}

impl Default for RootLayout {
    fn default() -> Self {
        RootLayout {
            params: Vec::new(),
            arg_buffer_index: bindidx::ROOT_ARGS,
            heaps_index: bindidx::ROOT_HEAPS,
            static_samplers: Vec::new(),
        }
    }
}

/// A root signature static sampler: an MSL `constexpr sampler` when `desc` is given and
/// [`constexpr_sampler`] can express it, else bound by the executor at `[[sampler(slot)]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticSampler {
    pub reg: u32,
    pub space: u32,
    pub slot: u32,
    /// D3D12_SHADER_VISIBILITY (two static samplers may share a register for different
    /// stages).
    pub visibility: u32,
    /// The D3D12 description (None: always a sampler slot).
    pub desc: Option<SamplerDesc>,
}

impl StaticSampler {
    /// The MSL `constexpr sampler` arguments of this sampler, None when it takes its slot.
    pub fn constexpr_args(&self) -> Option<String> {
        self.desc.as_ref().and_then(constexpr_sampler)
    }
}

/// D3D12_STATIC_SAMPLER_DESC(1) without its register, space and visibility; floats as bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct SamplerDesc {
    /// D3D12_FILTER.
    pub filter: u32,
    /// D3D12_TEXTURE_ADDRESS_MODE of U, V, W.
    pub address: [u32; 3],
    /// f32 bits.
    pub mip_lod_bias: u32,
    pub max_anisotropy: u32,
    /// D3D12_COMPARISON_FUNC.
    pub comparison: u32,
    /// D3D12_STATIC_BORDER_COLOR.
    pub border: u32,
    /// f32 bits.
    pub min_lod: u32,
    /// f32 bits.
    pub max_lod: u32,
    /// D3D12_SAMPLER_FLAGS (root signature 1.2; 0 before).
    pub flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootParam {
    Constants {
        offset: u32,
        reg: u32,
        space: u32,
        num: u32,
        visibility: u32,
    },
    /// Root CBV / SRV / UAV (a GPU virtual address; no bounds checks, as D3D12 defines).
    View {
        offset: u32,
        class: ResClass,
        reg: u32,
        space: u32,
        visibility: u32,
    },
    Table {
        offset: u32,
        ranges: Vec<RootRange>,
        visibility: u32,
    },
}

impl RootParam {
    /// The parameter's byte offset in the root argument buffer.
    pub fn offset(&self) -> u32 {
        match self {
            RootParam::Constants { offset, .. }
            | RootParam::View { offset, .. }
            | RootParam::Table { offset, .. } => *offset,
        }
    }

    /// D3D12_SHADER_VISIBILITY.
    pub fn visibility(&self) -> u32 {
        match self {
            RootParam::Constants { visibility, .. }
            | RootParam::View { visibility, .. }
            | RootParam::Table { visibility, .. } => *visibility,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootRange {
    pub class: ResClass,
    pub base: u32,
    /// u32::MAX = unbounded.
    pub count: u32,
    pub space: u32,
    /// Descriptor offset from the table start.
    pub table_offset: u32,
}

/// Where a resource lives in a root layout ([`locate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootLoc {
    /// Root constants of parameter `param` (`num` 32-bit values).
    Constants { param: usize, num: u32 },
    /// A root CBV / SRV / UAV of parameter `param` (a u64 GPU address).
    View { param: usize },
    /// A descriptor table of parameter `param`: heap index = root value + `base` (descriptors
    /// from the table start to the resource's lower bound) + array index; `count`: descriptors
    /// the range has from the lower bound (`u32::MAX`: unbounded).
    Table { param: usize, base: u32, count: u32 },
    /// Static sampler `index` of `RootLayout::static_samplers`.
    Static { index: usize },
}

enum Lookup {
    Found(RootLoc),
    Clamped(RootLoc),
    Split,
    Missing,
}

fn lookup(
    l: &RootLayout,
    class: ResClass,
    space: u32,
    lower: u32,
    size: u32,
    visible: &dyn Fn(u32) -> bool,
) -> Lookup {
    if class == ResClass::Sampler
        && let Some(index) = l
            .static_samplers
            .iter()
            .position(|s| s.space == space && s.reg == lower && visible(s.visibility))
    {
        return Lookup::Found(RootLoc::Static { index });
    }
    let mut split = false;
    for (param, p) in l.params.iter().enumerate() {
        match p {
            RootParam::Constants {
                reg,
                space: sp,
                num,
                visibility,
                ..
            } if class == ResClass::Cbv
                && *reg == lower
                && *sp == space
                && visible(*visibility) =>
            {
                return Lookup::Found(RootLoc::Constants { param, num: *num });
            }
            RootParam::View {
                class: c,
                reg,
                space: sp,
                visibility,
                ..
            } if *c == class && *reg == lower && *sp == space && visible(*visibility) => {
                return Lookup::Found(RootLoc::View { param });
            }
            RootParam::Table {
                ranges, visibility, ..
            } if visible(*visibility) => {
                for rg in ranges {
                    if rg.class != class || rg.space != space || rg.base > lower {
                        continue;
                    }
                    let mut end = if rg.count == u32::MAX {
                        u64::MAX
                    } else {
                        u64::from(rg.base).saturating_add(u64::from(rg.count))
                    };
                    if u64::from(lower) >= end {
                        continue;
                    }
                    for _ in 0..ranges.len() {
                        if end == u64::MAX {
                            break;
                        }
                        let expected_off = u64::from(rg.table_offset)
                            .saturating_add(end.saturating_sub(u64::from(rg.base)));
                        let Some(next) = ranges.iter().find(|n| {
                            n.class == class
                                && n.space == space
                                && n.count != 0
                                && u64::from(n.base) == end
                                && u64::from(n.table_offset) == expected_off
                        }) else {
                            break;
                        };
                        end = if next.count == u32::MAX {
                            u64::MAX
                        } else {
                            end.saturating_add(u64::from(next.count))
                        };
                    }
                    let needs_more =
                        size == u32::MAX || u64::from(lower).saturating_add(u64::from(size)) > end;
                    let expected_off = u64::from(rg.table_offset)
                        .saturating_add(end.saturating_sub(u64::from(rg.base)));
                    let has_noncontig = end != u64::MAX
                        && needs_more
                        && ranges.iter().any(|n| {
                            n.class == class
                                && n.space == space
                                && n.count != 0
                                && u64::from(n.base) == end
                                && u64::from(n.table_offset) != expected_off
                        });
                    if has_noncontig && size != u32::MAX {
                        split = true;
                        continue;
                    }
                    // an unbounded shader array (size u32::MAX) binds to any range holding its
                    // lower bound: D3D12 lets a bounded table back it, and the shader indexes
                    // only the descriptors the range has (the handle clamps to `count`)
                    let fits = if size == u32::MAX {
                        u64::from(lower) < end
                    } else {
                        u64::from(lower).saturating_add(u64::from(size)) <= end
                    };
                    if fits {
                        let loc = RootLoc::Table {
                            param,
                            base: rg
                                .table_offset
                                .saturating_add(lower.saturating_sub(rg.base)),
                            // in 64 bits: base + count may pass u32::MAX
                            count: if end == u64::MAX {
                                u32::MAX
                            } else {
                                u32::try_from(end.saturating_sub(u64::from(lower)))
                                    .unwrap_or(u32::MAX)
                            },
                        };
                        return if has_noncontig {
                            Lookup::Clamped(loc)
                        } else {
                            Lookup::Found(loc)
                        };
                    }
                }
            }
            _ => {}
        }
    }
    if split {
        Lookup::Split
    } else {
        Lookup::Missing
    }
}

/// Where `size` registers of `class` from (`space`, `lower`) live in `l` for a stage whose
/// visibility test is `visible` (D3D12_SHADER_VISIBILITY -> visible to this stage). None: not
/// in the root signature, or a bounded array spanning non-contiguous ranges of one table
/// ([`splits_table`]).
pub fn locate(
    l: &RootLayout,
    class: ResClass,
    space: u32,
    lower: u32,
    size: u32,
    visible: &dyn Fn(u32) -> bool,
) -> Option<RootLoc> {
    match lookup(l, class, space, lower, size, visible) {
        Lookup::Found(loc) | Lookup::Clamped(loc) => Some(loc),
        Lookup::Split | Lookup::Missing => None,
    }
}

/// True when `size` registers of `class` from (`space`, `lower`) cannot bind through [`locate`]
/// because a same-class, same-space range of the same table continues at the merged register end
/// with a non-contiguous descriptor offset and the bounded array needs registers past that end.
pub fn splits_table(
    l: &RootLayout,
    class: ResClass,
    space: u32,
    lower: u32,
    size: u32,
    visible: &dyn Fn(u32) -> bool,
) -> bool {
    matches!(lookup(l, class, space, lower, size, visible), Lookup::Split)
}

/// True when an unbounded array (`size == u32::MAX`) of `class` from (`space`, `lower`) binds
/// through [`locate`] clamped to its merged contiguous run because a same-class, same-space
/// range of the same table continues at that run's register end with a non-contiguous descriptor
/// offset.
pub fn clamps_unbounded(
    l: &RootLayout,
    class: ResClass,
    space: u32,
    lower: u32,
    visible: &dyn Fn(u32) -> bool,
) -> bool {
    matches!(
        lookup(l, class, space, lower, u32::MAX, visible),
        Lookup::Clamped(_)
    )
}

/// The program-scope MSL of a root layout: `struct VmmRoot` (parameter `i` is field `p{i}` at
/// its byte offset: root constants `uint p{i}[num]`, root CBVs `constant uint4 *`, root SRVs
/// and UAVs `device uint *`, tables `uint`) and `struct VmmHeaps`. Err: an invalid layout.
pub fn root_struct_msl(l: &RootLayout) -> Result<String, String> {
    let mut params: Vec<(u32, String, u32)> = Vec::new(); // (offset, field decl, size)
    for (i, p) in l.params.iter().enumerate() {
        match p {
            RootParam::Constants { offset, num, .. } => {
                if *num == 0 || *num > 64 {
                    return Err("root constant count".into());
                }
                params.push((*offset, format!("uint p{i}[{num}];"), num.saturating_mul(4)));
            }
            RootParam::View { offset, class, .. } => {
                let d = match class {
                    ResClass::Cbv => format!("constant uint4 *p{i};"),
                    ResClass::Srv | ResClass::Uav => format!("device uint *p{i};"),
                    ResClass::Sampler => return Err("root sampler descriptor".into()),
                };
                params.push((*offset, d, 8));
            }
            RootParam::Table { offset, .. } => {
                params.push((*offset, format!("uint p{i};"), 4));
            }
        }
    }
    params.sort_by_key(|p| p.0);
    let mut s = String::from("struct VmmRoot {\n");
    let mut at = 0u32;
    for (k, (off, decl, size)) in params.iter().enumerate() {
        if *off % 4 != 0 || *off < at {
            return Err("root parameter offsets overlap or are misaligned".into());
        }
        if decl.contains('*') && *off % 8 != 0 {
            return Err("root descriptor not 8-byte aligned".into());
        }
        if *off > at {
            let _ = writeln!(s, "    uchar pad{k}[{}];", off.saturating_sub(at));
        }
        let _ = writeln!(s, "    {decl}");
        at = off.saturating_add(*size);
        if at > 4096 {
            return Err("root arguments larger than 4 KiB".into());
        }
    }
    if params.is_empty() {
        s.push_str("    uint unused;\n");
    }
    s.push_str("};\n\n");
    s.push_str(HEAPS_MSL);
    Ok(s)
}

/// `VmmHeaps` at `buffer(RootLayout::heaps_index)`.
pub const HEAPS_MSL: &str = "struct VmmHeaps {\n    device const uchar *res;\n    device const uchar *smp;\n    uint res_count;\n    uint smp_count;\n};\n\n";

/// The 32-byte heap record structs (vmmate-gpu `dheap`): buffers (address, size, stride,
/// counter address), CBVs (address, size) and samplers (`MTLResourceID` at 0); textures get
/// theirs from [`tex_record`].
pub const HEAP_RECORDS_MSL: &str = "struct VmmRecBuf {\n    device uint *va;\n    uint size;\n    uint stride;\n    device atomic_uint *counter;\n    ulong r3;\n};\n\nstruct VmmRecCb {\n    constant uint4 *va;\n    uint size;\n    uint r1;\n    ulong r2;\n    ulong r3;\n};\n\nstruct VmmRecSmp {\n    sampler s;\n    ulong r1;\n    ulong r2;\n    ulong r3;\n};\n\n";

/// The record struct holding texture type `ty` (its `MTLResourceID` at byte 24), added to
/// `types` once; returns its name.
pub fn tex_record(types: &mut String, ty: &str) -> String {
    let key: String = ty
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let name = format!("VmmRecT_{key}");
    if !types.contains(&format!("struct {name} ")) {
        let _ = writeln!(
            types,
            "struct {name} {{\n    ulong r0;\n    ulong r1;\n    ulong r2;\n    {ty} t;\n}};\n"
        );
    }
    name
}

/// D3D12_SAMPLER_FLAG_UINT_BORDER_COLOR.
const FLAG_UINT_BORDER: u32 = 1;
/// D3D12_SAMPLER_FLAG_NON_NORMALIZED_COORDINATES.
const FLAG_NON_NORMALIZED: u32 = 2;
/// D3D12_FILTER: min / mag / mip (2 bits each), anisotropic bit, reduction (2 bits).
const FILTER_BITS: u32 = 0x1ff;
const FILTER_ANISOTROPIC: u32 = 0x40;

fn lod_literal(bits: u32) -> Option<String> {
    let v = f32::from_bits(bits);
    v.is_finite().then(|| format!("{v:?}f"))
}

/// The MSL `constexpr sampler` arguments for a D3D12 static sampler, or None when MSL cannot
/// express it exactly and it keeps a `[[sampler(n)]]` slot: a nonzero MipLODBias, MIRROR_ONCE
/// addressing, minimum / maximum reduction filters, integer border colours, non-normalized
/// coordinates, LOD clamps MSL does not take (negative, inverted, infinite or NaN) and invalid
/// values. D3D12's three float static border colours map exactly (transparent black, opaque
/// black, opaque white); the border colour is given only when an address mode uses it.
pub fn constexpr_sampler(d: &SamplerDesc) -> Option<String> {
    let f = d.filter;
    if f & !FILTER_BITS != 0 {
        return None;
    }
    let (mip, mag, min, reduction) = (f & 3, (f >> 2) & 3, (f >> 4) & 3, (f >> 7) & 3);
    if mip > 1 || mag > 1 || min > 1 || reduction > 1 {
        return None;
    }
    let lin = |b: u32| if b == 1 { "linear" } else { "nearest" };
    let mut a = String::from("coord::normalized");
    for (axis, &m) in ["s", "t", "r"].iter().zip(&d.address) {
        let mode = match m {
            1 => "repeat",
            2 => "mirrored_repeat",
            3 => "clamp_to_edge",
            4 => "clamp_to_border",
            _ => return None,
        };
        let _ = write!(a, ", {axis}_address::{mode}");
    }
    if d.address.contains(&4) {
        if d.flags & FLAG_UINT_BORDER != 0 {
            return None;
        }
        let colour = match d.border {
            0 => "transparent_black",
            1 => "opaque_black",
            2 => "opaque_white",
            _ => return None,
        };
        let _ = write!(a, ", border_color::{colour}");
    }
    if d.flags & !FLAG_UINT_BORDER != 0 {
        // non-normalized coordinates (FLAG_NON_NORMALIZED) or an unknown flag
        let _ = FLAG_NON_NORMALIZED;
        return None;
    }
    if f & FILTER_ANISOTROPIC != 0 {
        if !(1..=16).contains(&d.max_anisotropy) {
            return None;
        }
        let _ = write!(
            a,
            ", mag_filter::linear, min_filter::linear, mip_filter::{}, max_anisotropy({})",
            lin(mip),
            d.max_anisotropy
        );
    } else {
        let _ = write!(
            a,
            ", mag_filter::{}, min_filter::{}, mip_filter::{}",
            lin(mag),
            lin(min),
            lin(mip)
        );
    }
    if reduction == 1 {
        let func = match d.comparison {
            1 => "never",
            2 => "less",
            3 => "equal",
            4 => "less_equal",
            5 => "greater",
            6 => "not_equal",
            7 => "greater_equal",
            8 => "always",
            _ => return None,
        };
        let _ = write!(a, ", compare_func::{func}");
    }
    // +0.0 or -0.0 only
    if d.mip_lod_bias & 0x7fff_ffff != 0 {
        return None;
    }
    let (lo, hi) = (f32::from_bits(d.min_lod), f32::from_bits(d.max_lod));
    if !(lo >= 0.0 && hi >= lo) {
        return None;
    }
    let _ = write!(
        a,
        ", lod_clamp({}, {})",
        lod_literal(d.min_lod)?,
        lod_literal(d.max_lod)?
    );
    Some(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(filter: u32, address: u32) -> SamplerDesc {
        SamplerDesc {
            filter,
            address: [address; 3],
            mip_lod_bias: 0,
            max_anisotropy: 16,
            comparison: 4,
            border: 2,
            min_lod: 0.0f32.to_bits(),
            max_lod: f32::MAX.to_bits(),
            flags: 0,
        }
    }

    /// D3D12DynamicIndexing's pixel shader declares `Texture2D g_txMats[]`
    /// (t1, unbounded) and its root signature backs it with a bounded SRV table (t0..t120); the
    /// array binds to that range with the range's count from its lower bound.
    #[test]
    fn an_unbounded_shader_array_binds_to_a_bounded_range() {
        let table = |count| RootLayout {
            params: vec![RootParam::Table {
                offset: 0,
                ranges: vec![RootRange {
                    class: ResClass::Srv,
                    base: 0,
                    count,
                    space: 0,
                    table_offset: 4,
                }],
                visibility: 5,
            }],
            ..Default::default()
        };
        let all = |_| true;
        assert_eq!(
            locate(&table(121), ResClass::Srv, 0, 1, u32::MAX, &all),
            Some(RootLoc::Table {
                param: 0,
                base: 5,
                count: 120
            })
        );
        assert_eq!(
            locate(&table(u32::MAX), ResClass::Srv, 0, 1, u32::MAX, &all),
            Some(RootLoc::Table {
                param: 0,
                base: 5,
                count: u32::MAX
            })
        );
        assert_eq!(
            locate(&table(1), ResClass::Srv, 0, 1, u32::MAX, &all),
            None,
            "the lower bound past the range"
        );
        assert_eq!(
            locate(&table(121), ResClass::Srv, 0, 1, 121, &all),
            None,
            "a bounded array larger than the range"
        );
        assert_eq!(
            locate(&table(121), ResClass::Srv, 0, 1, 120, &all),
            Some(RootLoc::Table {
                param: 0,
                base: 5,
                count: 120
            })
        );
        assert_eq!(
            locate(&table(121), ResClass::Srv, 1, 1, u32::MAX, &all),
            None,
            "another space"
        );
    }

    #[test]
    fn an_array_spans_contiguous_ranges_of_one_table() {
        let table = |ranges| RootLayout {
            params: vec![RootParam::Table {
                offset: 0,
                ranges,
                visibility: 5,
            }],
            ..Default::default()
        };
        let r = |class, base, count, space, table_offset| RootRange {
            class,
            base,
            count,
            space,
            table_offset,
        };
        let all = |_| true;

        let contiguous = table(vec![
            r(ResClass::Srv, 4, 8, 0, 4),
            r(ResClass::Srv, 0, 4, 0, 0),
        ]);
        assert_eq!(
            locate(&contiguous, ResClass::Srv, 0, 1, u32::MAX, &all),
            Some(RootLoc::Table {
                param: 0,
                base: 1,
                count: 11
            })
        );
        assert!(!clamps_unbounded(&contiguous, ResClass::Srv, 0, 1, &all));
        assert_eq!(
            locate(&contiguous, ResClass::Srv, 0, 2, 9, &all),
            Some(RootLoc::Table {
                param: 0,
                base: 2,
                count: 10
            })
        );
        assert_eq!(locate(&contiguous, ResClass::Srv, 0, 2, 11, &all), None);
        assert!(!splits_table(&contiguous, ResClass::Srv, 0, 2, 11, &all));

        let unbounded_tail = table(vec![
            r(ResClass::Srv, 4, u32::MAX, 0, 4),
            r(ResClass::Srv, 0, 4, 0, 0),
        ]);
        assert_eq!(
            locate(&unbounded_tail, ResClass::Srv, 0, 1, u32::MAX, &all),
            Some(RootLoc::Table {
                param: 0,
                base: 1,
                count: u32::MAX
            })
        );
        assert!(!clamps_unbounded(
            &unbounded_tail,
            ResClass::Srv,
            0,
            1,
            &all
        ));

        let split = table(vec![
            r(ResClass::Srv, 0, 4, 0, 0),
            r(ResClass::Srv, 4, 8, 0, 10),
        ]);
        assert_eq!(
            locate(&split, ResClass::Srv, 0, 1, u32::MAX, &all),
            Some(RootLoc::Table {
                param: 0,
                base: 1,
                count: 3
            })
        );
        assert!(!splits_table(&split, ResClass::Srv, 0, 1, u32::MAX, &all));
        assert!(clamps_unbounded(&split, ResClass::Srv, 0, 1, &all));
        assert_eq!(
            locate(&split, ResClass::Srv, 0, 0, u32::MAX, &all),
            Some(RootLoc::Table {
                param: 0,
                base: 0,
                count: 4
            })
        );
        assert!(!splits_table(&split, ResClass::Srv, 0, 0, u32::MAX, &all));
        assert!(clamps_unbounded(&split, ResClass::Srv, 0, 0, &all));
        assert_eq!(locate(&split, ResClass::Srv, 0, 0, 5, &all), None);
        assert!(splits_table(&split, ResClass::Srv, 0, 0, 5, &all));
        assert_eq!(
            locate(&split, ResClass::Srv, 0, 1, 3, &all),
            Some(RootLoc::Table {
                param: 0,
                base: 1,
                count: 3
            })
        );
        assert!(!splits_table(&split, ResClass::Srv, 0, 1, 3, &all));
        assert!(!matches!(
            lookup(&split, ResClass::Srv, 0, 1, 3, &all),
            Lookup::Clamped(_)
        ));
        assert_eq!(locate(&split, ResClass::Srv, 0, 1, 4, &all), None);
        assert!(splits_table(&split, ResClass::Srv, 0, 1, 4, &all));

        for other in [
            r(ResClass::Srv, 4, 8, 1, 4),
            r(ResClass::Uav, 4, 8, 0, 4),
            r(ResClass::Uav, 4, 8, 0, 10),
        ] {
            let l = table(vec![r(ResClass::Srv, 0, 4, 0, 0), other]);
            assert_eq!(
                locate(&l, ResClass::Srv, 0, 1, u32::MAX, &all),
                Some(RootLoc::Table {
                    param: 0,
                    base: 1,
                    count: 3
                })
            );
            assert!(!splits_table(&l, ResClass::Srv, 0, 1, u32::MAX, &all));
            assert!(!clamps_unbounded(&l, ResClass::Srv, 0, 1, &all));
        }

        for off in [4, 10] {
            let l = table(vec![
                r(ResClass::Srv, 0, 4, 0, 0),
                r(ResClass::Srv, 4, 0, 0, off),
            ]);
            assert_eq!(
                locate(&l, ResClass::Srv, 0, 1, u32::MAX, &all),
                Some(RootLoc::Table {
                    param: 0,
                    base: 1,
                    count: 3
                })
            );
            assert!(!splits_table(&l, ResClass::Srv, 0, 1, u32::MAX, &all));
            assert!(!clamps_unbounded(&l, ResClass::Srv, 0, 1, &all));
        }
    }

    #[test]
    fn default_layout_uses_the_shared_indices() {
        let l = RootLayout::default();
        assert_eq!(l.arg_buffer_index, bindidx::ROOT_ARGS);
        assert_eq!(l.heaps_index, bindidx::ROOT_HEAPS);
    }

    #[test]
    fn constexpr_sampler_mapping_table() {
        let max = "3.4028235e38f";
        let cases: &[(SamplerDesc, Option<String>)] = &[
            // MIN_MAG_MIP_POINT, wrap
            (
                desc(0x00, 1),
                Some(format!(
                    "coord::normalized, s_address::repeat, t_address::repeat, r_address::repeat, mag_filter::nearest, min_filter::nearest, mip_filter::nearest, lod_clamp(0.0f, {max})"
                )),
            ),
            // MIN_MAG_MIP_LINEAR, clamp
            (
                desc(0x15, 3),
                Some(format!(
                    "coord::normalized, s_address::clamp_to_edge, t_address::clamp_to_edge, r_address::clamp_to_edge, mag_filter::linear, min_filter::linear, mip_filter::linear, lod_clamp(0.0f, {max})"
                )),
            ),
            // MIN_POINT_MAG_LINEAR_MIP_POINT (0x04), mirror
            (
                desc(0x04, 2),
                Some(format!(
                    "coord::normalized, s_address::mirrored_repeat, t_address::mirrored_repeat, r_address::mirrored_repeat, mag_filter::linear, min_filter::nearest, mip_filter::nearest, lod_clamp(0.0f, {max})"
                )),
            ),
            // ANISOTROPIC, border opaque white
            (
                desc(0x55, 4),
                Some(format!(
                    "coord::normalized, s_address::clamp_to_border, t_address::clamp_to_border, r_address::clamp_to_border, border_color::opaque_white, mag_filter::linear, min_filter::linear, mip_filter::linear, max_anisotropy(16), lod_clamp(0.0f, {max})"
                )),
            ),
            // COMPARISON_MIN_MAG_LINEAR_MIP_POINT, LESS_EQUAL
            (
                desc(0x94, 3),
                Some(format!(
                    "coord::normalized, s_address::clamp_to_edge, t_address::clamp_to_edge, r_address::clamp_to_edge, mag_filter::linear, min_filter::linear, mip_filter::nearest, compare_func::less_equal, lod_clamp(0.0f, {max})"
                )),
            ),
            // MIRROR_ONCE has no constexpr form
            (desc(0x15, 5), None),
            // MINIMUM / MAXIMUM reductions
            (desc(0x115, 3), None),
            (desc(0x195, 3), None),
            // unknown filter bits, invalid address mode
            (desc(0x215, 3), None),
            (desc(0x15, 0), None),
        ];
        for (d, want) in cases {
            assert_eq!(&constexpr_sampler(d), want, "{d:?}");
        }
        let border = |b: u32| {
            let mut d = desc(0x15, 4);
            d.border = b;
            constexpr_sampler(&d)
        };
        assert!(
            border(0)
                .unwrap()
                .contains("border_color::transparent_black")
        );
        assert!(border(1).unwrap().contains("border_color::opaque_black"));
        assert!(border(2).unwrap().contains("border_color::opaque_white"));
        assert_eq!(border(3), None);
        assert_eq!(border(4), None);
        // the border colour is irrelevant without a border address mode
        let mut d = desc(0x15, 1);
        d.border = 4;
        assert!(constexpr_sampler(&d).is_some());
        // keeps a slot: MipLODBias, UINT border flag with border addressing, non-normalized
        let mut d = desc(0x15, 3);
        d.mip_lod_bias = 0.5f32.to_bits();
        assert_eq!(constexpr_sampler(&d), None);
        d.mip_lod_bias = (-0.0f32).to_bits();
        assert!(constexpr_sampler(&d).is_some());
        let mut d = desc(0x15, 4);
        d.flags = 1;
        assert_eq!(constexpr_sampler(&d), None);
        let mut d = desc(0x15, 3);
        d.flags = 2;
        assert_eq!(constexpr_sampler(&d), None);
        // LOD clamps
        let mut d = desc(0x15, 3);
        d.min_lod = 2.0f32.to_bits();
        d.max_lod = 5.5f32.to_bits();
        assert!(
            constexpr_sampler(&d)
                .unwrap()
                .ends_with("lod_clamp(2.0f, 5.5f)")
        );
        d.min_lod = (-1.0f32).to_bits();
        assert_eq!(constexpr_sampler(&d), None);
        d.min_lod = 6.0f32.to_bits();
        assert_eq!(constexpr_sampler(&d), None);
        d.min_lod = 0;
        d.max_lod = f32::NAN.to_bits();
        assert_eq!(constexpr_sampler(&d), None);
        d.max_lod = f32::INFINITY.to_bits();
        assert_eq!(constexpr_sampler(&d), None);
        // anisotropy out of range, comparison function NONE
        let mut d = desc(0x55, 1);
        d.max_anisotropy = 0;
        assert_eq!(constexpr_sampler(&d), None);
        let mut d = desc(0x95, 1);
        d.comparison = 0;
        assert_eq!(constexpr_sampler(&d), None);
        // all eight comparison functions
        let funcs = [
            "never",
            "less",
            "equal",
            "less_equal",
            "greater",
            "not_equal",
            "greater_equal",
            "always",
        ];
        for (i, f) in funcs.iter().enumerate() {
            let mut d = desc(0x80, 1);
            d.comparison = i as u32 + 1;
            assert!(
                constexpr_sampler(&d)
                    .unwrap()
                    .contains(&format!("compare_func::{f},"))
            );
        }
    }
}
