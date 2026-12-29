//! TT-T and TT-T2 (docs/specs/d3d9-tables.md sections C and C.2): the texture coordinate the
//! fixed-function pipeline hands the rasterizer, through a CPU model of the generated shaders:
//! the vertex shader's `dp4` of the coordinate with each column of [`texture_matrix`]
//! (ff/vs.rs), then the pixel stage's division by w where [`ps_divides`] says (ff/ps.rs, and
//! ps_1_0 to ps_1_3 through the device). Expected values follow Microsoft's rule for counts 2
//! to 4, and build A's ttprobe 2 record (TT-12, TODAY) for every case it covers.

use vmmate_d3d9::abi::{Fog, SamplerDim, ff_vs};
use vmmate_d3d9::ff::d3d::{self, tci, tss, ttff};
use vmmate_d3d9::ff::*;

#[cfg(target_os = "macos")]
mod common;
#[path = "ff_random.rs"]
mod random;
mod sm_common;
use random::State;

/// What the rasterizer gets for a 4-element coordinate `e`: vertex stage, then pixel stage.
fn pipeline(m: &Matrix, flags: u32, e: [f32; 4], coords: u32) -> [f32; 4] {
    let t = texture_matrix(m, flags, coords);
    let out: [f32; 4] = std::array::from_fn(|k| (0..4).map(|i| e[i] * t[i][k]).sum());
    if flags & ttff::PROJECTED != 0 {
        out.map(|x| x / out[3])
    } else {
        out
    }
}

/// Microsoft's rule: `e * m`, the first `n` elements; projected, divided by the n-th.
fn rule(m: &Matrix, n: usize, projected: bool, e: [f32; 4]) -> Vec<f32> {
    let r: [f32; 4] = std::array::from_fn(|k| (0..4).map(|i| e[i] * m[i][k]).sum());
    if projected {
        r[..n - 1].iter().map(|x| x / r[n - 1]).collect()
    } else {
        r[..n].to_vec()
    }
}

fn matrices() -> [(&'static str, Matrix); 4] {
    let mut scale = IDENTITY;
    for (i, s) in [2.0, 3.0, 4.0, 5.0].into_iter().enumerate() {
        scale[i][i] = s;
    }
    let mut translation = IDENTITY;
    translation[3] = [0.25, 0.5, 0.75, 1.0];
    let fourth_column = [
        [1.0, 0.0, 0.5, 0.25],
        [0.0, 2.0, 0.0, 0.5],
        [0.5, 0.0, 1.0, 0.75],
        [0.1, 0.2, 0.3, 2.0],
    ];
    [
        ("identity", IDENTITY),
        ("scale", scale),
        ("translation", translation),
        ("fourth column", fourth_column),
    ]
}

const COORDS: [[f32; 4]; 3] = [
    [0.5, 0.25, 0.75, 1.0],
    [-1.5, 2.0, 0.125, 3.0],
    [0.3, -0.6, 1.25, 0.5],
];

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() <= 1e-5 * (1.0 + b.abs())
}

/// The 4-vector the vertex shader reads for a coordinate of `n` elements from `e`: the supplied
/// elements, then the input defaults (0, 0, 0, 1) (TT-13; the declaration's FLOATn formats).
fn input(e: [f32; 4], n: usize) -> [f32; 4] {
    std::array::from_fn(|k| match k {
        _ if k < n => e[k],
        3 => 1.0,
        _ => 0.0,
    })
}

/// TT-1 made precise by TT-12b (TODAY): DISABLE, and COUNT1, pass the coordinate as the vertex
/// supplies it, whatever the matrix; every element past the n supplied is 0, w included.
#[test]
fn tt1_disable_passes_the_coordinate() {
    for (name, m) in matrices() {
        for e in COORDS {
            for n in 1..=4 {
                let want: [f32; 4] = std::array::from_fn(|k| if k < n { e[k] } else { 0.0 });
                for flags in [ttff::DISABLE, ttff::COUNT1] {
                    let got = pipeline(&m, flags, input(e, n), n as u32);
                    assert_eq!(got, want, "{name} flags {flags} n {n}");
                }
            }
        }
    }
}

