//! Isoline tessellation (VMMATE_DXBC_NEXT; docs/designs/dxbc-refusals.md): the D3D11
//! isoline domain emulated with a domain kernel and an indexed line strip, on
//! hand-assembled stages. The point placement is checked against the D3D11 reference
//! tessellator's rules by a host port of the same fixed-point code.

mod shaders;

use shaders::iso::{ds, hs, vs};
use vmmate_dxbc::msl::TranslateError;
use vmmate_dxbc::msl::gs::{InputTopology, ObjectConfig, PullAttribute};
use vmmate_dxbc::msl::tess::{
    ISO_ARGS_SLOT, ISO_BASE_SLOT, ISO_CAP_SLOT, ISO_INDEX_SLOT, ISO_OUT_SLOT, describe,
    describe_with, tess_info, translate_ds, translate_isoline,
};

fn cfg() -> ObjectConfig {
    ObjectConfig {
        topology: InputTopology::PointList,
        attributes: vec![PullAttribute {
            attribute: 0,
            format: 30,
            slot: 0,
            offset: 0,
            step: 0,
        }],
        index_slot: 1,
        gs_instances: 1,
    }
}

fn has(src: &str, wants: &[&str]) {
    for w in wants {
        assert!(src.contains(w), "missing {w:?}:\n{src}");
    }
}

#[test]
fn isolines_stay_refused_by_default() {
    let (v, h, d) = (vs(), hs(1, 2, 1, 64.0), ds(1));
    let iso =
        TranslateError::Unsupported("isoline tessellation (Metal has no isoline domain)".into());
    assert_eq!(describe(&h).unwrap_err(), iso);
    assert_eq!(describe(&d).unwrap_err(), iso);
    assert_eq!(tess_info(&v, &h, &d).unwrap_err(), iso);
    assert_eq!(translate_ds(&v, &h, &d).unwrap_err(), iso);
    assert!(describe_with(&h, true).is_ok());
    assert!(describe_with(&d, true).is_ok());
}

#[test]
fn isoline_draw_stages() {
    let (v, h, d) = (vs(), hs(1, 2, 3, 16.0), ds(1));
    let t = translate_isoline(&v, &h, &d, &cfg()).unwrap();
    assert_eq!(
        (t.info.domain, t.info.partitioning, t.info.factor_bytes()),
        (1, 3, 16)
    );
    // maximum factor 16: 16 lines of up to 18 points (fractional odd rounds 16 up to 17)
    assert_eq!((t.lines, t.points, t.out_regs), (16, 18, 2));
    has(
        &t.pc.source,
        &[
            "device uint4 *vmm_tf [[buffer(3)]]",
            "float vmm_dn = ((as_type<uint>(o[1].x) & 0x7fffffffu) > 0x7f800000u ? 0.0 : clamp(o[1].x, 0.0, 16.0));",
            "float vmm_dt = ((as_type<uint>(o[0].x) & 0x7fffffffu) > 0x7f800000u ? 0.0 : clamp(o[0].x, 0.0, 16.0));",
            "uint2 vmm_c = vmm_iso_counts(vmm_dn, vmm_dt, 3);",
            "min(vmm_c.x, 16u), min(vmm_c.y, 18u)",
        ],
    );
    assert!(!t.pc.source.contains("half("), "{}", t.pc.source);
    has(
        &t.scan.source,
        &[
            "kernel void tess_iso_scan(",
            &format!("device uint2 *vmm_base [[buffer({ISO_BASE_SLOT})]]"),
            &format!("device uint *vmm_args [[buffer({ISO_ARGS_SLOT})]]"),
            &format!("constant uint2 &vmm_cap [[buffer({ISO_CAP_SLOT})]]"),
            "vmm_tf[vmm_p].z = 0u;",
        ],
    );
    assert_eq!(t.scan.threads_per_group, Some([256, 1, 1]));
    has(
        &t.ds.source,
        &[
            "kernel void tess_iso_ds(uint2 vmm_t [[thread_position_in_grid]]",
            &format!("device float4 *vmm_dsout [[buffer({ISO_OUT_SLOT})]]"),
            &format!("device uint *vmm_idx [[buffer({ISO_INDEX_SLOT})]]"),
            "vmm_t.x >= 288u",
            "vmm_iso_loc(as_type<float>(vmm_f.x), as_type<float>(vmm_f.y), 3, int(vmm_ln), int(vmm_pt))",
            "vmm_idx[vmm_ii + 1u] = 0xffffffffu;",
            "float4(vmm_loc, 0.0, 0.0)",
            "vmm_cpout[(vmm_pid * 4u + 0u) * 1u + 0u]",
            "vmm_pc[vmm_pid * 2u + 1u]",
            "vmm_dsout[vmm_vi * 2u + vmm_k] = o[vmm_k];",
        ],
    );
    has(
        &t.draw.source,
        &[
            "vertex StageOut tess_ds(",
            "uint vmm_vid [[vertex_id]]",
            "o[vmm_k] = vmm_dsout[vmm_vid * 2u + vmm_k];",
            "return finish(o, o_s);",
        ],
    );
    assert_eq!(t.draw.entry, "tess_ds");
}

