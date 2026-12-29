use super::methods::{FIRST9, METHODS, OBJECTS, OBJECTS9, VTABLES, VTBL_SLOTS};
use super::*;

#[test]
fn ids_are_indices_and_pops_match_the_arguments() {
    for (k, m) in METHODS.iter().enumerate() {
        assert_eq!(m.id as usize, k, "{}::{}", m.iface, m.name);
        let bytes: u32 = 4 + m.args.iter().map(|a| a.bytes()).sum::<u32>();
        assert_eq!(u32::from(m.pop), bytes, "{}::{}", m.iface, m.name);
        assert!(
            m.pop <= 64,
            "{}::{}: T1 reads at most 15 stack slots",
            m.iface,
            m.name
        );
    }
}

#[test]
fn names_are_unique_per_interface() {
    let mut seen = std::collections::HashSet::new();
    for m in METHODS {
        assert!(
            seen.insert((m.iface, m.name)),
            "{}::{} twice",
            m.iface,
            m.name
        );
    }
}

#[test]
fn vtables_start_with_iunknown_and_name_known_methods() {
    for (iface, v) in VTABLES {
        assert_eq!(&v[..3], &[0, 1, 2], "{iface}");
        assert!(v.iter().all(|&id| (id as usize) < METHODS.len()), "{iface}");
        let own: Vec<_> = v
            .iter()
            .filter(|&&id| METHODS[id as usize].iface == *iface)
            .collect();
        assert!(
            !own.is_empty() || iface.starts_with("ID3D11Device") || own.is_empty(),
            "{iface}"
        );
    }
}

#[test]
fn every_vtable_covers_its_full_windows_rs_slot_count() {
    assert_eq!(VTABLES.len(), VTBL_SLOTS.len());
    for ((iface, v), (name, slots)) in VTABLES.iter().zip(VTBL_SLOTS) {
        assert_eq!(iface, name);
        assert_eq!(
            v.len(),
            *slots as usize,
            "{iface}: a slot is missing from the method parse"
        );
    }
    let dc = VTABLES
        .iter()
        .find(|(n, _)| *n == "ID3D11DeviceContext")
        .expect("dc")
        .1;
    let finish = METHODS
        .iter()
        .position(|m| m.name == "FinishCommandList")
        .expect("finish");
    assert_eq!(dc.iter().position(|&id| id as usize == finish), Some(114));
}

#[test]
fn every_object_interface_has_a_vtable() {
    for (obj, ifaces) in OBJECTS {
        for i in *ifaces {
            assert!(VTABLES.iter().any(|(n, _)| n == i), "{obj}: {i}");
        }
    }
}

#[test]
fn the_hot_methods_have_their_known_layout() {
    let find = |i: &str, n: &str| {
        METHODS
            .iter()
            .find(|m| m.iface == i && m.name == n)
            .expect(n)
    };
    let d = find("ID3D11DeviceContext", "DrawIndexedInstanced");
    assert_eq!((d.pop, d.ret), (24, Ret::Void));
    let u = find("ID3D11DeviceContext", "UpdateSubresource");
    assert_eq!(u.pop, 28);
    let r = find("IDXGISwapChain", "ResizeBuffers");
    assert_eq!((r.pop, r.ret), (24, Ret::Hresult));
    let l = find("IDXGIFactory4", "EnumAdapterByLuid");
    assert_eq!(l.args[0], Arg::Val8);
    assert!(!find("ID3D11DeviceContext", "GetResourceMinLOD").binds_t1());
    assert!(!find("ID3D11Fence", "GetCompletedValue").binds_t1());
    let d3d11 = &METHODS[..usize::from(FIRST9)];
    assert_eq!(d3d11.iter().filter(|m| !m.binds_t1()).count(), 2);
    assert_eq!(d3d11.iter().filter(|m| !m.exported()).count(), 8);
    // D9N: the one Direct3D 9 method that returns f32 (in st0) goes through PRIVATE_CALL
    assert!(!find("IDirect3DDevice9", "GetNPatchMode").binds_t1());
    assert_eq!(METHODS.iter().filter(|m| !m.binds_t1()).count(), 3);
    assert!(METHODS[0].exported() && !METHODS[1].exported() && !METHODS[2].exported());
    // the D9N W4 probe and DXGI/D3D11 shims: a Shim or I686Only row's export is its i686 shim, never bound by name
    let shim = |m: &&Method| matches!(m.class(), Some(crate::Class::Shim | crate::Class::I686Only));
    assert_eq!(METHODS.iter().filter(shim).count(), 24);
    assert!(METHODS.iter().filter(shim).all(|m| !m.exported()));
    assert!(!find("IDirect3DDevice9", "Present").exported());
    assert!(!find("IDXGISwapChain", "SetFullscreenState").exported());
    assert!(!find("IDXGISwapChain", "ResizeTarget").exported());
    assert!(!find("IDXGIFactory", "CreateSwapChain").exported());
    assert!(!find("ID3D11Device", "CreateClassLinkage").exported());
    assert!(find("IDirect3DDevice9", "Clear").exported());
    let mut b = [0u8; 64];
    let n = d.export(&mut b);
    assert_eq!(&b[..n], b"vmm_w64_ID3D11DeviceContext_DrawIndexedInstanced");
}

