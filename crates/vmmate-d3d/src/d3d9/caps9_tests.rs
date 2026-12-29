//! VMMATE_D3D9_CAPS (docs/designs/d3d9-caps.md): the caps and CheckDeviceFormat answers with
//! and without it. No device, no executor: run under Linux Wine (linux-pregate.sh "tests d3d
//! under wine", x86_64 and i686); the interface test answers for the switch this process
//! runs with.

use super::*;

const ATI1: u32 = u32::from_le_bytes(*b"ATI1");
const ATI2: u32 = u32::from_le_bytes(*b"ATI2");

fn bytes(c: &D3DCAPS9) -> Vec<u8> {
    // SAFETY: a plain-data struct read as its bytes.
    unsafe {
        std::slice::from_raw_parts((c as *const D3DCAPS9).cast::<u8>(), size_of::<D3DCAPS9>())
    }
    .to_vec()
}

/// CP-1's "P" column in D3DCAPS9 order, one dword per row, the floats as their bits.
const P: [u32; 76] = [
    1,           // 0 DeviceType
    0,           // 1 AdapterOrdinal
    0,           // 2 Caps
    0x6002_0000, // 3 Caps2
    0x320,       // 4 Caps3
    0x8000_000f, // 5 PresentationIntervals
    0,           // 6 CursorCaps
    0x19_aff0,   // 7 DevCaps
    0x2f_cef2,   // 8 PrimitiveMiscCaps
    0x773_2190,  // 9 RasterCaps
    0xff,        // 10 ZCmpCaps
    0x3fff,      // 11 SrcBlendCaps
    0x27ff,      // 12 DestBlendCaps
    0xff,        // 13 AlphaCmpCaps
    0x8_4208,    // 14 ShadeCaps
    0x1_ecc5,    // 15 TextureCaps
    0x703_0700,  // 16 TextureFilterCaps
    0x703_0700,  // 17 CubeTextureFilterCaps
    0x303_0300,  // 18 VolumeTextureFilterCaps
    0x3f,        // 19 TextureAddressCaps
    0x3f,        // 20 VolumeTextureAddressCaps
    0x1f,        // 21 LineCaps
    0x4000,      // 22 MaxTextureWidth
    0x4000,      // 23 MaxTextureHeight
    0x800,       // 24 MaxVolumeExtent
    0x2000,      // 25 MaxTextureRepeat
    0x4000,      // 26 MaxTextureAspectRatio
    0x10,        // 27 MaxAnisotropy
    0x5015_02f9, // 28 MaxVertexW 1e10
    0xc700_0000, // 29 GuardBandLeft -32768
    0xc700_0000, // 30 GuardBandTop -32768
    0x46ff_fe00, // 31 GuardBandRight 32767
    0x46ff_fe00, // 32 GuardBandBottom 32767
    0,           // 33 ExtentsAdjust 0
    0x1ff,       // 34 StencilCaps
    0x10_0008,   // 35 FVFCaps
    0x3ff_ffff,  // 36 TextureOpCaps
    8,           // 37 MaxTextureBlendStages
    8,           // 38 MaxSimultaneousTextures
    0x17b,       // 39 VertexProcessingCaps
    8,           // 40 MaxActiveLights
    6,           // 41 MaxUserClipPlanes
    4,           // 42 MaxVertexBlendMatrices
    0,           // 43 MaxVertexBlendMatrixIndex
    0x43ff_8000, // 44 MaxPointSize 511
    0x7f_ffff,   // 45 MaxPrimitiveCount
    0xff_ffff,   // 46 MaxVertexIndex
    0x10,        // 47 MaxStreams
    0xffff,      // 48 MaxStreamStride
    0xfffe_0300, // 49 VertexShaderVersion
    0x100,       // 50 MaxVertexShaderConst
    0xffff_0300, // 51 PixelShaderVersion
    0x7f7f_ffff, // 52 PixelShader1xMaxValue FLT_MAX
    0x51,        // 53 DevCaps2
    0,           // 54 MaxNpatchTessellationLevel 0
    0,           // 55 Reserved5
    0,           // 56 MasterAdapterOrdinal
    0,           // 57 AdapterOrdinalInGroup
    1,           // 58 NumberOfAdaptersInGroup
    0x33f,       // 59 DeclTypes
    4,           // 60 NumSimultaneousRTs
    0x300_0300,  // 61 StretchRectFilterCaps
    1,           // 62 VS20Caps.Caps
    0x18,        // 63 VS20Caps.DynamicFlowControlDepth
    0x20,        // 64 VS20Caps.NumTemps
    4,           // 65 VS20Caps.StaticFlowControlDepth
    0x1f,        // 66 PS20Caps.Caps
    0x18,        // 67 PS20Caps.DynamicFlowControlDepth
    0x20,        // 68 PS20Caps.NumTemps
    4,           // 69 PS20Caps.StaticFlowControlDepth
    0x200,       // 70 PS20Caps.NumInstructionSlots
    0,           // 71 VertexTextureFilterCaps
    0xffff_ffff, // 72 MaxVShaderInstructionsExecuted
    0xffff_ffff, // 73 MaxPShaderInstructionsExecuted
    0x8000,      // 74 MaxVertexShader30InstructionSlots
    0x8000,      // 75 MaxPixelShader30InstructionSlots
];

