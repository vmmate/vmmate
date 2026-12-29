//! HLSL `globallycoherent`: such UAVs are declared device-coherent (MSL 3.2
//! `coherent(device)` buffers, `memory_coherence_device` textures) in every binding model, so a
//! spin-wait across thread groups reads fresh data; plain UAVs beside them stay as they were
//! (tests/hlsl/coherent.hlsl).

use vmmate_dxil::meta::ResClass;
use vmmate_dxil::msl::{Binding, RootParam, RootRange, SlotRange};
use vmmate_dxil::{Options, translate};

fn cso(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/tests/slots/coherent-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

/// Off under the kill switch (VMMATE_SHADER_COHERENT=0): nothing to check here.
fn on() -> bool {
    vmmate_dxbc::msl::coherent()
}

#[test]
fn slot_model_declares_globallycoherent_uavs_device_coherent() {
    if !on() {
        return;
    }
    let t = translate(&cso("slots"), &Options::default()).expect("translates");
    let s = &t.source;
    // u0 raw and u2 structured are coherent, u1 raw is not
    assert!(
        s.contains("coherent(device) device uint *u0 [[buffer(0)]]"),
        "{s}"
    );
    assert!(
        s.contains("coherent(device) device uint *u2 [[buffer(2)]]"),
        "{s}"
    );
    assert!(s.contains("device uint *u1 [[buffer(1)]]"), "{s}");
    assert!(!s.contains("coherent(device) device uint *u1"), "{s}");
    // typed: u3 coherent, u4 not
    assert!(
        s.contains("memory_coherence::memory_coherence_device> u3 [[texture(115)]]"),
        "{s}"
    );
    assert!(s.contains("> u4 [[texture(116)]]"), "{s}");
    assert!(
        !s.contains("memory_coherence::memory_coherence_device> u4"),
        "{s}"
    );
    // the spin-wait reads u0 through its coherent declaration: no cast drops it
    assert!(s.contains("u0[uint("), "{s}");
}

/// Root descriptors and descriptor tables (heap records): the record's or root argument's
/// pointer is read through a coherent cast, typed UAV records hold a coherent texture.
#[test]
fn root_model_reads_globallycoherent_uavs_device_coherent() {
    if !on() {
        return;
    }
    let bytes = cso("slots");
    let info = vmmate_dxil::parse(&bytes).unwrap().info;
    let mut layout = vmmate_dxil::rootsig::synthesize(&info);
    layout.params = vec![
        // u0 as a root UAV descriptor
        RootParam::View {
            offset: 0,
            class: ResClass::Uav,
            reg: 0,
            space: 0,
            visibility: 0,
        },
        // u1-u4 in a table
        RootParam::Table {
            offset: 8,
            ranges: vec![RootRange {
                class: ResClass::Uav,
                base: 1,
                count: 4,
                space: 0,
                table_offset: 0,
            }],
            visibility: 0,
        },
    ];
    let opts = Options {
        binding: Binding::Root(layout),
        ..Default::default()
    };
    let t = translate(&bytes, &opts).expect("translates");
    let s = &t.source;
    assert!(
        s.contains("((coherent(device) device uint *)vmm_root.p0)"),
        "root u0: {s}"
    );
    // u2 (structured) through its record coherent; u1 (raw) through its plain record
    let coherent_recs = s
        .matches("((coherent(device) device uint *)((device const VmmRecBuf *)vmm_heaps.res)[")
        .count();
    let recs = s
        .matches("((device const VmmRecBuf *)vmm_heaps.res)[")
        .count();
    assert!(coherent_recs > 0, "u2 record: {s}");
    assert!(recs > coherent_recs, "u1 record stays plain: {s}");
    // u3's texture record is coherent, u4's is not
    assert!(
        s.contains("access::read_write, memory_coherence::memory_coherence_device> t;"),
        "{s}"
    );
    assert!(s.contains("access::read_write> t;"), "{s}");
}

/// SM 6.6 `ResourceDescriptorHeap`: the annotation's globallycoherent bit (DxilResourceProperties
/// bit 14) picks the coherent record view.
#[test]
fn heap_records_of_globallycoherent_views_are_device_coherent() {
    if !on() {
        return;
    }
    let opts = Options {
        binding: Binding::SlotMap(vec![SlotRange {
            class: ResClass::Cbv,
            space: 0,
            lower: 0,
            count: 1,
            slot: 0,
        }]),
        ..Default::default()
    };
    let t = translate(&cso("heap"), &opts).expect("translates");
    let s = &t.source;
    let coherent_recs = s
        .matches("((coherent(device) device uint *)((device const VmmRecBuf *)vmm_ha.res)[")
        .count();
    let recs = s.matches("((device const VmmRecBuf *)vmm_ha.res)[").count();
    assert!(coherent_recs > 0, "flags record: {s}");
    assert!(recs > coherent_recs, "plain record stays plain: {s}");
    assert!(
        s.contains("access::read_write, memory_coherence::memory_coherence_device> t;"),
        "{s}"
    );
    assert!(s.contains("access::read_write> t;"), "{s}");
}

/// Without globallycoherent nothing is declared coherent: the whole corpus.
#[test]
fn plain_uavs_stay_plain() {
    let dir = format!("{}/tests/corpus", env!("CARGO_MANIFEST_DIR"));
    let mut stack = vec![std::path::PathBuf::from(dir)];
    let mut n = 0;
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            if p.extension().is_none_or(|x| x != "cso") {
                continue;
            }
            let bytes = std::fs::read(&p).unwrap();
            let Ok(info) = vmmate_dxil::parse(&bytes).map(|m| m.info) else {
                continue;
            };
            if info.resources.uavs.iter().any(|r| r.globally_coherent) {
                continue;
            }
            let Ok(t) = translate(&bytes, &Options::default()) else {
                continue;
            };
            assert!(!t.source.contains("coherent(device)"), "{}", p.display());
            assert!(!t.source.contains("memory_coherence"), "{}", p.display());
            n += 1;
        }
    }
    assert!(n > 0);
}
