//! Translated D3D9 control flow (if/else, comparisons, rep/loop with aL, break forms,
//! predication, subroutines) and pixel system values, drawn on the Metal executor.
#![cfg(target_os = "macos")]

mod common;
mod sm_common;

use sm_common::draw::*;

fn ps(src: &str) -> Case {
    Case::ps(src)
}

/// b# register `n` in cb1.
fn b(c: Case, n: u32, v: bool) -> Case {
    let mut c = c;
    c.ps_ib.push((16 + n, [u32::from(v), 0, 0, 0]));
    c
}

#[test]
fn if_bool_else() {
    vmmate_gpulock::gpu_test_guard!();
    let src = "ps_3_0; def c0, 0.2, 0.4, 0.6, 0.8; def c1, 0.9, 0.7, 0.5, 0.3
        if b3; mov r0, c0; else; mov r0, c1; endif; mov oC0, r0";
    check(b(ps(src), 3, true).center(), [0.2, 0.4, 0.6, 0.8], 1);
    check(b(ps(src), 3, false).center(), [0.9, 0.7, 0.5, 0.3], 1);
    // negated condition; defb overrides the app value
    let src = "ps_3_0; def c0, 0.2, 0.4, 0.6, 0.8; def c1, 0.9, 0.7, 0.5, 0.3; defb b1, true
        mov r0, c1; if !b1; mov r0, c0; endif; mov oC0, r0";
    check(b(ps(src), 1, false).center(), [0.9, 0.7, 0.5, 0.3], 1);
}

#[test]
fn if_comparisons() {
    vmmate_gpulock::gpu_test_guard!();
    let want: [(&str, [f32; 3]); 6] = [
        ("gt", [0.0, 0.0, 1.0]),
        ("eq", [0.0, 1.0, 0.0]),
        ("ge", [0.0, 1.0, 1.0]),
        ("lt", [1.0, 0.0, 0.0]),
        ("ne", [1.0, 0.0, 1.0]),
        ("le", [1.0, 1.0, 0.0]),
    ];
    for (cmp, w) in want {
        let c = ps(&format!(
            "ps_3_0; def c3, 0, 0, 0, 1; def c2, 1, 1, 1, 1
            mov r0, c3
            if_{cmp} c0.x, c1.x; mov r0.x, c2.x; endif
            if_{cmp} c0.y, c1.y; mov r0.y, c2.x; endif
            if_{cmp} c0.z, c1.z; mov r0.z, c2.x; endif
            mov oC0, r0"
        ))
        .c(0, [1.0, 2.0, 3.0, 0.0])
        .c(1, [2.0, 2.0, 2.0, 0.0]);
        check(c.center(), [w[0], w[1], w[2], 1.0], 1);
    }
}

