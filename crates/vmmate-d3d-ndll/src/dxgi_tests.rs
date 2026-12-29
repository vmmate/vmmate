use super::*;
use crate::call::Stop;
use crate::device::tests::World;
use vmmate_d3d_w64abi::face_flags;

const OUT: u32 = 0x13_0200;
const OUT2: u32 = 0x13_0210;
const IID: u32 = 0x13_0300;
const BUF: u32 = 0x13_1000;
const BAD: u32 = 0x13_8000;

pub(crate) fn iid_of(name: &str) -> [u8; 16] {
    let (u, _) = IIDS.iter().find(|(_, n)| *n == name).unwrap();
    guid_bytes(*u)
}

pub(crate) fn put_iid(w: &World, at: u32, name: &str) {
    w.g.poke(at, &iid_of(name));
}

pub(crate) fn factory(w: &World) -> Created {
    factory_create(w.t, &w.g, &w.slab, 0).unwrap()
}

fn handle(w: &World, face: u32) -> Handle {
    Handle(w.g.peek_u32(face + 8))
}

fn adapter(w: &World, f: &Created) -> u32 {
    assert_eq!(enum_adapters(w.t, &w.g, f.factory, 0, OUT), Ok(hr::S_OK));
    w.g.peek_u32(OUT)
}

fn output(w: &World, a: u32) -> u32 {
    assert_eq!(enum_outputs(w.t, &w.g, handle(w, a), 0, OUT2), Ok(hr::S_OK));
    w.g.peek_u32(OUT2)
}

