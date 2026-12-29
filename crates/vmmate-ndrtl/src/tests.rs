use super::abi::*;
use super::*;

const VT_BSTR: u16 = 8;
const VT_I4: u16 = 3;
const VT_PTR: u16 = 26;
const VT_CY: u16 = 6;
const VT_DECIMAL: u16 = 14;

#[test]
fn claims_only_the_string_types() {
    assert!(claims(VT_LPWSTR) && claims(VT_LPSTR));
    for vt in [
        0,
        VT_I4,
        VT_CY,
        VT_BSTR,
        VT_DECIMAL,
        VT_PTR,
        29,
        32,
        0x2000 | VT_LPWSTR,
        0x4000 | VT_LPSTR,
        u16::MAX,
    ] {
        assert!(!claims(vt), "{vt}");
        assert_eq!(memsize(vt, 8), None);
        assert_eq!(tfs(vt, true), None);
        assert_eq!(pointer_needs_deref(vt), None);
        assert_eq!(param(vt, false, DIR_IN, 8), None);
        assert_eq!(param(vt, true, DIR_OUT, 4), None);
    }
}

#[test]
fn memory_size_is_a_pointer() {
    for vt in [VT_LPWSTR, VT_LPSTR] {
        assert_eq!(memsize(vt, 4), Some((4, 4)));
        assert_eq!(memsize(vt, 8), Some((8, 8)));
        assert_eq!(memsize(vt, 0), None);
        assert_eq!(memsize(vt, 2), None);
        assert_eq!(memsize(vt, 16), None);
    }
}

/// The bytes widl -Oicf emits for `[in, string] const WCHAR*` (FC_RP), `[in, string] const char*`,
/// and the target of `[out, string] WCHAR**` / `[in, unique, string] const WCHAR*` (FC_UP); MS-RPCE
/// 2.2.4.2 (0x11 FC_RP, 0x12 FC_UP, 0x08 FC_SIMPLE_POINTER, 0x22 FC_C_CSTRING, 0x25 FC_C_WSTRING,
/// 0x5c FC_PAD).
#[test]
fn format_strings_match_midl() {
    assert_eq!(tfs(VT_LPWSTR, true), Some([0x11, 0x08, 0x25, 0x5c]));
    assert_eq!(tfs(VT_LPSTR, true), Some([0x11, 0x08, 0x22, 0x5c]));
    assert_eq!(tfs(VT_LPWSTR, false), Some([0x12, 0x08, 0x25, 0x5c]));
    assert_eq!(tfs(VT_LPSTR, false), Some([0x12, 0x08, 0x22, 0x5c]));
    // the outer pointer of [out] WCHAR** is FC_RP with FC_ALLOCED_ON_STACK | FC_POINTER_DEREF (0x14)
    assert_eq!(pointer_needs_deref(VT_LPWSTR), Some(true));
    assert_eq!(FC_POINTER_DEREF | 0x04, 0x14);
}

#[test]
fn parameter_attributes() {
    for ptr in [4, 8] {
        for vt in [VT_LPWSTR, VT_LPSTR] {
            // [in] LPCWSTR and [in, out] LPWSTR: MustSize | MustFree, nothing allocated on the server's stack
            for dir in [DIR_IN, DIR_IN | DIR_OUT] {
                assert_eq!(
                    param(vt, false, dir, ptr),
                    Some(Param {
                        flags: 0x3,
                        server_size: 0
                    })
                );
            }
            // [out] LPWSTR* (and [in] or [in, out] LPWSTR*): the string pointer lives on the server's
            // stack (one pointer)
            for dir in [DIR_OUT, DIR_IN, DIR_IN | DIR_OUT] {
                assert_eq!(
                    param(vt, true, dir, ptr),
                    Some(Param {
                        flags: 0x3,
                        server_size: ptr as u16
                    })
                );
            }
        }
    }
    assert_eq!(param(VT_LPWSTR, true, DIR_OUT, 3), None);
}

/// A string by value that is not [in] ([out]-only, which MIDL rejects, or a return value) has no
/// buffer on the server to unmarshal into: declined, so ndr_typelib.c fails the interface as before.
#[test]
fn a_string_by_value_must_be_in() {
    for vt in [VT_LPWSTR, VT_LPSTR] {
        for ptr in [4, 8] {
            assert_eq!(param(vt, false, DIR_OUT, ptr), None);
            assert_eq!(param(vt, false, 0, ptr), None);
        }
    }
}

#[test]
fn c_abi_answers_and_declines() {
    // SAFETY: no arguments
    assert_eq!(unsafe { vmmate_ndrtl_version() }, 2);
    let mut buf = [0xaau8; 8];
    let mut len = 0u32;
    // SAFETY: buf has 8 writable bytes, len is a local
    let r = unsafe { vmmate_ndrtl_tfs(VT_LPWSTR, 1, buf.as_mut_ptr(), 8, &mut len) };
    assert_eq!(
        (r, &buf[..4], len, buf[4]),
        (1, &[0x11, 0x08, 0x25, 0x5c][..], 4, 0xaa)
    );
    // too small a buffer, a null buffer and an unclaimed type all decline without writing
    let mut small = [0u8; 3];
    // SAFETY: small has 3 writable bytes and cap says 3
    let r = unsafe { vmmate_ndrtl_tfs(VT_LPWSTR, 0, small.as_mut_ptr(), 3, &mut len) };
    assert_eq!((r, small), (0, [0; 3]));
    // SAFETY: a null buffer is checked before any write
    let r = unsafe { vmmate_ndrtl_tfs(VT_LPWSTR, 0, std::ptr::null_mut(), 8, &mut len) };
    assert_eq!(r, 0);
    // SAFETY: buf has 8 writable bytes
    let r = unsafe { vmmate_ndrtl_tfs(VT_I4, 0, buf.as_mut_ptr(), 8, &mut len) };
    assert_eq!(r, 0);

    // SAFETY: a VARTYPE by value, no pointers
    assert_eq!(unsafe { vmmate_ndrtl_deref(VT_LPSTR) }, 1);
    // SAFETY: as above
    assert_eq!(unsafe { vmmate_ndrtl_deref(VT_PTR) }, 0);

    let mut p = NdrtlParam {
        flags: 0,
        server_size: 0,
    };
    // SAFETY: p is a writable local
    let r = unsafe { vmmate_ndrtl_param(VT_LPWSTR, 1, DIR_OUT, 4, &mut p) };
    assert_eq!((r, p.flags, p.server_size), (1, 3, 4));
    // SAFETY: a null out is checked before any write
    let r = unsafe { vmmate_ndrtl_param(VT_LPWSTR, 0, DIR_IN, 8, std::ptr::null_mut()) };
    assert_eq!(r, 0);
    // SAFETY: p is a writable local
    let r = unsafe { vmmate_ndrtl_param(VT_DECIMAL, 0, DIR_IN, 8, &mut p) };
    assert_eq!(r, 0);
    // SAFETY: p is a writable local
    let r = unsafe { vmmate_ndrtl_param(VT_LPWSTR, 0, DIR_OUT, 8, &mut p) };
    assert_eq!(r, 0);
}
