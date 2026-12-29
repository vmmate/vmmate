use super::*;
use crate::device::create_device;
use crate::device::level;
use crate::device::tests::World;
use crate::exec::Drain;

const DATA: u32 = 0x13_0000;
const OUT: u32 = 0x13_0200;
/// DXGI_FORMAT_R8G8B8A8_UNORM, and a format nothing supports.
const RGBA8: u32 = 28;
const NONE: u32 = 0xdead;

fn words(w: &World, at: u32, v: &[u32]) {
    let b: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    w.g.poke(at, &b);
}

fn got(w: &World, at: u32, n: usize) -> Vec<u32> {
    (0..n as u32).map(|i| w.g.peek_u32(at + 4 * i)).collect()
}

#[test]
fn format_support_is_todays() {
    let w = World::new();
    let c = w.device();
    let s = crate::format::format_support_at(RGBA8, level::L11_0);
    assert_ne!(s, 0);
    assert_eq!(
        check_format_support(w.t, &w.g, c.device, RGBA8, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), s);
    words(&w, OUT, &[7]);
    assert_eq!(
        check_format_support(w.t, &w.g, c.device, NONE, OUT),
        Ok(hr::E_FAIL)
    );
    assert_eq!(w.g.peek_u32(OUT), 7, "untouched on E_FAIL");
    assert!(matches!(
        check_format_support(w.t, &w.g, c.device, RGBA8, 0),
        Err(Stop::Av(f)) if f.addr == 0 && f.write
    ));
    assert_eq!(
        check_format_support(w.t, &w.g, Handle::new(900, 1), RGBA8, OUT),
        Ok(hr::E_INVALIDARG)
    );
}

#[test]
fn multisample_quality_levels_are_todays() {
    let w = World::new();
    let c = w.device();
    let q = crate::format::msaa_quality_levels_at(RGBA8, 4, level::L11_0);
    assert_eq!(
        check_multisample_quality_levels(w.t, &w.g, c.device, RGBA8, 4, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), q);
    words(&w, OUT, &[9]);
    assert_eq!(
        check_multisample_quality_levels1(w.t, &w.g, c.device, RGBA8, 4, 0, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), q);
    assert_eq!(
        check_multisample_quality_levels1(w.t, &w.g, c.device, RGBA8, 4, 1, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), 0, "no tiled resources");
    assert_eq!(
        check_multisample_quality_levels1(w.t, &w.g, c.device, RGBA8, 4, 2, OUT),
        Ok(hr::E_INVALIDARG)
    );
    w.g.protect(OUT, 4);
    assert!(matches!(
        check_multisample_quality_levels(w.t, &w.g, c.device, RGBA8, 4, OUT),
        Err(Stop::Av(f)) if f.write
    ));
}

#[test]
fn every_feature_checks_its_size() {
    let w = World::new();
    let c = w.device();
    for (feature, &n) in WORDS.iter().enumerate() {
        let feature = feature as u32;
        for size in [4 * n - 4, 4 * n + 4] {
            assert_eq!(
                check_feature_support(w.t, &w.g, c.device, feature, DATA, size),
                Ok(hr::E_INVALIDARG),
                "feature {feature} size {size}"
            );
        }
        words(&w, DATA, &[RGBA8; 14]);
        assert_eq!(
            check_feature_support(w.t, &w.g, c.device, feature, DATA, 4 * n),
            Ok(hr::S_OK),
            "feature {feature}"
        );
    }
    assert_eq!(
        check_feature_support(w.t, &w.g, c.device, 20, DATA, 4),
        Ok(hr::E_INVALIDARG),
        "D3D11_FEATURE_DISPLAYABLE is not answered"
    );
    assert_eq!(
        check_feature_support(w.t, &w.g, c.device, feature::THREADING, 0, 8),
        Ok(hr::E_INVALIDARG)
    );
}

