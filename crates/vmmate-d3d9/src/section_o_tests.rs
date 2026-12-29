//! Section O's case lists (docs/specs/d3d9-tables-o.md O.8) for the rules this crate decides
//! without a device: table O-1 and `CheckDeviceFormat` (OF-T2 to OF-T8, OF-T2b), the creation
//! rules (OC-T1 to OC-T4, OC-T9), StretchRect's kinds, UpdateTexture's pools and format
//! conversion (OS-T1, OS-T4, OS-T5), the memory layout (OM-T1 to OM-T3, OM-T1a, tables O-1 and
//! O-2), and the
//! values behind what a shader reads (OF-T7, OF-T9 to OF-T11). Cases on a NEEDS-SOURCE rule
//! test the retained answer and move when the rule is settled. The cases that draw or sample
//! need the executor and are not here.

use crate::cpustore::CpuStore;
use crate::format::{self, Conv, Ext, d3dfmt as f};
use crate::resource::*;

const NA: Result<Support, i32> = Err(D3DERR_NOTAVAILABLE);
const OK: Result<Support, i32> = Ok(Support::Yes);
const NOAUTOGEN: Result<Support, i32> = Ok(Support::NoAutogen);
const IC_CHECK: Result<Support, i32> = Err(D3DERR_INVALIDCALL);
const C: Result<(), i32> = Ok(());
const IC: Result<(), i32> = Err(D3DERR_INVALIDCALL);

const RT: u32 = usage::RENDERTARGET;
const DS: u32 = usage::DEPTHSTENCIL;
const DY: u32 = usage::DYNAMIC;
const AG: u32 = usage::AUTOGENMIPMAP;
const SR: u32 = usage::QUERY_SRGBREAD;
const SW: u32 = usage::QUERY_SRGBWRITE;
const VT: u32 = usage::QUERY_VERTEXTEXTURE;

use rtype::{CUBETEXTURE, SURFACE, TEXTURE, VOLUME, VOLUMETEXTURE};

/// Table O-1's classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
    J,
    K,
    L,
}

/// Table O-1's rows without a switch.
const TABLE: [(Class, &[u32]); 12] = [
    (Class::A, &[f::A8R8G8B8, f::X8R8G8B8, f::A8B8G8R8]),
    (
        Class::B,
        &[
            f::A2B10G10R10,
            f::G16R16,
            f::A16B16G16R16,
            f::R16F,
            f::G16R16F,
            f::A16B16G16R16F,
        ],
    ),
    (Class::C, &[f::R32F, f::G32R32F, f::A32B32G32R32F]),
    (Class::D, &[f::R5G6B5, f::X1R5G5B5, f::A1R5G5B5]),
    (Class::E, &[f::A2R10G10B10]),
    (
        Class::F,
        &[
            f::X8B8G8R8,
            f::R8G8B8,
            f::A4R4G4B4,
            f::X4R4G4B4,
            f::R3G3B2,
            f::A8R3G3B2,
            f::A8,
            f::L8,
            f::A8L8,
            f::A4L4,
            f::P8,
            f::A8P8,
        ],
    ),
    (Class::G, &[f::L16, f::V8U8]),
    (Class::H, &[f::Q8W8V8U8]),
    (Class::I, &[f::DXT1, f::DXT2, f::DXT3, f::DXT4, f::DXT5]),
    (
        Class::J,
        &[
            f::D16,
            f::D32,
            f::D24X8,
            f::D24S8,
            f::D24FS8,
            f::D24X4S4,
            f::D15S1,
        ],
    ),
    (Class::K, &[f::D16_LOCKABLE, f::D32F_LOCKABLE]),
    (Class::L, &[f::YUY2, f::UYVY, f::ATI1, f::ATI2]),
];

/// OF-2's checks (2) to (5) over table O-1 for a format of class `c`, written from the
/// rule text alone; `vtf` is OF-6's switch.
fn o1(c: Class, u: u32, t: u32, vtf: bool) -> Result<Support, i32> {
    use Class as K;
    let volume = matches!(t, VOLUME | VOLUMETEXTURE);
    let depth = matches!(c, K::J | K::K);
    // (2) not offered
    if c == K::L {
        return NA;
    }
    // (3) every usage bit the table names
    if u & RT != 0 && (volume || !matches!(c, K::A | K::B | K::C | K::D | K::E)) {
        return NA;
    }
    if u & DS != 0 {
        let ok = match c {
            K::J => !volume,
            K::K => t == SURFACE,
            _ => false,
        };
        if !ok {
            return NA;
        }
    }
    if u & (SR | SW) != 0 && !matches!(c, K::A | K::D | K::F | K::I) {
        return NA;
    }
    if u & VT != 0 && (!vtf || depth) {
        return NA;
    }
    // (4) OF-12
    if depth && t != SURFACE && (c == K::K || u & DS == 0) {
        return NA;
    }
    // (5) the autogeneration column
    if u & AG != 0 {
        if volume || u & DY != 0 {
            return NA;
        }
        return match c {
            K::A | K::B | K::H => OK,
            _ => NOAUTOGEN,
        };
    }
    OK
}

/// D3DUSAGE_QUERY_FILTER and D3DUSAGE_QUERY_POSTPIXELSHADER_BLENDING (OF-2a).
const QF: u32 = 0x2_0000;
const PB: u32 = 0x8_0000;
/// OF-2a's other named bits (DMAP, SOFTWAREPROCESSING, QUERY_LEGACYBUMPMAP,
/// QUERY_WRAPANDMIP) and the undefined bit of OF-2b (5a).
const DM: u32 = 0x4000;
const SP: u32 = 0x10;
const LB: u32 = 0x8000;
const WM: u32 = 0x20_0000;
const X4: u32 = 0x0400_0000;
/// The bits Microsoft's headers do not define (OF-2a, OF-2b (5a), amended 13 Nov 2026 with
/// Windows run 20): every bit but the 23 D3DUSAGE values of Microsoft's metadata.
const UNDEFINED: u32 = !(0x1
    | 0x2
    | 0x8
    | 0x10
    | 0x20
    | 0x40
    | 0x80
    | 0x100
    | 0x200
    | 0x400
    | 0x800
    | 0x1000
    | 0x2000
    | 0x4000
    | 0x8000
    | 0x1_0000
    | 0x2_0000
    | 0x4_0000
    | 0x8_0000
    | 0x10_0000
    | 0x20_0000
    | 0x80_0000
    | 0x1000_0000);
/// D3DFMT_BINARYBUFFER.
const BB: u32 = 199;

/// The 48 D3DFORMAT members of OF-2b (4) (amended 13 Nov 2026, LIC-O-5): table O-1's rows a to
/// i, YUY2 and UYVY (row l), and the ten of OC-4a's twelve that are neither depth nor stencil
/// formats.
fn colour_member(fmt: u32) -> bool {
    TABLE
        .iter()
        .any(|(c, r)| !matches!(c, Class::J | Class::K | Class::L) && r.contains(&fmt))
        || [
            f::YUY2,
            f::UYVY,
            61,  // L6V5U5
            67,  // A2W10V10U10
            117, // CxV8U8
            f::fourcc(b"GRGB"),
            f::fourcc(b"RGBG"),
            f::fourcc(b"MET1"),
            118, // A1
            f::V16U16,
            f::Q16W16V16U16,
            f::X8L8V8U8,
        ]
        .contains(&fmt)
}

/// OF-1a's resource types and OF-2b's requests (as amended 13 Nov 2026 with Windows run 17:
/// (2a), (3a), (5a) to (5c), and with Windows run 20: (3b), (5a) for every undefined bit, (5c)
/// on every type, (5d)), written from the rule text alone: Some is D3DERR_INVALIDCALL before the
/// format is looked at.
fn refused(u: u32, t: u32, fmt: u32) -> Option<Result<Support, i32>> {
    let volume = matches!(t, VOLUME | VOLUMETEXTURE);
    let surface_bits = AG | DY | SR | SW | VT | QF | PB | DM | SP | LB | WM;
    let refused = !(1..=5).contains(&t)
        || (u & DS != 0 && u & AG != 0)
        || (volume && u & (RT | DS | AG) != 0)
        || (t == VOLUME && u & RT == 0 && u & VT != 0)
        || (t == SURFACE && u & RT == 0 && u & surface_bits != 0)
        || (t == SURFACE && u & RT != 0 && u & VT != 0)
        || (u & DS != 0 && colour_member(fmt))
        || (fmt == f::fourcc(b"MET1") && matches!(t, TEXTURE | CUBETEXTURE) && u & AG != 0)
        || u & UNDEFINED != 0
        || (t != TEXTURE && u & DM != 0)
        || (fmt == BB && (t != SURFACE || u != 0))
        || fmt == f::UNKNOWN;
    refused.then_some(Err(D3DERR_INVALIDCALL))
}

/// OF-2's answer for a format of table O-1's class `c`: OF-1a and OF-2b, then checks (2) to
/// (5).
fn answer(c: Class, fmt: u32, u: u32, t: u32, vtf: bool) -> Result<Support, i32> {
    refused(u, t, fmt).unwrap_or_else(|| o1(c, u, t, vtf))
}

/// Every subset of the usage bits table O-1 and OF-6 name, with D3DUSAGE_DYNAMIC.
fn usages() -> impl Iterator<Item = u32> {
    const BITS: [u32; 7] = [RT, DS, DY, AG, SR, SW, VT];
    (0u32..1 << BITS.len()).map(|m| {
        BITS.iter()
            .enumerate()
            .filter(|(i, _)| m & 1 << i != 0)
            .fold(0, |u, (_, b)| u | b)
    })
}

