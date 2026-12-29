//! D9N §6f S2b: GetDeviceCaps against com.rs's D3DCAPS9 (caps9_tests.rs's P column and CP-4's
//! today values), and the gamma rows: SetGammaRamp's native half through PRIVATE_CALL, GetGammaRamp.
use vmmate_d3d_w64abi::methods::METHODS;

use super::*;
use crate::d9dev::D3DERR_INVALIDCALL;
use crate::d9state::tests::{BUF, T};

/// caps9_tests.rs P (the switch on).
const P: [u32; CAPS_WORDS] = [
    1,
    0,
    0,
    0x6002_0000,
    0x320,
    0x8000_000f,
    0,
    0x19_aff0,
    0x2f_cef2,
    0x773_2190,
    0xff,
    0x3fff,
    0x27ff,
    0xff,
    0x8_4208,
    0x1_ecc5,
    0x703_0700,
    0x703_0700,
    0x303_0300,
    0x3f,
    0x3f,
    0x1f,
    0x4000,
    0x4000,
    0x800,
    0x2000,
    0x4000,
    0x10,
    0x5015_02f9,
    0xc700_0000,
    0xc700_0000,
    0x46ff_fe00,
    0x46ff_fe00,
    0,
    0x1ff,
    0x10_0008,
    0x3ff_ffff,
    8,
    8,
    0x17b,
    8,
    6,
    4,
    0,
    0x43ff_8000,
    0x7f_ffff,
    0xff_ffff,
    0x10,
    0xffff,
    0xfffe_0300,
    0x100,
    0xffff_0300,
    0x7f7f_ffff,
    0x51,
    0,
    0,
    0,
    0,
    1,
    0x33f,
    4,
    0x300_0300,
    1,
    0x18,
    0x20,
    4,
    0x1f,
    0x18,
    0x20,
    4,
    0x200,
    0,
    0xffff_ffff,
    0xffff_ffff,
    0x8000,
    0x8000,
];

/// caps9_tests.rs TODAY (CP-4: the switch off).
const TODAY: [(usize, u32); 16] = [
    (8, 0x2e_ccf2),
    (9, 0x733_2191),
    (15, 0x1_ec85),
    (25, 0x8000),
    (31, 0x4700_0000),
    (32, 0x4700_0000),
    (36, 0x3fe_ffff),
    (39, 0x13b),
    (42, 0),
    (44, 0x4380_0000),
    (45, 0xff_ffff),
    (48, 0x400),
    (52, 0x4100_0000),
    (59, 0x322),
    (72, 0xffff),
    (73, 0xffff),
];

#[test]
fn caps_match_com_rs_with_and_without_the_switch() {
    assert_eq!(caps_for(true, false), P);
    let mut today = P;
    for (i, v) in TODAY {
        today[i] = v;
    }
    assert_eq!(caps_for(false, false), today);
    assert_eq!(caps_for(false, true)[71], 0x303_0300, "compat_caps");
}

#[test]
fn get_device_caps_writes_the_structure() {
    let t = T::new();
    assert_eq!(t.call("GetDeviceCaps", &[BUF]), 0);
    assert_eq!(t.words(BUF, CAPS_WORDS), caps());
    assert_eq!(t.call("GetDeviceCaps", &[0]), D3DERR_INVALIDCALL);
}

fn id(iface: &str, name: &str) -> u16 {
    METHODS
        .iter()
        .position(|m| m.iface == iface && m.name == name)
        .unwrap() as u16
}

#[test]
fn set_gamma_ramp_is_served_only_through_private_call() {
    let t = T::new();
    let esp = 0x13_8100;
    let ramp: Vec<u16> = (0..crate::gamma::ENTRIES as u16)
        .map(|i| i ^ 0x5a5a)
        .collect();
    let b: Vec<u8> = ramp.iter().flat_map(|v| v.to_le_bytes()).collect();
    t.w.g.poke(BUF, &b);
    let set = id("IDirect3DDevice9", "SetGammaRamp");
    let frame: Vec<u8> = [0xdead_beef, t.face, 0, 0, BUF]
        .iter()
        .flat_map(|x: &u32| x.to_le_bytes())
        .collect();
    t.w.g.poke(esp, &frame);
    let before = crate::d9dispatch::misrouted();
    assert_eq!(
        crate::dispatch::call_via(t.w.t, &t.w.g, set, esp, None, true),
        Ok(0)
    );
    crate::d9arena::take_teardown(true);
    assert_eq!(
        crate::d9dispatch::misrouted(),
        before,
        "a forwarded native half is not misrouted"
    );
    let out = BUF + 0x1000;
    assert_eq!(t.call("GetGammaRamp", &[0, out]), 0);
    let got = t.words(out, crate::gamma::ENTRIES / 2);
    let want = if crate::gamma::enabled() {
        ramp
    } else {
        crate::gamma::identity().to_vec()
    };
    let want: Vec<u32> = want
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| u32::from(p[0]) | u32::from(p[1]) << 16)
        .collect();
    assert_eq!(got, want);
    t.w.g.poke(esp, &frame);
    assert_eq!(
        crate::dispatch::call_via(t.w.t, &t.w.g, set, esp, None, false),
        Ok(0),
        "through its method export it is the i686 side's (a void row answers 0)"
    );
    crate::d9arena::take_teardown(true);
    assert!(crate::d9dispatch::misrouted() > before);
}