/// TT-2 (TT-12a): COUNTn, n = 2 to 4, gives the first n elements of the row-vector product.
/// COUNT1 applies no matrix (TT-12b, `tt1_disable_passes_the_coordinate`).
#[test]
fn tt2_count_n_multiplies_as_a_row_vector() {
    for (name, m) in matrices() {
        for e in COORDS {
            for n in 2..=4u32 {
                let got = pipeline(&m, n, e, 4);
                let want = rule(&m, n as usize, false, e);
                for (k, w) in want.iter().enumerate() {
                    assert!(
                        close(got[k], *w),
                        "{name} COUNT{n} element {k}: {got:?} vs {want:?}"
                    );
                }
            }
        }
    }
}

/// TT-3: COUNTn | PROJECTED divides the elements by the n-th, in the pixel stage.
#[test]
fn tt3_projected_divides_by_the_last_element() {
    for (name, m) in matrices() {
        for e in COORDS {
            for n in 2..=4u32 {
                let got = pipeline(&m, n | ttff::PROJECTED, e, 4);
                let want = rule(&m, n as usize, true, e);
                for (k, w) in want.iter().enumerate() {
                    assert!(
                        close(got[k], *w),
                        "{name} COUNT{n}|PROJECTED element {k}: {got:?} vs {want:?}"
                    );
                }
            }
        }
    }
    // Microsoft's example: COUNT3 | PROJECTED, the first two divided by the third
    let got = pipeline(
        &IDENTITY,
        ttff::COUNT3 | ttff::PROJECTED,
        [1.5, 1.0, 2.0, 1.0],
        3,
    );
    assert_eq!((got[0], got[1]), (0.75, 0.5));
}

/// The vertex stage leaves the division to the pixel stage: with PROJECTED the n-th element
/// is in w and the elements before it are undivided.
#[test]
fn tt3_the_division_is_left_to_the_pixel_stage() {
    let mut m = IDENTITY;
    m[3] = [0.25, 0.5, 0.75, 1.0];
    let e = [1.0, 2.0, 3.0, 1.0];
    let t = texture_matrix(&m, ttff::COUNT3 | ttff::PROJECTED, 4);
    let out: [f32; 4] = std::array::from_fn(|k| (0..4).map(|i| e[i] * t[i][k]).sum());
    assert_eq!(out, [1.25, 2.5, 3.75, 3.75]);
}

/// TT-5 with TT-6's retained value: generated coordinates (3 elements) and sets of fewer than
/// four elements are multiplied as (e0 .. e(c-1), 1, 0 ..), so the row after the last supplied
/// element translates. TT-6 is unconfirmed (section F); this checks the value retained.
#[test]
fn tt6_retained_short_coordinates_append_one() {
    let mut m = IDENTITY;
    m[2] = [0.125, 0.375, 1.0, 0.0];
    m[3] = [0.25, 0.5, 0.75, 1.0];
    // two elements (u, v), read by the shader as (u, v, 0, 1): row 2 of m translates
    let got = pipeline(&m, ttff::COUNT2, [0.5, 0.25, 0.0, 1.0], 2);
    assert_eq!((got[0], got[1]), (0.625, 0.625));
    // three elements (generated, TT-5): row 3 translates
    let got = pipeline(&m, ttff::COUNT3, [0.5, 0.25, 0.5, 1.0], 3);
    assert_eq!((got[0], got[1], got[2]), (0.8125, 0.9375, 1.25));
}

