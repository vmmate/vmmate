//! reflection.c's expectations (Windows' answers) on its own shaders, through the vtables.

use super::com::*;
use crate::api::reflect;
use crate::com::*;
use core::ffi::{CStr, c_char, c_void};

fn fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/wine")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

const VS: &str = "reflection_002_test_reflection_desc_vs_blob.dxbc";
const PS: &str = "reflection_003_test_reflection_desc_ps_blob.dxbc";
const BOUND: &str = "reflection_010_test_reflection_bound_resources_blob.dxbc";
const BOUND51: &str = "reflection_015_test_reflection_bound_resources_sm51_blob.dxbc";
const CB5: &str = "reflection_013_test_reflection_constant_buffer_blob.dxbc";
const CS40: &str = "reflection_011_test_blob_cs_4_0.dxbc";
const CS51: &str = "reflection_012_test_blob.dxbc";
const CREATOR: &str = "Microsoft (R) HLSL Shader Compiler 9.29.952.3111";

/// A reflection object as its interface pointer.
struct R(*mut c_void);

impl R {
    fn new(ver: u32, name: &str, d3d12: bool) -> R {
        let iid = if d3d12 {
            IID_ID3D12SHADERREFLECTION
        } else {
            IID_ID3D11SHADERREFLECTION
        };
        R(reflect(ver, Some(&fixture(name)), Some(iid))
            .unwrap()
            .cast())
    }
    fn v(&self) -> &ReflectionVtbl {
        // SAFETY: a live reflection object starts with its vtable pointer.
        unsafe { &**self.0.cast::<*const ReflectionVtbl>() }
    }
    fn release(self) -> u32 {
        // SAFETY: a live object, one reference given back.
        unsafe { (self.v().release)(self.0) }
    }
    fn desc(&self) -> ShaderDesc {
        let mut d = core::mem::MaybeUninit::<ShaderDesc>::zeroed();
        // SAFETY: a live object, a writable description.
        assert_eq!(unsafe { (self.v().get_desc)(self.0, d.as_mut_ptr()) }, S_OK);
        // SAFETY: written by GetDesc.
        unsafe { d.assume_init() }
    }
}