/// OF-T2 and table O-1 in full (OF-2, OF-2b, OF-3, OF-12, OF-1a's resource types, OF-6 off):
/// every format of every row, every resource type and every subset of the named usage bits.
#[test]
fn of_t2_table_o1_every_cell() {
    for (class, formats) in TABLE {
        for &fmt in formats {
            for u in usages() {
                for t in [SURFACE, VOLUME, TEXTURE, VOLUMETEXTURE, CUBETEXTURE] {
                    assert_eq!(
                        check_device_format(u, t, fmt),
                        answer(class, fmt, u, t, false),
                        "{class:?} format {fmt:#x} usage {u:#x} type {t}"
                    );
                }
                // OF-1a: any other resource type is an invalid call
                for t in [0, 6, 7, 8, 0x7fff_ffff] {
                    assert_eq!(
                        check_device_format(u, t, fmt),
                        Err(D3DERR_INVALIDCALL),
                        "format {fmt:#x} usage {u:#x} type {t}"
                    );
                }
            }
        }
    }
    // OF-T2's named cases
    assert_eq!(check_device_format(0, TEXTURE, f::A8R8G8B8), OK);
    assert_eq!(check_device_format(0, VOLUMETEXTURE, f::DXT1), OK);
    assert_eq!(check_device_format(0, SURFACE, f::D24S8), OK);
    assert_eq!(check_device_format(0, TEXTURE, f::D24S8), NA);
    assert_eq!(check_device_format(DS, TEXTURE, f::D24S8), OK);
    assert_eq!(check_device_format(DS, CUBETEXTURE, f::D24S8), OK);
    assert_eq!(check_device_format(DS, VOLUMETEXTURE, f::D24S8), IC_CHECK);
    assert_eq!(check_device_format(RT, SURFACE, f::D24S8), NA);
    assert_eq!(check_device_format(DS, SURFACE, f::D16_LOCKABLE), OK);
    assert_eq!(check_device_format(DS, TEXTURE, f::D16_LOCKABLE), NA);
    assert_eq!(check_device_format(DS, SURFACE, f::A8R8G8B8), IC_CHECK);
    assert_eq!(
        check_device_format(RT, VOLUMETEXTURE, f::A8R8G8B8),
        IC_CHECK
    );
    assert_eq!(check_device_format(RT, TEXTURE, f::L8), NA);
    assert_eq!(check_device_format(RT, SURFACE, f::R5G6B5), OK);
    assert_eq!(check_device_format(RT, TEXTURE, f::A2R10G10B10), OK);
    for fmt in [f::X8R8G8B8, f::A16B16G16R16F, f::Q8W8V8U8] {
        assert_eq!(check_device_format(AG, TEXTURE, fmt), OK, "{fmt:#x}");
    }
    for fmt in [f::A1R5G5B5, f::DXT1, f::A32B32G32R32F, f::L8] {
        assert_eq!(check_device_format(AG, TEXTURE, fmt), NOAUTOGEN, "{fmt:#x}");
    }
    assert_eq!(check_device_format(AG | DS, TEXTURE, f::D24S8), IC_CHECK);
    assert_eq!(check_device_format(AG, TEXTURE, f::D24S8), NA);
    assert_eq!(check_device_format(AG, TEXTURE, f::YUY2), NA);
    assert_eq!(
        check_device_format(AG, VOLUMETEXTURE, f::X8R8G8B8),
        IC_CHECK
    );
    assert_eq!(check_device_format(AG | DY, TEXTURE, f::X8R8G8B8), NA);
    for q in [SR, SW] {
        for fmt in [f::A8R8G8B8, f::L8, f::DXT1, f::R5G6B5] {
            assert_eq!(check_device_format(q, TEXTURE, fmt), OK, "{fmt:#x}");
        }
        for fmt in [f::A2R10G10B10, f::A16B16G16R16F, f::V8U8, f::L16] {
            assert_eq!(check_device_format(q, TEXTURE, fmt), NA, "{fmt:#x}");
        }
    }
}

/// OF-T2b (OF-2b): the requests refused with D3DERR_INVALIDCALL before the format is looked
/// at, and three that are not.
#[test]
fn of_t2b_runtime_refusals() {
    let fourcc = 0x1234_5678;
    for fmt in [f::D24S8, f::A8R8G8B8, f::YUY2, fourcc] {
        assert_eq!(
            check_device_format(DS | AG, TEXTURE, fmt),
            IC_CHECK,
            "{fmt:#x}"
        );
    }
    for fmt in [f::A8R8G8B8, f::D24S8, fourcc] {
        for u in [RT, DS, AG, AG | DY] {
            assert_eq!(
                check_device_format(u, VOLUMETEXTURE, fmt),
                IC_CHECK,
                "{fmt:#x} {u:#x}"
            );
        }
    }
    for fmt in [f::A8R8G8B8, f::YUY2, fourcc] {
        for u in [AG, DY, SR, SW, VT, QF, PB] {
            assert_eq!(
                check_device_format(u, SURFACE, fmt),
                IC_CHECK,
                "{fmt:#x} {u:#x}"
            );
        }
    }
    for fmt in [f::A8R8G8B8, f::L8, f::DXT1, f::YUY2, f::R8G8B8] {
        for t in [TEXTURE, CUBETEXTURE, SURFACE] {
            assert_eq!(check_device_format(DS, t, fmt), IC_CHECK, "{fmt:#x} {t}");
        }
    }
    let multi2 = f::fourcc(b"MET1");
    for (u, t) in [(AG, TEXTURE), (AG | DY, TEXTURE), (AG, CUBETEXTURE)] {
        assert_eq!(check_device_format(u, t, multi2), IC_CHECK, "{u:#x} {t}");
    }
    assert_eq!(check_device_format(DS, TEXTURE, fourcc), NA);
    assert_eq!(check_device_format(AG, TEXTURE, 61), NA);
    assert_eq!(check_device_format(DY, VOLUMETEXTURE, f::A8R8G8B8), OK);
}

/// D3DFORMAT members and other values that are in no row of table O-1 (OF-3).
const NO_ROW: [u32; 17] = [
    f::UNKNOWN,
    61,  // L6V5U5
    67,  // A2W10V10U10
    117, // CxV8U8
    f::fourcc(b"GRGB"),
    f::fourcc(b"RGBG"),
    f::fourcc(b"MET1"),
    118, // A1
    84,  // D32_LOCKABLE
    85,  // S8_LOCKABLE
    f::V16U16,
    f::Q16W16V16U16,
    f::X8L8V8U8,
    f::INTZ,
    f::RESZ,
    12345,
    0x1234_5678,
];

/// OF-3: a value in no row gives D3DERR_NOTAVAILABLE for every usage and type that OF-1a and
/// OF-2b do not refuse first, and the format table holds no format beyond table O-1's rows,
/// the NULL FOURCC (OF-4) and the scratch pool's D3DFORMAT members (OC-4a), which no device
/// check offers.
#[test]
fn of_3_values_in_no_row() {
    for fmt in NO_ROW {
        for u in usages().chain([QF, PB, DS | QF]) {
            for t in 0..=8 {
                assert_eq!(
                    check_device_format(u, t, fmt),
                    refused(u, t, fmt).unwrap_or(NA),
                    "{fmt:#x} {u:#x} {t}"
                );
            }
        }
    }
    let scratch_only = [
        61,
        67,
        117,
        f::fourcc(b"GRGB"),
        f::fourcc(b"RGBG"),
        f::fourcc(b"MET1"),
        118,
        84,
        85,
        f::V16U16,
        f::Q16W16V16U16,
        f::X8L8V8U8,
        BB, // OC-4a, Windows run 17
    ];
    for d in scratch_only {
        assert!(format::info(d).is_some_and(|i| i.cpu_only), "{d:#x}");
    }
    let rows: Vec<u32> = TABLE.iter().flat_map(|(_, r)| r.iter().copied()).collect();
    let fourccs = [
        b"DXT1", b"DXT2", b"DXT3", b"DXT4", b"DXT5", b"YUY2", b"UYVY", b"ATI1", b"ATI2", b"NULL",
        b"INTZ", b"DF16", b"DF24", b"RESZ", b"GRGB", b"RGBG", b"MET1", b"RAWZ", b"NVDB", b"ATOC",
    ];
    for d in (0..=1024).chain(fourccs.map(f::fourcc)) {
        if format::info(d).is_some() {
            assert!(
                rows.contains(&d) || d == f::NULL || scratch_only.contains(&d),
                "{d:#x} is in no row"
            );
        }
    }
    for d in rows {
        assert!(format::info(d).is_some(), "{d:#x} has no format entry");
    }
}

/// OF-T3 (OF-2a): the usage bits no rule names do not change an answer, except the named ones
/// on SURFACE without D3DUSAGE_RENDERTARGET (OF-2b (3), (3a)) and DMAP on every type but
/// TEXTURE (OF-2b (5b); amended 13 Nov 2026 with Windows run 17), and the bits Microsoft's
/// headers do not define, which are refused on every type (OF-2b (5a); amended 13 Nov 2026
/// with Windows run 20).
#[test]
fn of_t3_unnamed_usage_bits_change_nothing() {
    const UNNAMED: [u32; 9] = [
        0x4000,      // DMAP
        0x10,        // SOFTWAREPROCESSING
        0x8000,      // QUERY_LEGACYBUMPMAP
        0x2_0000,    // QUERY_FILTER
        0x8_0000,    // QUERY_POSTPIXELSHADER_BLENDING
        0x20_0000,   // QUERY_WRAPANDMIP
        0x40_0000,   // not defined by the headers
        0x0200_0000, // not defined by the headers
        0x8000_0000, // not defined by the headers
    ];
    let all = UNNAMED
        .iter()
        .filter(|&&b| b & UNDEFINED == 0)
        .fold(0, |a, b| a | b);
    for fmt in TABLE
        .iter()
        .flat_map(|(_, r)| r.iter().copied())
        .chain(NO_ROW)
    {
        for u in usages() {
            for t in [SURFACE, VOLUME, TEXTURE, VOLUMETEXTURE, CUBETEXTURE] {
                let want = check_device_format(u, t, fmt);
                for extra in UNNAMED.into_iter().chain([all]) {
                    let want = refused(u | extra, t, fmt).unwrap_or(want);
                    if extra & UNDEFINED != 0 {
                        assert_eq!(want, IC_CHECK, "{fmt:#x} usage {u:#x} + {extra:#x}");
                    }
                    assert_eq!(
                        check_device_format(u | extra, t, fmt),
                        want,
                        "{fmt:#x} usage {u:#x} + {extra:#x} type {t}"
                    );
                }
            }
        }
    }
    // D3DUSAGE_DYNAMIC outside the autogeneration column
    assert_eq!(check_device_format(DY, TEXTURE, f::DXT1), OK);
    assert_eq!(
        check_device_format(0x2_0000 | 0x20_0000 | 0x8_0000, TEXTURE, f::A32B32G32R32F),
        OK
    );
    assert_eq!(check_device_format(0x2_0000, TEXTURE, f::YUY2), NA);
    assert_eq!(check_device_format(QF, SURFACE, f::A8R8G8B8), IC_CHECK);
    assert_eq!(check_device_format(DY, SURFACE, f::DXT1), IC_CHECK);
}

/// OF-T4 (OF-4, the other requests NEEDS-SOURCE, retained): the NULL FOURCC.
#[test]
fn of_t4_null_format() {
    assert_eq!(check_device_format(RT, SURFACE, f::NULL), OK);
    assert_eq!(check_device_format(RT, TEXTURE, f::NULL), OK);
    assert_eq!(check_device_format(RT | 0x8_0000, SURFACE, f::NULL), OK);
    // OF-2b (5a) comes first (amended 13 Nov 2026, Windows run 17): see OF-T4a
    assert_eq!(check_device_format(RT | X4, SURFACE, f::NULL), IC_CHECK);
    assert_eq!(check_device_format(RT, CUBETEXTURE, f::NULL), OK);
    // OF-2b (2) comes first: RENDERTARGET on a volume type
    for t in [VOLUME, VOLUMETEXTURE] {
        assert_eq!(check_device_format(RT, t, f::NULL), IC_CHECK, "type {t}");
    }
    assert_eq!(check_device_format(0, TEXTURE, f::NULL), NA);
    assert_eq!(check_device_format(0, SURFACE, f::NULL), NA);
    assert_eq!(check_device_format(DS, SURFACE, f::NULL), NA);
    assert_eq!(check_device_format(RT | DY, SURFACE, f::NULL), NA);
    assert_eq!(check_device_format(RT | SW, SURFACE, f::NULL), NA);
    assert_eq!(check_device_format(RT | DS, SURFACE, f::NULL), NA);
    // OF-2b (3): the bit without RENDERTARGET on SURFACE
    assert_eq!(check_device_format(0x8_0000, SURFACE, f::NULL), IC_CHECK);
    assert_eq!(check_device_format(0x8_0000, TEXTURE, f::NULL), NA);
}

