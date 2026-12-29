//! D9N §6f S1: the native D3D9 device on the mock guest: creation, faces, QueryInterface, the
//! Release-to-0 cascade and the final teardown's DEVICE entry.
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicU32, Ordering};

use vmmate_d3d_w64abi::face_flags;
use vmmate_d3d_w64abi::methods::{METHODS, VTABLES};

use super::*;
use crate::exec::Drain;
use crate::guest::Arena;
use crate::iids::IIDS;

pub(crate) const BLOCK: u32 = 0x14_0000;
const BLOCK2: u32 = 0x16_0000;
const ESP: u32 = 0x13_8000;
const OUT: u32 = 0x13_8100;
const RIID: u32 = 0x13_8200;
pub(crate) const COMPANION: u32 = 0x77;
const FREE: u32 = d9::teardown::FREE;
const DEVICE: u32 = d9::teardown::DEVICE;

/// Windowed 640x480 X8R8G8B8, one back buffer, DISCARD, D24S8 automatic depth stencil.
pub(crate) fn params() -> [u32; PP_WORDS] {
    [
        640,
        480,
        d3dfmt::X8R8G8B8,
        1,
        0,
        0,
        1,
        0x1234,
        1,
        1,
        75,
        0,
        0,
        0,
    ]
}

pub(crate) struct World9 {
    pub t: &'static Table,
    pub g: Arena,
    pub slab: Arc<Mutex<Slab>>,
    /// The WAKE TEARDOWN block the last call ended with (ctx::call::finish's take_teardown).
    pub tail: std::cell::Cell<Option<u32>>,
    _serial: MutexGuard<'static, ()>,
}

impl World9 {
    pub fn new() -> World9 {
        World9::with_releases(Vec::new())
    }

    /// A world whose arena owes the releases of these regions (FREE entries at the next drain).
    pub fn with_releases(releases: Vec<u32>) -> World9 {
        let serial = crate::d9arena::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::d9arena::reset_for_tests(releases);
        let g = Arena::new(0x10_0000, 0x8_0000);
        let dir = (0..VTABLES.len() as u32)
            .map(|i| 0x7000_0000 + 4 * i)
            .collect();
        World9 {
            t: Box::leak(Box::new(Table::with_quarantine(0))),
            g,
            slab: Arc::new(Mutex::new(Slab::new(0x10_3000, 0x3_0000, dir).unwrap())),
            tail: std::cell::Cell::new(None),
            _serial: serial,
        }
    }

    pub fn create(&self, block: u32, ex: bool, params: [u32; PP_WORDS]) -> Result<Created9, u32> {
        create_device(
            self.t,
            &self.g,
            &self.slab,
            &Drain,
            Create9 {
                block,
                companion: COMPANION,
                ex,
                creation: [0, DEVTYPE_HAL, 0x1234, create::HARDWARE_VERTEXPROCESSING],
                params,
                gpu: None,
            },
        )
    }

    pub fn device(&self, ex: bool) -> Created9 {
        self.create(BLOCK, ex, params()).unwrap()
    }

    fn count_of(&self, face: u32) -> &AtomicU32 {
        let addr = self.g.peek_u32(face + 4);
        // SAFETY: the face's count word is an arena word (Arena::host).
        unsafe { &*(self.g.host(addr) as usize as *const AtomicU32) }
    }

    pub fn count(&self, face: u32) -> u32 {
        self.count_of(face).load(Ordering::SeqCst)
    }

    /// Method id of iface::name through crate::dispatch (the method export's path).
    pub fn call(&self, id: u16, words: &[u32]) -> u32 {
        let b: Vec<u8> = [0xdead_beef]
            .iter()
            .chain(words)
            .flat_map(|x: &u32| x.to_le_bytes())
            .collect();
        self.g.poke(ESP, &b);
        let r = crate::dispatch::call(self.t, &self.g, id, ESP, None).unwrap();
        self.tail.set(crate::d9arena::take_teardown(true));
        r
    }

    /// A private id through PRIVATE_CALL's path, ended as finish ends it.
    pub fn private(&self, id: u16) -> u32 {
        let r = crate::d9dispatch::private(self.t, &self.g, id, ESP).unwrap();
        self.tail.set(crate::d9arena::take_teardown(true));
        r
    }

    /// The i686 thunk's Release: lock xadd -1; at 0 it crosses.
    pub fn app_release(&self, face: u32) -> u32 {
        self.app_release_and(face, || ())
    }