#[test]
fn guids_lie_in_memory_as_windows_has_them() {
    let b = guid_bytes(0x0000_0000_0000_0000_c000_0000_0000_0046);
    assert_eq!(b, [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
    let b = guid_bytes(0xaec22fb8_76f3_4639_9be0_28eb43a67a2e);
    assert_eq!(&b[..8], &[0xb8, 0x2f, 0xc2, 0xae, 0xf3, 0x76, 0x39, 0x46]);
    assert_eq!(iface_of(&b), Some("IDXGIObject"));
}

#[test]
fn a_factory_is_its_own_domain_and_dies_at_zero() {
    let w = World::new();
    let f = factory(&w);
    assert_eq!(w.t.peek(f.factory).unwrap().kind, Kind::Factory);
    assert_eq!(w.count(f.face), 1);
    assert_eq!(w.g.peek_u32(f.face + 8), f.factory.0);
    assert_eq!(w.app_release(f.face), 0);
    assert!(w.t.peek(f.factory).is_none());
    assert_ne!(w.g.peek_u32(f.face + 12) & face_flags::DEAD, 0);
    assert_eq!(w.t.live(), 0);
}

#[test]
fn adapters_and_outputs_hold_their_parents() {
    let w = World::new();
    let f = factory(&w);
    let a = adapter(&w, &f);
    assert_eq!(w.count(a), 1);
    assert_eq!(w.count(f.face), 2, "the app's and the adapter's");
    let o = output(&w, a);
    assert_eq!(w.count(a), 2, "the app's and the output's");
    assert_eq!(output(&w, a), o, "the same output while it lives");
    assert_eq!(w.count(o), 2);
    assert_eq!(w.app_release(f.face), 1, "inline: the adapter keeps it");
    assert_eq!(w.app_release(a), 1);
    assert_eq!(w.app_release(o), 1);
    assert_eq!(w.t.live(), 3);
    assert_eq!(w.app_release(o), 0, "the last one takes the whole chain");
    assert_eq!(w.t.live(), 0);
}

#[test]
fn enum_adapters_finds_one() {
    let w = World::new();
    let f = factory(&w);
    w.g.poke(OUT, &[0xff; 4]);
    assert_eq!(
        enum_adapters(w.t, &w.g, f.factory, 1, OUT),
        Ok(hr::DXGI_ERROR_NOT_FOUND)
    );
    assert_eq!(w.g.peek_u32(OUT), 0);
    assert_eq!(
        enum_adapters(w.t, &w.g, f.factory, 0, 0),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        enum_adapters(w.t, &w.g, Handle::new(900, 1), 0, OUT),
        Ok(hr::E_INVALIDARG),
        "stale"
    );
    let a = adapter(&w, &f);
    assert_eq!(w.t.peek(handle(&w, a)).unwrap().kind, Kind::Adapter);
    assert_eq!(
        enum_outputs(w.t, &w.g, handle(&w, a), 1, OUT2),
        Ok(hr::DXGI_ERROR_NOT_FOUND)
    );
    assert_eq!(
        enum_outputs(w.t, &w.g, f.factory, 0, OUT2),
        Ok(hr::E_INVALIDARG),
        "not an adapter"
    );
    assert_eq!(w.t.live(), 2);
}

#[test]
fn adapter_descriptions() {
    let w = World::new();
    let f = factory(&w);
    let a = handle(&w, adapter(&w, &f));
    w.g.poke(BUF, &[0xee; 320]);
    assert_eq!(adapter_get_desc(w.t, &w.g, a, 1, BUF), Ok(hr::S_OK));
    let d = w.g.peek(BUF, 296);
    let name: Vec<u16> = d[..18]
        .chunks(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    assert_eq!(String::from_utf16_lossy(&name), "Apple GPU");
    assert_eq!(w.g.peek_u32(BUF + 256), crate::gpuident::VENDOR_APPLE);
    assert_eq!(w.g.peek_u32(BUF + 272), 0x7ff0_0000, "SIZE_T capped");
    assert_eq!(w.g.peek_u32(BUF + 284), LUID_LOW);
    assert_eq!(w.g.peek_u32(BUF + 292), 0, "Flags");
    assert_eq!(w.g.peek(BUF + 296, 1), [0xee]);
    w.g.poke(BUF, &[0xee; 320]);
    assert_eq!(adapter_get_desc(w.t, &w.g, a, 0, BUF), Ok(hr::S_OK));
    assert_eq!(w.g.peek(BUF + 292, 1), [0xee], "DESC is 292 bytes");
    assert_eq!(adapter_get_desc(w.t, &w.g, a, 3, BUF), Ok(hr::S_OK));
    assert_eq!(w.g.peek(BUF + 304, 1), [0xee], "DESC3 is 304 bytes");
    assert_eq!(
        adapter_get_desc(w.t, &w.g, a, 2, 0),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert!(matches!(
        adapter_get_desc(w.t, &w.g, a, 0, 0),
        Err(Stop::Av(x)) if x.addr == 0
    ));
}

#[test]
fn adapters_by_luid_warp_and_preference() {
    let w = World::new();
    let f = factory(&w).factory;
    put_iid(&w, IID, "IDXGIAdapter1");
    assert_eq!(
        enum_adapter_by_luid(w.t, &w.g, f, LUID_LOW, 0, IID, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(
        w.t.peek(handle(&w, w.g.peek_u32(OUT))).unwrap().kind,
        Kind::Adapter
    );
    w.g.poke(OUT, &[0xff; 4]);
    assert_eq!(
        enum_adapter_by_luid(w.t, &w.g, f, 1, 0, IID, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(w.g.peek_u32(OUT), 0);
    assert_eq!(enum_warp_adapter(w.t, &w.g, f, IID, OUT), Ok(hr::S_OK));
    assert_eq!(
        enum_adapter_by_gpu_preference(w.t, &w.g, f, 1, 0, IID, OUT),
        Ok(hr::DXGI_ERROR_NOT_FOUND)
    );
    put_iid(&w, IID, "IUnknown");
    assert_eq!(
        enum_adapter_by_gpu_preference(w.t, &w.g, f, 0, 0, IID, OUT),
        Ok(hr::S_OK)
    );
    let live = w.t.live();
    put_iid(&w, IID, "IDXGIFactory");
    assert_eq!(
        enum_warp_adapter(w.t, &w.g, f, IID, OUT),
        Ok(hr::E_NOINTERFACE)
    );
    assert_eq!(w.g.peek_u32(OUT), 0);
    assert_eq!(enum_warp_adapter(w.t, &w.g, f, 0, OUT), Ok(hr::E_POINTER));
    assert_eq!(enum_warp_adapter(w.t, &w.g, f, IID, 0), Ok(hr::E_POINTER));
    assert_eq!(w.t.live(), live, "nothing made on a failure");
}

#[test]
fn parents() {
    let w = World::new();
    let f = factory(&w);
    let a = adapter(&w, &f);
    let o = output(&w, a);
    put_iid(&w, IID, "IDXGIAdapter");
    assert_eq!(get_parent(w.t, &w.g, handle(&w, o), IID, OUT), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT), a);
    assert_eq!(w.count(a), 3);
    put_iid(&w, IID, "IDXGIFactory1");
    assert_eq!(get_parent(w.t, &w.g, handle(&w, a), IID, OUT), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT), f.face);
    assert_eq!(w.count(f.face), 3);
    w.g.poke(OUT, &[0xff; 4]);
    assert_eq!(
        factory_get_parent(w.t, &w.g, f.factory, IID, OUT),
        Ok(hr::E_NOINTERFACE)
    );
    assert_eq!(w.g.peek_u32(OUT), 0);
    put_iid(&w, IID, "IDXGIOutput");
    assert_eq!(
        get_parent(w.t, &w.g, handle(&w, a), IID, OUT),
        Ok(hr::E_NOINTERFACE)
    );
    assert_eq!(w.count(f.face), 3, "a failed query takes no count");
}

#[test]
fn outputs_describe_the_display() {
    let w = World::new();
    let f = factory(&w);
    let o = handle(&w, output(&w, adapter(&w, &f)));
    w.g.poke(BUF, &[0xee; 160]);
    assert_eq!(output_get_desc(w.t, &w.g, o, false, BUF), Ok(hr::S_OK));
    assert_eq!(w.g.peek(BUF, 6), [b'\\', 0, b'\\', 0, b'.', 0]);
    assert_eq!(w.g.peek_u32(BUF + 72), 1920);
    assert_eq!(w.g.peek_u32(BUF + 76), 1080);
    assert_eq!(w.g.peek_u32(BUF + 80), 1, "attached");
    assert_eq!(w.g.peek_u32(BUF + 84), 1, "identity");
    assert_eq!(w.g.peek_u32(BUF + 88), Fixed.monitor());
    assert_eq!(w.g.peek(BUF + 92, 1), [0xee]);
    assert_eq!(output_get_desc(w.t, &w.g, o, true, BUF), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(BUF + 92), 8, "bits per colour");
    assert_eq!(w.g.peek_u32(BUF + 140), 270.0f32.to_bits());
    assert_eq!(w.g.peek(BUF + 144, 1), [0xee]);
    assert_eq!(
        output_get_desc(w.t, &w.g, o, false, 0),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
}

#[test]
fn display_mode_lists() {
    let w = World::new();
    let f = factory(&w);
    let o = handle(&w, output(&w, adapter(&w, &f)));
    let all = modes(&Fixed, 87).len() as u32;
    assert!(all > 4);
    w.g.write_u32(OUT, 0).unwrap();
    assert_eq!(
        get_display_mode_list(w.t, &w.g, o, 87, 0, OUT, 0, false),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), all);
    assert_eq!(
        get_display_mode_list(w.t, &w.g, o, 87, 0, OUT, BUF, false),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(BUF), 640, "ascending");
    assert_eq!(w.g.peek_u32(BUF + 8), 60);
    assert_eq!(w.g.peek_u32(BUF + 16), 87);
    assert_eq!(w.g.peek_u32(BUF + 20), 1, "progressive");
    w.g.write_u32(OUT, 2).unwrap();
    assert_eq!(
        get_display_mode_list(w.t, &w.g, o, 87, 0, OUT, BUF, true),
        Ok(hr::DXGI_ERROR_MORE_DATA)
    );
    assert_eq!(w.g.peek_u32(OUT), 2);
    assert_eq!(w.g.peek_u32(BUF + 32), 800, "DESC1 is 32 bytes");
    w.g.write_u32(OUT, 2).unwrap();
    assert_eq!(
        get_display_mode_list(w.t, &w.g, o, 87, 0, OUT, BUF, false),
        Ok(hr::S_OK),
        "version 0 has no MORE_DATA"
    );
    assert_eq!(
        get_display_mode_list(w.t, &w.g, o, 0, 0, OUT, 0, false),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), 0, "no format, no modes");
    assert_eq!(modes(&Fixed, 85)[0][4], 85, "16 bpp formats list");
    assert_eq!(
        get_display_mode_list(w.t, &w.g, o, 87, 0, 0, 0, false),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    w.g.unmap(BAD, 0x1000);
    assert!(matches!(
        get_display_mode_list(w.t, &w.g, o, 87, 0, BAD, 0, false),
        Err(Stop::Av(x)) if x.addr == BAD
    ));
    w.g.write_u32(OUT, 100).unwrap();
    assert!(matches!(
        get_display_mode_list(w.t, &w.g, o, 87, 0, OUT, BAD - 64, false),
        Err(Stop::Av(x)) if x.addr == BAD
    ));
}

#[test]
fn closest_modes() {
    let w = World::new();
    let f = factory(&w);
    let o = handle(&w, output(&w, adapter(&w, &f)));
    let want = |m: [u32; 7]| {
        let b: Vec<u8> = m.iter().flat_map(|x| x.to_le_bytes()).collect();
        w.g.poke(BUF, &b);
    };
    want([1000, 700, 0, 0, 87, 0, 0]);
    assert_eq!(
        find_closest_matching_mode(w.t, &w.g, o, BUF, OUT, 0, false),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek(OUT, 8), [0, 4, 0, 0, 0, 3, 0, 0], "1024x768");
    want([0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        find_closest_matching_mode(w.t, &w.g, o, BUF, OUT, 0, true),
        Ok(hr::DXGI_ERROR_INVALID_CALL),
        "no format needs a device"
    );
    assert_eq!(
        find_closest_matching_mode(w.t, &w.g, o, BUF, OUT, 0x1234, true),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), 1920, "the current mode's size");
    assert_eq!(w.g.peek_u32(OUT + 16), 87);
    want([800, 0, 0, 0, 87, 0, 0]);
    assert_eq!(
        find_closest_matching_mode(w.t, &w.g, o, BUF, OUT, 0, false),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        find_closest_matching_mode(w.t, &w.g, o, 0, OUT, 0, false),
        Ok(hr::E_INVALIDARG)
    );
    w.g.unmap(BAD, 0x1000);
    assert!(matches!(
        find_closest_matching_mode(w.t, &w.g, o, BAD, OUT, 0, false),
        Err(Stop::Av(_))
    ));
    w.g.protect(0x13_0400, 4);
    assert!(matches!(
        find_closest_matching_mode(w.t, &w.g, o, BUF, 0x13_0400, 0, false),
        Err(Stop::Av(x)) if x.write
    ));
}

#[test]
fn the_small_factory_answers() {
    let w = World::new();
    let f = factory(&w).factory;
    assert_eq!(make_window_association(w.t, f, 0x1234, 0), Ok(hr::S_OK));
    w.g.poke(OUT, &[0xff; 4]);
    assert_eq!(get_window_association(w.t, &w.g, f, OUT), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT), 0);
    assert_eq!(
        get_window_association(w.t, &w.g, f, 0),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        check_feature_support(w.t, &w.g, f, FEATURE_ALLOW_TEARING, OUT, 4),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), 1);
    assert_eq!(
        check_feature_support(w.t, &w.g, f, 1, OUT, 4),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        check_feature_support(w.t, &w.g, f, 0, OUT, 8),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        register_cookie(w.t, &w.g, f, Kind::Factory, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), 1);
    assert_eq!(
        register_cookie(w.t, &w.g, f, Kind::Factory, 0),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        register_cookie(w.t, &w.g, f, Kind::Adapter, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(unregister(w.t, f, Kind::Factory), Ok(hr::S_OK));
    assert_eq!(not_implemented(0), hr::DXGI_ERROR_INVALID_CALL);
    assert_eq!(not_implemented(OUT), hr::E_NOTIMPL);
    assert_eq!(
        (
            is_current(),
            is_windowed_stereo_enabled(),
            get_creation_flags()
        ),
        (1, 0, 0)
    );
}

/// G24: Register asks the i686 side for a duplicate of the event (HOST DUP_EVENT; nothing kept
/// before the answer) and registers that; the adapter's final release drops the registration and
/// owes the duplicate its CloseHandle.
#[test]
fn budget_events_register_a_duplicate_and_go_with_their_adapter() {
    use crate::budget::{Due, take_due};
    use crate::ctx::call::set_host_answer_for_tests;
    let w = World::new();
    let f = factory(&w);
    let af = adapter(&w, &f);
    let a = handle(&w, af);
    let dup = vmmate_d3d_w64abi::host_query::DUP_EVENT;
    assert_eq!(
        register_budget_event(w.t, &w.g, a, 0x44, 0),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        register_budget_event(w.t, &w.g, a, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        register_budget_event(w.t, &w.g, a, 0x44, OUT),
        Err(Stop::Host {
            hwnd: 0x44,
            query: dup
        })
    );
    assert_eq!(
        take_due(crate::calltls::CallTls::here(), 1),
        None,
        "nothing kept before the answer"
    );
    set_host_answer_for_tests(dup, 0);
    assert_eq!(
        register_budget_event(w.t, &w.g, a, 0x44, OUT),
        Ok(hr::E_INVALIDARG),
        "DuplicateHandle failed"
    );
    set_host_answer_for_tests(dup, 0x48);
    assert_eq!(register_budget_event(w.t, &w.g, a, 0x44, OUT), Ok(hr::S_OK));
    assert_ne!(w.g.peek_u32(OUT), 0);
    assert_eq!(take_due(crate::calltls::CallTls::here(), 1), None);
    assert_eq!(w.app_release(af), 0);
    assert_eq!(
        take_due(crate::calltls::CallTls::here(), 1),
        Some(Due::Close(0x48))
    );
    // the re-issue finds the adapter gone: the answered duplicate is not lost
    set_host_answer_for_tests(dup, 0x4c);
    assert_ne!(register_budget_event(w.t, &w.g, a, 0x44, OUT), Ok(hr::S_OK));
    assert_eq!(
        take_due(crate::calltls::CallTls::here(), 1),
        Some(Due::Close(0x4c))
    );
    assert_eq!(w.app_release(f.face), 0);
}

#[test]
fn the_small_adapter_and_output_answers() {
    let w = World::new();
    let fc = factory(&w);
    let af = adapter(&w, &fc);
    let a = handle(&w, af);
    let o = handle(&w, output(&w, af));
    put_iid(&w, IID, "ID3D10Device1");
    assert_eq!(
        check_interface_support(w.t, &w.g, a, IID, BUF),
        Ok(hr::S_OK)
    );
    let v = u64::from(w.g.peek_u32(BUF)) | u64::from(w.g.peek_u32(BUF + 4)) << 32;
    assert_eq!(v, Fixed.ident().driver_version);
    put_iid(&w, IID, "IDXGIFactory");
    assert_eq!(
        check_interface_support(w.t, &w.g, a, IID, BUF),
        Ok(hr::DXGI_ERROR_UNSUPPORTED)
    );
    assert_eq!(
        check_interface_support(w.t, &w.g, a, 0, BUF),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        query_video_memory_info(w.t, &w.g, a, 0, SEGMENT_LOCAL, BUF),
        Ok(hr::S_OK)
    );
    let peek64 = |at| u64::from(w.g.peek_u32(at)) | u64::from(w.g.peek_u32(at + 4)) << 32;
    assert_eq!(peek64(BUF), 2 << 30, "UINT64: not the SIZE_T desc's cap");
    assert_eq!(peek64(BUF + 16), 1 << 30, "half for reservation");
    assert_eq!(
        query_video_memory_info(w.t, &w.g, a, 1, SEGMENT_LOCAL, BUF),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        query_video_memory_info(w.t, &w.g, a, 0, 2, BUF),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        query_video_memory_info(w.t, &w.g, a, 0, 0, 0),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(set_video_memory_reservation(w.t, a, 0), Ok(hr::S_OK));
    assert_eq!(
        set_video_memory_reservation(w.t, a, 1),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        register_cookie(w.t, &w.g, a, Kind::Adapter, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(wait_for_vblank(w.t, o), Ok(hr::S_OK));
    assert_eq!(wait_for_vblank(w.t, a), Ok(hr::E_INVALIDARG));
    assert_eq!(output_get_frame_statistics(w.t, &w.g, o, BUF), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(BUF + 8), 60, "vblanks at 1 s");
    assert_eq!(w.g.peek_u32(BUF + 16), 10_000_000, "QPC at 1 s");
    assert_eq!(
        output_get_frame_statistics(w.t, &w.g, o, 0),
        Ok(hr::E_INVALIDARG)
    );
    let gamma = gamma_control(w.t, o, BUF).unwrap();
    assert!(gamma == hr::DXGI_ERROR_INVALID_CALL || gamma == hr::E_NOTIMPL);
    assert_eq!(no_support(w.t, &w.g, o, OUT), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT), 0);
    assert_eq!(no_support(w.t, &w.g, o, 0), Ok(hr::DXGI_ERROR_INVALID_CALL));
    assert_eq!(supports_overlays(), 0);
}

#[test]
fn guest_faults_create_nothing() {
    let w = World::new();
    let f = factory(&w).factory;
    w.g.unmap(BAD, 0x1000);
    w.g.protect(0x13_0400, 4);
    let ro = 0x13_0400;
    let live = w.t.live();
    assert!(matches!(
        enum_adapters(w.t, &w.g, f, 0, ro),
        Err(Stop::Av(x)) if x.write
    ));
    assert!(matches!(
        enum_adapter_by_luid(w.t, &w.g, f, LUID_LOW, 0, BAD, OUT),
        Err(Stop::Av(x)) if x.addr == BAD
    ));
    put_iid(&w, IID, "IDXGIAdapter");
    assert!(matches!(
        enum_warp_adapter(w.t, &w.g, f, IID, ro),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        enum_adapter_by_gpu_preference(w.t, &w.g, f, 0, 0, IID, BAD),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        get_window_association(w.t, &w.g, f, ro),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        check_feature_support(w.t, &w.g, f, 0, ro, 4),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        register_cookie(w.t, &w.g, f, Kind::Factory, ro),
        Err(Stop::Av(_))
    ));
    assert_eq!(w.t.live(), live);
}

#[test]
fn adapter_and_output_faults() {
    let w = World::new();
    let fc = factory(&w);
    let af = adapter(&w, &fc);
    let a = handle(&w, af);
    let o = handle(&w, output(&w, af));
    w.g.unmap(BAD, 0x1000);
    let live = w.t.live();
    assert!(matches!(
        enum_outputs(w.t, &w.g, a, 0, BAD),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        adapter_get_desc(w.t, &w.g, a, 1, BAD - 8),
        Err(Stop::Av(x)) if x.addr == BAD
    ));
    assert!(matches!(
        get_parent(w.t, &w.g, a, BAD, OUT),
        Err(Stop::Av(_))
    ));
    put_iid(&w, IID, "IDXGIObject");
    assert!(matches!(
        get_parent(w.t, &w.g, a, IID, BAD),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        check_interface_support(w.t, &w.g, a, BAD, OUT),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        query_video_memory_info(w.t, &w.g, a, 0, 0, BAD),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        output_get_desc(w.t, &w.g, o, true, BAD),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        output_get_frame_statistics(w.t, &w.g, o, BAD),
        Err(Stop::Av(_))
    ));
    assert_eq!(w.t.live(), live);
}

#[test]
fn a_deferred_factory_release_runs_after_the_device_lock() {
    let w = World::new();
    let f = factory(&w);
    // a swap chain's count, given back lock-free (swapchain::give_back_factory)
    let mut guard = lock_of(w.t, f.factory).unwrap().unwrap();
    guard.objs().add_ref(f.factory);
    drop(guard);
    assert_eq!(w.app_release(f.face), 1);
    w.count_of(f.face)
        .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    defer_release(f.factory);
    assert!(w.t.peek(f.factory).is_some(), "only queued");
    run_deferred(crate::calltls::CallTls::here(), w.t, &w.g);
    assert!(w.t.peek(f.factory).is_none());
    assert_eq!(w.t.live(), 0);
}

#[test]
fn get_adapter_returns_the_native_adapter_and_holds_it_until_device_destroy() {
    let w = World::new();
    let f = factory(&w);
    let af = adapter(&w, &f);
    let ah = handle(&w, af);
    assert_eq!(w.count(f.face), 2);
    assert_eq!(w.count(af), 1);
    let dev = crate::device::create_device_owning(
        w.t,
        &w.g,
        &w.slab,
        &crate::exec::Drain,
        crate::device::level::L11_0,
        0,
        false,
        None,
        Some(ah),
    )
    .unwrap();
    assert_eq!(w.count(af), 2, "app and device");
    assert_eq!(w.count(f.face), 2, "app and adapter");
    assert_eq!(device_get_adapter(w.t, &w.g, dev.device, OUT), Ok(hr::S_OK));
    let got1 = w.g.peek_u32(OUT);
    assert_eq!(got1, af, "same adapter object");
    assert_eq!(w.count(af), 3);
    assert_eq!(
        device_get_adapter(w.t, &w.g, dev.device, OUT2),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT2), af, "same handle on repeated calls");
    assert_eq!(w.count(af), 4);
    assert_eq!(w.app_release(af), 3);
    assert_eq!(w.app_release(af), 2);
    assert_eq!(w.app_release(af), 1);
    assert_eq!(w.app_release(f.face), 1);
    assert!(
        w.t.peek(ah).is_some() && w.t.peek(f.factory).is_some(),
        "adapter and factory outlive the app's own Release while the device lives"
    );
    assert_eq!(w.app_release(dev.device_face), 0);
    assert!(w.t.peek(dev.device).is_none());
    assert!(w.t.peek(ah).is_none(), "adapter dies with the device");
    assert!(
        w.t.peek(f.factory).is_none(),
        "factory dies with the adapter"
    );
    assert_eq!(w.t.live(), 0);
}

#[test]
fn get_adapter_on_null_adapter_device_creates_one_hidden_factory() {
    let w = World::new();
    let dev = crate::device::create_device(
        w.t,
        &w.g,
        &w.slab,
        &crate::exec::Drain,
        crate::device::level::L11_0,
        0,
        false,
    )
    .unwrap();
    assert_eq!(w.t.live(), 1);
    assert_eq!(device_get_adapter(w.t, &w.g, dev.device, OUT), Ok(hr::S_OK));
    let a1 = w.g.peek_u32(OUT);
    let ah = handle(&w, a1);
    assert_eq!(w.t.peek(ah).unwrap().kind, Kind::Adapter);
    assert_eq!(w.count(a1), 2, "device hold plus caller");
    assert_eq!(w.t.live(), 3, "device, hidden factory, adapter");
    put_iid(&w, IID, "IDXGIFactory");
    assert_eq!(get_parent(w.t, &w.g, ah, IID, OUT2), Ok(hr::S_OK));
    let hf = w.g.peek_u32(OUT2);
    let hfh = handle(&w, hf);
    assert_eq!(w.count(hf), 2, "adapter hold plus GetParent");
    assert_eq!(
        w.app_release(hf),
        1,
        "only the adapter holds the hidden factory"
    );
    assert_eq!(
        device_get_adapter(w.t, &w.g, dev.device, OUT2),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT2), a1, "same adapter on repeated calls");
    assert_eq!(w.count(a1), 3);
    assert_eq!(w.t.live(), 3);
    assert_eq!(w.app_release(a1), 2);
    assert_eq!(w.app_release(a1), 1);
    assert!(w.t.peek(ah).is_some() && w.t.peek(hfh).is_some());
    assert_eq!(w.app_release(dev.device_face), 0);
    assert!(w.t.peek(ah).is_none());
    assert!(w.t.peek(hfh).is_none());
    assert_eq!(w.t.live(), 0);
}

#[test]
fn get_adapter_and_get_parent_validate_out_and_faults() {
    let w = World::new();
    let dev = crate::device::create_device(
        w.t,
        &w.g,
        &w.slab,
        &crate::exec::Drain,
        crate::device::level::L11_0,
        0,
        false,
    )
    .unwrap();
    w.g.unmap(BAD, 0x1000);
    w.g.protect(0x13_0400, 4);
    let ro = 0x13_0400;
    assert_eq!(
        device_get_adapter(w.t, &w.g, dev.device, 0),
        Ok(hr::E_INVALIDARG)
    );
    assert!(matches!(
        device_get_adapter(w.t, &w.g, dev.device, ro),
        Err(Stop::Av(x)) if x.write
    ));
    assert!(matches!(
        device_get_adapter(w.t, &w.g, dev.device, BAD),
        Err(Stop::Av(x)) if x.write
    ));
    assert_eq!(
        w.t.live(),
        1,
        "no hidden factory created on invalid or faulting out"
    );
    assert_eq!(
        device_get_parent(w.t, &w.g, dev.device, 0, OUT),
        Ok(hr::E_POINTER)
    );
    put_iid(&w, IID, "IDXGIAdapter1");
    assert_eq!(
        device_get_parent(w.t, &w.g, dev.device, IID, 0),
        Ok(hr::E_POINTER)
    );
    assert!(matches!(
        device_get_parent(w.t, &w.g, dev.device, IID, ro),
        Err(Stop::Av(x)) if x.write
    ));
    put_iid(&w, IID, "IDXGIFactory");
    assert_eq!(
        device_get_parent(w.t, &w.g, dev.device, IID, OUT),
        Ok(hr::E_NOINTERFACE)
    );
    assert_eq!(w.t.live(), 1, "still no hidden factory created");
    put_iid(&w, IID, "IDXGIAdapter1");
    assert_eq!(
        device_get_parent(w.t, &w.g, dev.device, IID, OUT),
        Ok(hr::S_OK)
    );
    let a = w.g.peek_u32(OUT);
    assert_eq!(w.count(a), 2, "device hold plus GetParent");
    assert_eq!(
        device_get_adapter(w.t, &w.g, dev.device, OUT2),
        Ok(hr::S_OK)
    );
    assert_eq!(
        w.g.peek_u32(OUT2),
        a,
        "GetParent and GetAdapter return the same adapter"
    );
    assert_eq!(w.count(a), 3);
    assert_eq!(w.app_release(a), 2);
    assert_eq!(w.app_release(a), 1);
    assert_eq!(w.app_release(dev.device_face), 0);
    assert_eq!(w.t.live(), 0);
}

#[test]
fn failed_device_creation_gives_back_its_adapter_hold() {
    let w = World::new();
    let f = factory(&w);
    let af = adapter(&w, &f);
    let ah = handle(&w, af);
    assert_eq!(w.app_release(f.face), 1);
    // fails before create_domain (slab too small for device faces): AdapterHold drops the hold
    let tiny_pre = Arc::new(Mutex::new(Slab::new(BUF + 0x400, 0x20, vec![]).unwrap()));
    assert_eq!(
        crate::device::create_device_owning(
            w.t,
            &w.g,
            &tiny_pre,
            &crate::exec::Drain,
            crate::device::level::L11_0,
            0,
            false,
            None,
            Some(ah),
        )
        .err(),
        Some(hr::E_OUTOFMEMORY)
    );
    assert_eq!(
        w.count(af),
        1,
        "adapter hold returned on pre-domain failure"
    );
    // fails after create_domain (room for device, none for immediate context): destroy_device
    // gives the hold back and runs deferred release
    let tiny_post = Arc::new(Mutex::new(Slab::new(BUF + 0x500, 0x40, vec![]).unwrap()));
    assert_eq!(
        crate::device::create_device_owning(
            w.t,
            &w.g,
            &tiny_post,
            &crate::exec::Drain,
            crate::device::level::L11_0,
            0,
            true,
            None,
            Some(ah),
        )
        .err(),
        Some(hr::E_OUTOFMEMORY)
    );
    assert_eq!(
        w.count(af),
        1,
        "adapter hold returned on post-domain failure"
    );
    assert_eq!(w.app_release(af), 0);
    assert_eq!(w.t.live(), 0);
}

#[test]
fn refresh_display_changes_output_desktop_coordinates() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            reset_display_for_tests();
        }
    }
    let _reset = Reset;
    let w = World::new();
    let f = factory(&w);
    let o = handle(&w, output(&w, adapter(&w, &f)));
    assert_eq!(output_get_desc(w.t, &w.g, o, false, BUF), Ok(hr::S_OK));
    assert_eq!(
        (w.g.peek_u32(BUF + 72), w.g.peek_u32(BUF + 76)),
        (1920, 1080)
    );
    assert_eq!(refresh_display(&w.g, 0), hr::E_INVALIDARG);
    let blk = BUF + 0x200;
    w.g.poke(
        blk,
        &[0u8; std::mem::size_of::<vmmate_d3d_w64abi::DisplayBlock>()],
    );
    assert_eq!(
        refresh_display(&w.g, blk),
        hr::E_INVALIDARG,
        "zero current mode is refused"
    );
    let mut words = [0u32; 20];
    words[10..14].copy_from_slice(&[1280, 720, 32, 120]);
    words[14] = 120;
    words[15] = 0x2222;
    words[16] = 10_000_000;
    let raw: Vec<u8> = words.iter().flat_map(|x| x.to_le_bytes()).collect();
    w.g.poke(blk, &raw);
    assert_eq!(refresh_display(&w.g, blk), hr::S_OK);
    assert_eq!(output_get_desc(w.t, &w.g, o, false, BUF), Ok(hr::S_OK));
    assert_eq!(
        (
            w.g.peek_u32(BUF + 64),
            w.g.peek_u32(BUF + 68),
            w.g.peek_u32(BUF + 72),
            w.g.peek_u32(BUF + 76),
            w.g.peek_u32(BUF + 88),
        ),
        (0, 0, 1280, 720, 0x2222)
    );
}