/// TT-7 (TT-12a, TODAY): for counts 2 and 3 the elements past the count n reach the
/// rasterizer as 0; with PROJECTED, w carries the n-th element (the pixel stage divides by it).
#[test]
fn tt7_elements_past_the_count_are_zero() {
    for (name, m) in matrices() {
        for e in COORDS {
            for n in 2..=3u32 {
                for projected in [false, true] {
                    let flags = n | if projected { ttff::PROJECTED } else { 0 };
                    let t = texture_matrix(&m, flags, 4);
                    let out: [f32; 4] =
                        std::array::from_fn(|k| (0..4).map(|i| e[i] * t[i][k]).sum());
                    let r = rule(&m, n as usize, false, e);
                    assert!(
                        out[n as usize..3].iter().all(|&x| x == 0.0),
                        "{name} flags {flags:#x}: {out:?}"
                    );
                    let w = if projected { r[n as usize - 1] } else { 0.0 };
                    assert!(close(out[3], w), "{name} flags {flags:#x} w: {out:?}");
                }
            }
        }
    }
}

/// TT-12b (TODAY): PROJECTED with a count of 0 or 1 applies no matrix and puts the last
/// supplied element in w, which the pixel stage divides by; TT-12e keeps TT-8's choice for
/// counts above 4, with or without PROJECTED: the identity, and the pixel stage still divides
/// by w.
#[test]
fn tt8_tt12b_projected_without_a_count_and_counts_above_four() {
    for (name, m) in matrices() {
        for flags in [5, 6, 0xff, 5 | ttff::PROJECTED, 0xff | ttff::PROJECTED] {
            for coords in 1..=4 {
                assert_eq!(
                    texture_matrix(&m, flags, coords),
                    IDENTITY,
                    "{name} flags {flags:#x}"
                );
            }
        }
        for e in COORDS {
            assert_eq!(pipeline(&m, 5, e, 4), e, "{name}");
            for n in 1..=4 {
                for flags in [ttff::PROJECTED, ttff::COUNT1 | ttff::PROJECTED] {
                    let got = pipeline(&m, flags, input(e, n), n as u32);
                    let w = e[n - 1];
                    let want: [f32; 4] =
                        std::array::from_fn(|k| if k < n { e[k] / w } else { 0.0 });
                    let want = [want[0], want[1], want[2], 1.0];
                    assert_eq!(got, want, "{name} flags {flags:#x} n {n}");
                }
            }
        }
    }
}

/// The input coordinate of ttprobe (d3d9-tables.md TT-12): the first n of these.
const PROBE: [f32; 4] = [0.5, 0.25, 2.0, 4.0];

/// One line of build A's ttprobe 2 record: the matrix (T, S or the identity), n, the vertex
/// and pixel modes, the flags, and the `raw` or `texel` values.
struct Case<'a> {
    /// The record's matrix name: "T", "S" or "I" (the identity).
    matrix: &'a str,
    /// ttprobe 3's coordinate source ("none", "set1" or "campos"); empty for ttprobe 2.
    src: &'a str,
    m: Matrix,
    n: usize,
    vs: &'a str,
    ps: &'a str,
    flags: u32,
    raw: bool,
    values: Vec<f32>,
}

fn record() -> Vec<Case<'static>> {
    let mut t = IDENTITY;
    t[3] = [0.1, 0.2, 0.3, 1.4];
    let mut s = IDENTITY;
    for (i, v) in [2.0, 3.0, 4.0, 5.0].into_iter().enumerate() {
        s[i][i] = v;
    }
    include_str!("../../../docs/specs/probes/sbtt/records/A-ttprobe2.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let mut w: Vec<&str> = l.split_whitespace().collect();
            let (matrix, m) = match w[0] {
                "m=T" => ("T", t),
                "m=S" => ("S", s),
                _ => ("I", IDENTITY),
            };
            if w[0].starts_with("m=") {
                w.remove(0);
            }
            assert_eq!(w[4], "hr=00000000", "{l}");
            Case {
                matrix,
                src: "",
                m,
                n: w[0].trim_start_matches("n=").parse().unwrap(),
                vs: w[1],
                ps: w[2],
                flags: u32::from_str_radix(w[3].trim_start_matches("flags=0x"), 16).unwrap(),
                raw: w[5] == "raw",
                values: w[6..].iter().map(|v| v.parse().unwrap()).collect(),
            }
        })
        .collect()
}