#[test]
fn feature_answers_are_todays() {
    use feature as f;
    let w = World::new();
    let c = w.device();
    let ask = |which: u32, n: usize| {
        words(&w, DATA, &[0xffff_ffff; 14]);
        assert_eq!(
            check_feature_support(w.t, &w.g, c.device, which, DATA, 4 * n as u32),
            Ok(hr::S_OK)
        );
        got(&w, DATA, n)
    };
    let next = caps11_next();
    assert_eq!(ask(f::THREADING, 2), [1, u32::from(next || deferred_par())]);
    assert_eq!(ask(f::DOUBLES, 1), [0]);
    assert_eq!(ask(f::D3D10_X_HARDWARE_OPTIONS, 1), [1]);
    let n = u32::from(next);
    assert_eq!(
        ask(f::D3D11_OPTIONS, 14),
        [0, 0, n, 0, n, 0, 1, 1, n, n, 0, 0, 0, 0],
        "no hello: no CopyWithOverlap"
    );
    assert_eq!(ask(f::ARCHITECTURE_INFO, 1), [1]);
    assert_eq!(ask(f::D3D9_OPTIONS, 1), [1]);
    assert_eq!(ask(f::SHADER_MIN_PRECISION_SUPPORT, 2), [0, 0]);
    assert_eq!(ask(f::D3D9_SHADOW_SUPPORT, 1), [1]);
    assert_eq!(ask(f::D3D11_OPTIONS1, 4), [0, 0, 0, 1]);
    assert_eq!(ask(f::D3D9_SIMPLE_INSTANCING_SUPPORT, 1), [1]);
    assert_eq!(ask(f::MARKER_SUPPORT, 1), [0]);
    assert_eq!(ask(f::D3D9_OPTIONS1, 4), [0; 4]);
    assert_eq!(
        ask(f::D3D11_OPTIONS2, 8),
        [u32::from(d3d11_raster()), 0, 0, 0, 0, n, 0, 0]
    );
    assert_eq!(ask(f::D3D11_OPTIONS3, 1), [0], "no hello: no RASTER_ORDER");
    assert_eq!(ask(f::GPU_VIRTUAL_ADDRESS_SUPPORT, 2), [0, 0]);
    assert_eq!(ask(f::D3D11_OPTIONS4, 1), [0]);
    assert_eq!(ask(f::SHADER_CACHE, 1), [0]);
    assert_eq!(ask(f::D3D11_OPTIONS5, 1), [0]);
}

#[test]
fn map_on_default_buffers_needs_11_0() {
    let w = World::new();
    let c = create_device(w.t, &w.g, &w.slab, &Drain, level::L10_0, 0, true).unwrap();
    assert_eq!(
        check_feature_support(w.t, &w.g, c.device, feature::D3D11_OPTIONS1, DATA, 16),
        Ok(hr::S_OK)
    );
    assert_eq!(got(&w, DATA, 4), [0; 4]);
    assert_eq!(
        check_feature_support(w.t, &w.g, c.device, feature::D3D11_OPTIONS2, DATA, 32),
        Ok(hr::S_OK)
    );
    assert_eq!(
        w.g.peek_u32(DATA + 20),
        0,
        "MapOnDefaultTextures needs 11_0"
    );
}

#[test]
fn format_features_keep_the_format_and_answer_the_bits() {
    let w = World::new();
    let c = w.device();
    words(&w, DATA, &[RGBA8, 0]);
    assert_eq!(
        check_feature_support(w.t, &w.g, c.device, feature::FORMAT_SUPPORT, DATA, 8),
        Ok(hr::S_OK)
    );
    assert_eq!(
        got(&w, DATA, 2),
        [RGBA8, crate::format::format_support_at(RGBA8, level::L11_0)]
    );
    words(&w, DATA, &[NONE, 5]);
    assert_eq!(
        check_feature_support(w.t, &w.g, c.device, feature::FORMAT_SUPPORT, DATA, 8),
        Ok(hr::E_FAIL)
    );
    assert_eq!(got(&w, DATA, 2), [NONE, 0], "zeroed, then E_FAIL");
    words(&w, DATA, &[RGBA8, 0]);
    assert_eq!(
        check_feature_support(w.t, &w.g, c.device, feature::FORMAT_SUPPORT2, DATA, 8),
        Ok(hr::S_OK)
    );
    assert_eq!(
        got(&w, DATA, 2),
        [RGBA8, crate::format::format_support2(RGBA8)],
        "no hello: no typed loads added"
    );
}

#[test]
fn feature_faults_are_av_tails() {
    let w = World::new();
    let c = w.device();
    w.g.unmap(DATA, 4);
    assert!(matches!(
        check_feature_support(w.t, &w.g, c.device, feature::FORMAT_SUPPORT, DATA, 8),
        Err(Stop::Av(f)) if f.addr == DATA && !f.write
    ));
    w.g.protect(OUT, 4);
    assert!(matches!(
        check_feature_support(w.t, &w.g, c.device, feature::THREADING, OUT, 8),
        Err(Stop::Av(f)) if f.addr == OUT && f.write
    ));
    assert!(matches!(
        check_feature_support(w.t, &w.g, c.device, feature::D3D11_OPTIONS, 0xffff_fff0, 56),
        Err(Stop::Av(_))
    ));
}