    /// [World9::app_release] with pending run between the thunk's count and the crossing at 0.
    pub fn app_release_and(&self, face: u32, pending: impl FnOnce()) -> u32 {
        let n = self.count_of(face).fetch_sub(1, Ordering::SeqCst) - 1;
        if n != 0 {
            return n;
        }
        pending();
        self.call(2, &[face])
    }

    pub fn qi(&self, face: u32, iface: &str) -> (u32, u32) {
        let v = IIDS.iter().find(|(n, _)| *n == iface).unwrap().1;
        let mut b = Vec::new();
        b.extend(((v >> 96) as u32).to_le_bytes());
        b.extend(((v >> 80) as u16).to_le_bytes());
        b.extend(((v >> 64) as u16).to_le_bytes());
        b.extend((v as u64).to_be_bytes());
        self.g.poke(RIID, &b);
        self.g.poke(OUT, &[0xff; 4]);
        let r = self.call(0, &[face, RIID, OUT]);
        (r, self.g.peek_u32(OUT))
    }

    pub fn face_of(&self, h: Handle) -> u32 {
        let mut guard = self.t.lock(self.t.peek(h).unwrap().domain);
        let objs = guard.objs();
        objs.body(h).map_or(0, |(_, b)| b.faces.first)
    }

    /// A child of the device (public count 1, one count on the device) keeping held alive.
    pub fn child(&self, dev: Handle, kind: Kind, held: Vec<Handle>, count: u32) -> (Handle, u32) {
        let mut guard = self.t.lock(self.t.peek(dev).unwrap().domain);
        let dom = guard.handle();
        let (d, mut objs) = parts(&mut guard).unwrap();
        let mut s = d.slab.lock().unwrap();
        let faces = s.reserve(&self.g, kind).unwrap();
        let h = objs
            .alloc(kind, Obj::D9(Obj9::Plain { held: held.clone() }), faces)
            .unwrap();
        s.write(&self.g, &faces, kind, h, count).unwrap();
        for o in held {
            objs.hold(o);
        }
        if count == 0 {
            objs.body_mut(h).unwrap().1.dom_ref = false;
        } else {
            objs.add_ref(dom);
        }
        (h, faces.first)
    }

    /// The teardown queue's entries the wake stub has not taken.
    pub fn queue(&self, block: u32) -> Vec<(u32, u32)> {
        let q = block + d9::TEARDOWN;
        let (head, tail) = (self.g.peek_u32(q), self.g.peek_u32(q + 4));
        (tail..head)
            .map(|i| {
                let e = q + 8 + (i % d9::TEARDOWN_SLOTS) * 8;
                (self.g.peek_u32(e), self.g.peek_u32(e + 4))
            })
            .collect()
    }
}

fn id_of(iface: &str, name: &str) -> u16 {
    METHODS
        .iter()
        .position(|m| m.iface == iface && m.name == name)
        .unwrap() as u16
}

#[test]
fn a_device_has_its_face_its_core_and_its_implicit_swap_chain() {
    let w = World9::new();
    let c = w.device(false);
    let p = w.t.peek(c.device).unwrap();
    assert_eq!(p.kind, Kind::Device9);
    assert_eq!(w.g.peek_u32(c.face + 8), c.device.0);
    assert_eq!(w.count(c.face), 1);
    assert_eq!(
        p.domain.word().addr(),
        w.g.host(BLOCK + d9::LOCK),
        "the domain's lock word is d9::LOCK in the block"
    );
    assert_eq!(w.t.peek(c.swap_chain).unwrap().kind, Kind::SwapChain9);
    assert_eq!(
        w.t.resolve(&w.g, c.face).map(|(h, _)| h),
        Some(c.device),
        "the face round-trips"
    );
    let mut guard = w.t.lock(p.domain);
    let (d, objs) = parts(&mut guard).unwrap();
    assert!(d.core.rts[0].is_some() && d.core.ds.is_some());
    assert_eq!(d.swap_chains, [c.swap_chain]);
    assert_eq!((d.block, d.companion, d.ex), (BLOCK, COMPANION, false));
    assert_eq!(objs.public(c.swap_chain), Some(0));
    assert_eq!(
        objs.body(c.swap_chain).map(|(_, b)| (b.holds, b.dom_ref)),
        Some((1, false)),
        "held by the device, no count on it"
    );
}

