//! D8-3 and D8-T's two D8-3 cases (docs/specs/d3d9-tables.md section T): a Direct3D 8
//! declaration that binds one register twice, converted as the Direct3D 8 face's
//! CreateVertexShader converts it, is refused by `create_converted_declaration` with
//! D3DERR_INVALIDCALL, so no shader is made, while the same declaration without the repeat is
//! accepted; IDirect3DDevice9::CreateVertexDeclaration gives the repeated array FV-5's E_FAIL.
//! What would be unsafe is still refused. Windows target, run under Wine; the device needs the GPU
//! executor, so the device test skips without one (com::executor_or_skip) and runs on the Mac
//! under the gpu-tests lock.

use super::*;
use std::ptr::null_mut;
use vmmate_d3d9::d3d8 as rules8;

const END: u32 = 0xFFFF_FFFF;

fn stream(s: u32) -> u32 {
    1 << 29 | s
}

fn reg(r: u32, ty: u32) -> u32 {
    2 << 29 | ty << 16 | r
}

fn el(stream: u16, offset: u16, ty: u8, usage: u8) -> VertexElement {
    VertexElement {
        stream,
        offset,
        ty,
        method: 0,
        usage,
        usage_index: 0,
    }
}

/// D8-T: register 0 (FLOAT3) twice on stream 0, and register 5 (D3DCOLOR) on streams 0 and 1;
/// each with the declaration without the repeat and the elements that converts to.
fn cases() -> [(Vec<u32>, Vec<u32>, Vec<VertexElement>); 2] {
    [
        (
            vec![stream(0), reg(0, 2), reg(0, 2), END],
            vec![stream(0), reg(0, 2), END],
            vec![el(0, 0, 2, 0)],
        ),
        (
            vec![stream(0), reg(5, 4), stream(1), reg(5, 4), END],
            vec![stream(0), reg(5, 4), stream(1), END],
            vec![el(0, 0, 4, 10)],
        ),
    ]
}

fn converted(tokens: &[u32]) -> Vec<u8> {
    rules8::elements9(&rules8::parse_declaration(tokens).expect("parse_declaration"))
}

fn read(els: &[u8]) -> impl Fn(usize) -> [u8; 8] + '_ {
    |i| els[i * 8..i * 8 + 8].try_into().unwrap()
}

fn element9(b: &[u8]) -> D3DVERTEXELEMENT9 {
    let e = VertexElement::from_bytes(b.try_into().unwrap());
    D3DVERTEXELEMENT9 {
        Stream: e.stream,
        Offset: e.offset,
        Type: e.ty,
        Method: e.method,
        Usage: e.usage,
        UsageIndex: e.usage_index,
    }
}

fn tuple(e: &D3DVERTEXELEMENT9) -> (u16, u16, u8, u8, u8, u8) {
    (e.Stream, e.Offset, e.Type, e.Method, e.Usage, e.UsageIndex)
}

/// D8-3 at the conversion: the repeated register is refused with D3DERR_INVALIDCALL (FV-5's
/// reader refuses it too, with E_FAIL), the declaration without the repeat is accepted.
#[test]
fn d8_3_register_twice_is_refused() {
    for (twice, once, want) in cases() {
        let els = converted(&twice);
        let n = els.len() / 8;
        assert_eq!(
            fvf::parse_converted_decl(read(&els), n),
            Err(D3DERR_INVALIDCALL.0),
            "{twice:x?}"
        );
        assert_eq!(
            fvf::parse_decl(read(&els), n),
            Err(fvf::E_FAIL),
            "{twice:x?}"
        );
        let els = converted(&once);
        assert_eq!(
            fvf::parse_converted_decl(read(&els), els.len() / 8),
            Ok(want),
            "{once:x?}"
        );
    }
}

/// D8-3 at the device: the Direct3D 8 face's constructor refuses both cases with
/// D3DERR_INVALIDCALL and makes nothing, CreateVertexDeclaration refuses them with E_FAIL (FV-5),
/// the declarations without the repeat are made with their elements, and the constructor still
/// refuses a stream of 16 or more, an offset that is not a multiple of 4 and an array with no end
/// within 65 elements, leaving `out` untouched.
#[test]
fn d8_3_converted_declaration_on_the_device() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("d8_3_converted_declaration_on_the_device") {
        return;
    }
    let dev = super::stateblock_tests::device_with(0x20);
    for (twice, once, want) in cases() {
        let els = converted(&twice);
        let mut out: *mut c_void = null_mut();
        assert_eq!(
            create_converted_declaration(dev.as_raw(), &els, &mut out),
            D3DERR_INVALIDCALL.0,
            "{twice:x?}"
        );
        assert!(out.is_null());
        let twice9: Vec<_> = els.chunks(8).map(element9).collect();
        // SAFETY: an array ending with D3DDECL_END.
        let r = unsafe { dev.CreateVertexDeclaration(twice9.as_ptr()) };
        assert_eq!(
            r.map(|_| ()).map_err(|e| e.code()),
            Err(E_FAIL),
            "{twice:x?}"
        );
        let els = converted(&once);
        assert_eq!(
            create_converted_declaration(dev.as_raw(), &els, &mut out),
            0,
            "{once:x?}"
        );
        assert!(!out.is_null());
        // SAFETY: the reference the constructor returned.
        let decl = unsafe { IDirect3DVertexDeclaration9::from_raw(out) };
        out = null_mut();
        let mut n = 0;
        // SAFETY: plain COM call with valid pointers.
        unsafe { decl.GetDeclaration(null_mut(), &mut n) }.unwrap();
        assert_eq!(n as usize, want.len() + 1, "{once:x?}");
        let mut got = vec![D3DVERTEXELEMENT9::default(); n as usize];
        // SAFETY: `got` holds `n` elements.
        unsafe { decl.GetDeclaration(got.as_mut_ptr(), &mut n) }.unwrap();
        assert_eq!(
            got.iter().map(tuple).collect::<Vec<_>>(),
            els.chunks(8)
                .map(element9)
                .map(|e| tuple(&e))
                .collect::<Vec<_>>(),
            "{once:x?}"
        );
    }
    let pos = el(0, 0, 2, 0).to_bytes();
    let end = converted(&[END]);
    for bad in [
        VertexElement {
            stream: 16,
            ..el(0, 12, 2, 3)
        },
        el(0, 14, 2, 3),
    ] {
        let els = [&pos[..], &bad.to_bytes()[..], &end[..]].concat();
        let mut out: *mut c_void = null_mut();
        assert_eq!(
            create_converted_declaration(dev.as_raw(), &els, &mut out),
            D3DERR_INVALIDCALL.0,
            "{bad:?}"
        );
        assert!(out.is_null());
    }
    let mut out: *mut c_void = null_mut();
    let distinct = |n: u8| -> Vec<u8> {
        (0..n)
            .flat_map(|i| {
                VertexElement {
                    usage_index: i % 16,
                    usage: i / 16,
                    ..el(0, 4 * u16::from(i), 0, 0)
                }
                .to_bytes()
            })
            .collect()
    };
    for els in [distinct(2), distinct(64), [distinct(65), end].concat()] {
        assert_eq!(
            create_converted_declaration(dev.as_raw(), &els, &mut out),
            D3DERR_INVALIDCALL.0,
            "{} bytes",
            els.len()
        );
    }
    assert!(out.is_null());
}
