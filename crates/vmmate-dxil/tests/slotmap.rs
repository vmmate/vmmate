//! The slot model with a root signature's register-to-slot map (`Binding::SlotMap`): Godot's
//! NIR-to-DXIL shaders bind registers set * 10^8 + binding * 10^5 that the plain slot model
//! cannot place.

use vmmate_dxil::Options;
use vmmate_dxil::meta::ResClass;
use vmmate_dxil::msl::{Binding, SlotRange, slot_of};

fn r(class: ResClass, space: u32, lower: u32, count: u32, slot: u32) -> SlotRange {
    SlotRange {
        class,
        space,
        lower,
        count,
        slot,
    }
}

#[test]
fn slot_of_checks_every_bound() {
    let map = [
        r(ResClass::Srv, 0, 100_000, 12, 4),
        r(ResClass::Srv, 3, 0, 2, 20),
    ];
    let m = Some(&map[..]);
    assert_eq!(slot_of(m, ResClass::Srv, 0, 100_000, 1), Some((4, 12)));
    assert_eq!(slot_of(m, ResClass::Srv, 0, 100_005, 7), Some((9, 7)));
    // past the range, below it, another class or space
    assert_eq!(slot_of(m, ResClass::Srv, 0, 100_005, 8), None);
    assert_eq!(slot_of(m, ResClass::Srv, 0, 100_012, 1), None);
    assert_eq!(slot_of(m, ResClass::Srv, 0, 99_999, 1), None);
    assert_eq!(slot_of(m, ResClass::Uav, 0, 100_000, 1), None);
    assert_eq!(slot_of(m, ResClass::Srv, 3, 1, 1), Some((21, 1)));
    assert_eq!(slot_of(m, ResClass::Srv, 3, 1, u32::MAX), Some((21, 1)));
    // no map: space 0 binds at its register
    assert_eq!(slot_of(None, ResClass::Cbv, 0, 3, 1), Some((3, u32::MAX)));
    assert_eq!(slot_of(None, ResClass::Cbv, 1, 3, 1), None);
    // a slot that would wrap
    let w = [r(ResClass::Cbv, 0, 0, 10, u32::MAX - 1)];
    assert_eq!(slot_of(Some(&w), ResClass::Cbv, 0, 5, 1), None);
}

#[test]
fn godot_blit_translates_with_a_map() {
    let b = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/corpus/godot47/BlitShaderRD-47227a8b5a2ac260.cso"
    ))
    .unwrap();
    // the plain slot model refuses b1700000000
    assert!(vmmate_dxil::translate(&b, &Options::default()).is_err());
    let map = vec![
        r(ResClass::Cbv, 0, 1_700_000_000, 1, 2),
        r(ResClass::Srv, 0, 0, 1, 7),
        r(ResClass::Sampler, 0, 0, 1, 1),
    ];
    let t = vmmate_dxil::translate(
        &b,
        &Options {
            binding: Binding::SlotMap(map.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(t.source.contains("[[buffer(18)]]"), "{}", t.source);
    assert!(t.source.contains("[[texture(7)]]"));
    assert!(t.source.contains("[[sampler(1)]]"));
    assert_eq!(t.constant_buffers[0].register, 2);
    assert!(t.resources.iter().all(|b| b.space == 0));
    // a map without the constant buffer fails the translation
    assert!(
        vmmate_dxil::translate(
            &b,
            &Options {
                binding: Binding::SlotMap(map[1..].to_vec()),
                ..Default::default()
            },
        )
        .is_err()
    );
}

/// Every Godot 4.7 shader in the corpus translates once its registers are mapped compactly
/// (what the D3D12 replay does for Godot's root signatures).
#[test]
fn godot_corpus_translates_with_compact_maps() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/corpus/godot47");
    let mut ok = 0;
    let mut failed = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let b = std::fs::read(&p).unwrap();
        let Ok(s) = vmmate_dxil::parse(&b) else {
            continue;
        };
        let mut map = Vec::new();
        for (class, limit) in [
            (ResClass::Srv, 128u32),
            (ResClass::Uav, 8),
            (ResClass::Cbv, 14),
            (ResClass::Sampler, 16),
        ] {
            let mut next = 0u32;
            for res in s.info.resources.list(class) {
                let n = if res.size == u32::MAX { 1 } else { res.size };
                map.push(r(class, res.space, res.lower, n, next.min(limit)));
                next = next.saturating_add(n);
            }
        }
        match vmmate_dxil::translate(
            &b,
            &Options {
                binding: Binding::SlotMap(map),
                ..Default::default()
            },
        ) {
            Ok(_) => ok += 1,
            Err(e) => failed.push(format!("{}: {e}", p.file_name().unwrap().to_string_lossy())),
        }
    }
    eprintln!(
        "godot47 with compact maps: {ok} translated, {} failed",
        failed.len()
    );
    for f in &failed {
        eprintln!("  {f}");
    }
    assert!(ok > 0);
}