#[test]
fn query_interface_answers_the_bases_and_the_ex_iids_by_the_ex_bit() {
    let w = World9::new();
    let c = w.device(false);
    assert_eq!(w.qi(c.face, "IDirect3DDevice9"), (hr::S_OK, c.face));
    assert_eq!(w.qi(c.face, "IUnknown"), (hr::S_OK, c.face));
    assert_eq!(w.count(c.face), 3);
    for no in [
        "IDirect3DDevice9Ex",
        "ID3D11Device",
        "IDirect3DResource9",
        "IDirect3DSwapChain9",
    ] {
        assert_eq!(w.qi(c.face, no), (hr::E_NOINTERFACE, 0), "{no}");
    }
    assert_eq!(w.count(c.face), 3);
    let sc = w.face_of(c.swap_chain);
    assert_eq!(w.qi(sc, "IDirect3DSwapChain9"), (hr::S_OK, sc));
    assert_eq!(w.count(sc), 1);
    assert_eq!(
        w.count(c.face),
        4,
        "a native AddRef from 0 takes a count on the device"
    );
    assert_eq!(w.qi(sc, "IDirect3DSwapChain9Ex"), (hr::E_NOINTERFACE, 0));
    let ex = w.create(BLOCK2, true, params()).unwrap();
    assert_eq!(w.qi(ex.face, "IDirect3DDevice9Ex"), (hr::S_OK, ex.face));
    let esc = w.face_of(ex.swap_chain);
    assert_eq!(w.qi(esc, "IDirect3DSwapChain9Ex"), (hr::S_OK, esc));
    assert_eq!(w.call(0, &[c.face, RIID, 0]), hr::E_POINTER);
}

#[test]
fn the_final_release_queues_the_device_entry_after_the_frees() {
    let w = World9::with_releases(vec![0x2000_0000, 0x2040_0000]);
    let c = w.device(false);
    let d = w.t.peek(c.device).unwrap().domain;
    assert_eq!(w.call(1, &[c.face]), 2, "AddRef through the crossing");
    assert_eq!(w.app_release(c.face), 1);
    assert_eq!(w.app_release(c.face), 0);
    assert!(w.t.peek(c.device).is_none() && w.t.peek(c.swap_chain).is_none());
    assert_eq!(w.t.live(), 0);
    assert_eq!(
        w.queue(BLOCK),
        [
            (FREE, 0x2000_0000),
            (FREE, 0x2040_0000),
            (DEVICE, COMPANION)
        ],
        "the arena's FREEs, then DEVICE last"
    );
    assert_ne!(
        d.word().addr(),
        w.g.host(BLOCK + d9::LOCK),
        "the lock word moved off the block"
    );
    assert_eq!(
        w.g.peek_u32(BLOCK + d9::LOCK),
        0,
        "and the block's word was unlocked"
    );
    assert_ne!(w.g.peek_u32(c.face + 12) & face_flags::DEAD, 0);
    assert_eq!(w.tail.take(), Some(BLOCK));
    assert_eq!(w.tail.take(), None, "one tail");
    assert_eq!(
        w.call(id_of("IUnknown", "AddRef"), &[c.face]),
        0,
        "a dead face"
    );
}

#[test]
fn a_device_released_first_dies_with_its_last_child() {
    let w = World9::new();
    let c = w.device(false);
    let (b, _) = w.child(c.device, Kind::VertexBuffer9, Vec::new(), 0);
    let (child, cf) = w.child(c.device, Kind::Texture9, vec![b], 1);
    assert_eq!(w.count(c.face), 2);
    assert_eq!(
        w.app_release(c.face),
        1,
        "the child's count keeps the device"
    );
    assert!(w.t.peek(c.device).is_some());
    assert!(w.queue(BLOCK).is_empty());
    assert_eq!(w.tail.take(), None);
    assert_eq!(w.app_release(cf), 0);
    assert!(w.t.peek(child).is_none(), "the child");
    assert!(w.t.peek(b).is_none(), "what only it held");
    assert!(w.t.peek(c.device).is_none(), "the device its count kept");
    assert_eq!(w.queue(BLOCK), [(DEVICE, COMPANION)]);
    assert_eq!(w.tail.take(), Some(BLOCK));
}

#[test]
fn a_child_destroyed_alone_leaves_the_device() {
    let w = World9::new();
    let c = w.device(false);
    let (child, cf) = w.child(c.device, Kind::Surface9, Vec::new(), 1);
    assert_eq!(w.app_release(cf), 0);
    assert!(w.t.peek(child).is_none());
    assert_eq!(w.count(c.face), 1);
    assert!(w.queue(BLOCK).is_empty());
    assert_eq!(w.tail.take(), None);
}