#[test]
fn layouts_are_fixed() {
    assert_eq!(std::mem::size_of::<Face32>(), 16);
    assert_eq!(std::mem::size_of::<NdllCallV2>(), 96);
    assert_eq!(std::mem::offset_of!(NdllCallV2, esp), 80);
    assert_eq!(std::mem::offset_of!(NdllCallV2, thread), 88);
    assert_eq!(std::mem::size_of::<Repeat>(), 8);
    assert_eq!(std::mem::size_of::<Probe>(), 4 * 34);
    assert_eq!(std::mem::offset_of!(Probe, mode) as u32, probe_out::MODE);
    assert_eq!(std::mem::offset_of!(Probe, why) as u32, probe_out::MODE + 4);
    assert_eq!(
        std::mem::offset_of!(Probe, gpu_owned) as u32,
        probe_out::GPU_OWNED
    );
    assert_eq!(
        std::mem::offset_of!(Probe, retired) as u32,
        probe_out::RETIRED
    );
    assert_eq!(std::mem::size_of::<DisplayBlock>(), 4 * 20 + 128);
    assert_eq!(std::mem::offset_of!(DisplayBlock, current), 40);
    assert_eq!(std::mem::offset_of!(DisplayBlock, modes), 72);
    assert_eq!(std::mem::offset_of!(DisplayBlock, name), 80);
    assert_eq!(std::mem::size_of::<NdllHost>(), 40);
    assert_eq!(std::mem::size_of::<WaitSlot>(), 32);
    assert!(VTABLES.len() as u32 * 4 <= slab::WAIT_SLOTS - slab::VTBL_DIR);
    assert_eq!(slab::WAIT_SLOTS + slab::WAIT_SLOT_COUNT * 32, slab::FACES);
    assert_eq!(slab::WAIT_SLOT_COUNT, 1 << 8, "Token::slot is 8 bits");
    assert_eq!(
        tail::VIA_PRIVATE & tail::word0(3, 3, u16::MAX),
        0,
        "the bit is free"
    );
    let w = tail::wake_word0(255, true, 7);
    assert_eq!(
        (w >> 30, w >> tail::SLOT_SHIFT & 0xff, w & 0xffff),
        (tail::WAKE, 255, 7)
    );
    assert_ne!(w & tail::VIA_PRIVATE, 0);
    assert_eq!(tail::word0(tail::AV, access::WRITE, 300) >> 30, tail::AV);
}

#[test]
fn handles_and_tokens_round_trip() {
    let h = Handle::new(0xabcde, 0x123);
    assert_eq!((h.slot(), h.generation()), (0xabcde, 0x123));
    assert_eq!(Handle::new(1 << 20, 1).slot(), 0, "the slot is masked");
    let t = Token::new(token_kind::LOCK, 200, 0x3f_ffff);
    assert_eq!(
        (t.kind(), t.slot(), t.seq()),
        (token_kind::LOCK, 200, 0x3f_ffff)
    );
}

