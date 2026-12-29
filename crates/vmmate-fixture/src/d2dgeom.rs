// `--d2d-geom`: Direct2D geometry booleans (ID2D1Geometry::CombineWithGeometry, ::Outline and
// ::Widen; Paint.NET's ColorRectangleControl): rectangles, an ellipse, a transformed operand and
// self-overlapping path figures under both fill modes, written into path geometries and checked
// by ComputeArea and GetFigureCount. Wine's d2d1 answers E_NOTIMPL unless vmmate-d2dgeom (in
// vmmate_d3d.dll; engine patch d2d1-geometry-booleans-through-vmmate-d2dgeom) is present.
// One line `d2dgeom: {...}` on stdout; exit 0 every case matched, 1 a wrong area or figure count,
// 2 E_NOTIMPL (no vmmate-d2dgeom), 3 setup failure.

use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows_core::Interface;
use windows_numerics::Matrix3x2;

fn rect(f: &ID2D1Factory1, l: f32, t: f32, r: f32, b: f32) -> windows_core::Result<ID2D1Geometry> {
    let rc = D2D_RECT_F {
        left: l,
        top: t,
        right: r,
        bottom: b,
    };
    // SAFETY: plain COM call with a valid rectangle.
    unsafe { f.CreateRectangleGeometry(&rc) }?.cast()
}

/// A path of `squares` (each as four corners), `fill` its fill mode.
fn squares(
    f: &ID2D1Factory1,
    sq: &[[f32; 4]],
    fill: D2D1_FILL_MODE,
) -> windows_core::Result<ID2D1Geometry> {
    // SAFETY: plain COM calls on objects made here.
    unsafe {
        let p = f.CreatePathGeometry()?;
        let s = p.Open()?;
        s.SetFillMode(fill);
        for &[l, t, r, b] in sq {
            s.BeginFigure(
                windows_numerics::Vector2 { X: l, Y: t },
                D2D1_FIGURE_BEGIN_FILLED,
            );
            let pts = [
                windows_numerics::Vector2 { X: r, Y: t },
                windows_numerics::Vector2 { X: r, Y: b },
                windows_numerics::Vector2 { X: l, Y: b },
            ];
            s.AddLines(&pts);
            s.EndFigure(D2D1_FIGURE_END_CLOSED);
        }
        s.Close()?;
        p.cast()
    }
}

/// `g` widened by `width` with `style` into a fresh path geometry: its area and figure count.
fn run_widen(
    f: &ID2D1Factory1,
    g: &ID2D1Geometry,
    width: f32,
    style: Option<&ID2D1StrokeStyle>,
) -> Run {
    // SAFETY: plain COM calls on objects made here.
    let r = unsafe {
        (|| -> windows_core::Result<(f32, u32)> {
            let p = f.CreatePathGeometry()?;
            let s = p.Open()?;
            g.Widen(width, style, None, 0.25, &s)?;
            s.Close()?;
            Ok((p.ComputeArea(None, 0.25)?, p.GetFigureCount()?))
        })()
    };
    match r {
        Ok((area, n)) => Run::Got(area, n),
        Err(e) => Run::Err(e),
    }
}

/// (name, a, b (None: Outline of a), mode, transform of b, area, area tolerance, figures)
type Case<'a> = (
    &'a str,
    &'a ID2D1Geometry,
    Option<&'a ID2D1Geometry>,
    D2D1_COMBINE_MODE,
    Option<&'a Matrix3x2>,
    f32,
    f32,
    u32,
);

enum Run {
    Got(f32, u32),
    Err(windows_core::Error),
}

/// `a` op `b` (None: Outline of `a`) into a fresh path geometry: its area and figure count.
fn run_op(
    f: &ID2D1Factory1,
    a: &ID2D1Geometry,
    b: Option<&ID2D1Geometry>,
    mode: D2D1_COMBINE_MODE,
    xf: Option<&Matrix3x2>,
) -> Run {
    // SAFETY: plain COM calls on objects made here; `xf` outlives the call.
    let r = unsafe {
        (|| -> windows_core::Result<(f32, u32)> {
            let p = f.CreatePathGeometry()?;
            let s = p.Open()?;
            match b {
                Some(b) => a.CombineWithGeometry(b, mode, xf.map(|m| m as *const _), 0.25, &s)?,
                None => a.Outline(xf.map(|m| m as *const _), 0.25, &s)?,
            }
            s.Close()?;
            Ok((p.ComputeArea(None, 0.25)?, p.GetFigureCount()?))
        })()
    };
    match r {
        Ok((area, n)) => Run::Got(area, n),
        Err(e) => Run::Err(e),
    }
}

