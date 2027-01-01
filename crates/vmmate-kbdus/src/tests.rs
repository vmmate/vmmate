// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-kbdus/LICENSE)
//! The tables read as a layout file's reader reads them: through the pointers, by entry size, to
//! each list's end mark.

use super::*;
use std::collections::BTreeMap;

/// (virtual key, column) -> character, and the order the entries come in.
fn walk() -> Vec<(u8, usize, u16)> {
    let mut out = vec![];
    // SAFETY: TABLES' lists end with a zero entry, and size and modifications describe the entries.
    unsafe {
        let mut t = TABLES.chars.ptr;
        while !(*t).chars.ptr.is_null() {
            let mut e = (*t).chars.ptr as *const u8;
            while *e != 0 {
                for col in 0..(*t).modifications as usize {
                    out.push((*e, col, *(e.add(2 + 2 * col) as *const u16)));
                }
                e = e.add((*t).size as usize);
            }
            t = t.add(1);
        }
    }
    out
}

/// The character of a key with these modifier bits.
fn typed(vk: u8, bits: u8) -> Option<u16> {
    // SAFETY: the modifier list of TABLES.
    let m = unsafe { &*TABLES.modifiers.ptr };
    let col = *m.mod_number.get(bits as usize)? as usize;
    walk()
        .into_iter()
        .find(|w| w.0 == vk && w.1 == col)
        .map(|w| w.2)
}

#[test]
fn letters_digits_and_signs_are_the_us_ones() {
    for c in b'A'..=b'Z' {
        assert_eq!(typed(c, 0), Some(c.to_ascii_lowercase() as u16));
        assert_eq!(typed(c, SHIFT), Some(c as u16));
        assert_eq!(
            typed(c, CTRL),
            None,
            "Ctrl+letter makes no character: a reader falls back to the letter"
        );
    }
    for (vk, want) in (b'0'..=b'9').zip(*b")!@#$%^&*(") {
        assert_eq!(typed(vk, 0), Some(vk as u16));
        assert_eq!(typed(vk, SHIFT), Some(want as u16), "Shift+{}", vk as char);
    }
    assert_eq!(
        (typed(0xbf, 0), typed(0xbf, SHIFT)),
        (Some(b'/' as u16), Some(b'?' as u16))
    );
}

#[test]
fn every_printable_ascii_character_has_a_main_key() {
    let mut first = BTreeMap::new();
    for (vk, col, ch) in walk() {
        first.entry(ch).or_insert((vk, col));
    }
    for c in 0x20..0x7f_u16 {
        let (vk, col) = first
            .get(&c)
            .copied()
            .unwrap_or_else(|| panic!("no key for {c:#x}"));
        assert!(col <= 1, "{c:#x} needs only Shift");
        assert!(
            !(0x60..=0x6f).contains(&vk),
            "{c:#x} is found on the number pad first"
        );
    }
}

/// GTK turns the list round (column -> modifiers, the last one wins): each column has one entry.
#[test]
fn each_column_has_one_modifier_combination() {
    // SAFETY: the modifier list of TABLES.
    let m = unsafe { &*TABLES.modifiers.ptr };
    assert_eq!(m.max_mod_bits as usize + 1, m.mod_number.len());
    assert_eq!(m.mod_number[SHIFT as usize], 1);
    let mut seen = m.mod_number.to_vec();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), m.mod_number.len());
}

#[test]
fn scan_codes_lead_to_the_keys_and_every_list_ends() {
    // SAFETY: the scan code lists of TABLES: max_vsc entries, and lists with a zero end mark.
    unsafe {
        let vsc = std::slice::from_raw_parts(TABLES.vsc_to_vk.ptr, TABLES.max_vsc as usize);
        for (from, keys) in [
            (0x02, &b"1234567890"[..]),
            (0x10, b"QWERTYUIOP"),
            (0x1e, b"ASDFGHJKL"),
            (0x2c, b"ZXCVBNM"),
        ] {
            for (i, k) in keys.iter().enumerate() {
                assert_eq!(vsc[from + i], *k as u16);
            }
        }
        assert_eq!((vsc[0x39], vsc[0x56], vsc[0x58]), (0x20, 0xe2, 0x7b));
        let ends = |p: *const VscVk| (0..64).any(|i| (*p.add(i)).vsc == 0);
        assert!(ends(TABLES.vsc_to_vk_e0.ptr) && ends(TABLES.vsc_to_vk_e1.ptr));
        assert_eq!((*TABLES.key_names.ptr).vsc, 0);
        assert_eq!((*(*TABLES.modifiers.ptr).vk_to_bit.ptr.add(3)).vk, 0);
    }
}