#[test]
fn get_device_hands_out_the_device_face() {
    let w = World9::new();
    let c = w.device(false);
    let (_, cf) = w.child(c.device, Kind::Surface9, Vec::new(), 1);
    let get = id_of("IDirect3DResource9", "GetDevice");
    assert_eq!(w.call(get, &[cf, OUT]), hr::S_OK);
    assert_eq!(w.g.peek_u32(OUT), c.face);
    assert_eq!(w.count(c.face), 3);
    assert_eq!(w.call(get, &[cf, 0]), D3DERR_INVALIDCALL);
    let sc = w.face_of(c.swap_chain);
    assert_eq!(
        w.call(id_of("IDirect3DSwapChain9", "GetDevice"), &[sc, OUT]),
        hr::S_OK
    );
    assert_eq!(
        w.call(id_of("IDirect3DVolume9", "GetDevice"), &[cf, OUT]),
        D3DERR_INVALIDCALL,
        "a surface is no volume: another interface's row is refused"
    );
    assert_eq!(
        w.call(id_of("ID3D11Device", "CreateBuffer"), &[c.face, 0, 0, 0]),
        D3DERR_INVALIDCALL,
        "a D3D11 row on a D3D9 object"
    );
}

#[test]
fn shim_and_i686_rows_never_cross_and_unserved_rows_are_not_implemented() {
    let w = World9::new();
    let c = w.device(false);
    let before = crate::d9dispatch::misrouted();
    let present = id_of("IDirect3DDevice9", "Present");
    assert_eq!(w.call(present, &[c.face, 0, 0, 0, 0]), D3DERR_INVALIDCALL);
    let tcl = id_of("IDirect3DDevice9", "TestCooperativeLevel");
    assert_eq!(w.call(tcl, &[c.face]), D3DERR_INVALIDCALL);
    let show = id_of("IDirect3DDevice9", "ShowCursor");
    assert_eq!(w.call(show, &[c.face, 1]), 0, "a u32 row answers 0");
    assert!(crate::d9dispatch::misrouted() >= before + 3);
    let caps = id_of("IDirect3DDevice9", "GetDeviceCaps");
    assert_eq!(w.call(caps, &[c.face, OUT]), 0, "a Native row is served");
}

#[test]
fn drain_runs_under_the_device_lock() {
    let w = World9::new();
    let c = w.device(false);
    w.g.poke(ESP, &[0xef, 0xbe, 0xad, 0xde]);
    w.g.poke(ESP + 4, &c.face.to_le_bytes());
    assert_eq!(w.private(d9::private::DRAIN), hr::S_OK);
    assert_eq!(w.g.peek_u32(BLOCK + d9::LOCK), 0, "unlocked again");
    assert_eq!(w.private(d9::private::LAST + 1), hr::E_NOTIMPL);
    w.g.poke(ESP + 4, &0x12_3450u32.to_le_bytes());
    assert_eq!(w.private(d9::private::DRAIN), D3DERR_INVALIDCALL);
}

#[test]
fn a_failed_creation_leaves_nothing_behind() {
    let w = World9::new();
    let mut p = params();
    p[3] = 31;
    assert_eq!(w.create(BLOCK, false, p).unwrap_err(), D3DERR_INVALIDCALL);
    assert_eq!(w.t.live(), 0);
    assert_eq!(w.g.peek_u32(BLOCK + d9::LOCK), 0);
    assert!(
        w.queue(BLOCK).is_empty(),
        "no DEVICE entry: the i686 side keeps its companion"
    );
    assert_eq!(w.tail.take(), None);
}

#[test]
fn destroy_cascade_while_a_release_is_pending_waits_for_the_crossing() {
    let w = World9::new();
    let c = w.device(false);
    let device = w.count(c.face);
    let (b, bf) = w.child(c.device, Kind::VertexBuffer9, Vec::new(), 1);
    let (holder, hf) = w.child(c.device, Kind::Texture9, vec![b], 1);
    let left = w.app_release_and(bf, || {
        assert_eq!(w.app_release(hf), 0);
        assert!(w.t.peek(holder).is_none());
        assert!(w.t.peek(b).is_some());
    });
    assert_eq!(left, 0);
    assert!(w.t.peek(b).is_none());
    assert_eq!(w.count(c.face), device);
}
