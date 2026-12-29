//! Direct3D 11 feature answers from a contract (docs/designs/d3d11-caps.md, block CF1).
//!
//! What `CheckFeatureSupport` answers beyond today's is computed here from:
//! - [`Mode`]: `VMMATE_D3D11_CAPS` (`current`, the default: today's answers and methods;
//!   `next`: the contract's; `legacy`: today's, the kill switch once `next` is the default).
//!   The same enum as `VMMATE_D3D12_CAPS` (`vmmate_d3d12::caps::Mode`).
//! - [`Host`]: what the GPU process said in its hello (protocol 1.22): the GPU's read-write
//!   texture tier and whether its copies handle overlapping regions. No hello: the answers that
//!   need one stay FALSE.
//! - the contract ([`CONTRACT`]): every field `next` raises names its source (Wine 11.18's d3d11,
//!   the floor; DXVK where we honour it; the host), the tests that prove it and its known gaps;
//!   every field kept FALSE that Wine or DXVK raise names why, and the translator refusal that
//!   blocks it when there is one. The tests below fail when a named test is gone, when a blocker
//!   refusal is gone (the feature runs now: the row is stale), or when an answer has no row.
//!
//! Nothing here is keyed on a chip name (M1 is the baseline; facts come from the hello).

pub use vmmate_d3d12::caps::Mode;

/// D3D_FEATURE_LEVEL_11_0.
pub const FL_11_0: u32 = 0xb000;

/// The host facts the answers depend on (from the GPU process's hello).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Host {
    /// Metal read-write texture tier 2 (hello flag `READ_WRITE_TIER2`).
    pub read_write_tier2: bool,
    /// The GPU process copies overlapping regions of one resource through staging (hello
    /// flag `COPY_OVERLAP`).
    pub copy_overlap: bool,
}

impl Host {
    /// From a hello's flags (`vmmate_gpucmd::hello_flags`); None (no hello): nothing.
    pub fn from_hello(flags: Option<u32>) -> Host {
        use vmmate_gpucmd::hello_flags as f;
        let Some(flags) = flags else {
            return Host::default();
        };
        Host {
            read_write_tier2: flags & f::READ_WRITE_TIER2 != 0,
            copy_overlap: flags & f::COPY_OVERLAP != 0,
        }
    }
}

/// The D3D11 answers `next` changes, and whether the methods behind them run (every field
/// FALSE in `current` and `legacy`: today's answers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answers {
    pub mode: Mode,
    /// ClearView, deferred-context discards and ClearView, default textures with CPU access,
    /// Write/ReadFromSubresource run (`next`).
    pub methods: bool,
    /// OPTIONS.MapNoOverwriteOnDynamicConstantBuffer.
    pub map_no_overwrite_cb: bool,
    /// OPTIONS.MapNoOverwriteOnDynamicBufferSRV.
    pub map_no_overwrite_srv: bool,
    /// THREADING.DriverCommandLists.
    pub driver_command_lists: bool,
    /// OPTIONS.DiscardAPIsSeenByDriver.
    pub discard_apis: bool,
    /// OPTIONS.ClearView.
    pub clear_view: bool,
    /// OPTIONS.CopyWithOverlap.
    pub copy_with_overlap: bool,
    /// OPTIONS2.TypedUAVLoadAdditionalFormats (and FORMAT_SUPPORT2 UAV_TYPED_LOAD for
    /// [`TYPED_LOAD_FORMATS`]).
    pub typed_uav_load_additional: bool,
    /// OPTIONS2.MapOnDefaultTextures.
    pub map_on_default_textures: bool,
}

/// The answers for `mode` on a device of feature level `level` (D3D_FEATURE_LEVEL value) and
/// `host` (None: no hello).
pub fn answers(mode: Mode, level: u32, host: Option<&Host>) -> Answers {
    let next = mode == Mode::Next;
    let fl11 = level >= FL_11_0;
    Answers {
        mode,
        methods: next,
        map_no_overwrite_cb: next,
        map_no_overwrite_srv: next,
        driver_command_lists: next,
        discard_apis: next,
        clear_view: next,
        copy_with_overlap: next && host.is_some_and(|h| h.copy_overlap),
        typed_uav_load_additional: next && fl11 && host.is_some_and(|h| h.read_write_tier2),
        map_on_default_textures: next && fl11,
    }
}

