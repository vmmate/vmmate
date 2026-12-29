use super::*;
use crate::guest::Arena;
use crate::objects::{Obj, Shader, State};
use std::sync::atomic::AtomicU32;
use vmmate_gpucmd::cmd::ShaderStage;

fn device(t: &Table) -> (Handle, &'static Domain) {
    let (h, g) = t
        .create_domain(
            LockWord::host(),
            Kind::Device,
            DomainState::Device(Box::new(DeviceState::new(
                0xb000,
                0,
                std::sync::Arc::new(std::sync::Mutex::new(
                    crate::slab::Slab::new(0x10_0000, 0x1000, vec![]).unwrap(),
                )),
            ))),
            Obj::Device,
            Faces::default(),
        )
        .unwrap();
    let d = g.domain();
    drop(g);
    (h, d)
}

/// D9N: a retirable (Direct3D 9 device) domain with no device state, unlocked.
fn device9(t: &Table) -> &'static Domain {
    let (_, g) = t
        .create_domain(
            LockWord::host(),
            Kind::Device9,
            DomainState::Dead,
            Obj::D9(crate::d9dev::Obj9::Device),
            Faces::default(),
        )
        .unwrap();
    g.domain()
}

fn state(id: u32) -> Obj {
    Obj::State(State {
        id,
        desc: Box::new([]),
    })
}

fn count_word() -> u64 {
    Box::leak(Box::new(AtomicU32::new(1))) as *mut AtomicU32 as usize as u64
}

#[test]
fn kinds_are_the_contract_objects_in_order() {
    assert_eq!(Kind::ALL.len(), OBJECTS.len() + OBJECTS9.len());
    for (k, (name, _)) in Kind::ALL.iter().zip(OBJECTS.iter().chain(OBJECTS9)) {
        assert_eq!(k.name(), *name);
        assert_eq!(Kind::from_u8(*k as u8), Some(*k));
    }
    assert_eq!(
        Kind::Fence as usize,
        30,
        "the D3D11 kinds keep their values"
    );
    assert_eq!(Kind::from_u8(45), None);
    assert!(
        Kind::ALL
            .iter()
            .all(|k| k.is_d9() == (*k as usize >= OBJECTS.len()))
    );
    assert_eq!(
        Kind::Texture9.interfaces(),
        [
            "IDirect3DResource9",
            "IDirect3DBaseTexture9",
            "IDirect3DTexture9"
        ]
    );
    assert_eq!(
        Kind::Device9.interfaces(),
        ["IDirect3DDevice9", "IDirect3DDevice9Ex"]
    );
    assert_eq!(Kind::Volume9.interfaces(), ["IDirect3DVolume9"]);
    assert_eq!(
        Kind::Surface9.interfaces(),
        ["IDirect3DResource9", "IDirect3DSurface9"]
    );
}

/// D9N: a domain's drain runs at every lock take, and a retired word moves later takes off the
/// old word while the guard that took the old one still unlocks it.
#[test]
fn a_domain_drain_runs_at_every_take_and_a_retired_word_moves() {
    static RUNS: AtomicU32 = AtomicU32::new(0);
    let t = Table::with_quarantine(0);
    let d = device9(&t);
    d.set_drain(|_| {
        RUNS.fetch_add(1, Ordering::SeqCst);
    });
    drop(t.lock(d));
    drop(t.lock(d));
    assert_eq!(RUNS.load(Ordering::SeqCst), 2);
    let old = d.word();
    let mut g = t.lock(d);
    drop(g.kill());
    let new = LockWord::host();
    g.retire_word(new);
    assert_eq!(d.word().addr(), new.addr());
    assert_eq!(old.get().load(Ordering::SeqCst), lock_word::HELD);
    drop(g);
    assert_eq!(
        old.get().load(Ordering::SeqCst),
        0,
        "the guard unlocked its own word"
    );
    let g = t.lock(d);
    assert_eq!(new.get().load(Ordering::SeqCst), lock_word::HELD);
    drop(g);
}