/// The pixel shader version of a ttprobe pixel mode (None: the fixed-function pipeline).
fn ps_version(mode: &str) -> Option<(u8, u8)> {
    match mode {
        "ff" => None,
        "ps_1_1" => Some((1, 1)),
        "ps_1_3" => Some((1, 3)),
        "ps_1_4" => Some((1, 4)),
        "ps_2_0" | "raw_2_0" => Some((2, 0)),
        "ps_3_0" | "raw_3_0" => Some((3, 0)),
        _ => panic!("pixel mode {mode}"),
    }
}

/// What a case's line shows for the coordinate `out` that reaches the pixel stage: the
/// coordinate itself (`raw`, a ps_2_0 or ps_3_0 that writes it), or for `texel` lines the
/// coordinate in texels of ttprobe's 256 x 256 texture (texel (x, y) holds x and y; point
/// filtering, clamp addressing), divided by w where the pixel stage divides (TT-12c), an
/// element that is 0 staying 0 (TT-12f, TT-12g).
fn shown(c: &Case, out: [f32; 4]) -> Vec<f32> {
    if c.raw {
        return out.to_vec();
    }
    let divide = |x: f32| if x == 0.0 { 0.0 } else { x / out[3] };
    let (u, v) = if ps_divides(ps_version(c.ps), c.flags) {
        (divide(out[0]), divide(out[1]))
    } else {
        (out[0], out[1])
    };
    [u, v].map(|x| x * 256.0).to_vec()
}

/// TT-T2's texel boundaries: the coordinates of matrix T whose exact decimal value times 256 is
/// a texel boundary k, as (n, source, vertex mode, pixel mode, flags, element, k): the three
/// TT-T2 names in ttprobe 2's record and the three TT-T3 names in ttprobe 3's. The float
/// result lies on either side of k by rounding alone, so the record may give texel k - 1 or k.
const T_BOUNDARIES: [(usize, &str, &str, &str, u32, usize, f32); 6] = [
    (4, "", "ff", "ff", 0x103, 0, 72.0),
    (4, "", "ff", "ff", 0x103, 1, 84.0),
    (4, "", "ff", "ff", 0x104, 1, 48.0),
    (3, "campos", "ff", "ff", 0x102, 0, 128.0),
    (3, "campos", "ff", "ff", 0x103, 0, 32.0),
    (3, "campos", "ff", "ff", 0x103, 1, 64.0),
];

/// A `raw` value within the record's four decimals; a texel exactly the record's, except at
/// one of TT-T2's named boundaries of matrix T, where a model value within 1e-3 of k accepts
/// texel k - 1 or k.
fn matches_record(c: &Case, got: &[f32]) -> bool {
    got.len() == c.values.len()
        && got.iter().zip(&c.values).enumerate().all(|(j, (&g, &w))| {
            if c.raw {
                return (g - w).abs() <= 6e-5;
            }
            if g.floor().clamp(0.0, 255.0) == w {
                return true;
            }
            c.matrix == "T"
                && T_BOUNDARIES.iter().any(|&(n, src, vs, ps, flags, e, k)| {
                    (n, src, vs, ps, flags, e) == (c.n, c.src, c.vs, c.ps, c.flags, j)
                        && (g - k).abs() <= 1e-3
                        && (w == k - 1.0 || w == k)
                })
        })
}