impl Answers {
    /// Every answer that differs from today's, by contract row name: each must have a row.
    pub fn raised(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        for (on, name) in [
            (
                self.map_no_overwrite_cb,
                "OPTIONS.MapNoOverwriteOnDynamicConstantBuffer",
            ),
            (
                self.map_no_overwrite_srv,
                "OPTIONS.MapNoOverwriteOnDynamicBufferSRV",
            ),
            (self.driver_command_lists, "THREADING.DriverCommandLists"),
            (self.discard_apis, "OPTIONS.DiscardAPIsSeenByDriver"),
            (self.clear_view, "OPTIONS.ClearView"),
            (self.copy_with_overlap, "OPTIONS.CopyWithOverlap"),
            (
                self.typed_uav_load_additional,
                "OPTIONS2.TypedUAVLoadAdditionalFormats",
            ),
            (
                self.map_on_default_textures,
                "OPTIONS2.MapOnDefaultTextures",
            ),
        ] {
            if on {
                v.push(name);
            }
        }
        v
    }
}

/// D3D's TypedUAVLoadAdditionalFormats set beyond R32_FLOAT/UINT/SINT (which every device
/// loads): RGBA32 F/U/I, RGBA16 F/U/I, RGBA8 UNORM/U/I, R16 F/U/I, R8 UNORM/U/I. Exactly
/// Metal's read-write texture tier 2 formats.
pub const TYPED_LOAD_FORMATS: [u32; 15] = [2, 3, 4, 10, 12, 14, 28, 30, 32, 54, 57, 59, 61, 62, 64];

/// D3D11_FORMAT_SUPPORT2_UAV_TYPED_LOAD.
pub const UAV_TYPED_LOAD: u32 = 0x40;

/// FORMAT_SUPPORT2 for format `f` as `a` answers it, from today's answer `today` (format.rs
/// `format_support2`): typed loads added for the tier-2 formats the device stores typed.
pub fn format_support2(f: u32, today: u32, a: &Answers) -> u32 {
    const UAV_TYPED_STORE: u32 = 0x80;
    if a.typed_uav_load_additional
        && today & UAV_TYPED_STORE != 0
        && TYPED_LOAD_FORMATS.contains(&f)
    {
        today | UAV_TYPED_LOAD
    } else {
        today
    }
}

/// Where one Write/ReadFromSubresource box lies in a mapped subresource: the offset of its
/// first byte, the bytes of each of its block rows, block rows per slice and slices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub offset: usize,
    pub row_bytes: usize,
    pub rows: usize,
    pub slices: usize,
}

/// The span of box `b` ([left, top, front, right, bottom, back] in texels) of a subresource
/// of `extent` texels stored in square blocks of `block` texels and `block_bytes` bytes,
/// mapped at `pitches` (row, slice) over `len` bytes. None for an empty box, one outside the
/// extent or off block boundaries (right and bottom may end at the extent's edge), or one
/// whose rows do not all fit the mapping.
pub fn box_span(
    b: [u32; 6],
    extent: (u32, u32, u32),
    block: u32,
    block_bytes: usize,
    pitches: (usize, usize),
    len: usize,
) -> Option<Span> {
    let [l, t, f, r, bottom, back] = b;
    let (w, h, d) = extent;
    let block = block.max(1);
    if l >= r || t >= bottom || f >= back || r > w || bottom > h || back > d || block_bytes == 0 {
        return None;
    }
    let edge = |v: u32, end: u32| v.is_multiple_of(block) || v == end;
    if !l.is_multiple_of(block) || !t.is_multiple_of(block) || !edge(r, w) || !edge(bottom, h) {
        return None;
    }
    let (row, slice) = pitches;
    let row_bytes = ((r - l).div_ceil(block) as usize).checked_mul(block_bytes)?;
    let rows = (bottom - t).div_ceil(block) as usize;
    let slices = (back - f) as usize;
    let first = ((l / block) as usize).checked_mul(block_bytes)?;
    if first.checked_add(row_bytes)? > row && rows > 1 {
        return None;
    }
    let offset = (f as usize)
        .checked_mul(slice)?
        .checked_add(((t / block) as usize).checked_mul(row)?)?
        .checked_add(first)?;
    let end = offset
        .checked_add((slices - 1).checked_mul(slice)?)?
        .checked_add((rows - 1).checked_mul(row)?)?
        .checked_add(row_bytes)?;
    (end <= len).then_some(Span {
        offset,
        row_bytes,
        rows,
        slices,
    })
}

