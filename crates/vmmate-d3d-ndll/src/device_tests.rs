use super::*;
use crate::exec::Drain;
use crate::guest::Arena;
use crate::objects::State;
use std::sync::atomic::{AtomicU32, Ordering};

pub(crate) struct World {
    pub t: &'static Table,
    pub g: Arena,
    pub slab: Arc<Mutex<Slab>>,
}

impl World {
    pub fn new() -> World {
        let g = Arena::new(0x10_0000, 0x4_0000);
        let dir = (0..200).map(|i| 0x7000_0000 + 4 * i).collect();
        let slab = Arc::new(Mutex::new(Slab::new(0x10_3000, 0x3_d000, dir).unwrap()));
        World {
            t: Box::leak(Box::new(Table::with_quarantine(0))),
            g,
            slab,
        }
    }

    pub fn device(&self) -> Created {
        create_device(self.t, &self.g, &self.slab, &Drain, level::L11_0, 0, true).unwrap()
    }

    /// The count word behind a face (the thunk's view).
    pub fn count_of(&self, face: u32) -> &AtomicU32 {
        let addr = self.g.peek_u32(face + 4);
        // SAFETY: the face's count word is an arena word (Arena::host).
        unsafe { &*(self.g.host(addr) as usize as *const AtomicU32) }
    }

    pub fn count(&self, face: u32) -> u32 {
        self.count_of(face).load(Ordering::SeqCst)
    }

    /// The i686 thunk's Release: lock xadd -1; at 0 it crosses.
    pub fn app_release(&self, face: u32) -> u32 {
        let n = self.count_of(face).fetch_sub(1, Ordering::SeqCst) - 1;
        if n != 0 {
            return n;
        }
        let h = Handle(self.g.peek_u32(face + 8));
        release_zero(self.t, &self.g, h).unwrap()
    }

    pub fn child(&self, dev: Handle) -> (Handle, u32) {
        let mut guard = lock_of(self.t, dev).unwrap().unwrap();
        let (h, f) = add_child(
            &self.g,
            &mut guard,
            Kind::BlendState,
            Obj::State(State {
                id: 0,
                desc: Box::new([]),
            }),
            0,
        )
        .unwrap();
        (h, f.first)
    }
}

#[test]
fn levels_are_picked_as_today() {
    assert_eq!(pick_level(&[]), Some(level::L11_0));
    assert_eq!(
        pick_level(&[level::L11_1, level::L10_0]),
        Some(level::L10_0)
    );
    assert_eq!(pick_level(&[level::L11_1]), None);
    assert_eq!(pick_level(&[0x9300, level::L11_0]), Some(0x9300));
}

#[test]
fn a_new_device_counts_its_context() {
    let w = World::new();
    let c = w.device();
    let (ctx, ctx_face) = c.context.unwrap();
    assert_eq!(
        w.count(c.device_face),
        2,
        "the app's reference and the context's"
    );
    assert_eq!(w.count(ctx_face), 1);
    assert_eq!(w.t.peek(ctx).unwrap().kind, Kind::Context);
    assert_eq!(w.t.peek(c.device).unwrap().kind, Kind::Device);
    assert_eq!(w.g.peek_u32(c.device_face + 8), c.device.0);
}

#[test]
fn releasing_the_context_gives_its_device_count_back_and_it_comes_back() {
    let w = World::new();
    let c = w.device();
    let (ctx, ctx_face) = c.context.unwrap();
    assert_eq!(w.app_release(ctx_face), 0);
    assert_eq!(w.count(c.device_face), 1);
    assert!(w.t.peek(ctx).is_none(), "destroyed: nothing held it");
    let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
    let (ctx2, face2) = immediate(&w.g, &mut guard).unwrap();
    let (again, _) = immediate(&w.g, &mut guard).unwrap();
    drop(guard);
    assert_eq!(again, ctx2, "the live context with a native AddRef");
    assert_eq!(w.count(face2), 2);
    assert_eq!(w.count(c.device_face), 2);
}

#[test]
fn the_last_device_release_destroys_it_and_its_faces_die() {
    let w = World::new();
    let c = create_device(w.t, &w.g, &w.slab, &Drain, level::L11_0, 0, false).unwrap();
    assert!(c.context.is_none());
    assert_eq!(w.count(c.device_face), 1);
    assert_eq!(w.app_release(c.device_face), 0);
    assert!(w.t.peek(c.device).is_none());
    use vmmate_d3d_w64abi::face_flags;
    assert_ne!(w.g.peek_u32(c.device_face + 12) & face_flags::DEAD, 0);
    assert_eq!(w.t.live(), 0);
}

#[test]
fn children_keep_their_device_alive() {
    let w = World::new();
    let c = w.device();
    let (_, ctx_face) = c.context.unwrap();
    let (child, child_face) = w.child(c.device);
    assert_eq!(w.count(c.device_face), 3);
    assert_eq!(w.app_release(c.device_face), 2, "inline: no crossing");
    assert_eq!(w.app_release(ctx_face), 0);
    assert_eq!(w.count(c.device_face), 1);
    assert!(w.t.peek(c.device).is_some());
    assert_eq!(w.app_release(child_face), 0);
    assert!(w.t.peek(child).is_none());
    assert!(
        w.t.peek(c.device).is_none(),
        "its last child took the device with it"
    );
    assert_eq!(w.t.live(), 0);
}