#[test]
fn isoline_refusals() {
    let (v, d) = (vs(), ds(1));
    // point output; a triangle hull shader with an isoline domain shader
    let e = translate_isoline(&v, &hs(1, 1, 1, 64.0), &d, &cfg()).unwrap_err();
    assert!(
        matches!(&e, TranslateError::Unsupported(m) if m.contains("points")),
        "{e:?}"
    );
    let e = translate_isoline(&v, &hs(2, 3, 1, 64.0), &d, &cfg()).unwrap_err();
    assert!(matches!(e, TranslateError::Malformed(_)), "{e:?}");
    let e = translate_isoline(&v, &hs(2, 3, 1, 64.0), &ds(2), &cfg()).unwrap_err();
    assert!(matches!(e, TranslateError::Malformed(_)), "{e:?}");
}

/// The reference tessellator's isoline processing on the host, written from the D3D11
/// functional spec's 16.16 fixed-point rules (the same steps the MSL helper takes).
mod reference {
    fn fxp(f: f32) -> i32 {
        (f * 65536.0 + 0.5) as i32
    }
    fn fceil(x: i32) -> i32 {
        if x & 0xffff != 0 {
            (x & 0x7fff0000) + 0x10000
        } else {
            x
        }
    }
    fn rmsb(v: u32) -> u32 {
        if v == 0 {
            0
        } else {
            v & !(1 << (31 - v.leading_zeros()))
        }
    }
    pub fn npoints(odd: bool, f: i32) -> i32 {
        let r = fceil((f + if odd { 0x10001 } else { 1 }) / 2) >> 15;
        if odd { r } else { r + 1 }
    }
    pub fn place(odd: bool, f: i32, mut p: i32) -> f32 {
        let mut h = (f + 1) / 2;
        if odd || h == 0x8000 {
            h += 0x8000;
        }
        let (fl, ce) = (h & 0x7fff0000, fceil(h));
        let frac = h - fl;
        let half = ce >> 16;
        let split = if ce == fl {
            half + 1
        } else if odd {
            if fl == 0x10000 {
                0
            } else {
                ((rmsb(((fl >> 16) - 1) as u32) << 1) + 1) as i32
            }
        } else {
            ((rmsb((fl >> 16) as u32) << 1) + 1) as i32
        };
        let (mut nf, mut nc) = ((fl * 2) >> 16, (ce * 2) >> 16);
        if odd {
            nf -= 1;
            nc -= 1;
        }
        let (invf, invc) = (
            fxp(1.0 / nf.max(1) as f32) as u32,
            fxp(1.0 / nc.max(1) as f32) as u32,
        );
        let flip = p >= half;
        if flip {
            p = (half << 1) - p - i32::from(odd);
        }
        if p == half {
            return 0.5;
        }
        let ic = p as u32;
        let ifl = if p > split { ic - 1 } else { ic };
        let mut loc =
            (ifl * invf * (0x10000 - frac as u32) + ic * invc * frac as u32 + 0x8000) >> 16;
        if flip {
            loc = 0x10000 - loc;
        }
        (loc >> 16) as f32 + (loc & 0xffff) as f32 / 65536.0
    }
}

#[test]
fn reference_point_counts_and_placement() {
    use reference::*;
    // integer: n segments of 1/n, in 16.16 fixed point (1/n rounded: within 2^-11)
    for n in 1..=64 {
        let f = (n as f32 * 65536.0 + 0.5) as i32;
        let odd = n % 2 == 1;
        assert_eq!(npoints(odd, f), n + 1, "integer {n}");
        for p in 0..=n {
            let u = place(odd, f, p);
            assert!(
                (u - p as f32 / n as f32).abs() < 1.0 / 2048.0,
                "integer {n} point {p}: {u}"
            );
            assert_eq!(
                u,
                1.0 - place(odd, f, n - p),
                "integer {n} point {p}: symmetric"
            );
        }
    }
    // fractional odd 2.5: rounds up to 3 segments of uneven length, symmetric about 0.5
    let f = (2.5f32 * 65536.0 + 0.5) as i32;
    assert_eq!(npoints(true, f), 4);
    let us: Vec<f32> = (0..4).map(|p| place(true, f, p)).collect();
    assert_eq!((us[0], us[3]), (0.0, 1.0));
    assert!(
        (us[1] + us[2] - 1.0).abs() < 1e-4 && us[1] < us[2],
        "{us:?}"
    );
    // fractional even 3.0: 4 segments, the middle point at exactly 0.5
    let f = (3.0f32 * 65536.0 + 0.5) as i32;
    assert_eq!(npoints(false, f), 5);
    assert_eq!(place(false, f, 2), 0.5);
}
