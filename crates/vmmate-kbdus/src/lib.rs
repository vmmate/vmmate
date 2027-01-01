// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-kbdus/LICENSE)
//! vmmate-kbdus: a keyboard layout file, as Windows has one per layout (kbdus.dll).
//!
//! Windows keeps each layout's tables in a DLL named by "Layout File" under
//! HKLM\SYSTEM\CurrentControlSet\Control\Keyboard Layouts\<id>, and its one export
//! KbdLayerDescriptor returns them. Wine has the tables inside win32u and no file. GTK 3 and 4 read
//! the file themselves to turn a key into a letter; without it no letter or number shortcut works
//! (docs/designs/keyboard-layout-file.md).
//!
//! The tables are Wine's US ones (dlls/win32u/input.c, structures of include/kbd.h, LGPL-2.1-or-later,
//! the authors are named in LICENSE), changed for this file in December 2026:
//! - the modifier list ends at Ctrl+Shift. Wine's also maps Alt and Alt+Shift onto the plain and
//!   Shift levels; a reader that turns the list round would then find Alt+Shift for the Shift level;
//! - the key names are left out (empty lists): GetKeyNameText does not come from here.
//!
//! Every pointer takes 8 bytes on every face: a 32-bit program on 64-bit Windows gets the tables in
//! the 64-bit system's form, and 32-bit GTK reads them so.

use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr::null;

/// A pointer in the 64-bit system's form: 8 bytes, the upper half 0 in a 32-bit program.
#[repr(C, align(8))]
pub struct Long<T> {
    pub ptr: *const T,
    #[cfg(target_pointer_width = "32")]
    pub high: u32,
}

impl<T> Long<T> {
    const fn new(ptr: *const T) -> Self {
        Self {
            ptr,
            #[cfg(target_pointer_width = "32")]
            high: 0,
        }
    }
}

// SAFETY: the pointers lead to constant tables in this image (or are null), never written.
unsafe impl<T> Sync for Long<T> {}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkToBit {
    pub vk: u8,
    pub mod_bits: u8,
}