/// OF-T5 (OF-5, MS-12): INTZ, DF24, DF16 and RESZ with and without VMMATE_D3D9_MSAA.
#[test]
fn of_t5_depth_textures_and_resz() {
    let on = Ext::msaa(true);
    for fmt in [f::INTZ, f::DF24, f::DF16] {
        for u in usages() {
            for t in 0..=8 {
                let want = if u == DS && t == TEXTURE { OK } else { NA };
                assert_eq!(
                    check_device_format_ext(u, t, fmt, on),
                    refused(u, t, fmt).unwrap_or(want),
                    "{fmt:#x} {u:#x} {t}"
                );
                assert_eq!(
                    check_device_format(u, t, fmt),
                    refused(u, t, fmt).unwrap_or(NA),
                    "off {fmt:#x} {u:#x} {t}"
                );
            }
        }
        // OF-T5: (DS + AUTOGENMIPMAP, TEXTURE) and (DS, VOLUMETEXTURE), with and without
        for ext in [on, Ext::default()] {
            assert_eq!(
                check_device_format_ext(DS | AG, TEXTURE, fmt, ext),
                IC_CHECK
            );
            assert_eq!(
                check_device_format_ext(DS, VOLUMETEXTURE, fmt, ext),
                IC_CHECK
            );
        }
        // a usage bit no rule names is still "another usage" for these three (OF-5: exactly
        // D3DUSAGE_DEPTHSTENCIL alone)
        assert_eq!(check_device_format_ext(DS | 0x2_0000, TEXTURE, fmt, on), NA);
    }
    for u in usages().chain([RT | 0x8_0000, RT | 0x2_0000, 0x8000_0001]) {
        for t in 0..=8 {
            let want = if u == RT && t == SURFACE { OK } else { NA };
            assert_eq!(
                check_device_format_ext(u, t, f::RESZ, on),
                refused(u, t, f::RESZ).unwrap_or(want),
                "RESZ {u:#x} {t}"
            );
            assert_eq!(
                check_device_format(u, t, f::RESZ),
                refused(u, t, f::RESZ).unwrap_or(NA),
                "RESZ off {u:#x} {t}"
            );
        }
    }
    // the switch changes no other row
    for (class, formats) in TABLE {
        for &fmt in formats {
            for u in usages() {
                for t in [SURFACE, TEXTURE, VOLUMETEXTURE] {
                    assert_eq!(
                        check_device_format_ext(u, t, fmt, on),
                        answer(class, fmt, u, t, false),
                        "{fmt:#x} {u:#x} {t}"
                    );
                }
            }
        }
    }
}

/// OF-T6 (OF-6): D3DUSAGE_QUERY_VERTEXTEXTURE with and without VMMATE_D3D9_COMPAT.
#[test]
fn of_t6_vertex_texture_query() {
    let on = Ext::compat(true);
    assert_eq!(check_device_format(VT, TEXTURE, f::A8R8G8B8), NA);
    for fmt in [f::A8R8G8B8, f::L8, f::DXT1, f::A32B32G32R32F, f::V8U8] {
        assert_eq!(
            check_device_format_ext(VT, TEXTURE, fmt, on),
            OK,
            "{fmt:#x}"
        );
    }
    assert_eq!(check_device_format_ext(VT | DS, TEXTURE, f::D24S8, on), NA);
    assert_eq!(check_device_format_ext(VT, TEXTURE, f::YUY2, on), NA);
    // every row and every usage subset with the switch: the model with OF-6 on
    for (class, formats) in TABLE {
        for &fmt in formats {
            for u in usages() {
                for t in [SURFACE, VOLUME, TEXTURE, VOLUMETEXTURE, CUBETEXTURE] {
                    assert_eq!(
                        check_device_format_ext(u, t, fmt, on),
                        answer(class, fmt, u, t, true),
                        "{class:?} {fmt:#x} {u:#x} {t}"
                    );
                }
            }
        }
    }
    // OF-5's rows are a depth class: never, with both switches
    let both = Ext {
        msaa: true,
        compat: true,
        ati: false,
        native: false,
    };
    for fmt in [f::INTZ, f::DF24, f::DF16] {
        assert_eq!(check_device_format_ext(VT | DS, TEXTURE, fmt, both), NA);
        assert_eq!(check_device_format_ext(DS, TEXTURE, fmt, both), OK);
    }
    // OF-8's rows with both switches: available
    let caps = Ext {
        ati: true,
        compat: true,
        msaa: false,
        native: false,
    };
    for fmt in [f::ATI1, f::ATI2] {
        for t in [TEXTURE, CUBETEXTURE] {
            assert_eq!(check_device_format_ext(VT, t, fmt, caps), OK);
        }
        // OF-2b (3): on SURFACE without RENDERTARGET, with and without the switch
        assert_eq!(check_device_format_ext(VT, SURFACE, fmt, caps), IC_CHECK);
        assert_eq!(check_device_format_ext(VT, VOLUMETEXTURE, fmt, caps), NA);
        assert_eq!(
            check_device_format_ext(VT, TEXTURE, fmt, Ext::ati(true)),
            NA
        );
    }
}

/// OF-T7 (OF-7, amended 13 Nov 2026): X8L8V8U8 is a class g row with VMMATE_D3D9_COMPAT and
/// in no row without it. What a shader reads, from the executor's 16-bit signed channels: the
/// texel U = 127, V = -127, L = 255 as (1, -1, 1, 1); U = -128 as -1; U = 0x40, V = 0x20 as
/// 64 / 127 and 32 / 127; L = 0x41 and 0x01 as 65 / 255 and 1 / 255; each within 1 / 510.
#[test]
fn of_t7_x8l8v8u8() {
    let on = Ext::compat(true);
    for t in 0..=8 {
        let want = if (1..=5).contains(&t) { NA } else { IC_CHECK };
        assert_eq!(check_device_format(0, t, f::X8L8V8U8), want);
    }
    let managed = |ext| {
        check_create_ext(
            &CreateDesc {
                kind: Kind::Texture,
                format: f::X8L8V8U8,
                pool: pool::MANAGED,
                usage: 0,
                width: 16,
                height: 16,
                depth: 1,
                levels: 1,
                ex: false,
            },
            ext,
        )
    };
    assert_eq!(managed(Ext::default()), IC);
    assert_eq!(managed(on), C);
    for u in usages() {
        for t in [SURFACE, VOLUME, TEXTURE, VOLUMETEXTURE, CUBETEXTURE] {
            assert_eq!(
                check_device_format_ext(u, t, f::X8L8V8U8, on),
                answer(Class::G, f::X8L8V8U8, u, t, true),
                "{u:#x} {t}"
            );
        }
    }
    assert_eq!(check_device_format_ext(0, TEXTURE, f::X8L8V8U8, on), OK);
    assert_eq!(check_device_format_ext(RT, TEXTURE, f::X8L8V8U8, on), NA);
    assert_eq!(check_device_format_ext(SR, TEXTURE, f::X8L8V8U8, on), NA);
    assert_eq!(
        check_device_format_ext(AG, TEXTURE, f::X8L8V8U8, on),
        NOAUTOGEN
    );
    let info = format::info_ext(f::X8L8V8U8, on).unwrap();
    assert_eq!((info.block_bytes, info.pitch(13)), (4, 52));
    assert!(!info.render_target && !info.depth && !info.cpu_only);
    let read = |texel: [u8; 4]| {
        let mut out = [0u8; 8];
        format::convert(&info, &texel, 4, 1, 1, &mut out, None);
        [0, 1, 2, 3].map(|i| {
            let v = i16::from_le_bytes([out[2 * i], out[2 * i + 1]]);
            (f32::from(v) / 32767.0).max(-1.0)
        })
    };
    let near = |got: [f32; 4], want: [f32; 4], what: &str| {
        for i in 0..4 {
            assert!(
                (got[i] - want[i]).abs() <= 1.0 / 510.0,
                "{what}: channel {i} {got:?} {want:?}"
            );
        }
    };
    near(
        read([127, 0x81, 255, 0xee]),
        [1.0, -1.0, 1.0, 1.0],
        "(1, -1, 1, 1)",
    );
    assert_eq!(read([0x80, 0, 0, 0])[0], -1.0, "-128");
    near(
        read([0x40, 0x20, 0, 0]),
        [64.0 / 127.0, 32.0 / 127.0, 0.0, 1.0],
        "U 0x40, V 0x20",
    );
    near(
        read([0, 0, 0x41, 0]),
        [0.0, 0.0, 65.0 / 255.0, 1.0],
        "L 0x41",
    );
    near(
        read([0, 0, 0x01, 0]),
        [0.0, 0.0, 1.0 / 255.0, 1.0],
        "L 0x01",
    );
}

/// OF-T8 beyond `ati_formats_with_caps` (OF-8, NEEDS-SOURCE, retained; OF-2b's refusals come
/// first): every usage subset for ATI1N and ATI2N with VMMATE_D3D9_CAPS.
#[test]
fn of_t8_ati_usages() {
    let on = Ext::ati(true);
    for fmt in [f::ATI1, f::ATI2] {
        for u in usages() {
            for t in [SURFACE, VOLUME, TEXTURE, VOLUMETEXTURE, CUBETEXTURE] {
                let volume = matches!(t, VOLUME | VOLUMETEXTURE);
                let want = if volume || u & (RT | DS | SR | SW | VT) != 0 {
                    NA
                } else if u & AG != 0 {
                    if u & DY != 0 { NA } else { NOAUTOGEN }
                } else {
                    OK
                };
                assert_eq!(
                    check_device_format_ext(u, t, fmt, on),
                    refused(u, t, fmt).unwrap_or(want),
                    "{fmt:#x} {u:#x} {t}"
                );
            }
        }
    }
}

/// OF-T9 (OF-9), the parts decided here: which channels the device fills with 1, and what the
/// converted formats store (the luminance replication is NEEDS-SOURCE, retained).
#[test]
fn of_t9_missing_channels() {
    for fmt in [f::R16F, f::R32F] {
        assert_eq!(format::one_filled(fmt), 0b11, "green and blue");
    }
    for fmt in [f::G16R16, f::G16R16F, f::G32R32F] {
        assert_eq!(format::one_filled(fmt), 0b01, "blue");
    }
    for fmt in [f::A8R8G8B8, f::A16B16G16R16F, f::A8] {
        assert_eq!(format::one_filled(fmt), 0);
    }
    // stored as B, G, R, A
    let px = |fmt, src: &[u8]| {
        let info = format::info(fmt).unwrap();
        let mut out = [0u8; 4];
        format::convert(&info, src, 4, 1, 1, &mut out, None);
        out
    };
    assert_eq!(px(f::A8, &[0x80]), [0, 0, 0, 0x80]);
    assert_eq!(px(f::L8, &[0x80]), [0x80, 0x80, 0x80, 0xff]);
    assert_eq!(px(f::A8L8, &[0x40, 0x80]), [0x40, 0x40, 0x40, 0x80]);
    assert_eq!(px(f::A4L4, &[0x84]), [0x44, 0x44, 0x44, 0x88]);
    let info = format::info(f::L16).unwrap();
    let mut out = [0u8; 8];
    format::convert(&info, &[0x34, 0x12], 4, 1, 1, &mut out, None);
    assert_eq!(out, [0x34, 0x12, 0x34, 0x12, 0x34, 0x12, 0xff, 0xff]);
}