#[test]
fn a_held_object_outlives_its_app_references() {
    let w = World::new();
    let c = w.device();
    let (child, child_face) = w.child(c.device);
    lock_of(w.t, c.device).unwrap().unwrap().objs().hold(child);
    assert_eq!(w.count(c.device_face), 3);
    assert_eq!(w.app_release(child_face), 0);
    assert!(w.t.peek(child).is_some(), "a binding keeps it");
    assert_eq!(
        w.count(c.device_face),
        2,
        "but it no longer counts on its device"
    );
    {
        let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
        let mut objs = guard.objs();
        assert_eq!(
            expose(&mut objs, child, c.device),
            1,
            "a Get* hands it out from 0"
        );
    }
    assert_eq!(w.count(c.device_face), 3);
    assert_eq!(w.app_release(child_face), 0);
    let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
    assert_eq!(guard.objs().unhold(child), Some(0));
    destroy(&w.g, &mut guard, child);
    drop(guard);
    assert!(w.t.peek(child).is_none());
}

#[test]
fn a_racing_native_add_ref_wins_over_the_crossing() {
    let w = World::new();
    let c = w.device();
    let (child, child_face) = w.child(c.device);
    assert_eq!(w.count_of(child_face).fetch_sub(1, Ordering::SeqCst), 1);
    {
        let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
        let mut objs = guard.objs();
        expose(&mut objs, child, c.device);
    }
    assert_eq!(release_zero(w.t, &w.g, child).unwrap(), 1);
    assert!(w.t.peek(child).is_some());
}

#[test]
fn a_device_destroyed_with_held_objects_frees_them_all() {
    let w = World::new();
    let c = w.device();
    let (_, ctx_face) = c.context.unwrap();
    let mut held = vec![];
    for _ in 0..3 {
        let (h, f) = w.child(c.device);
        lock_of(w.t, c.device).unwrap().unwrap().objs().hold(h);
        assert_eq!(w.app_release(f), 0);
        held.push(h);
    }
    assert_eq!(w.app_release(ctx_face), 0);
    assert_eq!(w.app_release(c.device_face), 0);
    for h in held {
        assert!(w.t.peek(h).is_none());
    }
    assert_eq!(w.t.live(), 0);
}

#[test]
fn a_stale_handle_releases_nothing() {
    let w = World::new();
    assert_eq!(release_zero(w.t, &w.g, Handle::new(77, 3)).unwrap(), 0);
}

#[test]
fn a_full_slab_fails_creation_cleanly() {
    let w = World::new();
    let tiny = Arc::new(Mutex::new(Slab::new(0x10_3000, 0x40, vec![]).unwrap()));
    assert_eq!(
        create_device(w.t, &w.g, &tiny, &Drain, level::L11_0, 0, true).err(),
        Some(hr::E_OUTOFMEMORY)
    );
    assert_eq!(w.t.live(), 0);
}

#[test]
fn a_racing_add_ref_leaves_the_device_count_alone() {
    let w = World::new();
    let c = w.device();
    let (child, child_face) = w.child(c.device);
    let before = w.count(c.device_face);
    assert_eq!(w.count_of(child_face).fetch_sub(1, Ordering::SeqCst), 1);
    {
        let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
        expose(&mut guard.objs(), child, c.device);
    }
    assert_eq!(release_zero(w.t, &w.g, child).unwrap(), 1);
    assert_eq!(
        w.count(c.device_face),
        before,
        "the crossing had not given it up"
    );
    assert_eq!(w.app_release(child_face), 0);
    assert_eq!(w.count(c.device_face), before - 1);
    assert!(w.t.peek(child).is_none());
}

#[test]
fn two_crossings_of_a_held_object_give_its_device_count_back_once() {
    let w = World::new();
    let c = w.device();
    let (child, child_face) = w.child(c.device);
    lock_of(w.t, c.device).unwrap().unwrap().objs().hold(child);
    let before = w.count(c.device_face);
    assert_eq!(w.count_of(child_face).fetch_sub(1, Ordering::SeqCst), 1);
    {
        let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
        expose(&mut guard.objs(), child, c.device);
    }
    assert_eq!(w.count_of(child_face).fetch_sub(1, Ordering::SeqCst), 1);
    assert_eq!(release_zero(w.t, &w.g, child).unwrap(), 0);
    assert_eq!(release_zero(w.t, &w.g, child).unwrap(), 0);
    assert_eq!(w.count(c.device_face), before - 1);
    assert!(w.t.peek(child).is_some(), "still held");
}

#[test]
fn an_object_a_context_gave_back_is_freed_and_its_faces_die_later() {
    let w = World::new();
    let c = w.device();
    let (child, child_face) = w.child(c.device);
    lock_of(w.t, c.device).unwrap().unwrap().objs().hold(child);
    assert_eq!(w.app_release(child_face), 0);
    {
        let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
        let (st, objs) = parts(&mut guard).unwrap();
        let mut world = ctx::world::World::of(st, objs).unwrap();
        assert_eq!(world.objs.unhold(child), Some(0));
        destroy_from_ctx(&mut world, child);
    }
    assert!(w.t.peek(child).is_none());
    let dead = vmmate_d3d_w64abi::face_flags::DEAD;
    assert_eq!(
        w.g.peek_u32(child_face + 12) & dead,
        0,
        "buried, not yet released"
    );
    w.child(c.device);
    assert_ne!(
        w.g.peek_u32(child_face + 12) & dead,
        0,
        "the next creation released it"
    );
}