#[repr(C)]
pub struct Modifiers {
    pub vk_to_bit: Long<VkToBit>,
    pub max_mod_bits: u16,
    /// Modifier bits -> column of the character tables.
    pub mod_number: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkToWchars<const N: usize> {
    pub vk: u8,
    pub attributes: u8,
    pub wch: [u16; N],
}

#[repr(C)]
pub struct VkToWcharTable {
    pub chars: Long<c_void>,
    pub modifications: u8,
    pub size: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VscVk {
    pub vsc: u8,
    pub vk: u16,
}

#[repr(C)]
pub struct VscName {
    pub vsc: u8,
    pub name: Long<u16>,
}

/// KBDTABLES.
#[repr(C)]
pub struct KbdTables {
    pub modifiers: Long<Modifiers>,
    pub chars: Long<VkToWcharTable>,
    pub dead_keys: Long<c_void>,
    pub key_names: Long<VscName>,
    pub key_names_ext: Long<VscName>,
    pub key_names_dead: Long<c_void>,
    pub vsc_to_vk: Long<u16>,
    pub max_vsc: u8,
    pub vsc_to_vk_e0: Long<VscVk>,
    pub vsc_to_vk_e1: Long<VscVk>,
    pub locale_flags: u32,
    pub ligature_max: u8,
    pub ligature_size: u8,
    pub ligatures: Long<c_void>,
    pub kind: u32,
    pub sub_kind: u32,
}

// The same offsets on every face, the i386 one included.
const _: () = {
    assert!(offset_of!(KbdTables, vsc_to_vk) == 48);
    assert!(offset_of!(KbdTables, vsc_to_vk_e0) == 64);
    assert!(offset_of!(KbdTables, locale_flags) == 80);
    assert!(offset_of!(KbdTables, ligatures) == 88);
    assert!(size_of::<KbdTables>() == 104);
    assert!(offset_of!(Modifiers, max_mod_bits) == 8 && offset_of!(Modifiers, mod_number) == 10);
    assert!(size_of::<VkToWcharTable>() == 16 && size_of::<VscName>() == 16);
    assert!(size_of::<VkToWchars<1>>() == 4 && size_of::<VkToWchars<4>>() == 10);
    assert!(size_of::<VscVk>() == 4 && size_of::<VkToBit>() == 2);
};

const SHIFT: u8 = 1;
const CTRL: u8 = 2;
const ALT: u8 = 4;
/// Caps Lock works as Shift on the key.
const CAPLOK: u8 = 1;
/// No character in this column.
const NONE: u16 = 0xf000;

const EXT: u16 = 0x100;
const MULTIVK: u16 = 0x200;
/// NumLock changes the key (KBDNUMPAD | KBDSPECIAL).
const PAD: u16 = 0xc00;
/// No virtual key at this scan code.
const NO: u16 = 0xff;

static VK_TO_BIT: [VkToBit; 4] = [
    VkToBit {
        vk: 0x10,
        mod_bits: SHIFT,
    },
    VkToBit {
        vk: 0x11,
        mod_bits: CTRL,
    },
    VkToBit {
        vk: 0x12,
        mod_bits: ALT,
    },
    VkToBit { vk: 0, mod_bits: 0 },
];

static MODIFIERS: Modifiers = Modifiers {
    vk_to_bit: Long::new(VK_TO_BIT.as_ptr()),
    max_mod_bits: (SHIFT | CTRL) as u16,
    mod_number: [0, 1, 2, 3],
};

const fn key<const N: usize>(vk: u8, wch: [u16; N]) -> VkToWchars<N> {
    VkToWchars {
        vk,
        attributes: 0,
        wch,
    }
}

const fn two(vk: u8, plain: u8, shift: u8) -> VkToWchars<2> {
    key(vk, [plain as u16, shift as u16])
}

const fn letter(upper: u8) -> VkToWchars<2> {
    VkToWchars {
        vk: upper,
        attributes: CAPLOK,
        wch: [upper.to_ascii_lowercase() as u16, upper as u16],
    }
}

static CHARS2: [VkToWchars<2>; 48] = [
    two(0xc0, b'`', b'~'),
    two(b'1', b'1', b'!'),
    two(b'3', b'3', b'#'),
    two(b'4', b'4', b'$'),
    two(b'5', b'5', b'%'),
    two(b'7', b'7', b'&'),
    two(b'8', b'8', b'*'),
    two(b'9', b'9', b'('),
    two(b'0', b'0', b')'),
    two(0xbb, b'=', b'+'),
    letter(b'Q'),
    letter(b'W'),
    letter(b'E'),
    letter(b'R'),
    letter(b'T'),
    letter(b'Y'),
    letter(b'U'),
    letter(b'I'),
    letter(b'O'),
    letter(b'P'),
    letter(b'A'),
    letter(b'S'),
    letter(b'D'),
    letter(b'F'),
    letter(b'G'),
    letter(b'H'),
    letter(b'J'),
    letter(b'K'),
    letter(b'L'),
    two(0xba, b';', b':'),
    two(0xde, b'\'', b'"'),
    letter(b'Z'),
    letter(b'X'),
    letter(b'C'),
    letter(b'V'),
    letter(b'B'),
    letter(b'N'),
    letter(b'M'),
    two(0xbc, b',', b'<'),
    two(0xbe, b'.', b'>'),
    two(0xbf, b'/', b'?'),
    two(0x6e, b'.', b'.'),
    two(0x09, b'\t', b'\t'),
    two(0x6b, b'+', b'+'),
    two(0x6f, b'/', b'/'),
    two(0x6a, b'*', b'*'),
    two(0x6d, b'-', b'-'),
    key(0, [0; 2]),
];

static CHARS3: [VkToWchars<3>; 10] = [
    key(0xdb, [b'[' as u16, b'{' as u16, 0x1b]),
    key(0xdd, [b']' as u16, b'}' as u16, 0x1d]),
    key(0xdc, [b'\\' as u16, b'|' as u16, 0x1c]),
    key(0xe2, [b'\\' as u16, b'|' as u16, 0x1c]),
    key(0x08, [0x08, 0x08, 0x7f]),
    key(0x1b, [0x1b; 3]),
    key(0x0d, [0x0d, 0x0d, 0x0a]),
    key(0x20, [0x20; 3]),
    key(0x03, [0x03; 3]),
    key(0, [0; 3]),
];

static CHARS4: [VkToWchars<4>; 4] = [
    key(b'2', [b'2' as u16, b'@' as u16, NONE, 0]),
    key(b'6', [b'6' as u16, b'^' as u16, NONE, 0x1e]),
    key(0xbd, [b'-' as u16, b'_' as u16, NONE, 0x1f]),
    key(0, [0; 4]),
];

static CHARS1: [VkToWchars<1>; 11] = [
    key(0x60, [b'0' as u16]),
    key(0x61, [b'1' as u16]),
    key(0x62, [b'2' as u16]),
    key(0x63, [b'3' as u16]),
    key(0x64, [b'4' as u16]),
    key(0x65, [b'5' as u16]),
    key(0x66, [b'6' as u16]),
    key(0x67, [b'7' as u16]),
    key(0x68, [b'8' as u16]),
    key(0x69, [b'9' as u16]),
    key(0, [0]),
];

const fn table<const N: usize, const K: usize>(t: &'static [VkToWchars<N>; K]) -> VkToWcharTable {
    VkToWcharTable {
        chars: Long::new(t.as_ptr() as *const c_void),
        modifications: N as u8,
        size: size_of::<VkToWchars<N>>() as u8,
    }
}

// The number pad last: a character both can make is found on the main keys first.
static CHARS: [VkToWcharTable; 5] = [
    table(&CHARS3),
    table(&CHARS4),
    table(&CHARS2),
    table(&CHARS1),
    VkToWcharTable {
        chars: Long::new(null()),
        modifications: 0,
        size: 0,
    },
];

static NO_NAMES: [VscName; 1] = [VscName {
    vsc: 0,
    name: Long::new(null()),
}];

#[rustfmt::skip]
static VSC_TO_VK: [u16; 127] = [
    NO, 0x1b, b'1' as u16, b'2' as u16, b'3' as u16, b'4' as u16, b'5' as u16, b'6' as u16,
    b'7' as u16, b'8' as u16, b'9' as u16, b'0' as u16, 0xbd, 0xbb, 0x08, 0x09,
    b'Q' as u16, b'W' as u16, b'E' as u16, b'R' as u16, b'T' as u16, b'Y' as u16, b'U' as u16, b'I' as u16,
    b'O' as u16, b'P' as u16, 0xdb, 0xdd, 0x0d, 0xa2, b'A' as u16, b'S' as u16,
    b'D' as u16, b'F' as u16, b'G' as u16, b'H' as u16, b'J' as u16, b'K' as u16, b'L' as u16, 0xba,
    0xde, 0xc0, 0xa0, 0xdc, b'Z' as u16, b'X' as u16, b'C' as u16, b'V' as u16,
    b'B' as u16, b'N' as u16, b'M' as u16, 0xbc, 0xbe, 0xbf, 0xa1 | EXT, 0x6a | MULTIVK,
    0xa4, 0x20, 0x14, 0x70, 0x71, 0x72, 0x73, 0x74,
    0x75, 0x76, 0x77, 0x78, 0x79, 0x90 | EXT | MULTIVK, 0x91 | MULTIVK, 0x24 | PAD,
    0x26 | PAD, 0x21 | PAD, 0x6d, 0x25 | PAD, 0x0c | PAD, 0x27 | PAD, 0x6b, 0x23 | PAD,
    0x28 | PAD, 0x22 | PAD, 0x2d | PAD, 0x2e | PAD, 0x2c, NO, 0xe2, 0x7a,
    0x7b, 0x0c, 0xee, 0xf1, 0xea, 0xf9, 0xf5, 0xf3,
    NO, NO, 0xfb, 0x2f, 0x7c, 0x7d, 0x7e, 0x7f,
    0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0xed,
    NO, 0xe9, NO, 0xc1, NO, NO, 0x87, NO,
    NO, NO, NO, 0xeb, 0x09, NO, 0xc2,
];

const fn e0(vsc: u8, vk: u16) -> VscVk {
    VscVk { vsc, vk: vk | EXT }
}

#[rustfmt::skip]
static VSC_TO_VK_E0: [VscVk; 39] = [
    e0(0x10, 0xb1), e0(0x19, 0xb0), e0(0x1d, 0xa3), e0(0x20, 0xad), e0(0x21, 0xb7), e0(0x22, 0xb3),
    e0(0x24, 0xb2), e0(0x2e, 0xae), e0(0x30, 0xaf), e0(0x32, 0xac), e0(0x35, 0x6f), e0(0x37, 0x2c),
    e0(0x38, 0xa5), e0(0x47, 0x24), e0(0x48, 0x26), e0(0x49, 0x21), e0(0x4b, 0x25), e0(0x4d, 0x27),
    e0(0x4f, 0x23), e0(0x50, 0x28), e0(0x51, 0x22), e0(0x52, 0x2d), e0(0x53, 0x2e), e0(0x5b, 0x5b),
    e0(0x5c, 0x5c), e0(0x5d, 0x5d), e0(0x5f, 0x5f), e0(0x65, 0xaa), e0(0x66, 0xab), e0(0x67, 0xa8),
    e0(0x68, 0xa9), e0(0x69, 0xa7), e0(0x6a, 0xa6), e0(0x6b, 0xb6), e0(0x6c, 0xb4), e0(0x6d, 0xb5),
    e0(0x1c, 0x0d), e0(0x46, 0x03), VscVk { vsc: 0, vk: 0 },
];

static VSC_TO_VK_E1: [VscVk; 2] = [
    VscVk {
        vsc: 0x1d,
        vk: 0x13,
    },
    VscVk { vsc: 0, vk: 0 },
];

/// What KbdLayerDescriptor returns.
pub static TABLES: KbdTables = KbdTables {
    modifiers: Long::new(&MODIFIERS),
    chars: Long::new(CHARS.as_ptr()),
    dead_keys: Long::new(null()),
    key_names: Long::new(NO_NAMES.as_ptr()),
    key_names_ext: Long::new(NO_NAMES.as_ptr()),
    key_names_dead: Long::new(null()),
    vsc_to_vk: Long::new(VSC_TO_VK.as_ptr()),
    max_vsc: VSC_TO_VK.len() as u8,
    vsc_to_vk_e0: Long::new(VSC_TO_VK_E0.as_ptr()),
    vsc_to_vk_e1: Long::new(VSC_TO_VK_E1.as_ptr()),
    locale_flags: 1 << 16, // KBD_VERSION, no AltGr
    ligature_max: 0,
    ligature_size: 0,
    ligatures: Long::new(null()),
    kind: 0,
    sub_kind: 0,
};

#[cfg(windows)]
mod win {
    use super::{KbdTables, TABLES};

    vmmate_modrt::exports! {
        module KBDUS = "vmmate_kbdus";
        fn KbdLayerDescriptor() -> *const KbdTables => descriptor;
    }

    /// # Safety
    /// None: it takes nothing and returns constant tables.
    unsafe fn descriptor() -> Option<*const KbdTables> {
        Some(&TABLES)
    }

    #[test]
    fn the_export_returns_the_tables() {
        // SAFETY: descriptor's contract.
        assert!(std::ptr::eq(unsafe { KbdLayerDescriptor() }, &TABLES));
    }
}

#[cfg(test)]
mod tests;