/// OF-T10 and OF-T11 (NEEDS-SOURCE, retained), the values behind the sampled colours: ATI2N's
/// view exchanges the executor's two BC5 channels and reads 1 for blue and alpha, ATI1N's is
/// the identity; INTZ alone replicates its depth into all four channels.
#[test]
fn of_t10_t11_views_and_replication() {
    use vmmate_gpucmd::cmd::swizzle::*;
    let on = Ext::ati(true);
    assert_eq!(
        format::info_ext(f::ATI2, on).unwrap().view_swizzle(),
        [GREEN, RED, ONE, ONE]
    );
    assert_eq!(
        format::info_ext(f::ATI1, on).unwrap().view_swizzle(),
        IDENTITY
    );
    assert_eq!(format::info(f::ATI2).unwrap().view_swizzle(), IDENTITY);
    assert!(format::replicates(f::INTZ));
    for fmt in [
        f::DF16,
        f::DF24,
        f::RESZ,
        f::D24S8,
        f::D16,
        f::A8R8G8B8,
        f::L8,
        0,
    ] {
        assert!(!format::replicates(fmt), "{fmt:#x}");
    }
    for fmt in [f::INTZ, f::DF24, f::DF16] {
        let info = format::info_ext(fmt, Ext::msaa(true)).unwrap();
        assert!(info.depth && info.view_swizzle() == IDENTITY);
        assert_eq!(info.stencil, fmt == f::INTZ);
    }
}

#[derive(Clone, Copy)]
struct Req {
    kind: Kind,
    format: u32,
    pool: u32,
    usage: u32,
    size: (u32, u32, u32),
    levels: u32,
    ex: bool,
}

fn req(kind: Kind, format: u32, pool: u32, usage: u32) -> Req {
    Req {
        kind,
        format,
        pool,
        usage,
        size: (16, 16, if kind == Kind::Volume { 16 } else { 1 }),
        levels: 1,
        ex: false,
    }
}

fn make_ext(r: Req, ext: Ext) -> Result<(), i32> {
    check_create_ext(
        &CreateDesc {
            kind: r.kind,
            format: r.format,
            pool: r.pool,
            usage: r.usage,
            width: r.size.0,
            height: r.size.1,
            depth: r.size.2,
            levels: r.levels,
            ex: r.ex,
        },
        ext,
    )
}

fn make(r: Req) -> Result<(), i32> {
    make_ext(r, Ext::default())
}

const KINDS: [Kind; 6] = [
    Kind::Texture,
    Kind::Cube,
    Kind::Volume,
    Kind::RenderTarget,
    Kind::DepthStencil,
    Kind::Offscreen,
];

/// OC-T1 (OC-1; the zero dimension NEEDS-SOURCE, retained).
#[test]
fn oc_t1_pools_sizes_and_unknown_formats() {
    use pool::*;
    for kind in KINDS {
        let fmt = if kind == Kind::DepthStencil {
            f::D24S8
        } else {
            f::A8R8G8B8
        };
        assert_eq!(make(req(kind, fmt, DEFAULT, 0)), C, "{kind:?}");
        for p in [4, 5, 0x7fff_ffff, u32::MAX] {
            assert_eq!(make(req(kind, fmt, p, 0)), IC, "{kind:?} pool {p}");
        }
        for size in [(0, 16, 1), (16, 0, 1), (0, 0, 1), (16, 16, 0)] {
            for p in [DEFAULT, SCRATCH] {
                let r = Req {
                    size,
                    ..req(kind, fmt, p, 0)
                };
                assert_eq!(make(r), IC, "{kind:?} {size:?} pool {p}");
            }
        }
        // sizes an application can pass do not overflow anything here
        let r = Req {
            size: (u32::MAX, u32::MAX, u32::MAX),
            levels: u32::MAX,
            ..req(kind, f::DXT1, SCRATCH, 0)
        };
        assert_eq!(make(r), IC, "{kind:?}: not whole blocks");
    }
    // OC-4a: the scratch pool creates the D3DFORMAT members in no row, and refuses the rest
    let members = |fmt| !matches!(fmt, f::UNKNOWN | f::INTZ | f::RESZ | 12345 | 0x1234_5678);
    for p in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
        for fmt in NO_ROW {
            for kind in [Kind::Texture, Kind::Cube, Kind::Volume, Kind::Offscreen] {
                let want = if p == SCRATCH && members(fmt) { C } else { IC };
                assert_eq!(
                    make(req(kind, fmt, p, 0)),
                    want,
                    "{kind:?} {fmt:#x} pool {p}"
                );
            }
        }
    }
}

/// OC-T2 (OC-2).
#[test]
fn oc_t2_managed_pool() {
    use pool::*;
    assert_eq!(make(req(Kind::Offscreen, f::A8R8G8B8, MANAGED, 0)), IC);
    for kind in [Kind::Texture, Kind::Cube, Kind::Volume] {
        let r = req(kind, f::A8R8G8B8, MANAGED, 0);
        assert_eq!(make(r), C, "{kind:?}");
        assert_eq!(make(Req { ex: true, ..r }), IC, "{kind:?} on Direct3D 9Ex");
    }
}

/// OC-T3 (OC-3; scratch with D3DUSAGE_AUTOGENMIPMAP refused since Windows run 10).
#[test]
fn oc_t3_texture_usages() {
    use pool::*;
    let tex = |p, u| req(Kind::Texture, f::A8R8G8B8, p, u);
    assert_eq!(make(tex(MANAGED, usage::WRITEONLY)), IC);
    assert_eq!(make(tex(SYSTEMMEM, AG)), IC);
    for (levels, want) in [(0, C), (1, C), (2, IC), (5, IC)] {
        let r = Req {
            levels,
            ..tex(MANAGED, AG)
        };
        assert_eq!(make(r), want, "levels {levels}");
    }
    assert_eq!(make(req(Kind::Volume, f::A8R8G8B8, MANAGED, AG)), IC);
    assert_eq!(make(tex(SCRATCH, AG)), IC);
    assert_eq!(make(req(Kind::Cube, f::A8R8G8B8, SCRATCH, AG)), IC);
    assert_eq!(make(tex(SCRATCH, DY)), IC);
    assert_eq!(make(tex(MANAGED, DY)), IC);
    assert_eq!(make(tex(SYSTEMMEM, DY)), C);
    assert_eq!(make(tex(DEFAULT, DY)), C);
    assert_eq!(make(tex(DEFAULT, DY | RT)), IC);
    assert_eq!(make(req(Kind::Volume, f::A8R8G8B8, DEFAULT, RT)), IC);
    assert_eq!(make(req(Kind::Volume, f::D24S8, DEFAULT, DS)), IC);
    assert_eq!(make(tex(MANAGED, RT)), IC);
    assert_eq!(make(tex(SYSTEMMEM, RT)), IC);
    assert_eq!(make(tex(SCRATCH, RT)), IC);
    assert_eq!(make(req(Kind::Texture, f::D24S8, SYSTEMMEM, DS)), IC);
    assert_eq!(make(tex(DEFAULT, RT | DS)), IC);
    assert_eq!(make(req(Kind::Texture, f::D24S8, DEFAULT, RT | DS)), IC);
    assert_eq!(make(req(Kind::Texture, f::D24S8, DEFAULT, DS | AG)), C);
    assert_eq!(make(tex(DEFAULT, RT)), C);
    for kind in [Kind::Texture, Kind::Cube] {
        assert_eq!(make(req(kind, f::A8R8G8B8, DEFAULT, RT)), C);
        assert_eq!(make(req(kind, f::D24S8, DEFAULT, DS)), C);
    }
}

