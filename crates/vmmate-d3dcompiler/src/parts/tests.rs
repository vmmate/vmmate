use super::*;
use crate::com::{D3DERR_INVALIDCALL, E_FAIL};

const PART: &[u8] = include_bytes!("../../tests/wine/blob_000_test_blob_part.dxbc");
const PART2: &[u8] = include_bytes!("../../tests/wine/blob_001_test_blob_part2.dxbc");

const PARTS: [u32; 12] = [
    INPUT_SIGNATURE,
    OUTPUT_SIGNATURE,
    INPUT_AND_OUTPUT_SIGNATURE,
    PATCH_CONSTANT_SIGNATURE,
    ALL_SIGNATURE,
    DEBUG_INFO,
    LEGACY_SHADER,
    XNA_PREPASS_SHADER,
    XNA_SHADER,
    TEST_ALTERNATE_SHADER,
    TEST_ALTERNATE_SHADER + 1,
    TEST_ALTERNATE_SHADER + 2,
];

fn word(b: &[u8], i: usize) -> [u8; 4] {
    b[i * 4..i * 4 + 4].try_into().unwrap()
}

/// Every part of `blob` that succeeds, as blob.c's loops check them.
fn ok_parts(ver: u32, blob: &[u8]) -> Vec<u32> {
    PARTS
        .into_iter()
        .filter(|&p| {
            let r = get_part(ver, Some(blob), p, 0);
            assert!(r.is_ok() || r == Err(E_FAIL), "part {p}: {r:?}");
            r.is_ok()
        })
        .collect()
}

#[test]
fn invalid_arguments() {
    for ver in [43, 47] {
        let expected = if ver >= 46 {
            D3DERR_INVALIDCALL
        } else {
            E_FAIL
        };
        assert_eq!(
            get_part(ver, None, INPUT_SIGNATURE, 0),
            Err(D3DERR_INVALIDCALL)
        );
        assert_eq!(
            get_part(ver, Some(&PART[..0]), INPUT_SIGNATURE, 0),
            Err(D3DERR_INVALIDCALL)
        );
        assert_eq!(
            get_part(ver, Some(&PART[..28]), INPUT_SIGNATURE, 0),
            Err(D3DERR_INVALIDCALL)
        );
        assert_eq!(
            get_part(ver, Some(&PART[..32]), INPUT_SIGNATURE, 0),
            Err(expected)
        );
        assert_eq!(
            get_part(ver, Some(PART), INPUT_SIGNATURE, 1),
            Err(D3DERR_INVALIDCALL)
        );
        assert_eq!(
            get_part(ver, Some(PART), 0xffff_ffff, 0),
            Err(D3DERR_INVALIDCALL)
        );
        assert_eq!(strip(ver, None, 0), Err(D3DERR_INVALIDCALL));
        assert_eq!(strip(ver, Some(&PART[..28]), 0), Err(D3DERR_INVALIDCALL));
        assert_eq!(strip(ver, Some(&PART[..32]), 0), Err(expected));
        assert!(strip(ver, Some(PART), 0xffff_ffff).is_ok());
        assert!(strip(ver, Some(PART), 0).is_ok());
    }
}

#[test]
fn signature_parts() {
    let i = get_part(43, Some(PART), INPUT_SIGNATURE, 0).unwrap();
    assert_eq!(i.len(), 124);
    assert_eq!(&word(&i, 0), b"DXBC");
    assert_eq!(&word(&i, 9), b"ISGN");
    assert_eq!(ok_parts(43, &i), [INPUT_SIGNATURE]);

    let o = get_part(43, Some(PART), OUTPUT_SIGNATURE, 0).unwrap();
    assert_eq!(o.len(), 88);
    assert_eq!(&word(&o, 9), b"OSGN");
    assert_eq!(ok_parts(43, &o), [OUTPUT_SIGNATURE]);

    let io = get_part(43, Some(PART), INPUT_AND_OUTPUT_SIGNATURE, 0).unwrap();
    assert_eq!(io.len(), 180);
    assert_eq!(&word(&io, 10), b"ISGN");
    assert_eq!(&word(&io, 32), b"OSGN");
    assert_eq!(
        ok_parts(43, &io),
        [
            INPUT_SIGNATURE,
            OUTPUT_SIGNATURE,
            INPUT_AND_OUTPUT_SIGNATURE
        ]
    );

    for p in [PATCH_CONSTANT_SIGNATURE, ALL_SIGNATURE, DEBUG_INFO] {
        assert_eq!(get_part(43, Some(PART), p, 0), Err(E_FAIL));
    }
}

#[test]
fn raw_parts() {
    for (part, size) in [
        (LEGACY_SHADER, 92),
        (XNA_PREPASS_SHADER, 68),
        (XNA_SHADER, 68),
    ] {
        let r = get_part(47, Some(PART), part, 0).unwrap();
        assert_eq!(r.len(), size);
        assert_ne!(&word(&r, 0), b"DXBC");
        for p in PARTS {
            assert_eq!(get_part(43, Some(&r), p, 0), Err(E_FAIL));
            assert_eq!(get_part(47, Some(&r), p, 0), Err(D3DERR_INVALIDCALL));
        }
    }
}