/// TT-T2 (TT-12a, TT-12b, TT-12c; TODAY until WP-27): every fixed-function vertex processing
/// line of build A's ttprobe 2 record (identity, T and S; flags 0 to 4 and 0x100 to 0x104;
/// n = 1 to 4; every pixel mode) through [`texture_matrix`] and [`ps_divides`] gives the
/// record's `raw` or `texel` values.
#[test]
fn tt_t2_fixed_function_cases_of_the_record() {
    let mut checked = 0;
    for c in record().iter().filter(|c| c.vs == "ff") {
        let t = texture_matrix(&c.m, c.flags, c.n as u32);
        let e = input(PROBE, c.n);
        let out: [f32; 4] = std::array::from_fn(|k| (0..4).map(|i| e[i] * t[i][k]).sum());
        let got = shown(c, out);
        assert!(
            matches_record(c, &got),
            "n={} {} flags={:#x} m={:?}: {got:?} vs {:?}",
            c.n,
            c.ps,
            c.flags,
            c.m[3],
            c.values
        );
        checked += 1;
    }
    assert_eq!(checked, 4 * 8 * 10 + 2 * 4 * 2 * 10);
}

/// TT-12c and TT-13 (MS; TODAY for the record), every vertex-shader line of the record: the
/// shader reads the input expanded as TT-13 says (the declaration's FLOATn formats, whose
/// missing elements read (0, 0, 1)), and the pixel stage divides where [`ps_divides`] says
/// (TT-12c), whatever the count. The model takes the shader's output to be that input, so no
/// device code runs here: TT-10 and TT-12d (no texture matrix with a vertex shader) are covered
/// by the device on the board, not by this test.
#[test]
fn tt12c_tt13_vertex_shader_cases_of_the_record() {
    use vmmate_d3d9::fvf::{decltype, dxgi_format};
    // DXGI R32_FLOAT, R32G32_FLOAT, R32G32B32_FLOAT, R32G32B32A32_FLOAT: Direct3D 11 reads the
    // missing elements of these as (0, 0, 1)
    let formats = [
        decltype::FLOAT1,
        decltype::FLOAT2,
        decltype::FLOAT3,
        decltype::FLOAT4,
    ]
    .map(|t| dxgi_format(t).unwrap());
    assert_eq!(formats, [41, 16, 6, 2]);
    let mut checked = 0;
    for c in record().iter().filter(|c| c.vs != "ff") {
        let got = shown(c, input(PROBE, c.n));
        assert!(
            matches_record(c, &got),
            "n={} {} {} flags={:#x}: {got:?} vs {:?}",
            c.n,
            c.vs,
            c.ps,
            c.flags,
            c.values
        );
        checked += 1;
    }
    assert_eq!(checked, 3 * 4 * 8 * 10);
}

/// A fixed-function state drawing stage 0 from a 2-element set, with a texture bound.
fn stage0_state(position: Position) -> State {
    let mut tss = d3d::default_stage_states();
    tss[0][tss::TEXTURETRANSFORMFLAGS] = ttff::COUNT2;
    let mut textures = [SamplerDim::None; 8];
    textures[0] = SamplerDim::Tex2D;
    State {
        rs: d3d::default_render_states(),
        tss,
        vertex: VertexInputs {
            position,
            normal: true,
            texcoords: [2, 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        },
        textures,
        transforms: Transforms::default(),
        material: Material::default(),
        lights: [None; 8],
    }
}

/// Whether the generated vertex shader reads stage 0's texture matrix from the
/// fixed-function constant buffer.
fn reads_texture_matrix(s: &State) -> bool {
    let msl = vmmate_dxbc::msl::translate(&vs(&vs_key(&s.inputs())))
        .unwrap()
        .source;
    msl.contains(&format!("[{}]", ff_vs::TEXTURE_MATRICES))
}

/// Build A's ttprobe 3 part 3 record (TT-12f, TT-12g): the matrix (T or the identity), the
/// coordinate source, the vertex and pixel modes, the flags, and the `raw` or `texel` values.
/// n is the number of elements the source supplies: 0 for a missing set, 3 for a generated one.
fn record3() -> Vec<Case<'static>> {
    let mut t = IDENTITY;
    t[3] = [0.1, 0.2, 0.3, 1.4];
    include_str!("../../../docs/specs/probes/sbtt/records/A-ttprobe3-part3.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            let (matrix, m) = match w[0] {
                "m=T" => ("T", t),
                "m=I" => ("I", IDENTITY),
                _ => panic!("{l}"),
            };
            let src = w[1].trim_start_matches("src=");
            assert_eq!(w[5], "hr=00000000", "{l}");
            Case {
                matrix,
                src,
                m,
                n: if src == "campos" { 3 } else { 0 },
                vs: w[2],
                ps: w[3],
                flags: u32::from_str_radix(w[4].trim_start_matches("flags=0x"), 16).unwrap(),
                raw: w[6] == "raw",
                values: w[7..].iter().map(|v| v.parse().unwrap()).collect(),
            }
        })
        .collect()
}