/// OC-T4 (OC-4, OC-4a, OC-4b, with OC-4d's scratch refusals; the managed and system-memory
/// pools and the NULL cells NEEDS-SOURCE, retained).
#[test]
fn oc_t4_formats_and_pools() {
    use pool::*;
    assert_eq!(make(req(Kind::Offscreen, f::YUY2, DEFAULT, 0)), IC);
    assert_eq!(make(req(Kind::Offscreen, f::YUY2, SYSTEMMEM, 0)), IC);
    assert_eq!(make(req(Kind::Offscreen, f::YUY2, SCRATCH, 0)), C);
    assert_eq!(make(req(Kind::Texture, f::YUY2, MANAGED, 0)), IC);
    assert_eq!(make(req(Kind::Texture, f::YUY2, SCRATCH, 0)), C);
    assert_eq!(make(req(Kind::RenderTarget, f::D24S8, DEFAULT, 0)), IC);
    assert_eq!(make(req(Kind::DepthStencil, f::A8R8G8B8, DEFAULT, 0)), IC);
    assert_eq!(make(req(Kind::RenderTarget, f::L8, DEFAULT, 0)), IC);
    assert_eq!(make(req(Kind::Offscreen, f::D24S8, DEFAULT, 0)), C);
    // OC-4: in the three device-checked pools a creation follows CheckDeviceFormat for the
    // bind usage alone; scratch creates every row but the depth formats of row j (OC-4d)
    for (_, formats) in TABLE {
        for &fmt in formats {
            let info = format::info(fmt).unwrap();
            let ati = matches!(fmt, f::ATI1 | f::ATI2);
            for (kind, bind) in [
                (Kind::Texture, 0),
                (Kind::Texture, RT),
                (Kind::Texture, DS),
                (Kind::Cube, 0),
                (Kind::Cube, RT),
                (Kind::Volume, 0),
                (Kind::RenderTarget, 0),
                (Kind::DepthStencil, 0),
                (Kind::Offscreen, 0),
            ] {
                let asked = match kind {
                    Kind::RenderTarget => RT,
                    Kind::DepthStencil => DS,
                    _ => bind,
                };
                let t = match kind {
                    Kind::Texture => TEXTURE,
                    Kind::Cube => CUBETEXTURE,
                    Kind::Volume => VOLUMETEXTURE,
                    _ => SURFACE,
                };
                let offered = check_device_format(asked, t, fmt).is_ok();
                let pools: &[u32] = match kind {
                    Kind::RenderTarget | Kind::DepthStencil => &[DEFAULT],
                    Kind::Offscreen => &[DEFAULT, SYSTEMMEM, SCRATCH],
                    _ => &[DEFAULT, MANAGED, SYSTEMMEM, SCRATCH],
                };
                let row_j = info.depth && !matches!(fmt, f::D16_LOCKABLE | f::D32F_LOCKABLE);
                for &p in pools {
                    let want = if bind != 0 && p != DEFAULT {
                        IC // OC-3: a bind usage only in the default pool
                    } else if p == SCRATCH {
                        if ati || row_j { IC } else { C } // AT-3, OC-4d
                    } else if offered {
                        C
                    } else {
                        IC
                    };
                    assert_eq!(
                        make(req(kind, fmt, p, bind)),
                        want,
                        "{kind:?} {fmt:#x} pool {p} usage {bind:#x}"
                    );
                }
            }
        }
    }
    // OC-4a: scratch creates the D3DFORMAT members table O-1 lacks, as a texture and an
    // offscreen plain surface, and refuses an unknown FOURCC and a value that is no format
    for fmt in [61, 67, 117, 118, 85] {
        for kind in [Kind::Offscreen, Kind::Texture] {
            assert_eq!(make(req(kind, fmt, SCRATCH, 0)), C, "{kind:?} {fmt:#x}");
            for p in [DEFAULT, MANAGED, SYSTEMMEM] {
                assert_eq!(make(req(kind, fmt, p, 0)), IC, "{kind:?} {fmt:#x} {p}");
            }
        }
    }
    for fmt in [f::fourcc(b"ABCD"), 200] {
        for kind in [Kind::Offscreen, Kind::Texture] {
            assert_eq!(make(req(kind, fmt, SCRATCH, 0)), IC, "{kind:?} {fmt:#x}");
        }
    }
    // X8L8V8U8 in scratch without VMMATE_D3D9_COMPAT, and with it
    for ext in [Ext::default(), Ext::compat(true)] {
        assert_eq!(
            make_ext(req(Kind::Texture, f::X8L8V8U8, SCRATCH, 0), ext),
            C
        );
    }
    // OC-4a: the buffer formats but BINARYBUFFER (OC-T4e) and A2B10G10R10_XR_BIAS are refused
    for fmt in [f::VERTEXDATA, f::INDEX16, f::INDEX32, 119] {
        assert_eq!(make(req(Kind::Texture, fmt, SCRATCH, 0)), IC, "{fmt}");
    }
    // OC-4b: the NULL format
    assert_eq!(make(req(Kind::RenderTarget, f::NULL, DEFAULT, 0)), C);
    assert_eq!(make(req(Kind::Texture, f::NULL, DEFAULT, RT)), C);
    assert_eq!(make(req(Kind::Texture, f::NULL, DEFAULT, 0)), IC);
    assert_eq!(make(req(Kind::Cube, f::NULL, DEFAULT, RT)), IC);
    assert_eq!(make(req(Kind::Volume, f::NULL, DEFAULT, 0)), IC);
    assert_eq!(make(req(Kind::Offscreen, f::NULL, DEFAULT, 0)), IC);
    assert_eq!(make(req(Kind::DepthStencil, f::NULL, DEFAULT, 0)), IC);
    for kind in [Kind::Texture, Kind::Cube, Kind::Volume, Kind::Offscreen] {
        for u in [0, RT] {
            assert_eq!(make(req(kind, f::NULL, SCRATCH, u)), IC, "{kind:?} {u}");
        }
    }
    // OC-4b: RESZ is never created; OC-T4's INTZ, DF24 and DF16 cells (OC-4c)
    let on = Ext::msaa(true);
    for kind in KINDS {
        for p in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
            for u in [0, RT, DS] {
                assert_eq!(make_ext(req(kind, f::RESZ, p, u), on), IC);
            }
        }
    }
    for fmt in [f::INTZ, f::DF24, f::DF16] {
        let tex = |p, u| req(Kind::Texture, fmt, p, u);
        assert_eq!(make_ext(tex(DEFAULT, DS), on), C);
        assert_eq!(make_ext(tex(SCRATCH, 0), on), IC);
        assert_eq!(make_ext(tex(SYSTEMMEM, 0), on), IC);
        assert_eq!(make_ext(tex(MANAGED, 0), on), IC);
        assert_eq!(make_ext(tex(DEFAULT, 0), on), IC);
        assert_eq!(make_ext(tex(DEFAULT, RT), on), IC);
        assert_eq!(make_ext(tex(MANAGED, DS), on), IC);
        assert_eq!(make_ext(tex(DEFAULT, DS | DY), on), IC);
        assert_eq!(make_ext(req(Kind::Cube, fmt, DEFAULT, DS), on), IC);
        assert_eq!(make_ext(req(Kind::DepthStencil, fmt, DEFAULT, 0), on), IC);
        assert_eq!(make_ext(req(Kind::Offscreen, fmt, DEFAULT, 0), on), IC);
        for p in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
            for u in [0, DS] {
                assert_eq!(make(tex(p, u)), IC, "without the switch: {fmt:#x} {p} {u}");
            }
        }
    }
}

/// OC-T4c (OC-4c, Windows run 10): with VMMATE_D3D9_MSAA, INTZ, DF24 and DF16 are created in
/// exactly one request, a texture with D3DUSAGE_DEPTHSTENCIL alone in the default pool;
/// every other usage, pool and kind is refused, and without the switch every one is.
#[test]
fn oc_t4c_intz_df24_df16() {
    use pool::*;
    let on = Ext::msaa(true);
    let pools = [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH];
    let usages = [
        0,
        DS,
        RT,
        DY,
        DS | DY,
        DS | RT,
        DS | AG,
        DS | usage::WRITEONLY,
    ];
    for fmt in [f::INTZ, f::DF24, f::DF16] {
        // the case list of OC-T4c
        assert_eq!(make_ext(req(Kind::Texture, fmt, DEFAULT, DS), on), C);
        for p in pools {
            assert_eq!(make_ext(req(Kind::Texture, fmt, p, 0), on), IC, "{p}");
        }
        assert_eq!(make_ext(req(Kind::Texture, fmt, SYSTEMMEM, DY), on), IC);
        assert_eq!(make_ext(req(Kind::Cube, fmt, SYSTEMMEM, 0), on), IC);
        assert_eq!(make_ext(req(Kind::Cube, fmt, SCRATCH, 0), on), IC);
        assert_eq!(make_ext(req(Kind::Cube, fmt, DEFAULT, DS), on), IC);
        assert_eq!(make_ext(req(Kind::Volume, fmt, SYSTEMMEM, 0), on), IC);
        assert_eq!(make_ext(req(Kind::Volume, fmt, SCRATCH, 0), on), IC);
        for p in [DEFAULT, SYSTEMMEM, SCRATCH] {
            assert_eq!(make_ext(req(Kind::Offscreen, fmt, p, 0), on), IC, "{p}");
        }
        assert_eq!(make_ext(req(Kind::RenderTarget, fmt, DEFAULT, 0), on), IC);
        assert_eq!(make_ext(req(Kind::DepthStencil, fmt, DEFAULT, 0), on), IC);
        // and every other cell: one request is created, with and without Direct3D 9Ex
        for ex in [false, true] {
            for kind in KINDS {
                for p in pools {
                    for u in usages {
                        let one = kind == Kind::Texture && p == DEFAULT && u == DS;
                        let r = Req {
                            ex,
                            ..req(kind, fmt, p, u)
                        };
                        let at = format!("{kind:?} {fmt:#x} pool {p} usage {u:#x} ex {ex}");
                        assert_eq!(make_ext(r, on), if one { C } else { IC }, "{at}");
                        assert_eq!(make(r), IC, "without the switch: {at}");
                    }
                }
            }
        }
    }
}

/// OC-T5b beyond `ati_formats_with_caps` (OC-5b, NEEDS-SOURCE, retained): sizes below 4.
#[test]
fn oc_t5b_small_ati_sizes() {
    use pool::*;
    let on = Ext::ati(true);
    for fmt in [f::ATI1, f::ATI2] {
        for size in [(1, 1, 1), (2, 2, 1), (3, 1, 1), (1, 3, 1)] {
            for p in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH] {
                let r = Req {
                    size,
                    ..req(Kind::Texture, fmt, p, 0)
                };
                assert_eq!(make_ext(r, on), C, "{fmt:#x} {size:?} pool {p}");
            }
        }
    }
}

/// OC-T9 beyond `shared_handles` (OC-9 as amended with Windows run 10): every pool value,
/// level count and handle state; without Direct3D 9Ex nothing passes, a buffer never passes,
/// and the order against OC-8's pool refusal.
#[test]
fn oc_t9_shared_handle_cases() {
    use pool::*;
    let kinds = [
        Shared::Texture,
        Shared::Cube,
        Shared::Volume,
        Shared::Offscreen,
        Shared::Target,
    ];
    for set in [false, true] {
        for p in [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH, 4, u32::MAX] {
            for levels in [0, 1, 2] {
                for t in kinds {
                    assert_eq!(check_shared(t, p, levels, set, false), IC, "{t:?} {p}");
                }
                for ex in [false, true] {
                    let pool_refused = p >= SCRATCH || (ex && p == MANAGED);
                    assert_eq!(
                        check_shared(Shared::Buffer, p, levels, set, ex),
                        if pool_refused {
                            IC
                        } else {
                            Err(D3DERR_NOTAVAILABLE)
                        },
                        "buffer pool {p} ex {ex}"
                    );
                    // the buffer's own pool checks agree on what OC-8 refuses
                    assert_eq!(check_buffer(p, 0, ex).is_err(), pool_refused, "{p} {ex}");
                }
            }
        }
    }
    // Direct3D 9Ex: the default pool passes whatever the handle; render targets and depth
    // buffers take no pool and always pass
    for set in [false, true] {
        for t in kinds {
            assert_eq!(check_shared(t, DEFAULT, 1, set, true), C, "{t:?}");
        }
        assert_eq!(check_shared(Shared::Target, SCRATCH, 1, set, true), C);
        for p in [MANAGED, SCRATCH, 4, u32::MAX] {
            for t in [
                Shared::Texture,
                Shared::Cube,
                Shared::Volume,
                Shared::Offscreen,
            ] {
                assert_eq!(check_shared(t, p, 1, set, true), IC, "{t:?} {p}");
            }
        }
        for t in [Shared::Cube, Shared::Volume] {
            assert_eq!(check_shared(t, SYSTEMMEM, 1, set, true), IC);
        }
    }
    // system memory: application memory only (a handle that points at it), one level
    for levels in [0, 1, 2] {
        assert_eq!(
            check_shared(Shared::Texture, SYSTEMMEM, levels, true, true),
            if levels == 1 { C } else { IC }
        );
        assert_eq!(
            check_shared(Shared::Texture, SYSTEMMEM, levels, false, true),
            IC
        );
        assert_eq!(
            check_shared(Shared::Offscreen, SYSTEMMEM, levels, true, true),
            C
        );
        assert_eq!(
            check_shared(Shared::Offscreen, SYSTEMMEM, levels, false, true),
            IC
        );
    }
}

/// OS-T1 (OS-1, OP to OP as amended with Windows run 10): the 25 kind pairs with both pools
/// default, as copies and as stretches, and every pool pair.
#[test]
fn os_t1_stretch_kinds() {
    use StretchEnd as E;
    use pool::*;
    let kinds = [
        E::Texture,
        E::RenderTarget,
        E::Offscreen,
        E::DepthStencil,
        E::DepthTexture,
    ];
    // rows: source T, RT, OP, DS, DT; columns: destination T, RT, OP, DS, DT
    let yes = [
        [false, true, false, false, false],
        [false, true, false, false, false],
        [false, true, true, false, false],
        [false, false, false, true, false],
        [false, false, false, false, false],
    ];
    let pools = [DEFAULT, MANAGED, SYSTEMMEM, SCRATCH];
    for (i, s) in kinds.into_iter().enumerate() {
        for (j, d) in kinds.into_iter().enumerate() {
            for sp in pools {
                for dp in pools {
                    for stretching in [false, true] {
                        let op_op = s == E::Offscreen && d == E::Offscreen;
                        let want =
                            yes[i][j] && sp == DEFAULT && dp == DEFAULT && !(op_op && stretching);
                        let at = format!("{s:?} pool {sp} to {d:?} pool {dp} {stretching}");
                        assert_eq!(
                            check_stretch(s, sp, d, dp, true, stretching).is_ok(),
                            want,
                            "{at}"
                        );
                        assert_eq!(
                            check_stretch(s, sp, d, dp, true, stretching).err(),
                            (!want).then_some(D3DERR_INVALIDCALL)
                        );
                    }
                }
            }
            // a device without D3DDEVCAPS2_CAN_STRETCHRECT_FROM_TEXTURES: "no" for the T row
            let want = yes[i][j] && s != E::Texture;
            assert_eq!(
                check_stretch(s, DEFAULT, d, DEFAULT, false, false).is_ok(),
                want,
                "{s:?} to {d:?} without the caps bit"
            );
        }
    }
}