#[test]
fn hull_shader_parts() {
    let pc = get_part(43, Some(PART2), PATCH_CONSTANT_SIGNATURE, 0).unwrap();
    assert_eq!(pc.len(), 232);
    assert_eq!(&word(&pc, 9), b"PCSG");
    assert_eq!(ok_parts(43, &pc), [PATCH_CONSTANT_SIGNATURE]);

    let all = get_part(43, Some(PART2), ALL_SIGNATURE, 0).unwrap();
    assert_eq!(all.len(), 344);
    assert_eq!(&word(&all, 11), b"ISGN");
    assert_eq!(&word(&all, 24), b"OSGN");
    assert_eq!(&word(&all, 37), b"PCSG");
    assert_eq!(
        ok_parts(43, &all),
        [
            INPUT_SIGNATURE,
            OUTPUT_SIGNATURE,
            INPUT_AND_OUTPUT_SIGNATURE,
            PATCH_CONSTANT_SIGNATURE,
            ALL_SIGNATURE
        ]
    );

    let dbg = get_part(43, Some(PART2), DEBUG_INFO, 0).unwrap();
    assert_eq!(dbg.len(), 4055);
    assert_ne!(&word(&dbg, 0), b"DXBC");
    for p in [LEGACY_SHADER, XNA_PREPASS_SHADER, XNA_SHADER] {
        assert_eq!(get_part(43, Some(PART2), p, 0), Err(E_FAIL));
    }
}

#[test]
fn strip_flags() {
    let s = strip(43, Some(PART), STRIP_DEBUG_INFO).unwrap();
    assert_eq!(s.len(), 736);
    for (i, tag) in [
        (16, b"XNAS"),
        (35, b"XNAP"),
        (54, b"Aon9"),
        (79, b"SHDR"),
        (96, b"STAT"),
        (127, b"RDEF"),
        (149, b"ISGN"),
        (171, b"OSGN"),
    ] {
        assert_eq!(&word(&s, i), tag);
    }
    assert_eq!(get_part(43, Some(&s), DEBUG_INFO, 0), Err(E_FAIL));

    let s = strip(43, Some(PART), STRIP_REFLECTION_DATA).unwrap();
    assert_eq!(s.len(), 516);
    for (i, tag) in [
        (14, b"XNAS"),
        (33, b"XNAP"),
        (52, b"Aon9"),
        (77, b"SHDR"),
        (94, b"ISGN"),
        (116, b"OSGN"),
    ] {
        assert_eq!(&word(&s, i), tag);
    }

    let s = strip(43, Some(PART2), STRIP_DEBUG_INFO).unwrap();
    assert_eq!(s.len(), 952);
    for (i, tag) in [
        (14, b"RDEF"),
        (44, b"ISGN"),
        (57, b"OSGN"),
        (70, b"PCSG"),
        (119, b"SHEX"),
        (199, b"STAT"),
    ] {
        assert_eq!(&word(&s, i), tag);
    }

    let s = strip(43, Some(PART2), STRIP_REFLECTION_DATA).unwrap();
    assert_eq!(s.len(), 4735);
    for (i, tag) in [
        (13, b"ISGN"),
        (26, b"OSGN"),
        (39, b"PCSG"),
        (88, b"SHEX"),
        (168, b"SDBG"),
    ] {
        assert_eq!(&word(&s, i), tag);
    }
}

#[test]
fn private_data() {
    assert_eq!(
        get_part(43, Some(PART), PRIVATE_DATA, 0),
        Err(D3DERR_INVALIDCALL)
    );
    assert_eq!(get_part(47, Some(PART), PRIVATE_DATA, 0), Err(E_FAIL));
    let with = set_part(47, Some(PART), PRIVATE_DATA, 0, Some(b"hello")).unwrap();
    assert_eq!(
        get_part(47, Some(&with), PRIVATE_DATA, 0).unwrap(),
        b"hello"
    );
    let again = set_part(47, Some(&with), PRIVATE_DATA, 0, Some(b"x")).unwrap();
    assert_eq!(get_part(47, Some(&again), PRIVATE_DATA, 0).unwrap(), b"x");
    assert_eq!(again.len(), PART.len() + 4 + 8 + 1);
    let stripped = strip(47, Some(&again), STRIP_PRIVATE_DATA).unwrap();
    assert_eq!(stripped.len(), PART.len());
    assert_eq!(
        set_part(47, Some(PART), PRIVATE_DATA, 1, Some(b"x")),
        Err(D3DERR_INVALIDCALL)
    );
    assert_eq!(
        set_part(47, Some(PART), ROOT_SIGNATURE, 0, Some(b"x")),
        Err(crate::com::E_NOTIMPL)
    );
    assert_eq!(
        set_part(47, Some(PART), PRIVATE_DATA, 0, None),
        Err(D3DERR_INVALIDCALL)
    );
}
