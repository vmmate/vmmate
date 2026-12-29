use super::*;
use crate::device::tests::World;
use crate::guest::Arena;

const IID: u32 = 0x13_0000;
const OUT: u32 = 0x13_0100;
const SIZE: u32 = 0x13_0200;
const DATA: u32 = 0x13_0300;

fn bytes_of(v: u128) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..4].copy_from_slice(&((v >> 96) as u32).to_le_bytes());
    b[4..6].copy_from_slice(&((v >> 80) as u16).to_le_bytes());
    b[6..8].copy_from_slice(&((v >> 64) as u16).to_le_bytes());
    b[8..].copy_from_slice(&(v as u64).to_be_bytes());
    b
}

fn iid(g: &Arena, name: &str) {
    let v = IIDS.iter().find(|(n, _)| *n == name).unwrap().1;
    g.poke(IID, &bytes_of(v));
}

#[test]
fn guids_round_trip_and_iunknown_is_known() {
    let unk = 0x0000_0000_0000_0000_c000_0000_0000_0046u128;
    assert_eq!(guid(&bytes_of(unk)), unk);
    assert_eq!(iface_of(unk), Some("IUnknown"));
}

#[test]
fn query_interface_answers_the_device_faces_with_a_reference() {
    let w = World::new();
    let c = w.device();
    let before = w.count(c.device_face);
    iid(&w.g, "ID3D11Device");
    assert_eq!(
        query_interface(w.t, &w.g, c.device, IID, OUT).unwrap(),
        hr::S_OK
    );
    assert_eq!(w.g.peek_u32(OUT), c.device_face);
    assert_eq!(w.count(c.device_face), before + 1);
    iid(&w.g, "IUnknown");
    assert_eq!(
        query_interface(w.t, &w.g, c.device, IID, OUT).unwrap(),
        hr::S_OK
    );
    assert_eq!(w.g.peek_u32(OUT), c.device_face);
    iid(&w.g, "IDXGIDevice");
    assert_eq!(
        query_interface(w.t, &w.g, c.device, IID, OUT).unwrap(),
        hr::S_OK
    );
    let dxgi = w.g.peek_u32(OUT);
    assert_ne!(dxgi, c.device_face);
    assert_eq!(Handle(w.g.peek_u32(dxgi + 8)), c.device);
}

#[test]
fn query_interface_refuses_what_it_does_not_answer() {
    let w = World::new();
    let c = w.device();
    assert_eq!(
        query_interface(w.t, &w.g, c.device, IID, 0).unwrap(),
        hr::E_POINTER
    );
    w.g.poke(IID, &[0x5a; 16]);
    w.g.poke(OUT, &[0xff; 4]);
    let before = w.count(c.device_face);
    assert_eq!(
        query_interface(w.t, &w.g, c.device, IID, OUT).unwrap(),
        hr::E_NOINTERFACE
    );
    assert_eq!(w.count(c.device_face), before);
    iid(&w.g, "ID3D11Texture2D");
    assert_eq!(
        query_interface(w.t, &w.g, c.device, IID, OUT).unwrap(),
        hr::E_NOINTERFACE
    );
}

#[test]
fn get_device_from_a_child_adds_a_reference() {
    let w = World::new();
    let c = w.device();
    let (child, _) = w.child(c.device);
    let before = w.count(c.device_face);
    assert_eq!(get_device(w.t, &w.g, child, OUT).unwrap(), 0);
    assert_eq!(w.g.peek_u32(OUT), c.device_face);
    assert_eq!(w.count(c.device_face), before + 1);
}

#[test]
fn private_data_round_trips() {
    let w = World::new();
    let c = w.device();
    let (child, _) = w.child(c.device);
    w.g.poke(IID, &[7; 16]);
    w.g.poke(DATA, b"abcdef");
    assert_eq!(
        set_private_data(w.t, &w.g, child, IID, 6, DATA).unwrap(),
        hr::S_OK
    );
    w.g.poke(SIZE, &0u32.to_le_bytes());
    assert_eq!(
        get_private_data(w.t, &w.g, child, IID, SIZE, 0).unwrap(),
        hr::S_OK
    );
    assert_eq!(w.g.peek_u32(SIZE), 6);
    w.g.poke(SIZE, &3u32.to_le_bytes());
    assert_eq!(
        get_private_data(w.t, &w.g, child, IID, SIZE, OUT).unwrap(),
        hr::DXGI_ERROR_MORE_DATA
    );
    assert_eq!(w.g.peek_u32(SIZE), 6);
    w.g.poke(SIZE, &16u32.to_le_bytes());
    assert_eq!(
        get_private_data(w.t, &w.g, child, IID, SIZE, OUT).unwrap(),
        hr::S_OK
    );
    assert_eq!(w.g.peek(OUT, 6), b"abcdef");
    assert_eq!(
        set_private_data(w.t, &w.g, child, IID, 0, 0).unwrap(),
        hr::S_OK
    );
    w.g.poke(SIZE, &16u32.to_le_bytes());
    assert_eq!(
        get_private_data(w.t, &w.g, child, IID, SIZE, OUT).unwrap(),
        hr::DXGI_ERROR_NOT_FOUND
    );
}

#[test]
fn a_private_interface_is_held_until_replaced() {
    let w = World::new();
    let c = w.device();
    let (a, _) = w.child(c.device);
    let (b, bf) = w.child(c.device);
    w.g.poke(IID, &[9; 16]);
    assert_eq!(
        set_private_data_interface(w.t, &w.g, a, IID, bf).unwrap(),
        hr::S_OK
    );
    assert_eq!(w.app_release(bf), 0);
    assert!(w.t.peek(b).is_some(), "held by a's private data");
    assert_eq!(
        set_private_data_interface(w.t, &w.g, a, IID, 0).unwrap(),
        hr::S_OK
    );
    assert!(w.t.peek(b).is_none(), "the hold was the last reference");
}

#[test]
fn a_foreign_private_interface_is_refused() {
    let w = World::new();
    let c = w.device();
    let (a, _) = w.child(c.device);
    w.g.poke(IID, &[9; 16]);
    w.g.poke(DATA, &[0; 16]);
    assert_eq!(
        set_private_data_interface(w.t, &w.g, a, IID, DATA).unwrap(),
        hr::E_INVALIDARG
    );
}
