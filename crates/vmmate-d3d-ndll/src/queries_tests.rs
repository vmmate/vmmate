use super::*;
use crate::device::create_device;
use crate::device::level;
use crate::device::tests::World;
use crate::exec::Drain;

const DESC: u32 = 0x13_0000;
const LEVELS: u32 = 0x13_0100;
const IID: u32 = 0x13_0180;
const CHOSEN: u32 = 0x13_01c0;
const OUT: u32 = 0x13_0200;
const GOT: u32 = 0x13_0300;

fn words(w: &World, at: u32, v: &[u32]) {
    let b: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    w.g.poke(at, &b);
}

fn handle_of(w: &World, face: u32) -> Handle {
    Handle(w.g.peek_u32(face + 8))
}

fn kind_of(w: &World, face: u32) -> Option<Kind> {
    w.t.peek(handle_of(w, face)).map(|p| p.kind)
}

#[test]
fn every_query_type_round_trips_its_description() {
    let w = World::new();
    let c = w.device();
    for q in 0..=query::LAST {
        words(&w, DESC, &[q, 1]);
        assert_eq!(create_query(w.t, &w.g, c.device, DESC, OUT), Ok(hr::S_OK));
        let face = w.g.peek_u32(OUT);
        let h = handle_of(&w, face);
        let expect = if is_predicate(q) {
            Kind::Predicate
        } else {
            Kind::Query
        };
        assert_eq!(kind_of(&w, face), Some(expect), "query {q}");
        get_desc(w.t, &w.g, h, GOT).unwrap();
        assert_eq!(w.g.peek(GOT, 8), w.g.peek(DESC, 8));
        words(&w, GOT, &[9, 9, 9]);
        get_desc1(w.t, &w.g, h, GOT).unwrap();
        assert_eq!([w.g.peek_u32(GOT + 4), w.g.peek_u32(GOT + 8)], [1, 0]);
        assert_eq!(get_data_size(w.t, h), Ok(data_size(q)));
        assert_eq!(w.count(c.device_face), 3);
        assert_eq!(w.app_release(face), 0);
        assert!(w.t.peek(h).is_none());
    }
    assert_eq!(w.t.live(), 2);
}

#[test]
fn data_sizes_are_todays() {
    let sizes: Vec<u32> = (0..=15).map(data_size).collect();
    assert_eq!(
        sizes,
        [4, 8, 8, 16, 88, 4, 16, 4, 16, 4, 16, 4, 16, 4, 16, 4]
    );
    let predicates: Vec<u32> = (0..=15).filter(|&q| is_predicate(q)).collect();
    assert_eq!(predicates, [5, 7, 9, 11, 13, 15]);
}