/// TT-T3 (TT-12f, TT-12g; TODAY until WP-27): every `src=` line of ttprobe 3's part 3 record.
/// A set the vertex does not supply (no TEXCOORD element, `src=none`; a TEXCOORD0-only vertex
/// read with `D3DTSS_TEXCOORDINDEX` 1, `src=set1`) is written by the vertex shader as
/// (0, 0, 0, 0) with no matrix; a `D3DTSS_TCI_CAMERASPACEPOSITION` coordinate, camera-space
/// position (0, 0, 0.5) at the probed pixel, goes through the constants the device uploads as a
/// supplied coordinate of 3 elements. The pixel stage's division keeps 0 elements 0 (the
/// generated pixel shader does so too), so every value is finite and no NaN reaches the
/// sampler.
#[test]
fn tt_t3_missing_sets_and_generated_coordinates_of_the_record() {
    let column = |c: &[[f32; 4]], k: usize| c[ff_vs::TEXTURE_MATRICES as usize + k];
    let mut checked = 0;
    for c in &record3() {
        let at = format!("m={} src={} {} flags={:#x}", c.matrix, c.src, c.ps, c.flags);
        let mut s = stage0_state(Position::Xyz);
        s.tss[0][tss::TEXTURETRANSFORMFLAGS] = c.flags;
        s.transforms.texture[0] = c.m;
        let out = match c.src {
            "none" | "set1" => {
                if c.src == "none" {
                    s.vertex.texcoords = [0; 8];
                } else {
                    s.tss[0][tss::TEXCOORDINDEX] = 1;
                }
                assert_eq!(vs_key(&s.inputs()).tex[0], TexSource::Zero, "{at}");
                stage0_constant(&s).unwrap_or_else(|| panic!("{at}"))
            }
            "campos" => {
                s.tss[0][tss::TEXCOORDINDEX] = tci::CAMERASPACEPOSITION;
                let consts = vs_constants(&s.inputs());
                let g = [0.0, 0.0, 0.5, 1.0];
                std::array::from_fn(|k| (0..4).map(|i| g[i] * column(&consts, k)[i]).sum())
            }
            other => panic!("source {other}"),
        };
        let got = shown(c, out);
        assert!(got.iter().all(|x| x.is_finite()), "{at}: {got:?}");
        assert!(matches_record(c, &got), "{at}: {got:?} vs {:?}", c.values);
        checked += 1;
    }
    assert_eq!(checked, 120);
    let mut s = stage0_state(Position::Xyz);
    s.tss[0][tss::TEXTURETRANSFORMFLAGS] = ttff::COUNT1 | ttff::PROJECTED;
    let msl = vmmate_dxbc::msl::translate(&ps(&ps_key(&s.inputs(), 0, Fog::None)))
        .unwrap()
        .source;
    assert!(keeps_zero_elements(&msl), "{msl}");
}