#[test]
fn caps_follow_d3d11caps() {
    use vmmate_gpucmd::hello_flags as hf;
    let all = Some(hf::COPY_OVERLAP | hf::READ_WRITE_TIER2);
    assert_eq!(
        Caps::new(true, level::L11_0, all),
        Caps {
            next: true,
            copy_with_overlap: true,
            typed_uav_load_additional: true,
            map_on_default_textures: true
        }
    );
    let at10 = Caps::new(true, level::L10_0, all);
    assert!(at10.copy_with_overlap && !at10.typed_uav_load_additional);
    assert!(!at10.map_on_default_textures);
    let current = Caps::new(false, level::L11_0, all);
    assert_eq!(
        current,
        Caps {
            next: false,
            copy_with_overlap: false,
            typed_uav_load_additional: false,
            map_on_default_textures: false
        }
    );
    let c = Caps::new(true, level::L11_0, all);
    assert_eq!(c.format_support2(RGBA8, 0x80), 0xc0);
    assert_eq!(c.format_support2(RGBA8, 0), 0, "only formats stored typed");
    assert_eq!(c.format_support2(87, 0x80), 0x80, "not a tier-2 format");
    assert_eq!(current.format_support2(RGBA8, 0x80), 0x80);
}

#[test]
fn caps_modes_parse_as_parse_or_next() {
    assert!(next_mode(None));
    assert!(next_mode(Some("next")));
    assert!(next_mode(Some(" next ")));
    assert!(!next_mode(Some("0")));
    assert!(!next_mode(Some("legacy")));
    assert!(!next_mode(Some("current")));
    assert!(!next_mode(Some("1")));
}

#[test]
fn device_getters() {
    let w = World::new();
    let c = create_device(w.t, &w.g, &w.slab, &Drain, level::L10_0, 0x20, true).unwrap();
    assert_eq!(get_feature_level(w.t, c.device), Ok(level::L10_0));
    assert_eq!(get_creation_flags(w.t, c.device), Ok(0x20));
    assert_eq!(get_device_removed_reason(w.t, c.device), Ok(hr::S_OK));
    assert_eq!(set_exception_mode(1), hr::S_OK);
    assert_eq!(get_exception_mode(), 0);
    unregister_device_removed(1);
    let stale = Handle::new(900, 1);
    assert_eq!(get_feature_level(w.t, stale), Ok(0));
    assert_eq!(get_creation_flags(w.t, stale), Ok(0));
    assert_eq!(get_device_removed_reason(w.t, stale), Ok(hr::S_OK));
}

#[test]
fn the_immediate_context_is_handed_out_with_a_reference() {
    let w = World::new();
    let c = w.device();
    let (ctx, ctx_face) = c.context.unwrap();
    get_immediate_context(w.t, &w.g, c.device, OUT).unwrap();
    assert_eq!(w.g.peek_u32(OUT), ctx_face);
    assert_eq!(w.count(ctx_face), 2);
    assert_eq!(w.app_release(ctx_face), 1);
    assert_eq!(w.app_release(ctx_face), 0);
    assert!(w.t.peek(ctx).is_none());
    assert_eq!(w.count(c.device_face), 1);
    get_immediate_context(w.t, &w.g, c.device, OUT).unwrap();
    let again = w.g.peek_u32(OUT);
    assert_eq!(
        w.t.peek(Handle(w.g.peek_u32(again + 8))).unwrap().kind,
        Kind::Context
    );
    assert_eq!(w.count(again), 1);
    assert_eq!(
        w.count(c.device_face),
        2,
        "a new context counts on its device"
    );
    get_immediate_context(w.t, &w.g, c.device, 0).unwrap();
    assert_eq!(w.count(again), 1, "nothing for a null out");
    get_immediate_context(w.t, &w.g, Handle(w.g.peek_u32(again + 8)), OUT).unwrap();
    assert_eq!(w.count(again), 1, "a context is no device");
    w.g.protect(0x13_0400, 4);
    assert!(matches!(
        get_immediate_context(w.t, &w.g, c.device, 0x13_0400),
        Err(Stop::Av(f)) if f.write
    ));
    assert_eq!(w.count(again), 1);
}

#[test]
fn resource_tiling_says_no_tiling() {
    let w = World::new();
    words(&w, DATA, &[0xffff_ffff; 8]);
    get_resource_tiling(&w.g, DATA, DATA + 4, DATA + 16, DATA + 28).unwrap();
    assert_eq!(got(&w, DATA, 8), [0; 8]);
    get_resource_tiling(&w.g, 0, 0, 0, 0).unwrap();
    w.g.protect(OUT, 4);
    assert!(matches!(
        get_resource_tiling(&w.g, 0, OUT, 0, 0),
        Err(Stop::Av(f)) if f.write
    ));
}

#[test]
fn device_removed_events_get_cookies() {
    let w = World::new();
    assert_eq!(
        register_device_removed_event(&w.g, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        register_device_removed_event(&w.g, u32::MAX, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(register_device_removed_event(&w.g, 0x40, OUT), Ok(hr::S_OK));
    let a = w.g.peek_u32(OUT);
    assert_eq!(register_device_removed_event(&w.g, 0x40, OUT), Ok(hr::S_OK));
    assert!(a != 0 && w.g.peek_u32(OUT) > a);
    assert!(matches!(
        register_device_removed_event(&w.g, 0x40, 0),
        Err(Stop::Av(_))
    ));
}