#[test]
fn query_descriptions_are_checked_as_today() {
    let w = World::new();
    let c = w.device();
    for (d, why) in [
        ([16, 0], "past the last type"),
        ([0, 2], "an unknown misc flag"),
    ] {
        words(&w, DESC, &d);
        assert_eq!(
            create_query(w.t, &w.g, c.device, DESC, OUT),
            Ok(hr::E_INVALIDARG),
            "{why}"
        );
    }
    assert_eq!(
        create_query(w.t, &w.g, c.device, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    words(&w, DESC, &[1, 0]);
    assert_eq!(create_query(w.t, &w.g, c.device, DESC, 0), Ok(hr::S_FALSE));
    words(&w, DESC, &[1, 0]);
    assert_eq!(
        create_predicate(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG),
        "occlusion is no predicate"
    );
    words(&w, DESC, &[9, 0]);
    assert_eq!(
        create_predicate(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG),
        "CreatePredicate takes the two stream-less predicate types only"
    );
    words(&w, DESC, &[7, 2]);
    assert_eq!(
        create_predicate(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG)
    );
    words(&w, DESC, &[7, 0]);
    assert_eq!(
        create_predicate(w.t, &w.g, c.device, DESC, 0),
        Ok(hr::S_FALSE)
    );
    assert_eq!(
        create_predicate(w.t, &w.g, c.device, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(w.t.live(), 2);
}

#[test]
fn predicates() {
    let w = World::new();
    let c = w.device();
    for q in [query::OCCLUSION_PREDICATE, query::SO_OVERFLOW_PREDICATE] {
        words(&w, DESC, &[q, 1]);
        assert_eq!(
            create_predicate(w.t, &w.g, c.device, DESC, OUT),
            Ok(hr::S_OK)
        );
        let face = w.g.peek_u32(OUT);
        assert_eq!(kind_of(&w, face), Some(Kind::Predicate));
        get_desc(w.t, &w.g, handle_of(&w, face), GOT).unwrap();
        assert_eq!(w.g.peek(GOT, 8), w.g.peek(DESC, 8));
        assert_eq!(get_data_size(w.t, handle_of(&w, face)), Ok(4));
        assert_eq!(w.app_release(face), 0);
    }
    assert_eq!(w.t.live(), 2);
}

#[test]
fn query1_checks_the_context_type_and_refuses_predicates() {
    let w = World::new();
    let c = w.device();
    words(&w, DESC, &[2, 0, 5]);
    assert_eq!(
        create_query1(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG)
    );
    words(&w, DESC, &[5, 0, 0]);
    assert_eq!(
        create_query1(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_NOINTERFACE),
        "a predicate is no ID3D11Query1"
    );
    assert_eq!(w.g.peek_u32(OUT), 0);
    assert_eq!(create_query1(w.t, &w.g, c.device, DESC, 0), Ok(hr::S_FALSE));
    assert_eq!(
        create_query1(w.t, &w.g, c.device, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    words(&w, DESC, &[17, 0, 0]);
    assert_eq!(
        create_query1(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(w.t.live(), 2);
    words(&w, DESC, &[2, 0, 3]);
    assert_eq!(create_query1(w.t, &w.g, c.device, DESC, OUT), Ok(hr::S_OK));
    let face = w.g.peek_u32(OUT);
    assert_eq!(kind_of(&w, face), Some(Kind::Query));
    get_desc1(w.t, &w.g, handle_of(&w, face), GOT).unwrap();
    assert_eq!(
        [
            w.g.peek_u32(GOT),
            w.g.peek_u32(GOT + 4),
            w.g.peek_u32(GOT + 8)
        ],
        [2, 0, 0],
        "GetDesc1 says CONTEXT_TYPE_ALL"
    );
}

#[test]
fn query_faults_stop_before_anything_is_created() {
    let w = World::new();
    let c = w.device();
    w.g.unmap(0x13_8000, 0x1000);
    assert!(matches!(
        create_query(w.t, &w.g, c.device, 0x13_8000, OUT),
        Err(Stop::Av(f)) if f.addr == 0x13_8000 && !f.write
    ));
    assert!(matches!(
        create_query1(w.t, &w.g, c.device, 0x13_7ffc, OUT),
        Err(Stop::Av(f)) if f.addr == 0x13_8000
    ));
    assert!(matches!(
        create_predicate(w.t, &w.g, c.device, 0x13_8000, OUT),
        Err(Stop::Av(_))
    ));
    words(&w, DESC, &[0, 0]);
    w.g.protect(0x13_0400, 4);
    assert!(matches!(
        create_query(w.t, &w.g, c.device, DESC, 0x13_0400),
        Err(Stop::Av(f)) if f.write
    ));
    assert_eq!(w.t.live(), 2);
    assert_eq!(create_query(w.t, &w.g, c.device, DESC, OUT), Ok(hr::S_OK));
    let h = handle_of(&w, w.g.peek_u32(OUT));
    assert!(matches!(get_desc(w.t, &w.g, h, 0x13_0400), Err(Stop::Av(f)) if f.write));
    assert!(matches!(
        get_desc1(w.t, &w.g, h, 0x13_8000),
        Err(Stop::Av(_))
    ));
}

#[test]
fn query_getters_ignore_other_objects() {
    let w = World::new();
    let c = w.device();
    let (ctx, _) = c.context.unwrap();
    words(&w, GOT, &[7, 7]);
    get_desc(w.t, &w.g, ctx, GOT).unwrap();
    get_desc(w.t, &w.g, Handle::new(900, 1), GOT).unwrap();
    assert_eq!(w.g.peek_u32(GOT), 7);
    assert_eq!(get_data_size(w.t, ctx), Ok(0));
    get_desc(w.t, &w.g, ctx, 0).unwrap();
}

#[test]
fn counters_are_not_implemented() {
    assert_eq!(create_counter(), hr::E_NOTIMPL);
    assert_eq!(check_counter(), hr::E_NOTIMPL);
    check_counter_info();
}

#[test]
fn deferred_contexts() {
    let w = World::new();
    let c = w.device();
    assert_eq!(
        create_deferred_context(w.t, &w.g, c.device, 1, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        create_deferred_context(w.t, &w.g, c.device, 0, 0),
        Ok(hr::E_POINTER)
    );
    assert_eq!(w.t.live(), 2);
    assert_eq!(
        create_deferred_context(w.t, &w.g, c.device, 0, OUT),
        Ok(hr::S_OK)
    );
    let face = w.g.peek_u32(OUT);
    let h = handle_of(&w, face);
    assert_eq!(kind_of(&w, face), Some(Kind::Deferred));
    {
        let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
        let objs = guard.objs();
        assert!(matches!(
            objs.get(h, Kind::Deferred),
            Some(Obj::Context(x)) if x.deferred
        ));
    }
    assert_eq!(w.count(c.device_face), 3);
    assert_eq!(w.app_release(face), 0);
    assert!(w.t.peek(h).is_none());
    assert_eq!(w.count(c.device_face), 2);
    w.g.protect(0x13_0400, 4);
    assert!(matches!(
        create_deferred_context(w.t, &w.g, c.device, 0, 0x13_0400),
        Err(Stop::Av(f)) if f.write
    ));
    assert_eq!(
        create_deferred_context(w.t, &w.g, Handle::new(900, 1), 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(w.t.live(), 2);
}

fn state(w: &World, dev: Handle, n: u32, iid: u32, out: u32) -> Res {
    create_device_context_state(w.t, &w.g, dev, 0, LEVELS, n, 7, iid, CHOSEN, out)
}

#[test]
fn context_states_pick_the_first_level_the_device_runs() {
    let w = World::new();
    let c = w.device();
    words(
        &w,
        LEVELS,
        &[level::L11_1, 0x9000, level::L10_0, level::L11_0],
    );
    w.g.poke(IID, &[0x5a; 16]);
    assert_eq!(state(&w, c.device, 4, IID, OUT), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(CHOSEN), level::L10_0);
    let face = w.g.peek_u32(OUT);
    let h = handle_of(&w, face);
    assert_eq!(kind_of(&w, face), Some(Kind::ContextState));
    {
        let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
        let objs = guard.objs();
        assert!(matches!(
            objs.get(h, Kind::ContextState),
            Some(Obj::ContextState(s)) if s.level == level::L10_0 && s.iid == [0x5a; 16]
        ));
    }
    assert_eq!(w.app_release(face), 0);
    assert!(w.t.peek(h).is_none());
    w.g.poke(CHOSEN, &[0; 4]);
    assert_eq!(state(&w, c.device, 4, 0, 0), Ok(hr::S_FALSE));
    assert_eq!(
        w.g.peek_u32(CHOSEN),
        level::L10_0,
        "chosen also when validating"
    );
    assert_eq!(w.t.live(), 2);
}

#[test]
fn context_states_are_checked_as_today() {
    let w = World::new();
    let c = create_device(w.t, &w.g, &w.slab, &Drain, level::L10_0, 0, true).unwrap();
    words(&w, LEVELS, &[level::L11_0, 0x9000]);
    words(&w, CHOSEN, &[0xdead]);
    assert_eq!(state(&w, c.device, 2, 0, OUT), Ok(hr::E_INVALIDARG));
    assert_eq!(w.g.peek_u32(CHOSEN), 0);
    words(&w, CHOSEN, &[0xdead]);
    assert_eq!(
        state(&w, c.device, 0, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "no levels"
    );
    assert_eq!(w.g.peek_u32(CHOSEN), 0);
    assert_eq!(
        create_device_context_state(w.t, &w.g, c.device, 0, 0, 1, 7, 0, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        create_device_context_state(w.t, &w.g, c.device, 0, 0xffff_fff0, 8, 7, 0, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "off the 32-bit space"
    );
    assert_eq!(w.t.live(), 2);
}

#[test]
fn context_state_faults_stop_before_anything_is_created() {
    for (bad, write) in [
        (LEVELS + 4, false),
        (IID, false),
        (CHOSEN, true),
        (OUT, true),
    ] {
        let w = World::new();
        let c = w.device();
        words(&w, LEVELS, &[level::L11_0, level::L10_0]);
        if write {
            w.g.protect(bad, 4);
        } else {
            w.g.unmap(bad, 4);
        }
        assert!(
            matches!(
                state(&w, c.device, 2, IID, OUT),
                Err(Stop::Av(f)) if f.addr == bad && f.write == write
            ),
            "{bad:#x}"
        );
        assert_eq!(w.t.live(), 2);
    }
}
