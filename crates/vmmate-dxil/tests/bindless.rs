//! Heap ranges of the slot model (d3d12.md 12.19-12.20): unbounded arrays in register spaces
//! read through descriptor heap records at `[[buffer(29)]]` (tests/bindless/bindless.hlsl).
//! The GPU side runs in vmmate-gpu tests/bindless.rs.

use vmmate_dxil::Options;
use vmmate_dxil::meta::ResClass;
use vmmate_dxil::msl::{Binding, HEAP_TABLE, SlotRange, heap_of, slot_of};

fn cso(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/tests/bindless/bindless-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

fn heap(class: ResClass, space: u32, table: u32) -> SlotRange {
    SlotRange {
        class,
        space,
        lower: 0,
        count: u32::MAX,
        slot: HEAP_TABLE | table,
    }
}

/// Spaces 1-6 as heap tables 0-5; the cbuffer in slot 0.
pub fn map() -> Vec<SlotRange> {
    vec![
        heap(ResClass::Srv, 1, 0),
        heap(ResClass::Srv, 2, 1),
        heap(ResClass::Srv, 3, 2),
        heap(ResClass::Srv, 4, 3),
        heap(ResClass::Sampler, 1, 0),
        heap(ResClass::Uav, 5, 4),
        heap(ResClass::Uav, 6, 5),
        SlotRange {
            class: ResClass::Cbv,
            space: 0,
            lower: 0,
            count: 1,
            slot: 0,
        },
    ]
}

#[test]
fn heap_of_and_slot_of_split_the_map() {
    let m = map();
    assert_eq!(
        heap_of(&m, ResClass::Srv, 2, 0, u32::MAX),
        Some((1, 0, u32::MAX))
    );
    assert_eq!(heap_of(&m, ResClass::Srv, 2, 7, 1), Some((1, 7, u32::MAX)));
    assert_eq!(heap_of(&m, ResClass::Cbv, 0, 0, 1), None);
    assert_eq!(
        slot_of(Some(&m), ResClass::Srv, 2, 0, 1),
        None,
        "heap ranges bind no slot"
    );
    assert_eq!(slot_of(Some(&m), ResClass::Cbv, 0, 0, 1), Some((0, 1)));
    // a bounded heap range: the room left, refused past it
    let b = [SlotRange {
        class: ResClass::Srv,
        space: 0,
        lower: 10,
        count: 200,
        slot: HEAP_TABLE | 3,
    }];
    assert_eq!(heap_of(&b, ResClass::Srv, 0, 15, 1), Some((3, 5, 195)));
    assert_eq!(heap_of(&b, ResClass::Srv, 0, 15, 196), None);
    assert_eq!(heap_of(&b, ResClass::Srv, 0, 210, 1), None);
    assert_eq!(heap_of(&b, ResClass::Srv, 0, 9, 1), None);
}

#[test]
fn unbounded_arrays_read_heap_records() {
    let opts = Options {
        binding: Binding::SlotMap(map()),
        ..Default::default()
    };
    // the slot model alone refuses unbounded arrays in spaces
    assert!(vmmate_dxil::translate(&cso("cs"), &Options::default()).is_err());
    let t = vmmate_dxil::translate(&cso("cs"), &opts).unwrap();
    assert!(t.heap_args && t.heap_uavs);
    let s = &t.source;
    assert!(
        s.contains("constant VmmHeapArgs &vmm_ha [[buffer(29)]]"),
        "{s}"
    );
    // every index is clamped into the heap (record `count` is the null record), the sum in
    // 64 bits (a base of u32::MAX or a wrapped index lands on the null record)
    assert!(s.contains("ulong(vmm_ha.res_count)"), "{s}");
    assert!(s.contains("ulong(vmm_ha.smp_count)"), "{s}");
    assert!(s.contains("ulong(vmm_ha.base[4])"), "{s}");
    assert!(s.contains("vmm_ha.base[4]"), "{s}");
    // only the cbuffer binds a slot
    assert!(
        t.resources.iter().all(|r| r.class == ResClass::Cbv),
        "{:?}",
        t.resources
    );
    assert_eq!(t.constant_buffers.len(), 1);
    let p = vmmate_dxil::translate(&cso("ps"), &opts).unwrap();
    assert!(p.heap_args && !p.heap_uavs);
    let v = vmmate_dxil::translate(&cso("vs"), &opts).unwrap();
    assert!(!v.heap_args);
}

/// `VMM_DUMP_DIR=<dir> cargo test --test bindless dump`: writes the MSL for inspection.
#[test]
fn dump() {
    let Ok(dir) = std::env::var("VMM_DUMP_DIR") else {
        return;
    };
    let opts = Options {
        binding: Binding::SlotMap(map()),
        ..Default::default()
    };
    for n in ["cs", "ps"] {
        let t = vmmate_dxil::translate(&cso(n), &opts).unwrap();
        std::fs::write(format!("{dir}/bindless-{n}.metal"), &t.source).unwrap();
    }
}

/// SM 6.6 `ResourceDescriptorHeap` / `SamplerDescriptorHeap` with a slot map: absolute
/// record indices into the stage's heaps at buffer(29), clamped to the null record.
#[test]
fn sm66_dynamic_resources_read_the_stage_heaps() {
    let read = |e: &str| {
        let p = format!(
            "{}/tests/corpus/feature/sm66_bindless-{e}.cso",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&p).unwrap_or_else(|err| panic!("{p}: {err}"))
    };
    let map = vec![SlotRange {
        class: ResClass::Cbv,
        space: 0,
        lower: 0,
        count: 1,
        slot: 0,
    }];
    let opts = Options {
        binding: Binding::SlotMap(map),
        ..Default::default()
    };
    // the plain slot model still refuses them
    assert!(vmmate_dxil::translate(&read("CSMain"), &Options::default()).is_err());
    for e in ["CSMain", "PSMain"] {
        let t = vmmate_dxil::translate(&read(e), &opts).unwrap_or_else(|err| panic!("{e}: {err}"));
        assert!(t.heap_args && t.dynamic_heap, "{e}");
        assert!(
            t.source.contains("< vmm_ha.res_count ? "),
            "{e}: {}",
            t.source
        );
        assert!(!t.source.contains("vmm_heaps"), "{e}");
    }
}

/// SM 6.6 dynamic resources: writes are classified per handle by the ops on it, in every stage
/// (tests/heapw/heapw.hlsl; design d3d12.md 12.28). `heap_uavs` drives the executor's
/// tessellation pre-pass hoisting and its heap hazard declarations.
#[test]
fn sm66_heap_writes_are_classified_per_handle() {
    let bytes = |e: &str| {
        let p = format!("{}/tests/heapw/heapw-{e}.cso", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(&p).unwrap_or_else(|err| panic!("{p}: {err}"))
    };
    let opts = Options {
        binding: Binding::SlotMap(vec![
            SlotRange {
                class: ResClass::Cbv,
                space: 0,
                lower: 0,
                count: 1,
                slot: 0,
            },
            // cs_read's bound u0: its writes are not heap writes
            SlotRange {
                class: ResClass::Uav,
                space: 0,
                lower: 0,
                count: 1,
                slot: 0,
            },
        ]),
        ..Default::default()
    };
    // vertex, pixel and compute shaders through the plain translator
    for (e, writes) in [
        ("vs_write", true),
        ("vs_read", false),
        ("ps_merge", true),
        ("ps_merge_read", false),
        ("cs_read", false),
    ] {
        let t = vmmate_dxil::translate(&bytes(e), &opts).unwrap_or_else(|err| panic!("{e}: {err}"));
        assert!(t.heap_args && t.dynamic_heap, "{e}");
        assert_eq!(t.heap_uavs, writes, "{e}");
    }
    // hull (with its patch-constant function) and domain shaders as pipeline creation sees them
    for (e, writes) in [
        ("hs_read", false),
        ("hs_write", true),
        ("ds_write", true),
        ("ds_read", false),
    ] {
        let sh = vmmate_dxil::parse(&bytes(e)).unwrap();
        let d =
            vmmate_dxil::msl::tess::describe(&sh, &opts).unwrap_or_else(|err| panic!("{e}: {err}"));
        assert!(d.heap_args && d.dynamic_heap, "{e}");
        assert_eq!(d.heap_uavs, writes, "{e}");
    }
}

/// D3D12DynamicIndexing: in the root model an unbounded array
/// (`Texture2D tex[] : register(t0, space1)`) binds to a bounded descriptor-table range, and its
/// index is clamped to that range's count; an unbounded range needs no clamp.
#[test]
fn unbounded_arrays_bind_to_bounded_root_table_ranges() {
    use vmmate_dxbc::msl::root::{RootLayout, RootParam, RootRange};
    let layout = |count| RootLayout {
        params: vec![
            RootParam::Constants {
                offset: 0,
                reg: 0,
                space: 0,
                num: 4,
                visibility: 0,
            },
            RootParam::Table {
                offset: 16,
                ranges: vec![RootRange {
                    class: ResClass::Srv,
                    base: 0,
                    count,
                    space: 1,
                    table_offset: 0,
                }],
                visibility: 0,
            },
            RootParam::Table {
                offset: 24,
                ranges: vec![RootRange {
                    class: ResClass::Sampler,
                    base: 0,
                    count: 2,
                    space: 1,
                    table_offset: 0,
                }],
                visibility: 0,
            },
        ],
        ..Default::default()
    };
    let root = |l| Options {
        binding: Binding::Root(l),
        ..Default::default()
    };
    let bounded = vmmate_dxil::translate(&cso("ps"), &root(layout(121)))
        .unwrap_or_else(|e| panic!("bounded table: {e}"));
    assert!(bounded.source.contains("120u)"), "{}", bounded.source);
    let unbounded = vmmate_dxil::translate(&cso("ps"), &root(layout(u32::MAX)))
        .unwrap_or_else(|e| panic!("unbounded table: {e}"));
    assert!(!unbounded.source.contains("120u)"));
    let none = vmmate_dxil::translate(&cso("ps"), &root(layout(0)));
    assert!(none.is_err(), "an empty range holds no array");
}