/// CP-4: the fields whose answer without the switch is today's (CP-1's "today" values), and
/// today's value.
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

fn dwords(c: &D3DCAPS9) -> Vec<u32> {
    bytes(c)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect()
}

fn assert_fields(got: &[u32], want: &[u32], what: &str) {
    assert_eq!(got.len(), want.len(), "{what}");
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        assert_eq!(g, w, "{what}: dword {i}");
    }
}

/// Off: today's caps (CP-4).
#[test]
fn caps_without_the_switch_are_unchanged() {
    // CP-1 and CP-4: the table's "P" column but the fields with a "today" value, which are today's
    let mut today = P;
    for (i, v) in TODAY {
        today[i] = v;
    }
    assert_fields(&dwords(&caps_for(false)), &today, "switch off");
    let c = caps_for(false);
    assert_eq!(c.VertexProcessingCaps & 0x40, 0, "no TWEENING");
    assert_eq!((c.MaxVertexBlendMatrices, c.DeclTypes), (0, 0x322));
}

/// On: section P's caps (CP-2, CP-3).
#[test]
fn caps_switch_adds_decl_types_and_k11_blend_matrices() {
    assert_fields(&dwords(&caps_for(true)), &P, "switch on");
    let (on, off) = (dwords(&caps_for(true)), dwords(&caps_for(false)));
    let differ: Vec<usize> = (0..P.len()).filter(|&i| on[i] != off[i]).collect();
    assert_eq!(
        differ,
        TODAY.map(|t| t.0),
        "CP-1: the fields with a today value differ"
    );
    let c = caps_for(true);
    // CP-2: D3DDTCAPS UBYTE4 to USHORT4N (0x3f) and FLOAT16_2, FLOAT16_4 (0x300), not UDEC3
    // (0x40) and DEC3N (0x80)
    assert_eq!(c.DeclTypes, 0x3f | 0x300);
    assert_eq!(c.DeclTypes & 0xc0, 0);
    // CP-3: four blend matrices, no indexed blending
    assert_eq!(
        (c.MaxVertexBlendMatrices, c.MaxVertexBlendMatrixIndex),
        (4, 0)
    );
    // K-13: TWEENING
    assert_eq!(c.VertexProcessingCaps & 0x40, 0x40);
    // the floats of CP-1
    assert_eq!(
        [
            c.MaxVertexW,
            c.GuardBandLeft,
            c.GuardBandTop,
            c.GuardBandRight,
            c.GuardBandBottom,
            c.ExtentsAdjust,
            c.MaxPointSize,
            c.PixelShader1xMaxValue,
            c.MaxNpatchTessellationLevel,
        ],
        [
            1e10,
            -32768.0,
            -32768.0,
            32767.0,
            32767.0,
            0.0,
            511.0,
            f32::MAX,
            0.0,
        ]
    );
}