#[test]
fn handles_are_checked_by_generation_kind_and_domain() {
    let t = Table::with_quarantine(0);
    let (dev, d) = device(&t);
    let (dev2, d2) = device(&t);
    assert_eq!(t.peek(dev).unwrap().kind, Kind::Device);
    assert!(t.peek(Handle(0)).is_none());
    let mut g = t.lock(d);
    let mut o = g.objs();
    let h = o
        .alloc(Kind::BlendState, state(7), Faces::default())
        .unwrap();
    assert!(matches!(o.get(h, Kind::BlendState), Some(Obj::State(s)) if s.id == 7));
    assert!(o.get(h, Kind::SamplerState).is_none(), "wrong kind");
    assert!(
        o.get(Handle::new(h.slot(), h.generation() + 1), Kind::BlendState)
            .is_none()
    );
    assert_eq!(t.peek(h).unwrap().domain.handle(), dev);
    drop(g);
    let mut g2 = t.lock(d2);
    assert_eq!(g2.handle(), dev2);
    assert!(
        g2.objs().get(h, Kind::BlendState).is_none(),
        "another device's object"
    );
    assert!(g2.objs().free(h).is_none(), "another device cannot free it");
    drop(g2);
    let mut g = t.lock(d);
    let body = g.objs().free(h).unwrap();
    assert!(matches!(body.obj, Obj::State(_)));
    assert!(g.objs().get(h, Kind::BlendState).is_none());
    assert!(t.peek(h).is_none(), "stale after free");
    // quarantine 0: the next alloc reuses the slot with the next generation
    let h2 = g
        .objs()
        .alloc(Kind::BlendState, state(8), Faces::default())
        .unwrap();
    assert_eq!(h2.slot(), h.slot());
    assert_eq!(h2.generation(), h.generation() + 1);
    assert!(
        g.objs().get(h, Kind::BlendState).is_none(),
        "the old handle stays dead"
    );
}

#[test]
fn freed_slots_wait_in_quarantine() {
    let t = Table::with_quarantine(4);
    let (_, d) = device(&t);
    let mut g = t.lock(d);
    let mut o = g.objs();
    let first = o
        .alloc(Kind::BlendState, state(0), Faces::default())
        .unwrap();
    o.free(first);
    let mut seen = vec![];
    for i in 0..4 {
        let h = o
            .alloc(Kind::BlendState, state(i), Faces::default())
            .unwrap();
        seen.push(h.slot());
        o.free(h);
    }
    assert!(
        !seen.contains(&first.slot()),
        "reused inside the quarantine: {seen:?}"
    );
    // first has waited 4 later frees: FIFO brings the oldest freed slot back first
    let reuse = o
        .alloc(Kind::BlendState, state(9), Faces::default())
        .unwrap();
    assert_eq!(reuse.slot(), first.slot());
    assert_eq!(reuse.generation(), 1);
    let next = o
        .alloc(Kind::BlendState, state(9), Faces::default())
        .unwrap();
    assert!(
        !seen.contains(&next.slot()),
        "4 waiting again: a fresh slot"
    );
}

#[test]
fn the_contract_quarantine_is_4096() {
    let t = Table::new();
    assert_eq!(t.quarantine, 4096);
}

#[test]
fn generations_wrap_within_12_bits() {
    let t = Table::with_quarantine(0);
    let (_, d) = device(&t);
    let mut g = t.lock(d);
    let mut o = g.objs();
    let mut h = o
        .alloc(Kind::BlendState, state(0), Faces::default())
        .unwrap();
    for _ in 0..4100 {
        o.free(h);
        h = o
            .alloc(Kind::BlendState, state(0), Faces::default())
            .unwrap();
    }
    assert!(h.generation() <= 0xfff);
    assert_eq!(h.generation(), 4100 % 4096);
}

#[test]
fn holds_and_public_counts() {
    let t = Table::with_quarantine(0);
    let (_, d) = device(&t);
    let mut g = t.lock(d);
    let mut o = g.objs();
    let faces = Faces {
        first: 0x10_0000,
        n: 1,
        count: count_word(),
    };
    let h = o
        .alloc(
            Kind::VertexShader,
            Obj::Shader(Shader {
                id: 3,
                stage: ShaderStage::Vertex,
                key: 0,
            }),
            faces,
        )
        .unwrap();
    assert_eq!(o.public(h), Some(1));
    assert_eq!(o.add_ref(h), Some(2));
    assert_eq!(o.release(h), Some(1));
    assert_eq!(o.release(h), Some(0));
    assert_eq!(o.release(h), Some(0), "never below 0");
    assert_eq!(
        o.add_ref(h),
        Some(1),
        "a native Get* may raise it from 0 under the lock"
    );
    assert!(o.hold(h));
    assert!(o.hold(h));
    assert_eq!(o.unhold(h), Some(1));
    assert_eq!(o.unhold(h), Some(0));
    assert_eq!(o.unhold(h), Some(0));
    let vs = crate::faces::vtable_index("ID3D11VertexShader").unwrap();
    let ps = crate::faces::vtable_index("ID3D11PixelShader").unwrap();
    assert_eq!(o.face(h, vs), Some(0x10_0000));
    assert_eq!(o.face(h, ps), None);
    o.free(h);
    assert!(!o.hold(h));
    assert_eq!(o.public(h), None);
}