/// The constant the generated vertex shader writes to stage 0's coordinate, read from its
/// MSL, when it writes one constant there and nothing else (no matrix); None otherwise.
fn stage0_constant(s: &State) -> Option<[f32; 4]> {
    let msl = vmmate_dxbc::msl::translate(&vs(&vs_key(&s.inputs())))
        .unwrap()
        .source;
    let writes: Vec<&str> = msl
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("o[3]"))
        .collect();
    let [write] = writes[..] else {
        return None;
    };
    let bits = write
        .strip_prefix("o[3].xyzw = (as_type<float4>(uint4(")?
        .strip_suffix("))).xyzw;")?;
    let v: Vec<f32> = bits
        .split(", ")
        .map(|x| {
            let x = x.trim_start_matches("0x").trim_end_matches('u');
            f32::from_bits(u32::from_str_radix(x, 16).unwrap())
        })
        .collect();
    v.try_into().ok()
}

/// Whether a translated pixel shader's MSL divides a texture coordinate `v` by its w with an
/// element that is 0 kept at 0 (TT-12f, TT-12g): `q = v / v.w`, `m = (v == 0)`, then
/// `select(q, 0, m)`, which is Metal's `movc m, 0, q`: 0 where the element is 0, q elsewhere.
fn keeps_zero_elements(msl: &str) -> bool {
    const ZERO: &str = "as_type<float4>(uint4(0x0u, 0x0u, 0x0u, 0x0u))";
    let lines: Vec<&str> = msl.lines().map(str::trim).collect();
    let split = |l: &str| {
        l.split_once(".xyzw = ")
            .map(|(r, e)| (r.to_string(), e.to_string()))
    };
    lines.windows(3).any(|w| {
        let (Some((q, div)), Some((m, eq)), Some((_, select))) =
            (split(w[0]), split(w[1]), split(w[2]))
        else {
            return false;
        };
        let Some(v) = div
            .strip_prefix("((")
            .and_then(|d| d.split_once(".xyzw / "))
            .map(|(v, _)| v.to_string())
        else {
            return false;
        };
        div == format!("(({v}.xyzw / {v}.wwww)).xyzw;")
            && eq
                == format!(
                    "(as_type<float4>(select(uint4(0u), uint4(0xffffffffu), {v}.xyzw == {ZERO}))).xyzw;"
                )
            && select == format!("(select({q}.xyzw, {ZERO}, as_type<uint4>({m}.xyzw) != 0u)).xyzw;")
    })
}

/// TT-12f and TT-12g through ps_1_1 and ps_1_3: a projected `tex` (TT-11, TT-12c) divides
/// with the elements that are 0 kept at 0, as the fixed-function pixel shader does
/// (TT-T3); without PROJECTED it does not divide.
#[test]
fn tt12f_tt12g_ps_1_x_projected_tex_keeps_zero_elements() {
    for version in ["ps_1_1", "ps_1_3"] {
        let p = vmmate_d3d9::sm::parse(&sm_common::asm(&format!("{version}; tex t0; mov r0, t0")))
            .unwrap();
        for projected in [0, 1] {
            let mut v = vmmate_d3d9::abi::PsVariant {
                projected,
                ..Default::default()
            };
            v.sampler_dims[0] = SamplerDim::Tex2D;
            let (code, _) = vmmate_d3d9::sm::translate_ps(&p, &v).unwrap();
            let msl = vmmate_dxbc::msl::translate(&code).unwrap().source;
            assert_eq!(
                keeps_zero_elements(&msl),
                projected == 1,
                "{version} {projected}: {msl}"
            );
            assert_eq!(
                msl.contains(".wwww"),
                projected == 1,
                "{version} {projected}: {msl}"
            );
        }
    }
}

/// TT-4: the transform applies to untransformed vertices only; the vertex shader for
/// pre-transformed (XYZRHW) vertices passes the coordinate without reading the matrix.
#[test]
fn tt4_pretransformed_vertices_are_not_transformed() {
    assert!(reads_texture_matrix(&stage0_state(Position::Xyz)));
    assert!(!reads_texture_matrix(&stage0_state(Position::Transformed)));
}