/// CP-5: D3DCAPS8 is the first 53 dwords of CP-1's caps, the fields CP-5 lists changed with
/// the switch, the versions at most vs_1_1 and ps_1_4 in both states, and with the switch off
/// the intervals IMMEDIATE and ONE alone (today's CP-5).
#[test]
fn cp5_d3d8_caps_from_the_d3d9_ones() {
    use vmmate_d3d9::d3d8 as rules;
    for on in [false, true] {
        let c9 = dwords(&caps_for(on));
        let c8 = rules::caps8(&c9, on);
        let mut want: Vec<u32> = c9[..rules::CAPS8_DWORDS].to_vec();
        want[49] = 0xfffe_0101;
        want[51] = 0xffff_0104;
        if on {
            for (i, v) in [
                (3, 0x200a_0000),
                (4, 0x20),
                (7, 0x19_bff0),
                (8, 0xef2),
                (9, 0x73_2190),
                (11, 0x1fff),
                (12, 0x7ff),
                (21, 0x1f),
                (34, 0xff),
                (39, 0x7b),
            ] {
                want[i] = v;
            }
        } else {
            want[5] = 0x8000_0001;
        }
        assert_fields(
            &c8,
            &want,
            if on {
                "D3DCAPS8, switch on"
            } else {
                "D3DCAPS8, switch off"
            },
        );
        assert_eq!(c8[5], if on { 0x8000_000f } else { 0x8000_0001 });
    }
}

/// CP-1: a device created with software, mixed or hardware vertex processing answers the
/// interface's caps.
#[test]
fn cp1_device_caps_are_the_interface_caps_for_every_vertex_processing() {
    if !crate::com::executor_or_skip(
        "cp1_device_caps_are_the_interface_caps_for_every_vertex_processing",
    ) {
        return;
    }
    for flags in [0x20, 0x40, 0x80] {
        let dev = super::stateblock_tests::device_with(flags);
        let mut c = D3DCAPS9::default();
        // SAFETY: a live device and a valid out pointer.
        unsafe { dev.GetDeviceCaps(&mut c) }.unwrap();
        assert_eq!(bytes(&c), bytes(&caps()), "flags {flags:#x}");
    }
}

/// CP-1b at the COM face: SetRenderState of D3DRS_POINTSIZE_MAX above MaxPointSize returns
/// D3D_OK and GetRenderState answers the value set; a new device answers its MaxPointSize in
/// this process's switch state, and Reset restores it.
#[test]
fn cp1b_point_size_max_above_the_cap_is_stored_and_reset_restores_the_cap() {
    if !crate::com::executor_or_skip(
        "cp1b_point_size_max_above_the_cap_is_stored_and_reset_restores_the_cap",
    ) {
        return;
    }
    const POINTSIZE_MAX: D3DRENDERSTATETYPE = D3DRENDERSTATETYPE(166);
    let cap = vmmate_d3d9::ff::max_point_size(c::caps9()).to_bits();
    let dev = super::stateblock_tests::device_with(0x20);
    let get = || {
        let mut v = 0u32;
        // SAFETY: a live device and a valid out pointer.
        unsafe { dev.GetRenderState(POINTSIZE_MAX, &mut v) }.unwrap();
        v
    };
    assert_eq!(get(), cap, "new device");
    // SAFETY: a live device.
    unsafe { dev.SetRenderState(POINTSIZE_MAX, 1000.0f32.to_bits()) }.unwrap();
    assert_eq!(get(), 1000.0f32.to_bits(), "stored above the cap");
    let mut pp = D3DPRESENT_PARAMETERS::default();
    // SAFETY: a live device, its implicit swap chain and a valid out pointer.
    unsafe { dev.GetSwapChain(0).unwrap().GetPresentParameters(&mut pp) }.unwrap();
    // SAFETY: a live device and valid parameters.
    unsafe { dev.Reset(&mut pp) }.unwrap();
    assert_eq!(get(), cap, "after Reset");
}