/// The byte ranges where `new` differs from `old`, in 64-byte granules (adjacent ones
/// merged, the last clipped to the length); everything when the lengths differ. A deferred
/// NO_OVERWRITE map replays only these, so ring slots the GPU may still read are not
/// rewritten.
pub fn changed_ranges(old: &[u8], new: &[u8]) -> Vec<std::ops::Range<usize>> {
    if old.len() != new.len() {
        return std::iter::once(0..new.len()).collect();
    }
    const GRANULE: usize = 64;
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    for (i, (a, b)) in old.chunks(GRANULE).zip(new.chunks(GRANULE)).enumerate() {
        if a == b {
            continue;
        }
        let (start, end) = (i * GRANULE, i * GRANULE + b.len());
        match out.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => out.push(start..end),
        }
    }
    out
}

/// A test that proves a row: `<crate dir under crates/>/<file>::<fn>`.
pub type TestRef = &'static str;

/// One contract row.
#[derive(Debug)]
pub struct Row {
    /// The D3D11 feature field.
    pub cap: &'static str,
    /// Who answers it TRUE: "Wine 11.18" (the floor), "DXVK" or "host".
    pub source: &'static str,
    /// What `next` answers for it (on a hello with every flag, at feature level 11_0).
    pub claimed: fn(&Answers) -> bool,
    /// Tests that must exist for a claimed row (at least one).
    pub tests: &'static [TestRef],
    /// Translator refusal texts (vmmate-dxbc string literals) that keep an unclaimed row
    /// unclaimed: when one is gone the translator runs the feature and the row is stale.
    pub blockers: &'static [&'static str],
    /// Known holes under a claimed row (what still does not behave as on Windows).
    pub gaps: &'static [&'static str],
    pub why: &'static str,
}

const NO_OVERWRITE_TESTS: &[TestRef] = &[
    "vmmate-d3d/src/com/caps11_tests.rs::no_overwrite_appends_on_dynamic_constant_and_srv_buffers",
    "vmmate-d3d/src/recorder_tests.rs::inline_constant_buffer_ring_appends_without_waits",
    "vmmate-d3d/src/com/caps11_tests.rs::deferred_no_overwrite_ring_keeps_earlier_slots",
];

