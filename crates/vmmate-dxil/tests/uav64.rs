//! UAVs past the slot model's 16 (docs/designs/dxil.md section 10): the probes translate through
//! the register map vmmate-d3d gives them (vmmate-d3d12 `stage_binds_heaps`, typed UAVs numbered
//! apart at slots 16-31, table ranges past the slots as heap ranges).

use vmmate_d3d12::layout::{self, HEAP_TABLE, Stage, Used};
use vmmate_d3d12::rootsig::{Param, Range, RangeKind, RootParam, RootSignature, UNBOUNDED, vis};
use vmmate_dxbc::msl::{UAV_BUFFER_SLOT_BASE, UAV_TEXTURE_SLOT_BASE};
use vmmate_dxil::meta::{ResClass, ResKind};
use vmmate_dxil::msl::{Binding, SlotRange};
use vmmate_dxil::{Options, Translated};

fn probe(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/probes/{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn used(bytes: &[u8]) -> Vec<Used> {
    let c = vmmate_dxbc::Container::parse(bytes).unwrap();
    layout::psv_resources(c.chunk(b"PSV0").unwrap().data).unwrap()
}

/// A space-0 root signature with one table u0-u63 (registers bind as they are).
fn identity_rs() -> RootSignature {
    RootSignature {
        version: 2,
        params: vec![RootParam {
            param: Param::Table(vec![Range {
                kind: RangeKind::Uav,
                count: 64,
                base: 0,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
            visibility: vis::ALL,
        }],
        ..Default::default()
    }
}

/// A root signature with one table per range the shader declares (Godot's shape: registers past
/// every slot limit, so the layout is compact).
fn table_per_range(u: &[Used]) -> RootSignature {
    RootSignature {
        version: 2,
        params: u
            .iter()
            .map(|u| RootParam {
                param: Param::Table(vec![Range {
                    kind: u.kind,
                    count: if u.count == u32::MAX {
                        UNBOUNDED
                    } else {
                        u.count
                    },
                    base: u.lower,
                    space: u.space,
                    flags: 0,
                    offset: 0,
                }]),
                visibility: vis::ALL,
            })
            .collect(),
        ..Default::default()
    }
}

/// The map vmmate-d3d's `stage_code` attaches (a 1.19+ executor: split UAVs, heap ranges).
fn map(rs: &RootSignature, u: &[Used]) -> Vec<SlotRange> {
    let (_, m, bad) = layout::stage_binds_heaps(rs, Stage::Compute, u, true, true);
    assert!(bad.is_empty(), "{bad:?}");
    m.iter()
        .map(|e| SlotRange {
            class: match e.kind {
                RangeKind::Srv => ResClass::Srv,
                RangeKind::Uav => ResClass::Uav,
                RangeKind::Cbv => ResClass::Cbv,
                RangeKind::Sampler => ResClass::Sampler,
            },
            space: e.space,
            lower: e.lower,
            count: e.count,
            slot: e.slot,
        })
        .collect()
}

fn translate(bytes: &[u8], binding: Binding) -> Result<Translated, vmmate_dxil::Error> {
    vmmate_dxil::translate(
        bytes,
        &Options {
            binding,
            srv_buffers: true,
            ..Default::default()
        },
    )
}

fn raw(kind: ResKind) -> bool {
    matches!(kind, ResKind::RawBuffer | ResKind::StructuredBuffer)
}

/// 20 raw and 28 typed UAVs, u0-u47: refused by the slot model; under an identity layout the
/// remap (on by default: registers from u16) binds raw u0-u15 at buffer(0-15), typed u20-u35 at
/// UAV slots 16-31 and the other 16 through heap records.
#[test]
fn sixty_four_uav_probe_binds_through_the_map() {
    let b = probe("sm60_uav64_cs");
    let err = translate(&b, Binding::Slots).unwrap_err().to_string();
    assert!(
        err.contains("UAV register >= 16 in the slot model"),
        "{err}"
    );
    let u = used(&b);
    assert_eq!(u.len(), 48);
    assert!(layout::uav_remap(&u, false));
    let m = map(&identity_rs(), &u);
    assert_eq!(m.iter().filter(|e| e.slot & HEAP_TABLE != 0).count(), 16);
    let t = translate(&b, Binding::SlotMap(m)).unwrap();
    assert!(t.heap_args && t.heap_uavs);
    let uavs: Vec<_> = t
        .resources
        .iter()
        .filter(|r| r.class == ResClass::Uav)
        .collect();
    assert_eq!(uavs.len(), 32, "the slot-bound UAVs");
    for r in &uavs {
        if raw(r.kind) {
            assert!(r.register < 16, "raw u at slot {}", r.register);
            assert_eq!(r.slot, UAV_BUFFER_SLOT_BASE + r.register);
        } else {
            assert!(
                (16..32).contains(&r.register),
                "typed u at slot {}",
                r.register
            );
            assert_eq!(r.slot, UAV_TEXTURE_SLOT_BASE + r.register % 16);
        }
    }
    assert_eq!(uavs.iter().filter(|r| raw(r.kind)).count(), 16);
    // the other 16 read their records through the heap arguments
    assert!(t.source.contains("vmm_ha.base["), "{}", t.source);
}

/// A typed array u10-u21: the slot model cuts it to 6 elements (default: not remapped);
/// with VMMATE_DXIL_NEXT the map binds all 12 at UAV slots 16-27.
#[test]
fn uav_array_across_u16_is_whole_only_with_next() {
    let b = probe("sm60_uav_array_cs");
    let cut = translate(&b, Binding::Slots).unwrap();
    let arr = |t: &Translated| {
        t.resources
            .iter()
            .find(|r| r.class == ResClass::Uav && !raw(r.kind))
            .map(|r| (r.register, r.slots))
            .unwrap()
    };
    assert_eq!(arr(&cut), (10, 6));
    let u = used(&b);
    assert!(!layout::uav_remap(&u, false));
    assert!(layout::uav_remap(&u, true));
    let t = translate(&b, Binding::SlotMap(map(&identity_rs(), &u))).unwrap();
    assert_eq!(arr(&t), (16, 12));
    assert!(!t.heap_args);
}

/// Godot's compute shape (census cs 4e7710fffb100c12): 2 raw UAVs at buffer(0-1) and 15
/// typed ones at UAV slots 16-30, no heap ranges. A map numbering both kinds together would
/// put the second raw UAV at slot 16, past the raw slots (the census's old false refusal).
#[test]
fn godot_shaped_uavs_number_typed_apart() {
    let b = probe("sm62_godot_uavs_cs");
    let u = used(&b);
    let t = translate(&b, Binding::SlotMap(map(&table_per_range(&u), &u))).unwrap();
    assert!(!t.heap_args);
    let mut raw_slots: Vec<u32> = Vec::new();
    let mut typed = 0;
    for r in t.resources.iter().filter(|r| r.class == ResClass::Uav) {
        if raw(r.kind) {
            raw_slots.push(r.slot);
        } else {
            assert!((16..32).contains(&r.register));
            typed += r.slots;
        }
    }
    raw_slots.sort();
    assert_eq!(raw_slots, [UAV_BUFFER_SLOT_BASE, UAV_BUFFER_SLOT_BASE + 1]);
    assert_eq!(typed, 15);
}