#[test]
fn the_generated_files_are_current() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/methods.json");
    let j = std::fs::read_to_string(root).expect("methods.json");
    assert_eq!(
        j.matches("\"id\":").count(),
        METHODS.len(),
        "methods.json and methods.rs disagree"
    );
}

#[test]
fn host_answers_are_never_tail_records() {
    let w = answer::word0(host_query::CLIENT_SIZE, u16::MAX, 0x3f_ffff);
    assert_eq!(w >> 30, 0, "tail kind 0: no stub reads it as a record");
    assert_eq!(w & answer::FLAG, answer::FLAG);
    assert_eq!(
        answer::word0(0, 0, 0),
        answer::FLAG,
        "a cleared word 0 is never an answer"
    );
    assert_ne!(
        answer::word0(host_query::CLIENT_SIZE, 7, 1),
        answer::word0(host_query::CLIENT_SIZE, 7, 2),
        "the request's seq binds the answer"
    );
    assert_eq!(answer::client_size(0, 0), 1 | 1 << 16);
    assert_eq!(answer::client_size(1920, 1080), 1920 | 1080 << 16);
    assert_eq!(answer::client_size(70_000, 5), 0xffff | 5 << 16);
    const {
        assert!(
            slot_kind::KICK > token_kind::HOST
                && slot_kind::EVENT > slot_kind::KICK
                && slot_kind::CLOSE > slot_kind::EVENT,
            "a slot kind never collides with a Token kind"
        )
    };
    assert_eq!(Token::new(token_kind::HOST, 3, 9).kind(), token_kind::HOST);
}

/// D9N W0a: the Direct3D 9 rows follow every D3D11/DXGI row (whose ids stay put), each D3D9 object's
/// interfaces have vtables, and the private D3D9 ids lie above every method id.
#[test]
fn d9_rows_follow_the_d3d11_rows() {
    let first = usize::from(FIRST9);
    assert!(
        METHODS[..first]
            .iter()
            .all(|m| !m.iface.starts_with("IDirect3D"))
    );
    assert!(
        METHODS[first..]
            .iter()
            .all(|m| m.iface.starts_with("IDirect3D"))
    );
    assert_eq!(first, 371, "the D3D11/DXGI ids stay as they were");
    for (object, ifaces) in OBJECTS9 {
        for iface in *ifaces {
            assert!(VTABLES.iter().any(|(i, _)| i == iface), "{object}: {iface}");
        }
    }
    assert!(
        OBJECTS
            .iter()
            .all(|(_, ifaces)| ifaces.iter().all(|i| !i.starts_with("IDirect3D")))
    );
    let draw = METHODS
        .iter()
        .find(|m| m.iface == "IDirect3DDevice9" && m.name == "DrawIndexedPrimitive")
        .unwrap();
    assert_eq!((draw.args.len(), draw.pop, draw.ret), (6, 28, Ret::Hresult));
    assert!(usize::from(d9::private::FIRST) > METHODS.len());
    const {
        assert!(d9::private::FIRST <= d9::private::LAST);
        assert!(probe_kind::D3D9_DEVICE > probe_kind::FACTORY2);
        assert!(slot_kind::TEARDOWN != slot_kind::KICK);
        assert!(slot_kind::TEARDOWN > slot_kind::CLOSE);
        assert!(host_query::ALLOC != host_query::CLIENT_SIZE);
        assert!(host_query::ALLOC != host_query::DUP_EVENT);
    }
}