pub fn run() -> i32 {
    // SAFETY: COM initialisation of this thread.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let f = match crate::d2dfx::d2d_factory() {
        Ok(f) => f,
        Err(msg) => {
            println!("d2dgeom: {{\"error\": {msg:?}}}");
            return 3;
        }
    };
    let setup = || -> windows_core::Result<_> {
        let a = rect(&f, 0.0, 0.0, 10.0, 10.0)?;
        let b = rect(&f, 5.0, 5.0, 15.0, 15.0)?;
        let hole = rect(&f, -2.0, -2.0, 2.0, 2.0)?;
        let e = D2D1_ELLIPSE {
            point: windows_numerics::Vector2 { X: 0.0, Y: 0.0 },
            radiusX: 10.0,
            radiusY: 10.0,
        };
        // SAFETY: plain COM call with a valid ellipse.
        let disc: ID2D1Geometry = unsafe { f.CreateEllipseGeometry(&e) }?.cast()?;
        let two_win = squares(
            &f,
            &[[0.0, 0.0, 4.0, 4.0], [0.0, 0.0, 4.0, 4.0]],
            D2D1_FILL_MODE_WINDING,
        )?;
        let two_alt = squares(
            &f,
            &[[0.0, 0.0, 4.0, 4.0], [0.0, 0.0, 4.0, 4.0]],
            D2D1_FILL_MODE_ALTERNATE,
        )?;
        let side = rect(&f, 2.0, 0.0, 6.0, 4.0)?;
        let props = D2D1_STROKE_STYLE_PROPERTIES1 {
            startCap: D2D1_CAP_STYLE_SQUARE,
            endCap: D2D1_CAP_STYLE_SQUARE,
            dashCap: D2D1_CAP_STYLE_FLAT,
            lineJoin: D2D1_LINE_JOIN_BEVEL,
            miterLimit: 10.0,
            dashStyle: D2D1_DASH_STYLE_DASH,
            dashOffset: 0.0,
            transformType: D2D1_STROKE_TRANSFORM_TYPE_NORMAL,
        };
        // SAFETY: plain COM call with valid properties.
        let dashed: ID2D1StrokeStyle = unsafe { f.CreateStrokeStyle(&props, None) }?.cast()?;
        // Geometry groups (Wine's group Simplify was a stub): the two overlapping squares as one group.
        let members = [Some(a.clone()), Some(b.clone())];
        // SAFETY: plain COM calls with live member geometries.
        let group_win: ID2D1Geometry =
            unsafe { f.CreateGeometryGroup(D2D1_FILL_MODE_WINDING, &members) }?.cast()?;
        // SAFETY: as above.
        let group_alt: ID2D1Geometry =
            unsafe { f.CreateGeometryGroup(D2D1_FILL_MODE_ALTERNATE, &members) }?.cast()?;
        Ok((
            a, b, hole, disc, two_win, two_alt, side, dashed, group_win, group_alt,
        ))
    };
    let (a, b, hole, disc, two_win, two_alt, side, dashed, group_win, group_alt) = match setup() {
        Ok(v) => v,
        Err(e) => {
            println!("d2dgeom: {{\"error\": \"setup {e}\"}}");
            return 3;
        }
    };
    let shift = Matrix3x2 {
        M11: 1.0,
        M12: 0.0,
        M21: 0.0,
        M22: 1.0,
        M31: 5.0,
        M32: 5.0,
    };
    let disc_area = std::f32::consts::PI * 100.0;
    // (name, a, b, mode, transform, area, area tolerance, figures)
    let cases: [Case<'_>; 12] = [
        // Group outline: WINDING is the union, ALTERNATE drops the overlap (the xor's two L shapes).
        (
            "group_outline_winding",
            &group_win,
            None,
            D2D1_COMBINE_MODE_UNION,
            None,
            175.0,
            0.01,
            1,
        ),
        (
            "group_outline_alternate",
            &group_alt,
            None,
            D2D1_COMBINE_MODE_UNION,
            None,
            150.0,
            0.01,
            2,
        ),
        // A group as either operand of a boolean: (a + b) minus the side square at (2,0)-(6,4).
        (
            "group_exclude",
            &group_win,
            Some(&side),
            D2D1_COMBINE_MODE_EXCLUDE,
            None,
            159.0,
            0.01,
            1,
        ),
        (
            "union",
            &a,
            Some(&b),
            D2D1_COMBINE_MODE_UNION,
            None,
            175.0,
            0.01,
            1,
        ),
        (
            "intersect",
            &a,
            Some(&b),
            D2D1_COMBINE_MODE_INTERSECT,
            None,
            25.0,
            0.01,
            1,
        ),
        (
            "xor",
            &a,
            Some(&b),
            D2D1_COMBINE_MODE_XOR,
            None,
            150.0,
            0.01,
            2,
        ),
        (
            "exclude",
            &a,
            Some(&b),
            D2D1_COMBINE_MODE_EXCLUDE,
            None,
            75.0,
            0.01,
            1,
        ),
        (
            "intersect_transformed",
            &a,
            Some(&a),
            D2D1_COMBINE_MODE_INTERSECT,
            Some(&shift),
            25.0,
            0.01,
            1,
        ),
        (
            "disc_minus_square",
            &disc,
            Some(&hole),
            D2D1_COMBINE_MODE_EXCLUDE,
            None,
            disc_area - 16.0,
            2.0,
            2,
        ),
        (
            "outline_winding",
            &two_win,
            None,
            D2D1_COMBINE_MODE_UNION,
            None,
            16.0,
            0.01,
            1,
        ),
        (
            "outline_alternate",
            &two_alt,
            None,
            D2D1_COMBINE_MODE_UNION,
            None,
            0.0,
            0.01,
            0,
        ),
        (
            "alternate_union_side",
            &two_alt,
            Some(&side),
            D2D1_COMBINE_MODE_UNION,
            None,
            16.0,
            0.01,
            1,
        ),
    ];
    let (mut wrong, mut missing) = (false, false);
    let mut parts = Vec::new();
    for (name, ga, gb, mode, xf, want, tol, figs) in cases {
        match run_op(&f, ga, gb, mode, xf) {
            Run::Got(area, n) => {
                let ok = (area - want).abs() <= tol && n == figs;
                wrong |= !ok;
                parts.push(format!(
                    "\"{name}\": \"{} area {area:.3} (want {want:.3}) figures {n} (want {figs})\"",
                    if ok { "ok" } else { "MISMATCH" }
                ));
            }
            Run::Err(e) => {
                if e.code() == E_NOTIMPL {
                    missing = true;
                } else {
                    wrong = true;
                }
                parts.push(format!("\"{name}\": \"error {:#010x}\"", e.code().0 as u32));
            }
        }
    }
    // A combine mode past EXCLUDE is E_INVALIDARG (the ABI's op 4 is Outline, never an app's mode).
    match run_op(&f, &a, Some(&a), D2D1_COMBINE_MODE(4), None) {
        Run::Err(e) if e.code() == E_INVALIDARG => {
            parts.push("\"bad_mode\": \"ok E_INVALIDARG\"".into())
        }
        Run::Err(e) if e.code() == E_NOTIMPL => {
            missing = true;
            parts.push("\"bad_mode\": \"error 0x80004001\"".into());
        }
        Run::Err(e) => {
            wrong = true;
            parts.push(format!(
                "\"bad_mode\": \"MISMATCH error {:#010x}\"",
                e.code().0 as u32
            ));
        }
        Run::Got(area, n) => {
            wrong = true;
            parts.push(format!(
                "\"bad_mode\": \"MISMATCH accepted: area {area:.3} figures {n}\""
            ));
        }
    }
    // Widen: a 10x10 square stroked 2 wide is a ring (miter joins: 144 - 64); bevel-joined
    // dashes of 2 widths on, 2 off along its 40-unit outline from a corner: 5 dashes of 4 x 2, the one over
    // the first corner (8..12) bevel-cut by half a unit square.
    let widen_cases: [(&str, Option<&ID2D1StrokeStyle>, f32, f32, u32); 2] = [
        ("widen_square", None, 80.0, 0.01, 2),
        ("widen_dashed", Some(&dashed), 39.5, 0.05, 5),
    ];
    for (name, style, want, tol, figs) in widen_cases {
        match run_widen(&f, &a, 2.0, style) {
            Run::Got(area, n) => {
                let ok = (area - want).abs() <= tol && n == figs;
                wrong |= !ok;
                parts.push(format!(
                    "\"{name}\": \"{} area {area:.3} (want {want:.3}) figures {n} (want {figs})\"",
                    if ok { "ok" } else { "MISMATCH" }
                ));
            }
            Run::Err(e) => {
                if e.code() == E_NOTIMPL {
                    missing = true;
                } else {
                    wrong = true;
                }
                parts.push(format!("\"{name}\": \"error {:#010x}\"", e.code().0 as u32));
            }
        }
    }
    // E_NOTIMPL is "not present"; any wrong answer outranks it.
    let code = if wrong {
        1
    } else if missing {
        2
    } else {
        0
    };
    println!("d2dgeom: {{{}, \"code\": {code}}}", parts.join(", "));
    code
}