/// TT-5: generated coordinates have three elements before the transform, so with COUNT3 rows
/// 0 to 2 multiply them and row 3 (the translation) is added; a 2-element set takes rows 0 and
/// 1 and adds row 2 (TT-6).
#[test]
fn tt5_generated_coordinates_have_three_elements() {
    let mut m = IDENTITY;
    m[2] = [0.125, 0.375, 1.0, 0.0];
    m[3] = [0.25, 0.5, 0.75, 1.0];
    let column = |c: &[[f32; 4]], k: usize| c[ff_vs::TEXTURE_MATRICES as usize + k];
    for generated in [
        tci::CAMERASPACENORMAL,
        tci::CAMERASPACEPOSITION,
        tci::CAMERASPACEREFLECTIONVECTOR,
        tci::SPHEREMAP,
    ] {
        let mut s = stage0_state(Position::Xyz);
        s.tss[0][tss::TEXCOORDINDEX] = generated;
        s.tss[0][tss::TEXTURETRANSFORMFLAGS] = ttff::COUNT3;
        s.transforms.texture[0] = m;
        let c = vs_constants(&s.inputs());
        let want = texture_matrix(&m, ttff::COUNT3, 3);
        let columns: [[f32; 4]; 4] = std::array::from_fn(|k| column(&c, k));
        let want: [[f32; 4]; 4] = std::array::from_fn(|k| std::array::from_fn(|i| want[i][k]));
        assert_eq!(columns, want, "{generated:#x}");
        assert_eq!(column(&c, 0), [1.0, 0.0, 0.125, 0.25], "{generated:#x}");
    }
    let mut s = stage0_state(Position::Xyz);
    s.tss[0][tss::TEXTURETRANSFORMFLAGS] = ttff::COUNT3;
    s.transforms.texture[0] = m;
    let c = vs_constants(&s.inputs());
    assert_eq!(column(&c, 0), [1.0, 0.0, 0.0, 0.125], "a 2-element set");
}

/// TT-12b through the constant builder: with count 0 or 1 the matrix the vertex shader reads
/// depends on how many elements the set supplies, which the device takes from the
/// declaration's FLOATn (`VertexInputs::texcoords`). For a set of 1 to 4 elements read as
/// TT-13 expands it, the shader's `dp4`s give the supplied elements, 0 after them (w
/// included) and, with PROJECTED, w = the last supplied element.
#[test]
fn tt12b_counts_0_and_1_take_the_set_size_from_the_declaration() {
    let m = matrices()[3].1;
    let column = |c: &[[f32; 4]], k: usize| c[ff_vs::TEXTURE_MATRICES as usize + k];
    let e = COORDS[1];
    for flags in [
        ttff::DISABLE,
        ttff::COUNT1,
        ttff::DISABLE | ttff::PROJECTED,
        ttff::COUNT1 | ttff::PROJECTED,
    ] {
        for n in 1..=4u8 {
            let mut s = stage0_state(Position::Xyz);
            s.vertex.texcoords[0] = n;
            s.tss[0][tss::TEXTURETRANSFORMFLAGS] = flags;
            s.transforms.texture[0] = m;
            let c = vs_constants(&s.inputs());
            let at = format!("flags={flags:#x} n={n}");
            let n = usize::from(n);
            let x = input(e, n);
            let got: [f32; 4] =
                std::array::from_fn(|k| (0..4).map(|i| x[i] * column(&c, k)[i]).sum());
            let mut want: [f32; 4] = std::array::from_fn(|k| if k < n { e[k] } else { 0.0 });
            if flags & ttff::PROJECTED != 0 {
                want[3] = e[n - 1];
            }
            assert_eq!(got, want, "{at}");
        }
    }
}