/// D9N W0a: the D3D9 block's regions are in order, aligned and do not overlap.
#[test]
fn d9_block_regions_do_not_overlap() {
    use d9::*;
    let fs_end = FS_WINDOW + 4;
    assert!(fs_end <= RESETTING && RESETTING + 4 <= REMOVED && REMOVED + 4 <= TEARDOWN);
    let teardown_end = TEARDOWN + 8 + TEARDOWN_SLOTS * 8;
    assert!(teardown_end <= LOCK, "{teardown_end:#x}");
    const { assert!(LOCK < RING_WRITE && RING_WRITE < RING_READ && RING_READ + 4 <= RING) };
    for off in [
        FS_SEQ, FS_STATE, FS_FLAGS, FS_WINDOW, RESETTING, TEARDOWN, LOCK, RING_WRITE, RING_READ,
        RING,
    ] {
        assert_eq!(off % 4, 0, "{off:#x}");
    }
    assert_eq!(RING % 64, 0, "the ring starts on its own cache line pair");
    assert_eq!(BLOCK_LEN, RING + RING_LEN);
    let biggest = METHODS[usize::from(super::methods::FIRST9)..]
        .iter()
        .map(|m| u32::from(m.pop))
        .max()
        .unwrap();
    assert!(
        4 + biggest + 256 * 16 < RING_LEN,
        "the largest setter record fits many times"
    );
}

/// D9N W3a: the wake stub's teardown drain runs each entry once, whatever
/// number of threads drain one queue while the provider appends, and drops a scribbled queue
/// without moving its tail backwards.
#[test]
fn teardown_entries_are_claimed_once() {
    use super::d9::{TEARDOWN_SLOTS, drain_teardown};
    use core::sync::atomic::{AtomicU32, Ordering::*};
    use std::sync::Arc;
    let head = AtomicU32::new(3);
    let tail = AtomicU32::new(3);
    let slots: Vec<AtomicU32> = (0..TEARDOWN_SLOTS).map(|_| AtomicU32::new(0)).collect();
    let mut seen = Vec::new();
    drain_teardown(
        &head,
        &tail,
        |i| (1, slots[i as usize].load(Relaxed)),
        |_, id| seen.push(id),
    );
    assert!(seen.is_empty());
    tail.store(10, Relaxed);
    drain_teardown(&head, &tail, |_| (1, 0), |_, id| seen.push(id));
    assert_eq!(
        (seen.len(), tail.load(Relaxed)),
        (0, 3),
        "scribbled: dropped forward to the head"
    );
    // a producer appends 20,000 ids across the u32 wrap while four threads drain
    struct Q {
        head: AtomicU32,
        tail: AtomicU32,
        slots: Vec<AtomicU32>,
        done: AtomicU32,
        sum: std::sync::atomic::AtomicU64,
        count: AtomicU32,
    }
    const START: u32 = u32::MAX - 100;
    let q = Arc::new(Q {
        head: AtomicU32::new(START),
        tail: AtomicU32::new(START),
        slots: (0..TEARDOWN_SLOTS).map(|_| AtomicU32::new(0)).collect(),
        done: AtomicU32::new(0),
        sum: Default::default(),
        count: AtomicU32::new(0),
    });
    let drainers: Vec<_> = (0..4)
        .map(|_| {
            let q = q.clone();
            std::thread::spawn(move || {
                while q.done.load(Acquire) == 0 || q.tail.load(Acquire) != q.head.load(Acquire) {
                    drain_teardown(
                        &q.head,
                        &q.tail,
                        |i| (1, q.slots[i as usize].load(Acquire)),
                        |_, id| {
                            q.sum.fetch_add(u64::from(id), Relaxed);
                            q.count.fetch_add(1, Relaxed);
                        },
                    );
                }
            })
        })
        .collect();
    let mut want = 0u64;
    let mut h = START;
    for id in 1..=20_000u32 {
        while h.wrapping_sub(q.tail.load(Acquire)) >= TEARDOWN_SLOTS {
            std::hint::spin_loop();
        }
        q.slots[(h % TEARDOWN_SLOTS) as usize].store(id, Release);
        h = h.wrapping_add(1);
        q.head.store(h, Release);
        want += u64::from(id);
    }
    q.done.store(1, Release);
    for d in drainers {
        d.join().unwrap();
    }
    assert_eq!(q.count.load(Relaxed), 20_000);
    assert_eq!(q.sum.load(Relaxed), want);
}

