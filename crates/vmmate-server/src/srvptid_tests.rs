// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
use super::*;

fn env<'e>(pairs: &'e [(&'e str, &'e str)]) -> impl Fn(&str) -> Option<&'e [u8]> + 'e {
    move |k| {
        pairs
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.as_bytes())
    }
}

#[test]
fn on_unless_zero() {
    assert!(wanted(&env(&[])));
    assert!(wanted(&env(&[("VMMATE_PTID_SHIFT", "1")])));
    assert!(wanted(&env(&[("VMMATE_PTID_SHIFT", "")])));
    assert!(!wanted(&env(&[("VMMATE_PTID_SHIFT", "0")])));
    assert!(!wanted(&env(&[("VMMATE_PTID_SHIFT", "00")])));
    assert!(wanted(&env(&[("VMMATE_PTID_SHIFT", "10")])));
}

#[test]
fn off_keeps_wines_first_id() {
    assert_eq!(shift(false, 0xdead_beef), 0);
    assert_eq!(first_id(0), 0x20);
}

#[test]
fn shifts_stay_in_the_span_and_ids_stay_multiples_of_four() {
    for r in [
        0,
        1,
        SPAN - 1,
        SPAN,
        SPAN + 7,
        u32::MAX,
        0x8000_0000,
        0x1234_5678,
    ] {
        let s = shift(true, r);
        assert!(s < SPAN, "{r:#x} -> {s}");
        let id = first_id(s);
        assert_eq!(id % 4, 0);
        assert!((0x20..=0x4020).contains(&id), "{id:#x}");
        assert!(
            crate::user::rw_slot(id).is_some(),
            "the thread's user-mirror slot"
        );
    }
    assert_eq!(first_id(shift(true, SPAN - 1)), 0x401c);
}

#[test]
fn sessions_draw_different_first_ids() {
    // what the qBittorrent lock needs: two sessions of one environment rarely start at the same id
    let ids: std::collections::BTreeSet<u32> =
        (0..16).map(|_| first_id(shift(true, random()))).collect();
    assert!(
        ids.len() >= 8,
        "{} distinct first ids in 16 draws",
        ids.len()
    );
}

#[test]
fn start_line() {
    let mut b = [0u8; 96];
    let n = line(&mut b, true, 0x100);
    assert_eq!(
        &b[..n],
        b"wineserver: vmmate: process ids from 0x0420 (shifted at random)\n"
    );
    let n = line(&mut b, false, 0);
    assert_eq!(
        &b[..n],
        b"wineserver: vmmate: process ids from 0x0020 (VMMATE_PTID_SHIFT=0: Wine's)\n"
    );
    let n = line(&mut b, true, SPAN - 1);
    assert_eq!(
        &b[..n],
        b"wineserver: vmmate: process ids from 0x401c (shifted at random)\n"
    );
}

#[test]
fn only_the_first_call_shifts() {
    let _ = vmm_server_ptid_shift();
    assert_eq!(vmm_server_ptid_shift(), 0);
    assert_eq!(vmm_server_ptid_shift(), 0);
}