/// OS-T5 (OS-5 as amended with Windows runs 10 and 17; the source and target sets
/// NEEDS-SOURCE, retained; the device types 0 and 5 are OS-T5a's).
#[test]
fn os_t5_format_conversion() {
    let hal = devtype::HAL;
    let ok = |s, d| check_format_conversion(0, hal, s, d) == Ok(());
    let na = |s, d| check_format_conversion(0, hal, s, d) == Err(D3DERR_NOTAVAILABLE);
    let ic = |s, d| check_format_conversion(0, hal, s, d) == Err(D3DERR_INVALIDCALL);
    for same in [f::L8, f::DXT1, f::YUY2, f::D24S8, 200, f::NULL, 0xffff_ffff] {
        assert!(ok(same, same), "{same:#x}");
    }
    assert!(ic(f::UNKNOWN, f::UNKNOWN));
    assert!(ic(f::UNKNOWN, f::X8R8G8B8));
    assert!(ic(f::X8R8G8B8, f::UNKNOWN));
    // adapter 1 for every pair; the software device type where HAL answers D3D_OK
    for (s, d) in [
        (f::X8R8G8B8, f::A8R8G8B8),
        (f::L8, f::L8),
        (f::YUY2, f::X8R8G8B8),
        (f::UNKNOWN, f::UNKNOWN),
    ] {
        for (adapter, t) in [(1, hal), (2, hal), (u32::MAX, hal), (1, devtype::SW)] {
            assert_eq!(
                check_format_conversion(adapter, t, s, d),
                Err(D3DERR_INVALIDCALL),
                "{adapter} {t} {s:#x} {d:#x}"
            );
        }
    }
    for (s, d) in [
        (f::X8R8G8B8, f::A8R8G8B8),
        (f::L8, f::L8),
        (f::R5G6B5, f::X8R8G8B8),
    ] {
        assert_eq!(
            check_format_conversion(0, devtype::SW, s, d),
            Err(D3DERR_NOTAVAILABLE)
        );
        for t in [2, 4] {
            assert_eq!(check_format_conversion(0, t, s, d), Ok(()), "type {t}");
        }
        for t in [0, 5] {
            assert_eq!(
                check_format_conversion(0, t, s, d),
                Err(D3DERR_INVALIDDEVICE),
                "type {t}"
            );
        }
    }
    assert_eq!(
        check_format_conversion(0, devtype::SW, f::UNKNOWN, f::X8R8G8B8),
        Err(D3DERR_INVALIDCALL)
    );
    assert_eq!(
        check_format_conversion(0, devtype::SW, f::YUY2, f::X8R8G8B8),
        Err(D3DERR_NOTAVAILABLE)
    );
    for (s, d) in [
        (f::X8R8G8B8, f::A8R8G8B8),
        (f::A8R8G8B8, f::X8R8G8B8),
        (f::R5G6B5, f::X8R8G8B8),
        (f::L8, f::X8R8G8B8),
        (f::NULL, f::X8R8G8B8),
    ] {
        assert!(ok(s, d), "{s:#x} to {d:#x}");
    }
    for (s, d) in [
        (f::R32F, f::R16F),
        (f::X8R8G8B8, f::L8),
        (f::A8, f::L8),
        (f::A8L8, f::L8),
        (f::L16, f::L8),
        (f::L8, f::A8),
        (f::L8, f::L16),
        (f::L8, f::A8L8),
        (f::X8R8G8B8, f::A8B8G8R8),
        (f::YUY2, f::X8R8G8B8),
        (f::D24S8, f::X8R8G8B8),
        (f::ATI2, f::X8R8G8B8),
        (f::X8L8V8U8, f::X8R8G8B8),
        (f::INTZ, f::X8R8G8B8),
    ] {
        assert!(na(s, d), "{s:#x} to {d:#x}");
    }
    // every source of rows a to i converts to exactly the six display targets
    let targets = [
        f::A8R8G8B8,
        f::X8R8G8B8,
        f::R5G6B5,
        f::X1R5G5B5,
        f::A1R5G5B5,
        f::A2R10G10B10,
    ];
    for (class, formats) in TABLE {
        let source = !matches!(class, Class::J | Class::K | Class::L);
        for &s in formats {
            for (_, all) in TABLE {
                for &d in all.iter().filter(|&&d| d != s) {
                    assert_eq!(ok(s, d), source && targets.contains(&d), "{s:#x} to {d:#x}");
                }
            }
        }
    }
}

/// Table O-2 (bytes per texel; D15S1's 4 is NEEDS-SOURCE, retained) and OM-T1 (OM-1; the
/// rounding to 4 is NEEDS-SOURCE, retained).
#[test]
fn om_t1_pitches_and_table_o2() {
    let rows: [(u32, &[u32]); 6] = [
        (1, &[f::R3G3B2, f::A8, f::L8, f::A4L4, f::P8]),
        (
            2,
            &[
                f::R5G6B5,
                f::X1R5G5B5,
                f::A1R5G5B5,
                f::A4R4G4B4,
                f::X4R4G4B4,
                f::A8R3G3B2,
                f::A8L8,
                f::A8P8,
                f::L16,
                f::V8U8,
                f::R16F,
                f::D16,
                f::D16_LOCKABLE,
            ],
        ),
        (3, &[f::R8G8B8]),
        (
            4,
            &[
                f::A8R8G8B8,
                f::X8R8G8B8,
                f::A8B8G8R8,
                f::X8B8G8R8,
                f::A2B10G10R10,
                f::A2R10G10B10,
                f::G16R16,
                f::Q8W8V8U8,
                f::X8L8V8U8,
                f::G16R16F,
                f::R32F,
                f::D32,
                f::D32F_LOCKABLE,
                f::D24X8,
                f::D24S8,
                f::D24FS8,
                f::D24X4S4,
                f::D15S1,
            ],
        ),
        (8, &[f::A16B16G16R16, f::A16B16G16R16F, f::G32R32F]),
        (16, &[f::A32B32G32R32F]),
    ];
    let mut seen = 0;
    for (bytes, formats) in rows {
        for &fmt in formats {
            let info = format::info_ext(fmt, Ext::compat(true)).unwrap();
            assert_eq!(info.block_bytes, bytes, "{fmt:#x}");
            assert_eq!((info.block_w, info.block_h), (1, 1), "{fmt:#x}");
            for w in [1u32, 2, 3, 5, 13, 64, 4097] {
                let row = w * bytes;
                assert_eq!(info.row_bytes(w), row, "{fmt:#x} {w}");
                assert_eq!(info.pitch(w), row.div_ceil(4) * 4, "{fmt:#x} {w}");
                assert_eq!(info.rows(7), 7);
                assert_eq!(info.surface_bytes(w, 7), (row.div_ceil(4) * 4 * 7) as usize);
            }
            seen += 1;
        }
    }
    // every non-block row of table O-1 is in table O-2 (plus X8L8V8U8)
    let plain = TABLE
        .iter()
        .filter(|(c, _)| !matches!(c, Class::I | Class::L))
        .map(|(_, r)| r.len())
        .sum::<usize>();
    assert_eq!(seen, plain + 1);
    let pitch = |fmt, w| format::info(fmt).unwrap().pitch(w);
    assert_eq!(pitch(f::X8R8G8B8, 13), 52);
    assert_eq!(pitch(f::DXT1, 13), 32);
    assert_eq!(format::info(f::DXT1).unwrap().rows(7), 2);
    assert_eq!(pitch(f::DXT5, 4), 16);
    assert_eq!(pitch(f::R5G6B5, 3), 8);
    assert_eq!(pitch(f::R5G6B5, 5), 12);
    assert_eq!(pitch(f::L8, 1), 4);
    assert_eq!(pitch(f::R8G8B8, 13), 40);
    assert_eq!(pitch(f::YUY2, 5), 12);
    assert_eq!(pitch(f::UYVY, 5), 12);
    assert_eq!(pitch(f::A8R8G8B8, 64), 256);
    assert_eq!(pitch(f::DXT1, 64), 128);
    assert_eq!(pitch(f::DXT1, 128), 256);
    assert_eq!(pitch(f::DXT1, 2), 8);
    for (fmt, want) in [
        (f::L8, 4),
        (f::R5G6B5, 4),
        (f::R8G8B8, 4),
        (f::A8R8G8B8, 4),
        (f::A16B16G16R16, 8),
        (f::A32B32G32R32F, 16),
        (f::D15S1, 4),
    ] {
        assert_eq!(pitch(fmt, 1), want, "{fmt:#x}");
    }
    for fmt in [f::DXT2, f::DXT3, f::DXT4, f::DXT5] {
        assert_eq!((pitch(fmt, 16), pitch(fmt, 13)), (64, 64), "{fmt:#x}");
    }
    // a 16 x 16 x 16 A8R8G8B8 volume: row 64, slice 1024
    let a = format::info(f::A8R8G8B8).unwrap();
    assert_eq!((a.pitch(16), a.surface_bytes(16, 16)), (64, 1024));
}

/// OM-T1a (OM-1a): the pitches of the scratch pool's formats outside table O-1, at the widths
/// of OM-1's record (1, 2, 3, 4, 5, 8, 12, 13, 16).
#[test]
fn om_t1a_scratch_format_pitches() {
    let widths = [1, 2, 3, 4, 5, 8, 12, 13, 16];
    let rows: [(u32, [u32; 9]); 12] = [
        (61, [4, 4, 8, 8, 12, 16, 24, 28, 32]),
        (117, [4, 4, 8, 8, 12, 16, 24, 28, 32]),
        (f::fourcc(b"GRGB"), [4, 4, 8, 8, 12, 16, 24, 28, 32]),
        (f::fourcc(b"RGBG"), [4, 4, 8, 8, 12, 16, 24, 28, 32]),
        (67, [4, 8, 12, 16, 20, 32, 48, 52, 64]),
        (f::V16U16, [4, 8, 12, 16, 20, 32, 48, 52, 64]),
        (f::X8L8V8U8, [4, 8, 12, 16, 20, 32, 48, 52, 64]),
        (84, [4, 8, 12, 16, 20, 32, 48, 52, 64]),
        (f::Q16W16V16U16, [8, 16, 24, 32, 40, 64, 96, 104, 128]),
        (f::fourcc(b"MET1"), [8, 16, 24, 32, 40, 64, 96, 104, 128]),
        (85, [4, 4, 4, 4, 8, 8, 12, 16, 16]),
        (118, [4; 9]),
    ];
    for (fmt, pitches) in rows {
        let info = format::info(fmt).unwrap();
        for (w, want) in widths.into_iter().zip(pitches) {
            assert_eq!(info.pitch(w), want, "{fmt:#x} width {w}");
            assert_eq!(info.lock_pitch(w), want, "{fmt:#x} width {w}");
        }
        assert_eq!(
            make(req(Kind::Texture, fmt, pool::SCRATCH, 0)),
            C,
            "{fmt:#x}"
        );
    }
    // OM-T1a's named cases
    let pitch = |fmt, w| format::info(fmt).unwrap().pitch(w);
    assert_eq!((pitch(61, 3), pitch(61, 13)), (8, 28));
    assert_eq!(pitch(67, 13), 52);
    let multi2 = f::fourcc(b"MET1");
    assert_eq!((pitch(multi2, 1), pitch(multi2, 13)), (8, 104));
    assert_eq!(pitch(85, 5), 8);
    assert_eq!((pitch(118, 1), pitch(118, 16)), (4, 4));
}