#[test]
fn faces_resolve_only_at_their_own_address() {
    use vmmate_d3d_w64abi::face_flags;
    let t = Table::with_quarantine(0);
    let (_, d) = device(&t);
    let arena = Arena::new(0x10_0000, 0x1000);
    let mut g = t.lock(d);
    let faces = Faces {
        first: 0x10_0100,
        n: 3,
        count: 0,
    };
    let h = g.objs().alloc(Kind::Texture2D, state(1), faces).unwrap();
    drop(g);
    let words = |handle: u32, kind: u32| {
        let mut b = Vec::new();
        for w in [0x7000_0000u32, 0x10_0000, handle, kind] {
            b.extend_from_slice(&w.to_le_bytes());
        }
        b
    };
    for i in 0..3 {
        arena.poke(0x10_0100 + 16 * i, &words(h.0, face_flags::NATIVE));
    }
    assert_eq!(t.resolve(&arena, 0x10_0110).map(|(x, _)| x), Some(h));
    assert_eq!(
        t.resolve(&arena, 0x10_0120).map(|(x, p)| (x, p.kind)),
        Some((h, Kind::Texture2D))
    );
    arena.poke(0x10_0200, &words(h.0, face_flags::NATIVE));
    assert!(
        t.resolve(&arena, 0x10_0200).is_none(),
        "a copy of a real face elsewhere"
    );
    arena.poke(0x10_0130, &words(h.0, face_flags::NATIVE));
    assert!(
        t.resolve(&arena, 0x10_0130).is_none(),
        "past the object's faces"
    );
    arena.poke(0x10_0100, &words(h.0, 0));
    assert!(
        t.resolve(&arena, 0x10_0100).is_none(),
        "an i686 object's face"
    );
    arena.poke(
        0x10_0100,
        &words(h.0, face_flags::NATIVE | face_flags::DEAD),
    );
    assert!(t.resolve(&arena, 0x10_0100).is_none(), "a dead face");
    assert!(t.resolve(&arena, 0x10_0ffe).is_none(), "an unreadable face");
    assert!(t.resolve(&arena, 0).is_none());
    let mut g = t.lock(d);
    g.objs().free(h);
    drop(g);
    assert!(t.resolve(&arena, 0x10_0110).is_none(), "freed");
}

#[test]
fn a_contended_lock_marks_the_word_and_unlock_asks_for_a_wake_tail() {
    let t = Table::with_quarantine(0);
    let (_, d) = device(&t);
    let held = t.lock(d);
    assert_eq!(d.word().get().load(Ordering::SeqCst), lock_word::HELD);
    let started = Instant::now();
    let err = t.try_lock(d, Duration::from_micros(2)).err().unwrap();
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(err.word, d.word().addr());
    assert_eq!(
        d.word().get().load(Ordering::SeqCst),
        lock_word::HELD | lock_word::CONTENDED
    );
    assert_eq!(take_wake(crate::calltls::CallTls::here()), 0);
    drop(held);
    assert_eq!(d.word().get().load(Ordering::SeqCst), 0);
    assert_eq!(
        take_wake(crate::calltls::CallTls::here()),
        d.word().addr(),
        "the unlocking call must tail to the wake stub"
    );
    assert_eq!(take_wake(crate::calltls::CallTls::here()), 0, "once");
    let g = t.try_lock(d, Duration::ZERO).unwrap();
    drop(g);
    assert_eq!(
        take_wake(crate::calltls::CallTls::here()),
        0,
        "no wake without CONTENDED"
    );
}

#[test]
fn a_destroyed_device_leaves_a_dead_domain() {
    let t = Table::with_quarantine(0);
    let (dev, d) = device(&t);
    let mut g = t.lock(d);
    assert!(g.device().is_some());
    g.objs().free(dev).unwrap();
    assert!(t.peek(dev).is_none());
    assert!(matches!(g.kill(), DomainState::Device(_)));
    assert!(matches!(g.state(), DomainState::Dead));
    assert!(g.device().is_none());
}

#[test]
fn handles_lists_one_domain() {
    let t = Table::with_quarantine(0);
    let (dev, d) = device(&t);
    let (_, d2) = device(&t);
    let mut g = t.lock(d);
    let a = g
        .objs()
        .alloc(Kind::BlendState, state(1), Faces::default())
        .unwrap();
    drop(g);
    let mut g2 = t.lock(d2);
    g2.objs()
        .alloc(Kind::BlendState, state(2), Faces::default())
        .unwrap();
    drop(g2);
    let mut g = t.lock(d);
    let mut hs = g.objs().handles();
    hs.sort_by_key(|(h, _)| h.0);
    assert_eq!(hs, vec![(dev, Kind::Device), (a, Kind::BlendState)]);
}