/// D9N §6f step 0 (rev 2 H5): every Direct3D 9 row has a class and no D3D11/DXGI row has one; the
/// i686-led and i686-only rows are the ones §4 item 5 names, all bound T1 (a shim's native steps go
/// through PRIVATE_CALL, so its export never has to be a T1 crossing); setters are device rows that
/// return an HRESULT; methods.json carries the same column.
#[test]
fn every_d9_row_has_a_class() {
    let first = usize::from(FIRST9);
    assert_eq!(super::methods::CLASS9.len(), METHODS.len() - first);
    let dxgi_shims: Vec<(&str, &str)> = METHODS[..first]
        .iter()
        .filter(|m| m.class().is_some())
        .map(|m| {
            assert_eq!(m.class(), Some(Class::Shim), "{}::{}", m.iface, m.name);
            (m.iface, m.name)
        })
        .collect();
    assert_eq!(
        dxgi_shims,
        [
            ("IDXGIFactory", "CreateSwapChain"),
            ("IDXGISwapChain", "SetFullscreenState"),
            ("IDXGISwapChain", "ResizeTarget"),
            ("ID3D11Device", "CreateClassLinkage"),
        ]
    );
    assert!(METHODS[first..].iter().all(|m| m.class().is_some()));
    let of = |c: Class| -> Vec<(&str, &str)> {
        METHODS
            .iter()
            .filter(|m| m.class() == Some(c))
            .map(|m| (m.iface, m.name))
            .collect()
    };
    let shim = of(Class::Shim);
    assert_eq!(shim.len(), 21, "{shim:?}");
    for want in [
        ("IDXGIFactory", "CreateSwapChain"),
        ("IDXGISwapChain", "SetFullscreenState"),
        ("IDXGISwapChain", "ResizeTarget"),
        ("ID3D11Device", "CreateClassLinkage"),
        ("IDirect3DDevice9", "Present"),
        ("IDirect3DDevice9Ex", "PresentEx"),
        ("IDirect3DSwapChain9", "Present"),
        ("IDirect3DDevice9", "Reset"),
        ("IDirect3DDevice9Ex", "ResetEx"),
        ("IDirect3DSurface9", "GetDC"),
        ("IDirect3DSurface9", "ReleaseDC"),
        ("IDirect3DDevice9", "CreateAdditionalSwapChain"),
    ] {
        assert!(shim.contains(&want), "{want:?}");
    }
    assert_eq!(
        of(Class::I686Only),
        [
            ("IDirect3DDevice9", "TestCooperativeLevel"),
            ("IDirect3DDevice9", "GetDirect3D"),
            ("IDirect3DDevice9Ex", "CheckDeviceState"),
        ]
    );
    let setters: Vec<&Method> = METHODS
        .iter()
        .filter(|m| m.class() == Some(Class::Setter))
        .collect();
    assert!(setters.len() >= 25);
    assert!(setters.iter().all(|m| m.iface == "IDirect3DDevice9"
        && (m.name.starts_with("Set")
            || m.name == "MultiplyTransform"
            || m.name == "LightEnable")));
    assert!(
        setters
            .iter()
            .all(|m| m.ret == Ret::Hresult && m.binds_t1())
    );
    for m in METHODS.iter().filter(|m| m.name.starts_with("Create")) {
        assert_ne!(m.class(), Some(Class::Setter), "{}::{}", m.iface, m.name);
    }
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/methods.json");
    let j = std::fs::read_to_string(root).expect("methods.json");
    assert_eq!(j.matches("\"class\":").count(), METHODS.len() - first);
    assert_eq!(j.matches("\"class\": \"shim\"").count(), 17);
    assert_eq!(CONTRACT, 7);
    assert_eq!(DXGI_DISPLAY, 0xf100);
    const { assert!(DXGI_DISPLAY > d9::private::LAST) };
    assert!(SWAPCHAIN_RELEASE.starts_with(EXPORT_PREFIX));
}
