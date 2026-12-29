//! Slot-model collisions: shaders whose resources would share a Metal slot are refused
//! with a clean "unsupported" (tests/hlsl/slots.hlsl), never a Metal compile failure.

use vmmate_dxil::{Options, translate};

fn cso(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/slots/slots-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

/// u0's counter (buffer 8) and raw u8 (buffer 8).
#[test]
fn counter_and_raw_uav_on_one_buffer_slot_are_refused() {
    let e = translate(&cso("counter_vs_raw8"), &Options::default())
        .map(|_| ())
        .expect_err("collision refused");
    let msg = e.to_string();
    assert!(msg.contains("share buffer(8)"), "{msg}");
}

#[test]
fn counter_without_a_collision_translates() {
    let t = translate(&cso("counter_ok"), &Options::default()).expect("translates");
    let msl = &t.source;
    assert!(msl.contains("[[buffer(8)]]"), "counter at buffer(8)");
    assert!(msl.contains("[[buffer(1)]]"), "raw u1 at buffer(1)");
}

/// A typed UAV array u1-u4 takes texture(113-116) as one Metal array; dynamic indices are
/// clamped to it.
#[test]
fn typed_uav_arrays_take_consecutive_slots() {
    let b = std::fs::read(format!(
        "{}/tests/corpus/feature/cs_uav_arrays-main.cso",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let t = translate(&b, &Options::default()).expect("translates");
    assert!(
        t.source.contains(", 4> u1 [[texture(113)]]"),
        "{}",
        t.source
    );
    assert!(t.source.contains("min(uint("), "dynamic index clamped");
    let u: Vec<_> = t
        .resources
        .iter()
        .filter(|r| r.class == vmmate_dxil::meta::ResClass::Uav)
        .map(|r| (r.register, r.count, r.slot))
        .collect();
    assert!(u.contains(&(1, 4, 113)), "{u:?}");
}

/// An unbounded typed UAV array records the slots its MSL array declares (the room the slot
/// map gives, not the slot model's last UAV), so the executor asks for only those.
#[test]
fn unbounded_uav_array_records_its_declared_slots() {
    use vmmate_dxil::meta::ResClass;
    use vmmate_dxil::msl::{Binding, SlotRange};
    let range = |class, space, lower, count, slot| SlotRange {
        class,
        space,
        lower,
        count,
        slot,
    };
    let map = vec![
        range(ResClass::Uav, 1, 2, 3, 5),
        range(ResClass::Cbv, 0, 0, 1, 0),
    ];
    let o = Options {
        binding: Binding::SlotMap(map),
        ..Default::default()
    };
    let t = translate(&cso("unbounded_uavs"), &o).expect("translates");
    assert!(
        t.source.contains(", 3> u2_s1 [[texture(117)]]"),
        "{}",
        t.source
    );
    let u: Vec<_> = t
        .resources
        .iter()
        .filter(|r| r.class == ResClass::Uav)
        .map(|r| (r.register, r.count, r.slots, r.slot))
        .collect();
    assert_eq!(u, [(5, 0, 3, 117)]);
    // a sized array declares its size
    let b = std::fs::read(format!(
        "{}/tests/corpus/feature/cs_uav_arrays-main.cso",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let t = translate(&b, &Options::default()).unwrap();
    let typed = t.resources.iter().find(|r| r.register == 1).unwrap();
    assert_eq!((typed.count, typed.slots), (4, 4));
}

/// A slot map numbering typed UAVs apart from raw ones (UAV slots 16-31, protocol 1.14): the
/// typed array at slot 16 binds at texture(112), the raw UAV at buffer(0); a raw UAV at slot
/// 16 or more is refused.
#[test]
fn typed_uavs_numbered_apart_bind_at_their_texture_slots() {
    use vmmate_dxil::meta::ResClass;
    use vmmate_dxil::msl::{Binding, SlotRange};
    let range = |class, lower, count, slot| SlotRange {
        class,
        space: 0,
        lower,
        count,
        slot,
    };
    let b = std::fs::read(format!(
        "{}/tests/corpus/feature/cs_uav_arrays-main.cso",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let with = |map| Options {
        binding: Binding::SlotMap(map),
        ..Default::default()
    };
    let map = vec![
        range(ResClass::Uav, 0, 1, 0),
        range(ResClass::Uav, 1, 4, 16),
        range(ResClass::Cbv, 0, 1, 0),
    ];
    let t = translate(&b, &with(map)).expect("translates");
    assert!(
        t.source.contains(", 4> u1 [[texture(112)]]"),
        "{}",
        t.source
    );
    let u: Vec<_> = t
        .resources
        .iter()
        .filter(|r| r.class == ResClass::Uav)
        .map(|r| (r.register, r.slots, r.slot))
        .collect();
    assert!(u.contains(&(16, 4, 112)), "{u:?}");
    assert!(u.contains(&(0, 1, 0)), "{u:?}");
    // raw UAVs stay at slots 0-15
    let map = vec![
        range(ResClass::Uav, 0, 1, 16),
        range(ResClass::Uav, 1, 4, 20),
        range(ResClass::Cbv, 0, 1, 0),
    ];
    assert!(translate(&b, &with(map)).is_err());
}

/// `Options::srv_buffers`: raw / structured SRVs take buffer slots no raw UAV or UAV counter of
/// the shader uses, read their size from the sizes table at that slot, and reads stay checked.
#[test]
fn srv_buffers_take_free_buffer_slots() {
    use vmmate_dxil::meta::ResClass;
    let bytes = std::fs::read(format!(
        "{}/tests/corpus/feature/cs_features-hostile.cso",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let o = Options {
        srv_buffers: true,
        ..Default::default()
    };
    let t = translate(&bytes, &o).expect("translates");
    let srv: Vec<_> = t
        .resources
        .iter()
        .filter(|r| r.class == ResClass::Srv)
        .collect();
    assert!(
        !srv.is_empty() && srv.iter().all(|r| r.buffer),
        "{:?}",
        t.resources
    );
    let uav_slots: Vec<u32> = t
        .resources
        .iter()
        .filter(|r| r.class == ResClass::Uav)
        .map(|r| r.slot)
        .collect();
    for r in &srv {
        assert!(
            r.slot < 16 && !uav_slots.contains(&r.slot),
            "t{} at {}",
            r.register,
            r.slot
        );
        let decl = format!("device const uint *t{} [[buffer({})]]", r.register, r.slot);
        assert!(t.source.contains(&decl), "{decl}\n{}", t.source);
        assert!(
            t.source.contains(&format!("vmm_uav_sizes[{}]", r.slot)),
            "t{} checked against its size",
            r.register
        );
    }
    // the counter shader: its counter's slot (buffer(8)) is not handed to an SRV
    let t = translate(&cso("counter_ok"), &o).expect("translates");
    assert!(
        t.resources
            .iter()
            .filter(|r| r.buffer)
            .all(|r| r.slot != 8 && r.slot != 1),
        "{:?}",
        t.resources
    );
    // off: texture buffers as before
    let t = translate(&bytes, &Options::default()).expect("translates");
    assert!(t.source.contains("texture_buffer<uint>") && t.resources.iter().all(|r| !r.buffer));
}

fn records_cso(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/slots/records-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

/// Records on, with a root signature's slot map: t0[4] (space 0) at slots 0..4, t2 (space 1)
/// at slot 2 (overlapping t0[2]), t0[2] / t3 (space 2) at 0..2 / 3, s0 and b0 at 0.
fn with_records() -> Options {
    use vmmate_dxil::meta::ResClass;
    use vmmate_dxil::msl::{Binding, SlotRange};
    let r = |class, space, lower, count, slot| SlotRange {
        class,
        space,
        lower,
        count,
        slot,
    };
    Options {
        texture_records: true,
        binding: Binding::SlotMap(vec![
            r(ResClass::Srv, 0, 0, 4, 0),
            r(ResClass::Srv, 1, 2, 1, 2),
            r(ResClass::Srv, 2, 0, 2, 0),
            r(ResClass::Srv, 2, 3, 1, 3),
            r(ResClass::Srv, 3, 1, 1, 1),
            r(ResClass::Sampler, 0, 0, 1, 0),
            r(ResClass::Cbv, 0, 0, 1, 0),
        ]),
        ..Options::default()
    }
}

/// Texture records: SRV ranges that overlap in the slot model (t0[4] and t2 in another space)
/// keep the slot layout, as the record's member order (by base register) and the executor's
/// register-sorted ids (0,1,2,2,3) would disagree (tests/hlsl/records.hlsl).
#[test]
fn overlapping_srv_ranges_keep_the_slot_layout() {
    let t = translate(&records_cso("overlap"), &with_records()).expect("translates");
    assert!(!t.texture_records, "{}", t.source);
    assert!(!t.source.contains("VmmTexRec"), "{}", t.source);
}

/// Disjoint ranges (t0[2], t3) go into the record in register order.
#[test]
fn disjoint_srv_ranges_use_the_record() {
    let t = translate(&records_cso("disjoint"), &with_records()).expect("translates");
    assert!(t.texture_records, "{}", t.source);
    let a = t.source.find("> t0_s2;").expect("t0 member");
    let b = t.source.find(" t3_s2;").expect("t3 member");
    assert!(a < b, "{}", t.source);
}

fn wave(name: &str) -> Result<vmmate_dxil::msl::Translated, vmmate_dxil::Error> {
    let b = std::fs::read(format!(
        "{}/tests/slots/wavesize-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    translate(&b, &Options::default())
}

/// `[WaveSize(N)]` / `[WaveSize(min, max[, preferred])]`: Apple SIMD groups have 32 lanes, so
/// only a shader that accepts 32 translates (the D3D12 caps contract claims SM 6.6 on it).
#[test]
fn wave_size_other_than_32_is_refused() {
    for name in ["w64", "r4_16"] {
        let e = wave(name)
            .err()
            .unwrap_or_else(|| panic!("{name} translated"));
        assert!(
            e.to_string().contains("WaveSize other than 32"),
            "{name}: {e}"
        );
    }
    for name in ["w32", "r16_64"] {
        wave(name).unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

/// SM 6.6 64-bit atomics (docs/designs/b3-dx12-ue5.md §11): Metal has only ulong max / min with
/// no result, so each other form is refused by its own class (the D3D12 caps contract lists
/// them as gaps under OPTIONS9.AtomicInt64OnTypedResourceSupported); atomic64.hlsl.
#[test]
fn atomic64_refusals_name_their_class() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let tr = |p: std::path::PathBuf| {
        let bytes = std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        vmmate_dxil::translate(&bytes, &vmmate_dxil::Options::default())
    };
    for (e, class) in [
        ("used", "64-bit atomic with a used result"),
        ("signed", "64-bit signed atomic min/max"),
        ("add", "64-bit atomic add"),
    ] {
        let r = tr(dir.join(format!("slots/atomic64-refused_{e}.cso")));
        let err = r.err().unwrap_or_else(|| panic!("refused_{e} translated"));
        assert!(err.to_string().contains(class), "refused_{e}: {err}");
    }
    let ok = tr(dir.join("corpus/feature/atomic64-CSMain.cso")).expect("CSMain");
    for want in [
        "texture2d<ulong, access::read_write>",
        ".atomic_max(",
        ".atomic_min(",
        "atomic_max_explicit((device atomic_ulong *)",
        "vmm_wide(",
        // the absolute address is 8-byte aligned before a ulong atomic (review b3b MED-2)
        "(reinterpret_cast<ulong>(vmm_p64) & 7ul) == 0ul",
    ] {
        assert!(ok.source.contains(want), "missing {want}");
    }
    // a heap-indexed 64-bit texture atomic only through a record tagged ATOMIC64 (MED-3)
    let heap = std::fs::read(dir.join("slots/atomic64-heap_tex.cso")).expect("heap_tex");
    let t = vmmate_dxil::translate(
        &heap,
        &vmmate_dxil::Options {
            binding: vmmate_dxil::msl::Binding::SlotMap(vec![]),
            ..Default::default()
        },
    )
    .expect("heap_tex");
    let tag = format!(".stride == {}u", vmmate_dxil::msl::REC_ATOMIC64_TEXTURE);
    assert!(
        t.source.contains(&tag),
        "missing the tag check:\n{}",
        t.source
    );
    assert!(t.source.contains(".atomic_max("));
    // narrowed (a GPU without ulong atomics, or the default caps mode): `uint` pairs, and
    // the atomic is refused instead of declaring `texture<ulong>`
    let mut s = vmmate_dxil::parse(
        &std::fs::read(dir.join("corpus/feature/atomic64-CSMain.cso")).expect("CSMain"),
    )
    .expect("parse");
    vmmate_dxil::meta::narrow_atomic64(&mut s.info.resources);
    let err = vmmate_dxil::msl::translate_shader(&s, &vmmate_dxil::Options::default())
        .expect_err("narrowed CSMain translated");
    assert!(
        err.to_string().contains("without the Atomic64Use tag"),
        "{err}"
    );
}