/// CP-4 at the COM face: IDirect3D9::GetDeviceCaps answers each switch state's caps.
#[test]
fn interface_caps_per_switch_state() {
    let d: IDirect3D9Ex = Direct3D9 { ex: false }.into();
    c::COMPAT_TEST.with(|s| s.set(Some(false)));
    for on in [false, true] {
        c::CAPS_TEST.with(|s| s.set(Some(on)));
        let mut caps = D3DCAPS9::default();
        // SAFETY: a live interface and a valid out pointer.
        let r = unsafe { d.GetDeviceCaps(0, D3DDEVTYPE_HAL, &mut caps) };
        c::CAPS_TEST.with(|s| s.set(None));
        r.unwrap();
        assert_eq!(bytes(&caps), bytes(&caps_for(on)), "switch {on}");
    }
    c::COMPAT_TEST.with(|s| s.set(None));
}

/// IDirect3D9::GetDeviceCaps and CheckDeviceFormat answer the caps of this process's switch:
/// ATI1N/ATI2N for 2D and cube textures and surfaces only with it, never volumes.
#[test]
fn interface_answers_follow_the_switch() {
    c::COMPAT_TEST.with(|s| s.set(Some(false)));
    let on = c::caps9();
    let d: IDirect3D9Ex = Direct3D9 { ex: false }.into();
    let mut caps = D3DCAPS9::default();
    // SAFETY: a live interface and a valid out pointer.
    unsafe { d.GetDeviceCaps(0, D3DDEVTYPE_HAL, &mut caps) }.unwrap();
    assert_eq!(bytes(&caps), bytes(&caps_for(on)));
    for f in [ATI1, ATI2] {
        for (t, ok) in [
            (D3DRTYPE_TEXTURE, on),
            (D3DRTYPE_CUBETEXTURE, on),
            (D3DRTYPE_SURFACE, on),
            (D3DRTYPE_VOLUMETEXTURE, false),
        ] {
            // SAFETY: a live interface.
            let r = unsafe {
                d.CheckDeviceFormat(0, D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8, 0, t, D3DFORMAT(f))
            };
            assert_eq!(r.is_ok(), ok, "{f:#x} type {}", t.0);
        }
        // never as a render target or a vertex texture
        // SAFETY: a live interface.
        let rt = unsafe {
            d.CheckDeviceFormat(
                0,
                D3DDEVTYPE_HAL,
                D3DFMT_X8R8G8B8,
                D3DUSAGE_RENDERTARGET as u32,
                D3DRTYPE_TEXTURE,
                D3DFORMAT(f),
            )
        };
        assert!(rt.is_err());
    }
    // an executor without view swizzles (protocol below 1.11): ATI2N answers as without the
    // caps, ATI1N needs no swizzle
    c::set_view_swizzle(false);
    let tex = |f| {
        // SAFETY: a live interface.
        unsafe {
            d.CheckDeviceFormat(
                0,
                D3DDEVTYPE_HAL,
                D3DFMT_X8R8G8B8,
                0,
                D3DRTYPE_TEXTURE,
                D3DFORMAT(f),
            )
        }
    };
    let (a1, a2) = (tex(ATI1).is_ok(), tex(ATI2).is_ok());
    c::set_view_swizzle(true);
    assert_eq!((a1, a2), (on, false));
    for on in [false, true] {
        for f in [ATI1, ATI2] {
            assert_eq!(
                rules::check_device_format_ext(0, 3, f, vmmate_d3d9::format::Ext::ati(on)).is_ok(),
                on,
                "{f:#x} caps {on}"
            );
        }
    }
}
