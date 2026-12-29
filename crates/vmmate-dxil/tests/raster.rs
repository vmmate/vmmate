//! The D3D12 raster block's translator side (docs/designs/d3d12-raster.md): rasterizer-ordered
//! views in raster order group 0 under `msl::set_raster_order`, and the stencil reference and
//! array-index outputs the D3D12 caps contract answers from (tests/hlsl/raster.hlsl).
//!
//! One binary of its own: `set_raster_order` is process-wide, and only this file sets it.

use vmmate_dxil::meta::ResClass;
use vmmate_dxil::msl::{Binding, SlotRange, set_raster_order};
use vmmate_dxil::{Options, translate};

fn cso(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/tests/raster/raster-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

/// The entry parameter that declares `name`: its type, name and attributes.
fn decl<'a>(msl: &'a str, name: &str) -> &'a str {
    let at = msl
        .match_indices(&format!("{name} [["))
        .map(|(i, _)| i)
        .find(|&i| i > 0 && matches!(msl.as_bytes()[i - 1], b' ' | b'*'))
        .unwrap_or_else(|| panic!("no declaration of {name} in\n{msl}"));
    let start = msl[..at].rfind([',', '(']).map_or(0, |i| i + 1);
    let end = at + msl[at..].find("]]").expect("attributes end") + 2;
    msl[start..end].trim()
}

/// Off (the default) is today's translation byte for byte; on, exactly the two ROVs join
/// group 0 and every resource keeps its binding. Both halves in one test: the setting is
/// process-wide.
#[test]
fn rovs_join_raster_order_group_zero() {
    set_raster_order(false);
    let off = translate(&cso("ps_rov"), &Options::default()).expect("translates");
    assert!(!off.source.contains("raster_order_group"), "{}", off.source);
    let kinds_off = translate(&cso("ps_rov_kinds"), &Options::default()).expect("translates");
    assert!(!kinds_off.source.contains("raster_order_group"));
    // a ROV array and a heap ROV translate unordered while it is off
    assert!(translate(&cso("ps_rov_array"), &Options::default()).is_ok());
    let heap_opts = Options {
        binding: Binding::SlotMap(vec![SlotRange {
            class: ResClass::Cbv,
            space: 0,
            lower: 0,
            count: 1,
            slot: 0,
        }]),
        ..Default::default()
    };
    assert!(translate(&cso("ps_rov_heap"), &heap_opts).is_ok());

    set_raster_order(true);
    let on = translate(&cso("ps_rov"), &Options::default()).expect("translates");
    let msl = &on.source;
    for rov in ["u0", "u1"] {
        let d = decl(msl, rov);
        assert!(d.contains(", raster_order_group(0)]]"), "{rov}: {d}");
    }
    assert!(
        decl(msl, "u0").contains("access::read_write"),
        "{}",
        decl(msl, "u0")
    );
    assert!(decl(msl, "u1").contains("device uint *u1 [[buffer(1),"));
    assert!(
        !decl(msl, "u2").contains("raster_order_group"),
        "the plain UAV"
    );
    assert_eq!(msl.matches("raster_order_group").count(), 2, "{msl}");
    // the same slots as off: only the attribute differs
    assert_eq!(off.resources, on.resources);
    assert_eq!(
        off.source,
        on.source.replace(", raster_order_group(0)]]", "]]"),
        "nothing else changes"
    );
    // a typed buffer, a structured buffer and atomics on a raw buffer
    let kinds = translate(&cso("ps_rov_kinds"), &Options::default()).expect("translates");
    for rov in ["u3", "u4", "u5"] {
        assert!(
            decl(&kinds.source, rov).contains(", raster_order_group(0)]]"),
            "{rov}: {}",
            decl(&kinds.source, rov)
        );
    }
    // what is not put in a group (an array, heap records) runs unordered, as with it off
    let array = translate(&cso("ps_rov_array"), &Options::default()).expect("translates");
    assert!(
        !array.source.contains("raster_order_group"),
        "{}",
        array.source
    );
    let heap = translate(&cso("ps_rov_heap"), &heap_opts).expect("translates");
    let heap_off = {
        set_raster_order(false);
        let t = translate(&cso("ps_rov_heap"), &heap_opts).expect("translates");
        set_raster_order(true);
        t
    };
    assert_eq!(heap.source, heap_off.source, "heap ROVs: unordered");
    set_raster_order(false);
}

#[test]
fn pixel_shader_writes_the_stencil_reference() {
    let t = translate(&cso("ps_stencil"), &Options::default()).expect("translates");
    assert!(
        t.source.contains("uint vmm_stencil [[stencil]];"),
        "{}",
        t.source
    );
}

/// A vertex shader picks its render-target layer and viewport (one pass for six cube faces).
#[test]
fn vertex_shader_writes_layer_and_viewport() {
    let t = translate(&cso("vs_layer"), &Options::default()).expect("translates");
    assert!(
        t.source.contains("[[render_target_array_index]]"),
        "{}",
        t.source
    );
    assert!(
        t.source.contains("[[viewport_array_index]]"),
        "{}",
        t.source
    );
}