/// The contract: every field `next` raises, and the ones Wine or DXVK raise that it keeps low.
pub const CONTRACT: &[Row] = &[
    Row {
        cap: "OPTIONS.MapNoOverwriteOnDynamicConstantBuffer",
        source: "Wine 11.18",
        claimed: |a| a.map_no_overwrite_cb,
        tests: NO_OVERWRITE_TESTS,
        blockers: &[],
        // 4-16 KiB dynamic buffers upload whole at Unmap (DM1's DYN_MIN): no wait, a copy
        gaps: &["dynamic buffers of 4-16 KiB upload the whole buffer at each Unmap"],
        why: "D3D11.1 constant-buffer rings append with NO_OVERWRITE: in place from 16 KiB \
              (DynMem keeps its region), inline at 4 KiB and below; never a rename or a wait",
    },
    Row {
        cap: "OPTIONS.MapNoOverwriteOnDynamicBufferSRV",
        source: "Wine 11.18",
        claimed: |a| a.map_no_overwrite_srv,
        tests: NO_OVERWRITE_TESTS,
        blockers: &[],
        gaps: &["dynamic buffers of 4-16 KiB upload the whole buffer at each Unmap"],
        why: "the same Map path as any dynamic buffer: resdesc::map_ok takes NO_OVERWRITE",
    },
    Row {
        cap: "THREADING.DriverCommandLists",
        source: "Wine 11.18",
        claimed: |a| a.driver_command_lists,
        tests: &[
            "vmmate-d3d/src/com/caps11_tests.rs::deferred_discards_and_clear_view_replay_in_order",
            "vmmate-d3d/src/com/indirect_tests.rs::deferred_indirect_draws_replay",
        ],
        blockers: &[],
        gaps: &[],
        why: "deferred contexts record calls and ExecuteCommandList replays them in order; Wine \
              answers TRUE for Tomb Raider 2013 and Deus Ex: Human Revolution",
    },
    Row {
        cap: "OPTIONS.DiscardAPIsSeenByDriver",
        source: "DXVK",
        claimed: |a| a.discard_apis,
        tests: &[
            "vmmate-d3d/src/com/caps11_tests.rs::deferred_discards_and_clear_view_replay_in_order",
            "vmmate-d3d/src/recorder_tests.rs::discard_ends_the_pass_after_pending_clears",
        ],
        blockers: &[],
        // DiscardView1 with rectangles keeps the contents (always valid)
        gaps: &[],
        why: "discards reach the executor as Ext::Discard (DontCare loads and stores) from \
              the immediate and, under next, deferred contexts",
    },
    Row {
        cap: "OPTIONS.ClearView",
        source: "DXVK",
        claimed: |a| a.clear_view,
        tests: &[
            "vmmate-d3d/src/clearpack.rs::rect_plans_clamp_drop_and_cover",
            "vmmate-d3d/src/clearpack.rs::integer_views_take_integral_floats",
            "vmmate-d3d/src/com/caps11_tests.rs::clear_view_clears_whole_views_and_rectangles",
            "vmmate-d3d/src/com/caps11_tests.rs::clear_view_drops_invalid_calls",
            "vmmate-d3d/src/recorder_tests.rs::rect_clear_after_a_pending_clear_keeps_order",
        ],
        blockers: &[],
        gaps: &[
            "multisampled render-target views with partial rectangles (nothing written)",
            "rectangles on buffer and 3D render-target views and 3D UAVs (whole views clear)",
            "views of a device without a GPU executor: the CPU copy is not cleared",
        ],
        why: "whole RTVs clear by load action, whole UAVs by the UAV clear; rectangles upload \
              the encoded texel after the clears before them; depth-stencil views are dropped",
    },
    Row {
        cap: "OPTIONS.CopyWithOverlap",
        source: "DXVK",
        claimed: |a| a.copy_with_overlap,
        tests: &["vmmate-gpu/src/transfer.rs::overlapping_copy_regions_are_detected"],
        blockers: &[],
        gaps: &[
            "overlapping copies within a multisampled, compressed or depth-stencil subresource",
        ],
        why: "the GPU process (hello COPY_OVERLAP) copies overlapping regions of one resource \
              through staging; Metal blits need disjoint regions",
    },
    Row {
        cap: "OPTIONS2.TypedUAVLoadAdditionalFormats",
        source: "host",
        claimed: |a| a.typed_uav_load_additional,
        tests: &[
            "vmmate-d3d/src/d3d11caps.rs::typed_loads_follow_the_tier_2_hello",
            "vmmate-dxbc/tests/translate.rs::typed_uav_access_follows_use",
        ],
        blockers: &[],
        gaps: &[],
        why: "ld_uav_typed is a read of an access::read_write texture; Metal tier 2 (every \
              Apple GPU, from the hello) reads exactly these 18 formats",
    },
    Row {
        cap: "OPTIONS2.MapOnDefaultTextures",
        source: "DXVK",
        claimed: |a| a.map_on_default_textures,
        tests: &[
            "vmmate-d3d/src/com/caps11_tests.rs::default_textures_map_null_and_take_write_and_read",
        ],
        blockers: &[],
        gaps: &["ROW_MAJOR and 64K_STANDARD_SWIZZLE layouts (E_INVALIDARG)"],
        why: "default textures with CPU access map without a pointer: Map(READ) reads back once, \
              Write/ReadFromSubresource use that copy, Unmap uploads what was written",
    },
    // ---- kept FALSE
    Row {
        cap: "OPTIONS.FlagsForUpdateAndCopySeenByDriver",
        source: "DXVK",
        claimed: |_| false,
        tests: &[],
        blockers: &[],
        gaps: &[],
        why: "the copy flags do not reach the executor: an UpdateSubresource1(NO_OVERWRITE) \
              append while the GPU is busy renames the whole buffer",
    },
    Row {
        cap: "OPTIONS2.UnifiedMemoryArchitecture",
        source: "host",
        claimed: |_| false,
        tests: &[],
        blockers: &[],
        gaps: &[],
        why: "every Apple GPU is UMA, but D3D11 Map on default resources reads back and uploads \
              (not in place); DXVK answers FALSE too",
    },
    Row {
        cap: "OPTIONS1.ClearViewAlsoSupportsDepthOnlyFormats",
        source: "DXVK",
        claimed: |_| false,
        tests: &[],
        blockers: &[],
        gaps: &[],
        why: "ClearView drops depth-stencil views (partial rectangles need a draw-based clear)",
    },
    Row {
        cap: "OPTIONS.SAD4ShaderInstructions",
        source: "DXVK",
        claimed: |_| false,
        tests: &[],
        blockers: &["msad (masked sum of absolute differences)"],
        gaps: &[],
        why: "the DXBC translator refuses msad",
    },
    Row {
        cap: "OPTIONS.UAVOnlyRenderingForcedSampleCount / MultisampleRTVWithForcedSampleCountOne",
        source: "DXVK",
        claimed: |_| false,
        tests: &[],
        blockers: &[],
        gaps: &[],
        why: "the rasterizer state keeps ForcedSampleCount; the executor does not honour it",
    },
    Row {
        cap: "OPTIONS.OutputMergerLogicOp",
        source: "DXVK",
        claimed: |_| false,
        tests: &[],
        blockers: &[],
        gaps: &[],
        why: "Metal has no logic ops",
    },
    Row {
        cap: "OPTIONS1.MinMaxFiltering",
        source: "DXVK",
        claimed: |_| false,
        tests: &[],
        blockers: &[],
        gaps: &[],
        why: "Metal samplers have no min/max reduction",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    fn all_flags() -> Host {
        Host {
            read_write_tier2: true,
            copy_overlap: true,
        }
    }

    /// Sources that hold the contract's tests and blockers (compiled in, so the check runs
    /// the same under Wine as on the host).
    fn source(path: &str) -> Option<&'static str> {
        Some(match path {
            "vmmate-d3d/src/clearpack.rs" => include_str!("clearpack.rs"),
            "vmmate-d3d/src/d3d11caps.rs" => include_str!("d3d11caps.rs"),
            "vmmate-d3d/src/recorder_tests.rs" => include_str!("recorder_tests.rs"),
            "vmmate-d3d/src/com/caps11_tests.rs" => include_str!("com/caps11_tests.rs"),
            "vmmate-d3d/src/com/indirect_tests.rs" => include_str!("com/indirect_tests.rs"),
            "vmmate-gpu/src/transfer.rs" => include_str!("../../vmmate-gpu/src/transfer.rs"),
            "vmmate-dxbc/tests/translate.rs" => {
                include_str!("../../vmmate-dxbc/tests/translate.rs")
            }
            _ => return None,
        })
    }

    const DXBC_MSL: &str = include_str!("../../vmmate-dxbc/src/msl/mod.rs");

    #[test]
    fn current_and_legacy_answer_today() {
        for mode in [Mode::Current, Mode::Legacy] {
            let a = answers(mode, FL_11_0, Some(&all_flags()));
            assert!(a.raised().is_empty(), "{mode:?}: {a:?}");
            assert!(!a.methods);
        }
        assert_eq!(Mode::parse(None), Mode::Current);
        assert_eq!(Mode::parse(Some("next")), Mode::Next);
    }

    #[test]
    fn next_raises_the_wine_floor_without_a_hello() {
        let a = answers(Mode::Next, FL_11_0, None);
        assert!(a.methods && a.map_no_overwrite_cb && a.map_no_overwrite_srv);
        assert!(a.driver_command_lists && a.discard_apis && a.clear_view);
        assert!(a.map_on_default_textures);
        // the host answers need the hello
        assert!(!a.copy_with_overlap && !a.typed_uav_load_additional);
        assert_eq!(
            a,
            answers(Mode::Next, FL_11_0, Some(&Host::from_hello(None)))
        );
        let full = answers(Mode::Next, FL_11_0, Some(&all_flags()));
        assert!(full.copy_with_overlap && full.typed_uav_load_additional);
        // feature level 10_1: no default-texture maps, no typed loads (D3D11's rule)
        let fl10 = answers(Mode::Next, 0xa100, Some(&all_flags()));
        assert!(!fl10.map_on_default_textures && !fl10.typed_uav_load_additional);
        assert!(fl10.map_no_overwrite_cb && fl10.clear_view);
    }

    #[test]
    fn typed_loads_follow_the_tier_2_hello() {
        use vmmate_gpucmd::hello_flags as f;
        let tier2 = Host::from_hello(Some(f::UNIFIED_MEMORY | f::READ_WRITE_TIER2));
        assert!(tier2.read_write_tier2 && !tier2.copy_overlap);
        let on = answers(Mode::Next, FL_11_0, Some(&tier2));
        let off = answers(
            Mode::Next,
            FL_11_0,
            Some(&Host::from_hello(Some(f::UNIFIED_MEMORY))),
        );
        let store = 0x80;
        for f in TYPED_LOAD_FORMATS {
            assert_eq!(
                format_support2(f, store, &on),
                store | UAV_TYPED_LOAD,
                "{f}"
            );
            assert_eq!(format_support2(f, store, &off), store, "{f}");
        }
        // R32 keeps its own answer; formats the device does not store typed get nothing
        assert_eq!(format_support2(41, 0xc0, &on), 0xc0);
        assert_eq!(format_support2(28, 0, &on), 0);
        // BGRA8 is not in the set
        assert_eq!(format_support2(87, store, &on), store);
        assert_eq!(TYPED_LOAD_FORMATS.len() + 3, 18);
    }

    #[test]
    fn boxes_span_mapped_subresources() {
        // 16x8 RGBA8, row pitch 64, one slice of 512
        let span = |b| box_span(b, (16, 8, 1), 1, 4, (64, 512), 512);
        assert_eq!(
            span([0, 0, 0, 16, 8, 1]),
            Some(Span {
                offset: 0,
                row_bytes: 64,
                rows: 8,
                slices: 1
            })
        );
        assert_eq!(
            span([2, 3, 0, 5, 4, 1]),
            Some(Span {
                offset: 3 * 64 + 8,
                row_bytes: 12,
                rows: 1,
                slices: 1
            })
        );
        // empty, outside, a slice past the end
        for b in [
            [2, 3, 0, 2, 4, 1],
            [0, 0, 0, 17, 1, 1],
            [0, 0, 0, 1, 9, 1],
            [0, 0, 1, 1, 1, 2],
        ] {
            assert_eq!(span(b), None, "{b:?}");
        }
        // BC1 (4x4 blocks of 8 bytes) 10x10: 3 block rows of 24 bytes; edges may end at 10
        let bc = |b| box_span(b, (10, 10, 1), 4, 8, (24, 72), 72);
        assert_eq!(
            bc([4, 4, 0, 10, 10, 1]),
            Some(Span {
                offset: 24 + 8,
                row_bytes: 16,
                rows: 2,
                slices: 1
            })
        );
        assert_eq!(bc([1, 0, 0, 4, 4, 1]), None, "left off a block boundary");
        assert_eq!(bc([0, 0, 0, 6, 4, 1]), None, "right off a block boundary");
        // a 3D subresource: slices at the slice pitch, and a mapping too short for them
        let v = box_span([0, 0, 1, 4, 4, 3], (4, 4, 4), 1, 4, (16, 64), 256);
        assert_eq!(
            v,
            Some(Span {
                offset: 64,
                row_bytes: 16,
                rows: 4,
                slices: 2
            })
        );
        assert_eq!(
            box_span([0, 0, 1, 4, 4, 3], (4, 4, 4), 1, 4, (16, 64), 191),
            None
        );
        // pitches that do not hold a row
        assert_eq!(
            box_span([0, 0, 0, 4, 2, 1], (4, 2, 1), 1, 4, (8, 16), 16),
            None
        );
    }

    /// Random boxes, extents and pitches: every span stays inside the mapping (the property
    /// Write/ReadFromSubresource's copies rely on), with no overflow panic (debug builds).
    #[test]
    fn random_boxes_stay_inside_the_mapping() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % m) as u32
        };
        let edge = [0, 1, 3, 4, 5, 16, 1 << 14, u32::MAX];
        for _ in 0..20_000 {
            let mut b = [0u32; 6];
            for v in &mut b {
                *v = if next(4) == 0 {
                    edge[next(8) as usize]
                } else {
                    next(40)
                };
            }
            let extent = (next(40), next(40), next(6));
            let block = [1, 4][next(2) as usize];
            let bb = [0usize, 1, 4, 8, 16][next(5) as usize];
            let pitches = (next(400) as usize, next(20_000) as usize);
            let len = if next(3) == 0 {
                usize::MAX
            } else {
                next(40_000) as usize
            };
            if let Some(s) = box_span(b, extent, block, bb, pitches, len) {
                let last = s.offset + (s.slices - 1) * pitches.1 + (s.rows - 1) * pitches.0;
                assert!(
                    last + s.row_bytes <= len,
                    "{b:?} {extent:?} {pitches:?} {s:?}"
                );
                assert!(s.rows == 1 || s.row_bytes <= pitches.0, "{s:?}");
            }
        }
    }

    #[test]
    fn changed_ranges_cover_every_difference() {
        let old = vec![0u8; 300];
        let mut new = old.clone();
        assert!(changed_ranges(&old, &new).is_empty());
        new[5] = 1;
        new[70] = 1;
        new[299] = 1;
        assert_eq!(changed_ranges(&old, &new), [0..128, 256..300]);
        assert_eq!(
            changed_ranges(&old[..10], &new),
            std::iter::once(0..300).collect::<Vec<_>>()
        );
        // every differing byte is inside a range, random cases
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..2000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let n = (x % 700) as usize;
            let a: Vec<u8> = (0..n).map(|i| (i as u64 ^ x) as u8 & 3).collect();
            let b: Vec<u8> = (0..n).map(|i| (i as u64 ^ (x >> 9)) as u8 & 3).collect();
            let rs = changed_ranges(&a, &b);
            for i in 0..n {
                if a[i] != b[i] {
                    assert!(rs.iter().any(|r| r.contains(&i)), "{i} {rs:?}");
                }
            }
            assert!(rs.iter().all(|r| r.end <= n && r.start < r.end));
        }
    }

    #[test]
    fn contract_rows_match_the_code() {
        let full = answers(Mode::Next, FL_11_0, Some(&all_flags()));
        for cap in full.raised() {
            let row = CONTRACT.iter().find(|r| r.cap == cap);
            let row = row.unwrap_or_else(|| panic!("{cap}: raised without a contract row"));
            assert!(
                (row.claimed)(&full),
                "{cap}: raised but its row does not claim it"
            );
        }
        for row in CONTRACT {
            let claimed = (row.claimed)(&full);
            assert!(
                ["Wine 11.18", "DXVK", "host"].contains(&row.source),
                "{}: source {}",
                row.cap,
                row.source
            );
            if claimed {
                assert!(
                    full.raised().contains(&row.cap),
                    "{}: claimed, not raised",
                    row.cap
                );
                assert!(!row.tests.is_empty(), "{}: claimed without a test", row.cap);
                assert!(
                    row.blockers.is_empty(),
                    "{}: claimed with blockers",
                    row.cap
                );
            } else {
                assert!(row.tests.is_empty() && row.gaps.is_empty(), "{}", row.cap);
            }
            for t in row.tests {
                let (file, name) = t.split_once("::").expect("file::fn");
                let body = source(file).unwrap_or_else(|| panic!("{t}: source not listed"));
                assert!(body.contains(&format!("fn {name}(")), "{t}: no such test");
            }
            for b in row.blockers {
                assert!(
                    DXBC_MSL.contains(b),
                    "{}: blocker {b:?} is gone from vmmate-dxbc: the row is stale",
                    row.cap
                );
            }
        }
    }
}