#[test]
fn threads_create_and_free_on_their_own_devices_while_others_peek() {
    use std::sync::Arc;
    let t: &'static Table = Box::leak(Box::new(Table::with_quarantine(64)));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Handle>::new()));
    let peeker = {
        let (stop, seen) = (stop.clone(), seen.clone());
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) || n == 0 {
                let hs = seen.lock().unwrap().clone();
                for h in hs {
                    if let Some(p) = t.peek(h) {
                        // a peek is only a hint: re-check under the lock
                        let mut g = t.lock(p.domain);
                        if let Some(Obj::State(s)) = g.objs().get(h, Kind::BlendState) {
                            assert_eq!(s.id, h.0, "a live handle names its own object");
                            n += 1;
                        }
                    }
                }
            }
            n
        })
    };
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let seen = seen.clone();
            std::thread::spawn(move || {
                let (_, d) = device(t);
                for round in 0..200 {
                    let mut g = t.lock(d);
                    let mut hs = vec![];
                    for _ in 0..8 {
                        let h = g
                            .objs()
                            .alloc(Kind::BlendState, state(0), Faces::default())
                            .unwrap();
                        if let Some(Obj::State(s)) = g.objs().get_mut(h, Kind::BlendState) {
                            s.id = h.0;
                        }
                        hs.push(h);
                    }
                    drop(g);
                    seen.lock().unwrap().extend(&hs);
                    let mut g = t.lock(d);
                    for h in hs.iter().skip(round % 2) {
                        g.objs().free(*h).unwrap();
                    }
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let checked = peeker.join().unwrap();
    assert!(checked > 0);
    // 4 devices, plus 4 x 100 rounds that kept one of their 8 objects
    assert_eq!(t.live(), 4 + 4 * 100);
}

/// D9N: every lock take of a retirable domain is counted until its unlock, so the destroyer's
/// quiesce returns only once no take still uses the word it retired; a D3D11 domain counts nothing.
#[test]
fn quiesce_waits_for_every_counted_take() {
    use std::sync::atomic::AtomicBool;
    let t: &'static Table = Box::leak(Box::new(Table::with_quarantine(0)));
    let d = device9(t);
    let old = d.word();
    let mut g = t.lock(d);
    assert_eq!(d.users.load(Ordering::SeqCst), 1);
    drop(g.kill());
    g.retire_word(LockWord::host());
    drop(g);
    assert_eq!(d.users.load(Ordering::SeqCst), 0);
    assert_eq!(
        old.get().load(Ordering::SeqCst),
        0,
        "the old word is unlocked"
    );
    let n = t.lock(d);
    assert_ne!(
        n.word.addr(),
        old.addr(),
        "a later take uses the moved word"
    );
    static DONE: AtomicBool = AtomicBool::new(false);
    let q = std::thread::spawn(move || {
        d.quiesce();
        DONE.store(true, Ordering::SeqCst);
    });
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(
        !DONE.load(Ordering::SeqCst),
        "quiesce waits while a take holds the lock"
    );
    drop(n);
    q.join().unwrap();
    assert!(DONE.load(Ordering::SeqCst));
    assert!(t.try_lock(d, std::time::Duration::ZERO).is_ok());
    assert_eq!(
        d.users.load(Ordering::SeqCst),
        0,
        "an Err or a dropped guard leaves"
    );
    let fresh = device(t).1;
    drop(t.lock(fresh));
    let _h = t.lock(fresh);
    assert_eq!(
        fresh.users.load(Ordering::SeqCst),
        0,
        "a D3D11 domain counts nothing"
    );
}

#[test]
fn l1_a_taker_behind_the_worker_sleeps_on_the_word_and_the_unlock_wakes_it() {
    let _park = PARK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    assert!(PARK_TEST.load(Ordering::SeqCst));
    let t = Table::with_quarantine(0);
    let (_, d) = device(&t);
    let native = t.try_lock_native(d).unwrap();
    std::thread::scope(|s| {
        let taker = s.spawn(|| {
            let g = t.try_lock(d, Duration::from_micros(2));
            assert!(g.is_ok(), "behind the worker a take waits, never CONTENDED");
        });
        let word = d.word();
        let w = word.get();
        let t0 = Instant::now();
        while w.load(Ordering::SeqCst) & NATIVE_WAIT == 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "the taker sleeps on the word"
            );
            std::thread::yield_now();
        }
        assert_eq!(w.load(Ordering::SeqCst) & lock_word::CONTENDED, 0);
        std::thread::sleep(Duration::from_millis(5));
        drop(native);
        taker.join().unwrap();
    });
    assert_eq!(d.word().get().load(Ordering::SeqCst), 0);
    assert_eq!(
        take_wake(crate::calltls::CallTls::here()),
        0,
        "no guest wake tail"
    );
}

#[test]
fn park_is_on_unless_zero() {
    assert!(park_from(None));
    assert!(park_from(Some("1")));
    assert!(!park_from(Some("0")));
    assert!(park_from(Some("")));
}
