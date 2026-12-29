//! Integer pixel rectangles in an effect graph's image space (D2D1_RECT_L semantics:
//! left/top inclusive, right/bottom exclusive). Kept in i64 so that inflating or offsetting
//! the "infinite" rectangle of a flood cannot overflow; clamped back to i32 at the ABI.

/// The bound used for "infinite" (a flood's output): D2D's own infinite rect is
/// {-2^31 .. 2^31 - 1}; anything at or beyond it reads as unbounded.
pub const INF: i64 = 1 << 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub l: i64,
    pub t: i64,
    pub r: i64,
    pub b: i64,
}

impl Rect {
    pub const EMPTY: Rect = Rect {
        l: 0,
        t: 0,
        r: 0,
        b: 0,
    };
    pub const INFINITE: Rect = Rect {
        l: -INF,
        t: -INF,
        r: INF - 1,
        b: INF - 1,
    };

    pub const fn new(l: i64, t: i64, r: i64, b: i64) -> Rect {
        Rect { l, t, r, b }
    }

    pub fn is_empty(&self) -> bool {
        self.r <= self.l || self.b <= self.t
    }

    pub fn is_infinite(&self) -> bool {
        self.l <= -INF || self.t <= -INF || self.r >= INF - 1 || self.b >= INF - 1
    }

    pub fn width(&self) -> i64 {
        (self.r - self.l).max(0)
    }

    pub fn height(&self) -> i64 {
        (self.b - self.t).max(0)
    }

    /// Clamp to the representable range (the infinite rect stays infinite).
    fn norm(self) -> Rect {
        let c = |v: i64| v.clamp(-INF, INF - 1);
        Rect {
            l: c(self.l),
            t: c(self.t),
            r: c(self.r),
            b: c(self.b),
        }
    }

    pub fn intersect(&self, o: &Rect) -> Rect {
        let r = Rect {
            l: self.l.max(o.l),
            t: self.t.max(o.t),
            r: self.r.min(o.r),
            b: self.b.min(o.b),
        };
        if r.is_empty() { Rect::EMPTY } else { r }
    }

    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        Rect {
            l: self.l.min(o.l),
            t: self.t.min(o.t),
            r: self.r.max(o.r),
            b: self.b.max(o.b),
        }
    }

    pub fn inflate(&self, n: i64) -> Rect {
        if self.is_empty() {
            return *self;
        }
        Rect {
            l: self.l - n,
            t: self.t - n,
            r: self.r + n,
            b: self.b + n,
        }
        .norm()
    }

    pub fn offset(&self, dx: i64, dy: i64) -> Rect {
        if self.is_empty() || self.is_infinite() {
            return *self;
        }
        Rect {
            l: self.l + dx,
            t: self.t + dy,
            r: self.r + dx,
            b: self.b + dy,
        }
        .norm()
    }

    pub fn contains(&self, x: i64, y: i64) -> bool {
        x >= self.l && x < self.r && y >= self.t && y < self.b
    }

    /// The smallest integer rect covering a float rect (D2D1_RECT_F: l, t, r, b).
    pub fn round_out(f: [f32; 4]) -> Rect {
        let lo = |v: f32| {
            if v.is_finite() {
                (v.floor() as i64).max(-INF)
            } else {
                -INF
            }
        };
        let hi = |v: f32| {
            if v.is_finite() {
                (v.ceil() as i64).min(INF - 1)
            } else {
                INF - 1
            }
        };
        let r = Rect {
            l: lo(f[0]),
            t: lo(f[1]),
            r: hi(f[2]),
            b: hi(f[3]),
        };
        if r.is_empty() { Rect::EMPTY } else { r }
    }

    /// The bounding box of this rect under the affine map `m` (D2D1_MATRIX_3X2_F order:
    /// _11 _12 _21 _22 _31 _32), rounded out. Infinite stays infinite.
    pub fn transform_bbox(&self, m: &[f32; 6]) -> Rect {
        if self.is_empty() || self.is_infinite() {
            return *self;
        }
        let pts = [
            (self.l, self.t),
            (self.r, self.t),
            (self.l, self.b),
            (self.r, self.b),
        ];
        let mut lo = [f64::INFINITY; 2];
        let mut hi = [f64::NEG_INFINITY; 2];
        for (x, y) in pts {
            let (x, y) = (x as f64, y as f64);
            let px = x * m[0] as f64 + y * m[2] as f64 + m[4] as f64;
            let py = x * m[1] as f64 + y * m[3] as f64 + m[5] as f64;
            lo = [lo[0].min(px), lo[1].min(py)];
            hi = [hi[0].max(px), hi[1].max(py)];
        }
        let c = |v: f64| v.clamp(-(INF as f64), (INF - 1) as f64) as i64;
        Rect {
            l: c(lo[0].floor()),
            t: c(lo[1].floor()),
            r: c(hi[0].ceil()),
            b: c(hi[1].ceil()),
        }
    }

    pub fn to_i32(&self) -> [i32; 4] {
        let c = |v: i64| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        [c(self.l), c(self.t), c(self.r), c(self.b)]
    }

    pub fn from_i32(v: [i32; 4]) -> Rect {
        let r = Rect {
            l: v[0] as i64,
            t: v[1] as i64,
            r: v[2] as i64,
            b: v[3] as i64,
        };
        if r.is_empty() { Rect::EMPTY } else { r }
    }
}

/// Inverse of a 3x2 affine matrix (None when singular).
pub fn invert_3x2(m: &[f32; 6]) -> Option<[f32; 6]> {
    let (a, b, c, d, e, f) = (
        m[0] as f64,
        m[1] as f64,
        m[2] as f64,
        m[3] as f64,
        m[4] as f64,
        m[5] as f64,
    );
    let det = a * d - b * c;
    if det.abs() < 1e-12 {
        return None;
    }
    let (ia, ib, ic, id) = (d / det, -b / det, -c / det, a / det);
    let ie = -(e * ia + f * ic);
    let if_ = -(e * ib + f * id);
    Some([
        ia as f32, ib as f32, ic as f32, id as f32, ie as f32, if_ as f32,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infinite_survives_inflate_and_offset() {
        assert!(Rect::INFINITE.inflate(10).is_infinite());
        assert!(Rect::INFINITE.offset(5, -5).is_infinite());
        assert_eq!(
            Rect::INFINITE.intersect(&Rect::new(1, 2, 3, 4)),
            Rect::new(1, 2, 3, 4)
        );
    }

    #[test]
    fn union_ignores_empty_and_intersection_can_be_empty() {
        let a = Rect::new(0, 0, 4, 4);
        assert_eq!(a.union(&Rect::EMPTY), a);
        assert_eq!(Rect::EMPTY.union(&a), a);
        assert!(a.intersect(&Rect::new(4, 0, 8, 4)).is_empty());
        assert_eq!(a.union(&Rect::new(2, 2, 6, 5)), Rect::new(0, 0, 6, 5));
    }

    #[test]
    fn round_out_and_bbox() {
        assert_eq!(Rect::round_out([0.5, 1.0, 2.2, 3.0]), Rect::new(0, 1, 3, 3));
        let rot90 = [0.0, 1.0, -1.0, 0.0, 10.0, 0.0];
        assert_eq!(
            Rect::new(0, 0, 4, 2).transform_bbox(&rot90),
            Rect::new(8, 0, 10, 4)
        );
        let inv = invert_3x2(&rot90).unwrap();
        assert_eq!(
            Rect::new(8, 0, 10, 4).transform_bbox(&inv),
            Rect::new(0, 0, 4, 2)
        );
        assert!(invert_3x2(&[0.0; 6]).is_none());
    }
}