#[test]
fn rep_counts_from_defi_and_cb1() {
    vmmate_gpulock::gpu_test_guard!();
    let c = ps(
        "ps_3_0; def c0, 0.1, 0.1, 0.1, 0.1; def c3, 0, 0, 0, 0; defi i0, 3, 0, 0, 0
        mov r0, c3; rep i0; add r0, r0, c0; endrep; mov oC0, r0",
    );
    check(c.center(), [0.3; 4], 1);
    let mut c = ps("ps_3_0; def c0, 0.1, 0.1, 0.1, 0.1; def c3, 0, 0, 0, 0
        mov r0, c3; rep i2; add r0, r0, c0; endrep; mov oC0, r0");
    c.ps_ib.push((2, [5, 0, 0, 0]));
    check(c.center(), [0.5; 4], 1);
    // nested
    let c = ps("ps_3_0; def c0, 0.05, 0.05, 0.05, 0.05; def c3, 0, 0, 0, 0
        defi i0, 2, 0, 0, 0; defi i1, 3, 0, 0, 0
        mov r0, c3; rep i0; rep i1; add r0, r0, c0; endrep; endrep; mov oC0, r0");
    check(c.center(), [0.3; 4], 1);
}

#[test]
fn loop_al_indexes_constants() {
    vmmate_gpulock::gpu_test_guard!();
    let consts = |c: Case| {
        c.c(1, [0.1; 4])
            .c(2, [0.2; 4])
            .c(3, [0.3; 4])
            .c(4, [0.05; 4])
    };
    let c = consts(ps("ps_3_0; def c9, 0, 0, 0, 0; defi i0, 3, 1, 1, 0
        mov r0, c9; loop aL, i0; add r0, r0, c[aL]; endloop; mov oC0, r0"));
    check(c.center(), [0.6; 4], 1);
    // step 2 with an offset: aL = 0, 2 -> c1 + c3
    let c = consts(ps("ps_3_0; def c9, 0, 0, 0, 0; defi i0, 2, 0, 2, 0
        mov r0, c9; loop aL, i0; add r0, r0, c[aL + 1]; endloop; mov oC0, r0"));
    check(c.center(), [0.4; 4], 1);
    // a vs_2_0 loop driven by cb1 (i5 = count 2, start 3, step 1): c3 + c4
    let mut c = consts(Case::pair(
        "vs_2_0; dcl_position v0; def c9, 0, 0, 0, 0; mov oPos, v0
         mov r0, c9; loop aL, i5; add r0, r0, c[aL]; endloop; mov oT0, r0",
        "ps_2_0; dcl t0; mov oC0, t0",
    ));
    c.vs_c = c.ps_c.clone();
    c.vs_ib.push((5, [2, 3, 1, 0]));
    check(c.center(), [0.35; 4], 1);
}

#[test]
fn break_forms() {
    vmmate_gpulock::gpu_test_guard!();
    // breakc: stop once the sum reaches 0.25
    let c = ps(
        "ps_3_0; def c0, 0.1, 0.1, 0.1, 0.1; def c1, 0.25, 0, 0, 0; def c3, 0, 0, 0, 0
        defi i0, 5, 0, 0, 0
        mov r0, c3; rep i0; add r0, r0, c0; breakc_ge r0.x, c1.x; endrep; mov oC0, r0",
    );
    check(c.center(), [0.3; 4], 1);
    // break inside an if
    let c = ps(
        "ps_3_0; def c0, 0.1, 0.1, 0.1, 0.1; def c1, 0.15, 0, 0, 0; def c3, 0, 0, 0, 0
        defi i0, 5, 0, 0, 0
        mov r0, c3; rep i0; add r0, r0, c0; if_gt r0.x, c1.x; break; endif; endrep; mov oC0, r0",
    );
    check(c.center(), [0.2; 4], 1);
    // breakp on a predicate
    let c = ps(
        "ps_3_0; def c0, 0.1, 0.1, 0.1, 0.1; def c1, 0.35, 0, 0, 0; def c3, 0, 0, 0, 0
        defi i0, 9, 0, 0, 0
        mov r0, c3; rep i0; add r0, r0, c0; setp_ge p0.x, r0.x, c1.x; breakp p0.x; endrep
        mov oC0, r0",
    );
    check(c.center(), [0.4; 4], 1);
}

#[test]
fn predication() {
    vmmate_gpulock::gpu_test_guard!();
    let c = ps("ps_3_0; def c0, 1, 2, 3, 4; def c1, 2, 2, 2, 2
        def c2, 0.9, 0.9, 0.9, 0.9; def c3, 0.1, 0.2, 0.3, 0.4; def c4, 0.5, 0.5, 0.5, 0.5
        mov r0, c3; setp_gt p0, c0, c1; (p0) mov r0, c2; (!p0.x) add r0.x, r0.x, c4.x
        mov oC0, r0");
    // lanes z, w predicated true; x not -> 0.1 + 0.5
    check(c.center(), [0.6, 0.2, 0.9, 0.9], 1);
    // a predicated ps_2_x write with a replicated predicate lane
    let c = ps(
        "ps_2_x; def c0, 1, 0, 0, 0; def c1, 0.5, 0.5, 0.5, 0.5; def c2, 0.2, 0.2, 0.2, 0.2
        def c5, 0, 0, 0, 0
        mov r0, c2; setp_lt p0, c5, c0; (p0.x) mov r0, c1; mov oC0, r0",
    );
    check(c.center(), [0.5; 4], 1);
}

#[test]
fn subroutines_are_inlined() {
    vmmate_gpulock::gpu_test_guard!();
    let src = "ps_3_0; def c0, 0.25, 0.25, 0.25, 0.25; def c3, 0, 0, 0, 0
        mov r0, c3; call l1; callnz l2, b0; call l1; mov oC0, r0; ret
        label l1; add r0, r0, c0; ret
        label l2; call l3; ret
        label l3; add r0, r0, c0; add r0, r0, c0; ret";
    check(b(ps(src), 0, false).center(), [0.5; 4], 1);
    check(b(ps(src), 0, true).center(), [1.0; 4], 1);
    // a subroutine called from a loop reads aL
    let c = ps("ps_3_0; def c9, 0, 0, 0, 0; defi i0, 3, 1, 1, 0
        mov r0, c9; loop aL, i0; call l0; endloop; mov oC0, r0; ret
        label l0; add r0, r0, c[aL]; ret")
    .c(1, [0.1; 4])
    .c(2, [0.2; 4])
    .c(3, [0.3; 4]);
    check(c.center(), [0.6; 4], 1);
}

#[test]
fn relative_io_with_al() {
    vmmate_gpulock::gpu_test_guard!();
    // vs_3_0 writes o[aL + 1], o[aL + 2]; ps_3_0 sums v[aL]
    let c = Case::pair(
        "vs_3_0; dcl_position v0; dcl_position o0; dcl_texcoord0 o1; dcl_texcoord1 o2
         defi i0, 2, 0, 1, 0
         mov o0, v0; loop aL, i0; mov o[aL + 1], c[aL]; endloop",
        "ps_3_0; dcl_texcoord0 v0; dcl_texcoord1 v1; def c9, 0, 0, 0, 0; defi i0, 2, 0, 1, 0
         mov r0, c9; loop aL, i0; add r0, r0, v[aL]; endloop; mov oC0, r0",
    )
    .vc(0, [0.1, 0.2, 0.3, 0.4])
    .vc(1, [0.3, 0.2, 0.1, 0.0]);
    check(c.center(), [0.4; 4], 1);
}

#[test]
fn vpos_and_vface() {
    vmmate_gpulock::gpu_test_guard!();
    let c = ps(
        "ps_3_0; dcl vPos.xy; def c0, 0.0625, 0.0625, 0, 0; def c1, 0, 0, 0, 1
        mov r0, c1; mul r0.xy, vPos, c0; mov oC0, r0",
    );
    let img = c.run();
    check(img.px(3, 5), [3.0 / 16.0, 5.0 / 16.0, 0.0, 1.0], 1);
    check(img.px(12, 1), [12.0 / 16.0, 1.0 / 16.0, 0.0, 1.0], 1);
    // vFace is +-1 and flips with the winding. (Which winding reads as front is the
    // executor's [[front_facing]] convention; see the translator report.)
    let (vsb, _) = vs(
        "vs_3_0; dcl_position v0; dcl_position o0; mov o0, v0",
        &Default::default(),
    );
    let (psb, _) = sm_common::draw::ps(
        "ps_3_0; dcl vFace; def c0, 0, 1, 0, 1; def c1, 1, 0, 0, 1
         cmp r0, vFace, c0, c1; mov oC0, r0",
        &Default::default(),
    );
    let mut got = Vec::new();
    for flip in [false, true] {
        let mut d = common::Draw::new(vsb.clone(), psb.clone()).quad(&[]);
        if flip {
            let v: Vec<&[u8]> = d.vertices.chunks(16).collect();
            d.vertices = [0usize, 2, 1, 3, 5, 4]
                .iter()
                .flat_map(|&i| v[i].to_vec())
                .collect();
        }
        d.vs_cbs = vec![(2, common::floats(&[0.0; 4]))];
        let (img, errors) = d.run();
        assert!(errors.is_empty(), "{errors:?}");
        let p = img.px(8, 8);
        assert!(p == [0, 255, 0, 255] || p == [255, 0, 0, 255], "{p:?}");
        got.push(p);
    }
    assert_ne!(got[0], got[1], "vFace must flip with the winding");
}