/// The level sizes of one face, as the device lays its copy out.
fn chain(fmt: u32, w: u32, h: u32, levels: u32) -> Vec<usize> {
    let info = format::info(fmt).unwrap();
    (0..levels)
        .map(|l| info.level_bytes((w >> l).max(1), (h >> l).max(1)))
        .collect()
}

/// OM-T2 and OM-T3 (OM-2, OM-3, NEEDS-SOURCE, retained), on the store the device's locks
/// point into: levels in order with no gap, faces on 16-byte boundaries.
#[test]
fn om_t2_t3_level_and_face_offsets() {
    let offsets = |sizes: Vec<usize>, levels: usize| {
        let s = CpuStore::new(sizes, levels);
        (0..s.len())
            .map(|i| s.offset(i).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(offsets(chain(f::A8R8G8B8, 8, 8, 4), 4), [0, 256, 320, 336]);
    assert_eq!(offsets(chain(f::L8, 4, 4, 3), 3), [0, 16, 24]);
    assert_eq!(
        offsets(chain(f::DXT1, 64, 64, 7), 7),
        [0, 2048, 2560, 2688, 2720, 2728, 2736]
    );
    // a cube texture of edge 4 in L8 with 3 levels: a face holds 28 bytes and starts at 32 f
    let face = chain(f::L8, 4, 4, 3);
    assert_eq!(face, [16, 8, 4]);
    let cube = offsets(face.repeat(6), 3);
    for (i, o) in cube.into_iter().enumerate() {
        assert_eq!(o, 32 * (i / 3) + [0, 16, 24][i % 3], "subresource {i}");
    }
    // a face of two levels of 12 and 4 bytes: the second face starts at 16
    assert_eq!(offsets(vec![12, 4, 12, 4], 2), [0, 12, 16, 28]);
    // the pointers do not move between two accesses of a store that is kept
    let mut s = CpuStore::new(chain(f::A8R8G8B8, 8, 8, 4), 4);
    let first: Vec<usize> = (0..4)
        .map(|i| s.get_mut(i).unwrap().0.as_ptr() as usize)
        .collect();
    let again: Vec<usize> = (0..4)
        .map(|i| s.get_mut(i).unwrap().0.as_ptr() as usize)
        .collect();
    assert_eq!(first, again);
    assert_eq!(
        first.iter().map(|p| p - first[0]).collect::<Vec<_>>(),
        [0, 256, 320, 336]
    );
    // OM-5: a level never written reads as zeros
    assert!(s.get(3).unwrap().iter().all(|&b| b == 0));
}

/// OC-T5's levels (OC-5): only level 0 is checked for whole blocks, and a block format's
/// lower levels keep one block.
#[test]
fn oc_5_lower_levels_are_not_checked() {
    let r = Req {
        size: (64, 64, 1),
        levels: 7,
        ..req(Kind::Texture, f::DXT1, pool::MANAGED, 0)
    };
    assert_eq!(make(r), C);
    assert_eq!(chain(f::DXT1, 64, 64, 7)[5..], [8, 8]);
    let conv = format::decoded_dxt(f::DXT1).unwrap();
    assert_eq!(conv.conv, Conv::Dxt1);
}

/// OF-T2c (OF-2b (4), (4a), (5c) and (5d); amended 13 Nov 2026, LIC-O-5, and with Windows run
/// 20): DEPTHSTENCIL with five of the 48 members is refused on the three non-volume types;
/// VERTEXDATA, INDEX16, INDEX32 and A2B10G10R10_XR_BIAS get the answer of a value that is no
/// format with every usage and on every type (NA for DEPTHSTENCIL on the three non-volume types,
/// (2)'s IC on a volume texture and (1)'s IC with AUTOGENMIPMAP); UNKNOWN is refused with every
/// usage on every type, and BINARYBUFFER with every usage on every type but SURFACE and on
/// SURFACE with every usage but 0, which is not offered.
#[test]
fn of_t2c_depth_stencil_with_the_members() {
    for fmt in [f::A1, f::MULTI2_ARGB8, f::CXV8U8, f::V16U16, f::G8R8_G8B8] {
        for t in [TEXTURE, CUBETEXTURE, SURFACE] {
            assert_eq!(check_device_format(DS, t, fmt), IC_CHECK, "{fmt:#x} {t}");
        }
    }
    let exts = [
        Ext::default(),
        Ext::compat(true),
        Ext::msaa(true),
        Ext::ati(true),
        Ext {
            ati: true,
            msaa: true,
            compat: true,
            native: true,
        },
    ];
    let more = [QF, PB, DM, SP, LB, WM, X4, 0x4, 0x8000_0000];
    for fmt in [
        f::VERTEXDATA,
        f::INDEX16,
        f::INDEX32,
        f::A2B10G10R10_XR_BIAS,
    ] {
        for t in [TEXTURE, CUBETEXTURE, SURFACE] {
            assert_eq!(check_device_format(DS, t, fmt), NA, "{fmt:#x} {t}");
        }
        assert_eq!(
            check_device_format(DS, VOLUMETEXTURE, fmt),
            IC_CHECK,
            "{fmt:#x}"
        );
        assert_eq!(
            check_device_format(DS | AG, TEXTURE, fmt),
            IC_CHECK,
            "{fmt:#x}"
        );
        for ext in exts {
            for u in usages().chain(more) {
                for t in 0..=8 {
                    assert_eq!(
                        check_device_format_ext(u, t, fmt, ext),
                        check_device_format_ext(u, t, 200, ext),
                        "{ext:?} {fmt:#x} {u:#x} {t}"
                    );
                }
            }
        }
    }
    for (u, t) in [
        (0, TEXTURE),
        (0, SURFACE),
        (DS, TEXTURE),
        (RT, CUBETEXTURE),
        (0, VOLUME),
    ] {
        assert_eq!(
            check_device_format(u, t, f::UNKNOWN),
            IC_CHECK,
            "UNKNOWN {u:#x} {t}"
        );
    }
    for (u, t) in [
        (DS, TEXTURE),
        (DS, SURFACE),
        (RT, SURFACE),
        (0, CUBETEXTURE),
        (0, VOLUMETEXTURE),
        (0, VOLUME),
    ] {
        assert_eq!(
            check_device_format(u, t, BB),
            IC_CHECK,
            "BINARYBUFFER {u:#x} {t}"
        );
    }
    assert_eq!(check_device_format(0, SURFACE, BB), NA);
    for ext in exts {
        for u in usages().chain(more) {
            for t in [SURFACE, VOLUME, TEXTURE, VOLUMETEXTURE, CUBETEXTURE] {
                assert_eq!(
                    check_device_format_ext(u, t, f::UNKNOWN, ext),
                    IC_CHECK,
                    "{ext:?} UNKNOWN {u:#x} {t}"
                );
                let want = if t == SURFACE && u == 0 { NA } else { IC_CHECK };
                assert_eq!(
                    check_device_format_ext(u, t, BB, ext),
                    want,
                    "{ext:?} BINARYBUFFER {u:#x} {t}"
                );
            }
        }
    }
}

/// OF-T2d (table O-1's notes with OF-2b (3) and (3b), amended 13 Nov 2026, LIC-O-6, and with
/// Windows run 20): RENDERTARGET with AUTOGENMIPMAP, QUERY_SRGBREAD or QUERY_FILTER on SURFACE is
/// answered as on TEXTURE; RENDERTARGET with QUERY_VERTEXTEXTURE on SURFACE is refused for every
/// format, with and without VMMATE_D3D9_COMPAT; AUTOGENMIPMAP alone, and with DEPTHSTENCIL, is
/// refused.
#[test]
fn of_t2d_autogen_with_render_target_on_surface() {
    let ra = RT | AG;
    for fmt in [f::A8R8G8B8, f::A16B16G16R16F] {
        assert_eq!(check_device_format(ra, SURFACE, fmt), OK, "{fmt:#x}");
    }
    for fmt in [f::R32F, f::R5G6B5, f::A2R10G10B10] {
        assert_eq!(check_device_format(ra, SURFACE, fmt), NOAUTOGEN, "{fmt:#x}");
    }
    for fmt in [f::L8, f::DXT1, f::D24S8] {
        assert_eq!(check_device_format(ra, SURFACE, fmt), NA, "{fmt:#x}");
    }
    for q in [SR, QF] {
        for (fmt, want) in [(f::A8R8G8B8, OK), (f::L8, NA), (f::D24S8, NA)] {
            assert_eq!(
                check_device_format(RT | q, SURFACE, fmt),
                check_device_format(RT | q, TEXTURE, fmt),
                "{q:#x} {fmt:#x}"
            );
            assert_eq!(
                check_device_format(RT | q, SURFACE, fmt),
                want,
                "{q:#x} {fmt:#x}"
            );
        }
    }
    for ext in [Ext::default(), Ext::compat(true)] {
        for fmt in [f::A8R8G8B8, f::D24S8, 200] {
            assert_eq!(
                check_device_format_ext(RT | VT, SURFACE, fmt, ext),
                IC_CHECK,
                "{ext:?} {fmt:#x}"
            );
        }
    }
    assert_eq!(check_device_format(AG, SURFACE, f::A8R8G8B8), IC_CHECK);
    assert_eq!(
        check_device_format(RT | DS | AG, SURFACE, f::A8R8G8B8),
        IC_CHECK
    );
}

/// OM-T1b (OM-1a, amended 13 Nov 2026, LIC-O-7; above 16 texels Windows run 20): A1's pitch is
/// ceil(W / 8) bytes rounded up to a multiple of 4, for a scratch texture and an offscreen plain
/// surface at each width. No case for rectangle locks.
#[test]
fn om_t1b_a1_pitches_above_16_texels() {
    let info = format::info(f::A1).unwrap();
    for (w, want) in [(17, 4), (32, 4), (33, 8), (64, 8), (2048, 256)] {
        assert_eq!(info.pitch(w), want, "width {w}");
        assert_eq!(info.lock_pitch(w), want, "width {w}");
        for kind in [Kind::Texture, Kind::Offscreen] {
            let r = Req {
                size: (w, 1, 1),
                ..req(kind, f::A1, pool::SCRATCH, 0)
            };
            assert_eq!(make(r), C, "{kind:?} width {w}");
        }
    }
}

/// OF-T2e (OF-2b (2a), (5c), table O-1's notes; Windows run 17): VOLUME answers as
/// VOLUMETEXTURE but for QUERY_VERTEXTEXTURE without RENDERTARGET; BINARYBUFFER on TEXTURE
/// with usage 0 is refused, on SURFACE not offered.
#[test]
fn of_t2e_volume_and_binarybuffer() {
    for ext in [Ext::default(), Ext::compat(true)] {
        assert_eq!(check_device_format_ext(0, VOLUME, f::A8R8G8B8, ext), OK);
        for (u, fmt) in [
            (RT, f::A8R8G8B8),
            (DS, f::D24S8),
            (AG, f::A8R8G8B8),
            (VT, f::A8R8G8B8),
        ] {
            assert_eq!(
                check_device_format_ext(u, VOLUME, fmt, ext),
                IC_CHECK,
                "{ext:?} {u:#x} {fmt:#x}"
            );
        }
        // the difference (2a) names is the only one between the two volume types
        for (_, formats) in TABLE {
            for &fmt in formats {
                for u in usages() {
                    let want = if u & VT != 0 && u & RT == 0 {
                        IC_CHECK
                    } else {
                        check_device_format_ext(u, VOLUMETEXTURE, fmt, ext)
                    };
                    assert_eq!(
                        check_device_format_ext(u, VOLUME, fmt, ext),
                        want,
                        "{ext:?} {fmt:#x} {u:#x}"
                    );
                }
            }
        }
    }
    assert_eq!(check_device_format(0, TEXTURE, BB), IC_CHECK);
    assert_eq!(check_device_format(0, SURFACE, BB), NA);
}

/// OF-T3a (OF-2a, OF-2b (3a), (5a), (5b); Windows run 17; QUERY_LEGACYBUMPMAP on the texture
/// types NEEDS-SOURCE, retained).
#[test]
fn of_t3a_dmap_and_the_named_bits() {
    assert_eq!(check_device_format(DM, TEXTURE, f::A8R8G8B8), OK);
    for t in [CUBETEXTURE, VOLUMETEXTURE, VOLUME] {
        assert_eq!(
            check_device_format(DM, t, f::A8R8G8B8),
            IC_CHECK,
            "type {t}"
        );
    }
    assert_eq!(check_device_format(SP, TEXTURE, f::A8R8G8B8), OK);
    assert_eq!(check_device_format(WM, VOLUMETEXTURE, f::L8), OK);
    assert_eq!(check_device_format(SP, SURFACE, f::A8R8G8B8), IC_CHECK);
    assert_eq!(check_device_format(WM, SURFACE, f::A8R8G8B8), IC_CHECK);
    assert_eq!(check_device_format(LB, SURFACE, f::V8U8), IC_CHECK);
    assert_eq!(check_device_format(X4, TEXTURE, f::A8R8G8B8), IC_CHECK);
    assert_eq!(check_device_format(LB, TEXTURE, f::A8R8G8B8), OK);
    // the refusals hold for a value that is no format, and 0x04000000 on every type, alone
    // and with RENDERTARGET
    for fmt in [f::A8R8G8B8, f::D24S8, 200, 0x1234_5678] {
        for t in [SURFACE, VOLUME, TEXTURE, VOLUMETEXTURE, CUBETEXTURE] {
            for u in [X4, RT | X4] {
                assert_eq!(
                    check_device_format(u, t, fmt),
                    IC_CHECK,
                    "{fmt:#x} {u:#x} {t}"
                );
            }
            if t != TEXTURE {
                assert_eq!(check_device_format(DM, t, fmt), IC_CHECK, "{fmt:#x} {t}");
            }
        }
        for u in [DM, SP, LB, WM] {
            assert_eq!(
                check_device_format(u, SURFACE, fmt),
                IC_CHECK,
                "{fmt:#x} {u:#x}"
            );
        }
    }
    // DMAP on TEXTURE gets the device's answer
    assert_eq!(check_device_format(DM, TEXTURE, 200), NA);
}

/// OF-T4a (OF-4, OF-2b (5a); Windows run 17): 0x04000000 with RENDERTARGET is refused before
/// the format is looked at, NULL included.
#[test]
fn of_t4a_null_with_the_bit_0x04000000() {
    assert_eq!(check_device_format(RT | X4, SURFACE, f::NULL), IC_CHECK);
    assert_eq!(check_device_format(RT | X4, SURFACE, f::A8R8G8B8), IC_CHECK);
    assert_eq!(check_device_format(RT, SURFACE, f::A8R8G8B8), OK);
}

/// OC-T4e (OC-4a; Windows run 17): the scratch pool's cube and volume textures in the twelve
/// formats outside table O-1, BINARYBUFFER, and the four members refused in every pool.
#[test]
fn oc_t4e_scratch_kinds_and_the_buffer_formats() {
    use pool::*;
    let twelve = [
        61,  // L6V5U5
        67,  // A2W10V10U10
        117, // CxV8U8
        f::fourcc(b"GRGB"),
        f::fourcc(b"RGBG"),
        f::fourcc(b"MET1"),
        118, // A1
        f::X8L8V8U8,
        84, // D32_LOCKABLE
        85, // S8_LOCKABLE
        f::V16U16,
        f::Q16W16V16U16,
    ];
    let cube = |fmt| req(Kind::Cube, fmt, SCRATCH, 0);
    let volume = |fmt| Req {
        size: (16, 16, 4),
        ..req(Kind::Volume, fmt, SCRATCH, 0)
    };
    for fmt in twelve {
        assert_eq!(make(cube(fmt)), C, "cube {fmt:#x}");
        assert_eq!(make(volume(fmt)), C, "volume {fmt:#x}");
    }
    assert_eq!(make(req(Kind::Texture, BB, SCRATCH, 0)), C);
    assert_eq!(make(cube(BB)), C);
    assert_eq!(make(volume(BB)), C);
    assert_eq!(make(req(Kind::Offscreen, BB, SCRATCH, 0)), IC);
    for p in [DEFAULT, MANAGED, SYSTEMMEM] {
        assert_eq!(make(req(Kind::Texture, BB, p, 0)), IC, "pool {p}");
    }
    for fmt in [
        f::VERTEXDATA,
        f::INDEX16,
        f::INDEX32,
        f::A2B10G10R10_XR_BIAS,
    ] {
        assert_eq!(make(req(Kind::Texture, fmt, SCRATCH, 0)), IC, "{fmt}");
        assert_eq!(make(cube(fmt)), IC, "cube {fmt}");
        assert_eq!(make(volume(fmt)), IC, "volume {fmt}");
        assert_eq!(make(req(Kind::Offscreen, fmt, SCRATCH, 0)), IC, "{fmt}");
    }
}

/// OM-T1c (OM-1a; Windows run 17, amended with Windows run 20): BINARYBUFFER has one byte per
/// texel, the pitch rounded up to 4, at the widths 1 to 16 that step L4 records.
#[test]
fn om_t1c_binarybuffer_pitch() {
    let info = format::info(BB).unwrap();
    for (w, want) in [
        (1, 4),
        (2, 4),
        (3, 4),
        (4, 4),
        (5, 8),
        (8, 8),
        (12, 12),
        (13, 16),
        (16, 16),
    ] {
        assert_eq!(
            (info.pitch(w), info.lock_pitch(w)),
            (want, want),
            "width {w}"
        );
        let r = Req {
            size: (w, 1, 1),
            ..req(Kind::Texture, BB, pool::SCRATCH, 0)
        };
        assert_eq!(make(r), C, "width {w}");
    }
}

/// OS-T5a (OS-5; Windows runs 17 and 20): the device types 0, 5 and 6 and up are no member of
/// D3DDEVTYPE; REF and NULLREF answer as HAL. The adapter is checked first.
#[test]
fn os_t5a_device_types() {
    for t in [0, 5, 6, 7, 0x7fff_ffff, 0x8000_0000] {
        assert_eq!(
            check_format_conversion(0, t, f::X8R8G8B8, f::A8R8G8B8),
            Err(D3DERR_INVALIDDEVICE),
            "type {t}"
        );
    }
    for t in [2, 4] {
        assert_eq!(
            check_format_conversion(0, t, f::X8R8G8B8, f::A8R8G8B8),
            Ok(()),
            "type {t}"
        );
    }
    for t in [0, 6, 0x8000_0000] {
        assert_eq!(
            check_format_conversion(1, t, f::X8R8G8B8, f::A8R8G8B8),
            Err(D3DERR_INVALIDCALL),
            "type {t}"
        );
    }
    assert_eq!(D3DERR_INVALIDDEVICE, 0x8876_086b_u32 as i32);
}

/// OF-T3b (OF-2a, OF-2b (5a); Windows run 20): a bit Microsoft's headers do not define is
/// refused on every resource type for every format, values that are no format included; the
/// defined bits no rule names change nothing.
#[test]
fn of_t3b_undefined_usage_bits() {
    assert_eq!(check_device_format(0x4, TEXTURE, f::A8R8G8B8), IC_CHECK);
    assert_eq!(
        check_device_format(0x40_0000, SURFACE, f::A8R8G8B8),
        IC_CHECK
    );
    assert_eq!(
        check_device_format(0x8000_0000, CUBETEXTURE, f::L8),
        IC_CHECK
    );
    assert_eq!(check_device_format(0x4, VOLUME, 200), IC_CHECK);
    assert_eq!(UNDEFINED.count_ones(), 9);
    let formats = [
        f::A8R8G8B8,
        f::L8,
        f::DXT1,
        f::D24S8,
        f::YUY2,
        f::NULL,
        f::UNKNOWN,
        BB,
        200,
        0x1234_5678,
    ];
    for bit in (0..32).map(|i| 1u32 << i).filter(|b| b & UNDEFINED != 0) {
        for ext in [Ext::default(), Ext::compat(true)] {
            for fmt in formats {
                for t in [SURFACE, VOLUME, TEXTURE, VOLUMETEXTURE, CUBETEXTURE] {
                    for u in [0, RT, DS, RT | QF] {
                        assert_eq!(
                            check_device_format_ext(u | bit, t, fmt, ext),
                            IC_CHECK,
                            "{ext:?} {fmt:#x} {u:#x} + {bit:#x} {t}"
                        );
                    }
                }
            }
        }
    }
    // WRITEONLY, DONOTCLIP, POINTS, RTPATCHES, NPATCHES, RESTRICTED_CONTENT,
    // RESTRICT_SHARED_RESOURCE_DRIVER, RESTRICT_SHARED_RESOURCE, NONSECURE and TEXTAPI
    let quiet = [
        0x8,
        0x20,
        0x40,
        0x80,
        0x100,
        0x800,
        0x1000,
        0x2000,
        0x80_0000,
        0x1000_0000,
    ];
    let all = quiet.iter().fold(0, |a, b| a | b);
    for fmt in TABLE
        .iter()
        .flat_map(|(_, r)| r.iter().copied())
        .chain(NO_ROW)
    {
        for u in usages() {
            for t in [SURFACE, VOLUME, TEXTURE, VOLUMETEXTURE, CUBETEXTURE] {
                let want = check_device_format(u, t, fmt);
                for extra in quiet.into_iter().chain([all]) {
                    assert_eq!(
                        check_device_format(u | extra, t, fmt),
                        want,
                        "{fmt:#x} usage {u:#x} + {extra:#x} type {t}"
                    );
                }
            }
        }
    }
}