fn s(p: *const c_char) -> String {
    assert!(!p.is_null());
    // SAFETY: a C string handed out by the reflection object.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

fn sig(r: &R, out: bool, i: u32) -> (String, [u32; 6], u32) {
    let mut d = SigDesc {
        base: SigDesc43 {
            name: core::ptr::null(),
            index: 0,
            register: 0,
            system_value: 0,
            component_type: 0,
            mask: 0,
            rw_mask: 0,
            stream: 0,
        },
        min_precision: 77,
    };
    let f = if out {
        r.v().get_output_parameter_desc
    } else {
        r.v().get_input_parameter_desc
    };
    // SAFETY: a live object and a writable 46+ description.
    assert_eq!(unsafe { f(r.0, i, (&raw mut d).cast()) }, S_OK);
    let b = d.base;
    (
        s(b.name),
        [
            b.index,
            b.register,
            b.system_value,
            b.component_type,
            u32::from(b.mask),
            u32::from(b.rw_mask),
        ],
        d.min_precision,
    )
}

#[test]
fn references_and_errors() {
    let blob = fixture("reflection_001_test_reflection_blob.dxbc");
    for ver in [43, 46, 47] {
        let r = reflect(ver, Some(&blob), Some(IID_ID3D11SHADERREFLECTION)).unwrap();
        let r = R(r.cast());
        let mut out = core::ptr::null_mut();
        // SAFETY: a live object.
        unsafe {
            assert_eq!(
                (r.v().query_interface)(r.0, &IID_ID3D11SHADERREFLECTION, &mut out),
                S_OK
            );
            assert_eq!(out, r.0);
            assert_eq!((r.v().release)(r.0), 1);
            let d3d10 = Guid::new(
                0x35e7_7ae7,
                0x8d9a,
                0x40a4,
                [0x93, 0x2d, 0x1d, 0x1a, 0x10, 0x05, 0x96, 0x4b],
            );
            assert_eq!(
                (r.v().query_interface)(r.0, &d3d10, &mut out),
                E_NOINTERFACE
            );
            let e12 = (r.v().query_interface)(r.0, &IID_ID3D12SHADERREFLECTION, &mut out);
            assert_eq!(e12 == S_OK, ver == 47);
            if e12 == S_OK {
                assert_eq!(out, r.0);
                (r.v().release)(r.0);
            }
        }
        assert_eq!(r.release(), 0);
        let other = Guid::new(1, 2, 3, [4; 8]);
        let expected = if ver >= 46 {
            E_INVALIDARG
        } else {
            E_NOINTERFACE
        };
        assert_eq!(reflect(ver, Some(&blob), Some(other)).err(), Some(expected));
        assert_eq!(
            reflect(ver, None, Some(IID_ID3D11SHADERREFLECTION)).err(),
            Some(D3DERR_INVALIDCALL)
        );
        assert_eq!(
            reflect(ver, Some(&blob[..31]), Some(other)).err(),
            Some(D3DERR_INVALIDCALL)
        );
        let bad = if ver >= 46 {
            D3DERR_INVALIDCALL
        } else {
            E_FAIL
        };
        assert_eq!(
            reflect(ver, Some(&blob[..32]), Some(other)).err(),
            Some(bad)
        );
        assert_eq!(
            reflect(
                ver,
                Some(&blob[..blob.len() - 1]),
                Some(IID_ID3D11SHADERREFLECTION)
            )
            .err(),
            Some(bad)
        );
        let e12 = reflect(ver, Some(&blob), Some(IID_ID3D12SHADERREFLECTION));
        let want = match ver {
            43 => Err(E_NOINTERFACE),
            46 => Err(E_INVALIDARG),
            _ => Ok(()),
        };
        assert_eq!(
            e12.map(|r| {
                R(r.cast()).release();
            }),
            want
        );
    }
}

#[test]
fn desc_vs() {
    let r = R::new(47, VS, false);
    assert_eq!(
        // SAFETY: GetDesc(NULL).
        unsafe { (r.v().get_desc)(r.0, core::ptr::null_mut()) },
        E_FAIL
    );
    let d = r.desc();
    assert_eq!(d.version, 0x10041);
    assert_eq!(s(d.creator), CREATOR);
    assert_eq!(d.flags, 0x100);
    // ConstantBuffers .. cTextureStoreInstructions
    assert_eq!(
        d.counts,
        [
            0, 0, 15, 11, 21, 1, 5, 0, 18, 0, 0, 0, 0, 0, 0, 1, 1, 1, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0
        ]
    );
    // SAFETY: a live object.
    unsafe {
        assert_eq!((r.v().get_bitwise_instruction_count)(r.0), 0);
        assert_eq!((r.v().get_conversion_instruction_count)(r.0), 2);
        assert_eq!((r.v().get_mov_instruction_count)(r.0), 10);
        assert_eq!((r.v().get_movc_instruction_count)(r.0), 0);
    }
    let inputs: [(&str, [u32; 6]); 15] = [
        ("SV_position", [0, 0, 0, 3, 0xf, 0x1]),
        ("BINORMAL", [0, 1, 0, 3, 0xf, 0]),
        ("BLENDINDICES", [0, 2, 0, 1, 1, 0]),
        ("BLENDWEIGHT", [0, 3, 0, 3, 1, 1]),
        ("COLOR", [0, 4, 0, 3, 0xf, 0xf]),
        ("COLOR", [1, 5, 0, 3, 0xf, 0]),
        ("NORMAL", [0, 6, 0, 3, 0xf, 0]),
        ("POSITION", [0, 7, 0, 3, 0xf, 0xf]),
        ("POSITIONT", [0, 8, 0, 3, 0xf, 0]),
        ("PSIZE", [0, 9, 0, 3, 1, 1]),
        ("TANGENT", [0, 10, 0, 3, 0xf, 0]),
        ("TEXCOORD", [0, 11, 0, 3, 0xf, 0xf]),
        ("SV_VertexID", [0, 12, 6, 1, 1, 0]),
        ("SV_InstanceID", [0, 13, 8, 1, 1, 0]),
        ("testin", [0, 14, 0, 3, 1, 1]),
    ];
    for (i, (n, v)) in inputs.iter().enumerate() {
        assert_eq!(
            sig(&r, false, i as u32),
            ((*n).to_string(), *v, 0),
            "input {i}"
        );
    }
    let outputs: [(&str, [u32; 6]); 11] = [
        ("SV_position", [0, 0, 1, 3, 0xf, 0]),
        ("COLOR", [0, 1, 0, 3, 0xf, 0]),
        ("FOG", [0, 2, 0, 3, 1, 0xe]),
        ("PSIZE", [0, 2, 0, 3, 2, 0xd]),
        ("TESSFACTOR", [0, 2, 0, 3, 4, 0xb]),
        ("testout", [0, 2, 0, 3, 8, 7]),
        ("POSITION", [0, 3, 0, 3, 0xf, 0]),
        ("TEXCOORD", [0, 4, 0, 3, 0xf, 0]),
        ("SV_ClipDistance", [0, 5, 2, 3, 1, 0xe]),
        ("SV_CullDistance", [0, 5, 3, 3, 2, 0xd]),
        ("SV_InstanceID", [0, 6, 0, 1, 1, 0xe]),
    ];
    for (i, (n, v)) in outputs.iter().enumerate() {
        assert_eq!(
            sig(&r, true, i as u32),
            ((*n).to_string(), *v, 0),
            "output {i}"
        );
    }
    assert_eq!(r.release(), 0);

    // d3dcompiler_43's description has no MinPrecision: it stays untouched
    let r = R::new(43, VS, false);
    assert_eq!(sig(&r, false, 0).2, 77);
    r.release();
}

#[test]
fn desc_ps() {
    let r = R::new(47, PS, false);
    let d = r.desc();
    assert_eq!(d.version, 0x41);
    assert_eq!(s(d.creator), CREATOR);
    assert_eq!(
        d.counts,
        [
            0, 4, 8, 4, 50, 3, 0, 0, 5, 1, 0, 3, 4, 5, 17, 0, 0, 6, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0
        ]
    );
    let mut d = SigDesc {
        base: SigDesc43 {
            name: core::ptr::null(),
            index: 0,
            register: 0,
            system_value: 0,
            component_type: 0,
            mask: 0,
            rw_mask: 0,
            stream: 0,
        },
        min_precision: 0,
    };
    let dp: *mut c_void = (&raw mut d).cast();
    // SAFETY: a live object; invalid-argument cases.
    unsafe {
        assert_eq!((r.v().get_mov_instruction_count)(r.0), 24);
        assert_eq!(
            (r.v().get_input_parameter_desc)(r.0, 0, core::ptr::null_mut()),
            E_INVALIDARG
        );
        assert_eq!(
            (r.v().get_input_parameter_desc)(r.0, u32::MAX, dp),
            E_INVALIDARG
        );
        assert_eq!(
            (r.v().get_output_parameter_desc)(r.0, 0, core::ptr::null_mut()),
            E_INVALIDARG
        );
        assert_eq!(
            (r.v().get_output_parameter_desc)(r.0, u32::MAX, dp),
            E_INVALIDARG
        );
        assert_eq!(
            (r.v().get_patch_constant_parameter_desc)(r.0, 0, dp),
            E_INVALIDARG
        );
        let (mut x, mut y, mut z) = (7, 7, 7);
        assert_eq!(
            (r.v().get_thread_group_size)(r.0, &mut x, &mut y, &mut z),
            0
        );
        assert_eq!((x, y, z), (0, 0, 0));
    }
    let inputs: [(&str, [u32; 6]); 8] = [
        ("SV_RenderTargetArrayIndex", [0, 0, 4, 1, 1, 0]),
        ("SV_InstanceID", [0, 0, 0, 1, 2, 0]),
        ("SV_PrimitiveID", [0, 0, 7, 1, 4, 0]),
        ("SV_IsFrontFace", [0, 0, 9, 1, 8, 0]),
        ("TEXCOORD", [0, 1, 0, 3, 3, 3]),
        ("VFACE", [0, 1, 0, 3, 4, 0]),
        ("COLOR", [3, 2, 0, 3, 0xf, 0]),
        ("SV_position", [0, 3, 1, 3, 0xf, 0]),
    ];
    for (i, (n, v)) in inputs.iter().enumerate() {
        assert_eq!(
            sig(&r, false, i as u32),
            ((*n).to_string(), *v, 0),
            "input {i}"
        );
    }
    let outputs: [(&str, [u32; 6]); 4] = [
        ("SV_Target", [0, 0, 64, 3, 1, 0xe]),
        ("SV_Target", [1, 1, 64, 3, 1, 0xe]),
        ("SV_Coverage", [0, u32::MAX, 66, 1, 1, 0xe]),
        ("SV_Depth", [0, u32::MAX, 65, 3, 1, 0xe]),
    ];
    for (i, (n, v)) in outputs.iter().enumerate() {
        assert_eq!(
            sig(&r, true, i as u32),
            ((*n).to_string(), *v, 0),
            "output {i}"
        );
    }
    r.release();
}

#[test]
fn desc_ps_output_stripped() {
    let cases: [(&str, &str, [u32; 6]); 6] = [
        (
            "reflection_004_test_reflection_desc_ps_output_blob_0.dxbc",
            "SV_Target",
            [3, 3, 64, 3, 0xf, 0],
        ),
        (
            "reflection_005_test_reflection_desc_ps_output_blob_1.dxbc",
            "SV_DepthLessEqual",
            [0, u32::MAX, 68, 3, 1, 0xe],
        ),
        (
            "reflection_006_test_reflection_desc_ps_output_blob_2.dxbc",
            "SV_DepthGreaterEqual",
            [0, u32::MAX, 67, 3, 1, 0xe],
        ),
        (
            "reflection_007_test_reflection_desc_ps_output_blob_3.dxbc",
            "sV_DePtH",
            [0, u32::MAX, 65, 3, 1, 0xe],
        ),
        (
            "reflection_008_test_reflection_desc_ps_output_blob_4.dxbc",
            "SV_Depth",
            [0, u32::MAX, 65, 3, 1, 0xe],
        ),
        (
            "reflection_009_test_reflection_desc_ps_output_blob_5.dxbc",
            "SV_COVERAGE",
            [0, u32::MAX, 66, 1, 1, 0xe],
        ),
    ];
    for (f, n, v) in cases {
        for ver in [43, 47] {
            let r = R::new(ver, f, false);
            assert_eq!(
                sig(&r, true, 0),
                (n.to_string(), v, if ver >= 46 { 0 } else { 77 }),
                "{f}"
            );
            assert_eq!(r.release(), 0);
        }
    }
}

#[test]
fn compute_shaders() {
    let r = R::new(47, CS40, false);
    r.release();
    let r = R::new(47, CS51, false);
    let (mut x, mut y, mut z) = (0, 0, 0);
    assert_eq!(
        // SAFETY: a live object.
        unsafe { (r.v().get_thread_group_size)(r.0, &mut x, &mut y, &mut z) },
        16 * 8 * 4
    );
    assert_eq!((x, y, z), (16, 8, 4));
    r.release();
    // an SM5.1 shader without bindings: d3dcompiler_43 reflects it too
    R(
        reflect(43, Some(&fixture(CS51)), Some(IID_ID3D11SHADERREFLECTION))
            .unwrap()
            .cast(),
    )
    .release();
}

/// (name, type, point, count, flags, return type, dimension, samples, space, id)
type Bind = (&'static str, [u32; 9]);

fn check_bindings(ver: u32, file: &str, want: &[Bind]) {
    let read = |r: &R, i: u32| -> BindDesc12 {
        let mut d = BindDesc12 {
            name: core::ptr::null(),
            ty: 0,
            bind_point: 0,
            bind_count: 0,
            flags: 0,
            return_type: 0,
            dimension: 0,
            samples: 0,
            space: 0xdead_beef,
            id: 0xdead_beef,
        };
        assert_eq!(
            // SAFETY: a live object, a writable D3D12 description.
            unsafe { (r.v().get_resource_binding_desc)(r.0, i, (&raw mut d).cast()) },
            S_OK
        );
        d
    };
    let r11 = R::new(ver, file, false);
    let r12 = R::new(ver, file, true);
    // SAFETY: invalid-argument cases on a live object.
    unsafe {
        let mut d = core::mem::zeroed::<BindDesc12>();
        assert_eq!(
            (r11.v().get_resource_binding_desc)(r11.0, 0, core::ptr::null_mut()),
            E_INVALIDARG
        );
        assert_eq!(
            (r11.v().get_resource_binding_desc)(r11.0, u32::MAX, (&raw mut d).cast()),
            E_INVALIDARG
        );
        assert_eq!(
            (r11.v().get_resource_binding_desc_by_name)(
                r11.0,
                core::ptr::null(),
                (&raw mut d).cast()
            ),
            E_INVALIDARG
        );
        assert_eq!(
            (r11.v().get_resource_binding_desc_by_name)(
                r11.0,
                c"sam".as_ptr(),
                core::ptr::null_mut()
            ),
            E_INVALIDARG
        );
        assert_eq!(
            (r11.v().get_resource_binding_desc_by_name)(
                r11.0,
                c"invalid".as_ptr(),
                (&raw mut d).cast()
            ),
            E_INVALIDARG
        );
    }
    for (i, (n, v)) in want.iter().enumerate() {
        let b = read(&r12, i as u32);
        let got = [
            b.ty,
            b.bind_point,
            b.bind_count,
            b.flags,
            b.return_type,
            b.dimension,
            b.samples,
            b.space,
            b.id,
        ];
        assert_eq!((s(b.name), got), ((*n).to_string(), *v), "binding {i}");
        let b11 = read(&r11, i as u32);
        assert_eq!(b11.id, 0xdead_beef);
        // D3D11_SHADER_INPUT_BIND_DESC is 40 bytes on 64-bit: Space lands in its padding
        let space = if size_of::<BindDesc11>() > 32 {
            v[7]
        } else {
            0xdead_beef
        };
        assert_eq!(b11.space, space);
        let cn = std::ffi::CString::new(*n).unwrap();
        let mut d = core::mem::MaybeUninit::<BindDesc12>::zeroed();
        assert_eq!(
            // SAFETY: a live object, a writable description.
            unsafe {
                (r12.v().get_resource_binding_desc_by_name)(
                    r12.0,
                    cn.as_ptr(),
                    d.as_mut_ptr().cast(),
                )
            },
            S_OK
        );
        // SAFETY: written.
        assert_eq!(unsafe { d.assume_init() }.id, v[8]);
    }
    assert_eq!(r11.release(), 0);
    assert_eq!(r12.release(), 0);
}

#[test]
fn bound_resources() {
    check_bindings(
        47,
        BOUND,
        &[
            ("sam", [3, 0, 1, 0, 0, 0, 0, 0, 0]),
            ("tex1", [2, 0, 2, 12, 5, 4, u32::MAX, 0, 0]),
            ("tex2", [2, 2, 1, 12, 5, 4, u32::MAX, 0, 2]),
            ("c1", [0, 0, 1, 0, 0, 0, 0, 0, 0]),
            ("c2", [0, 1, 1, 0, 0, 0, 0, 0, 1]),
        ],
    );
    check_bindings(
        47,
        BOUND51,
        &[
            ("sam", [3, 0, 1, 0, 0, 0, 0, 0, 0]),
            ("tex1", [2, 1, 1, 12, 5, 4, u32::MAX, 1, 0]),
            ("c1", [0, 0, 1, 1, 0, 0, 0, 0, 0]),
            ("c2", [0, 0, 1, 1, 0, 0, 0, 1, 1]),
        ],
    );
    assert_eq!(
        reflect(
            46,
            Some(&fixture(BOUND51)),
            Some(IID_ID3D11SHADERREFLECTION)
        )
        .err(),
        Some(E_INVALIDARG)
    );
}

fn cb_desc(cb: *mut c_void) -> Result<BufferDesc, i32> {
    let mut d = core::mem::MaybeUninit::<BufferDesc>::zeroed();
    // SAFETY: a constant-buffer interface; its vtable first.
    let hr = unsafe { ((**cb.cast::<*const CBufferVtbl>()).get_desc)(cb, d.as_mut_ptr()) };
    if hr == S_OK {
        // SAFETY: zeroed or written.
        Ok(unsafe { d.assume_init() })
    } else {
        Err(hr)
    }
}

fn var_v<'a>(v: *mut c_void) -> &'a VariableVtbl {
    // SAFETY: a variable interface; its vtable first.
    unsafe { &**v.cast::<*const VariableVtbl>() }
}

fn ty_v<'a>(t: *mut c_void) -> &'a TypeVtbl {
    // SAFETY: a type interface; its vtable first.
    unsafe { &**t.cast::<*const TypeVtbl>() }
}

fn ty_desc(t: *mut c_void) -> Result<TypeDesc, i32> {
    let mut d = core::mem::MaybeUninit::<TypeDesc>::zeroed();
    // SAFETY: a type interface.
    let hr = unsafe { (ty_v(t).get_desc)(t, d.as_mut_ptr()) };
    if hr == S_OK {
        // SAFETY: zeroed or written.
        Ok(unsafe { d.assume_init() })
    } else {
        Err(hr)
    }
}

#[test]
fn constant_buffers() {
    let r = R::new(47, CB5, false);
    let d = r.desc();
    assert_eq!(d.version, 0x50);
    assert_eq!(&d.counts[..9], &[2, 1, 1, 1, 8, 2, 0, 0, 2]);
    assert_eq!(d.counts[14..17], [2, 0, 1]);
    // SAFETY: a live object and the interfaces it returns.
    unsafe {
        let v = r.v();
        assert_eq!((v.get_num_interface_slots)(r.0), 1);
        let cb_dummy = (v.get_constant_buffer_by_index)(r.0, u32::MAX);
        let var_dummy =
            ((**cb_dummy.cast::<*const CBufferVtbl>()).get_variable_by_index)(cb_dummy, u32::MAX);
        let ty_dummy = (var_v(var_dummy).get_type)(var_dummy);
        assert_eq!(cb_desc(cb_dummy).err(), Some(E_FAIL));
        assert_eq!(
            (v.get_constant_buffer_by_name)(r.0, c"invalid".as_ptr()),
            cb_dummy
        );
        assert_eq!(
            (v.get_constant_buffer_by_name)(r.0, core::ptr::null()),
            cb_dummy
        );
        assert_eq!((v.get_variable_by_name)(r.0, core::ptr::null()), var_dummy);
        assert_eq!(
            (v.get_variable_by_name)(r.0, c"invalid".as_ptr()),
            var_dummy
        );
        assert_eq!(ty_desc(ty_dummy).err(), Some(E_FAIL));
        assert_eq!(
            s((ty_v(ty_dummy).get_member_type_name)(ty_dummy, u32::MAX)),
            "$Invalid"
        );
        assert_eq!((ty_v(ty_dummy).is_equal)(ty_dummy, ty_dummy), E_FAIL);

        let cb1 = (v.get_constant_buffer_by_index)(r.0, 1);
        let a = ((**cb1.cast::<*const CBufferVtbl>()).get_variable_by_index)(cb1, 0);
        assert_eq!((v.get_variable_by_name)(r.0, c"a".as_ptr()), a);
        assert_eq!(
            ((**cb1.cast::<*const CBufferVtbl>()).get_variable_by_name)(cb1, c"a".as_ptr()),
            a
        );
        assert_eq!(
            ((**cb1.cast::<*const CBufferVtbl>()).get_variable_by_name)(cb1, core::ptr::null()),
            var_dummy
        );
        assert_eq!((var_v(a).get_buffer)(a), cb1);
        let ta = (var_v(a).get_type)(a);
        assert!((ty_v(ta).get_member_type_name)(ta, u32::MAX).is_null());
        assert_eq!((ty_v(ta).get_member_type_by_index)(ta, u32::MAX), ty_dummy);
        assert_eq!((ty_v(ta).is_equal)(ta, ty_dummy), S_FALSE);
        assert_eq!((ty_v(ta).is_equal)(ta, ta), S_OK);

        for (i, (n, ty, vars, size)) in [("$ThisPointer", 2, 1, 16), ("c1", 0, 4, 64)]
            .into_iter()
            .enumerate()
        {
            let d = cb_desc((v.get_constant_buffer_by_index)(r.0, i as u32)).unwrap();
            assert_eq!(
                (s(d.name), d.ty, d.variables, d.size, d.flags),
                (n.to_string(), ty, vars, size, 0)
            );
        }
        // (name, offset, size, flags) and (class, type, rows, columns, elements, members, offset, name)
        let vars: [(&str, [u32; 3], [u32; 7], &str); 5] = [
            ("g_Test", [0, 1, 6], [7, 37, 1, 4, 0, 1, 0], "iTest"),
            ("a", [0, 4, 0], [0, 3, 1, 1, 0, 0, 0], "float"),
            ("b", [16, 20, 0], [0, 3, 1, 1, 2, 0, 0], "float"),
            ("i", [36, 4, 0], [0, 2, 1, 1, 0, 0, 0], "int"),
            ("t", [48, 8, 2], [5, 0, 1, 2, 0, 2, 0], "s"),
        ];
        for (n, vd, td, tn) in vars {
            let cn = std::ffi::CString::new(n).unwrap();
            let var = (v.get_variable_by_name)(r.0, cn.as_ptr());
            assert_ne!(var, var_dummy, "{n}");
            let mut d = core::mem::MaybeUninit::<VariableDesc>::zeroed();
            assert_eq!((var_v(var).get_desc)(var, d.as_mut_ptr()), S_OK);
            let d = d.assume_init();
            assert_eq!(
                (s(d.name), [d.start_offset, d.size, d.flags]),
                (n.to_string(), vd)
            );
            assert!(d.default_value.is_null());
            assert_eq!(
                (
                    d.start_texture,
                    d.texture_size,
                    d.start_sampler,
                    d.sampler_size
                ),
                (u32::MAX, 0, u32::MAX, 0)
            );
            let t = ty_desc((var_v(var).get_type)(var)).unwrap();
            assert_eq!(
                (
                    [
                        t.class, t.ty, t.rows, t.columns, t.elements, t.members, t.offset
                    ],
                    s(t.name)
                ),
                (td, tn.to_string()),
                "{n}"
            );
        }
        let g = (v.get_variable_by_name)(r.0, c"g_Test".as_ptr());
        assert_eq!((var_v(g).get_interface_slot)(g, 0), 0);
        let t = (v.get_variable_by_name)(r.0, c"t".as_ptr());
        let tt = (var_v(t).get_type)(t);
        let m0 = (ty_v(tt).get_member_type_by_index)(tt, 0);
        assert_eq!((ty_v(tt).get_member_type_by_name)(tt, c"a".as_ptr()), m0);
        assert_eq!(s((ty_v(tt).get_member_type_name)(tt, 0)), "a");
        let m1 = (ty_v(tt).get_member_type_by_index)(tt, 1);
        assert_eq!((ty_v(tt).get_member_type_by_name)(tt, c"b".as_ptr()), m1);
        assert_eq!(s((ty_v(tt).get_member_type_name)(tt, 1)), "b");
        assert_eq!(ty_desc(m1).unwrap().offset, 4);
        assert_eq!((ty_v(tt).is_equal)(tt, ta), S_FALSE);
        assert_eq!((ty_v(ta).is_equal)(ta, tt), S_FALSE);
        assert_eq!((ty_v(m0).is_equal)(m0, m1), S_OK);
    }
    assert_eq!(r.release(), 0);
}

/// GetResourceBindingDesc writes exactly the layout of the IID the object
/// was created for, through either interface (one pointer, as native), and never more.
#[test]
fn binding_desc_write_size() {
    let size11 = size_of::<BindDesc11>();
    let size12 = core::mem::offset_of!(BindDesc12, id) + 4;
    for (d3d12, n) in [(false, size11), (true, size12)] {
        let r = R::new(47, BOUND, d3d12);
        let other = if d3d12 {
            IID_ID3D11SHADERREFLECTION
        } else {
            IID_ID3D12SHADERREFLECTION
        };
        let mut q: *mut c_void = core::ptr::null_mut();
        // SAFETY: a live object, a writable out pointer.
        let hr = unsafe { (r.v().query_interface)(r.0, &other, &mut q) };
        assert_eq!(hr, S_OK);
        assert_eq!(q, r.0);
        for this in [r.0, q] {
            let mut buf = [0xaau8; 64];
            // SAFETY: a live object; 64 bytes are writable.
            let hr = unsafe { (r.v().get_resource_binding_desc)(this, 0, buf.as_mut_ptr().cast()) };
            assert_eq!(hr, S_OK);
            assert!(
                buf[n..].iter().all(|&b| b == 0xaa),
                "d3d12 {d3d12}: wrote past {n}"
            );
            assert!(buf[n - 4..n].iter().any(|&b| b != 0xaa));
        }
        // SAFETY: the reference QueryInterface added.
        unsafe { (r.v().release)(q) };
        assert_eq!(r.release(), 0);
    }
}

/// A CUSTOMDATA length that wraps the 32-bit word index ends the scan
/// (the index is u32 on every target, so this is the i686 case on any host).
#[test]
fn shex_customdata_wrap_ends() {
    let words: [u32; 7] = [
        0x0005_0050,
        7,
        0x0100_003e,
        0x35,
        0xffff_ffff,
        0x0100_003e,
        0,
    ];
    let p: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut tg = [0; 3];
    let mut early = false;
    super::scan_program(&p, &mut tg, &mut early);
    assert_eq!(tg, [0; 3]);
}

/// D3DCreateBlob's allocation refuses impossible sizes (E_OUTOFMEMORY)
/// instead of aborting.
#[test]
fn huge_blob_is_refused() {
    assert!(crate::blob::Blob::new(usize::MAX).is_none());
    assert!(crate::blob::Blob::new(isize::MAX as usize).is_none());
}
