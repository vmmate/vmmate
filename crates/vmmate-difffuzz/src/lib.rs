//! Host-side differential and oracle fuzzing for vmmate's Rust modules (see
//! docs/designs/diff-fuzz.md).
//!
//! The engine-run targets (bcrypt, XInput, the GDI engine, WIC) compare ours with Wine's code in
//! two processes (scripts/diff-fuzz.py, tests/engine/difffuzz). A module Wine has no working
//! counterpart for gets an independent oracle here instead: Direct2D's CombineWithGeometry is
//! E_NOTIMPL in Wine's d2d1, so `tests/d2dgeom_oracle.rs` checks vmmate-d2dgeom against point
//! membership (winding numbers under each operand's fill rule, combined by the operation).
//!
//! This library holds what such oracles share: a seeded generator and the geometry predicates.

/// SplitMix64: a seeded, reproducible stream (case `i` of seed `s` is the same everywhere).
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    /// The stream for case `idx` of `seed`.
    pub fn new(seed: u64, idx: u64) -> Self {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ idx.wrapping_add(1).wrapping_mul(0xd1b5_4a32_d192_ed03))
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n` > 0).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }

    /// Uniform in `[lo, hi)`.
    pub fn f64_in(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64 * (hi - lo)
    }
}

/// Figures as runs of points: `lens[i]` points each, closed (the closing edge is implicit).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Shape {
    pub points: Vec<[f32; 2]>,
    pub lens: Vec<u32>,
}

impl Shape {
    /// Each figure's edges, the closing one included.
    pub fn edges(&self) -> impl Iterator<Item = ([f64; 2], [f64; 2])> + '_ {
        let mut at = 0usize;
        self.lens.iter().flat_map(move |&n| {
            let run = &self.points[at..at + n as usize];
            at += n as usize;
            (0..run.len()).map(move |i| {
                let p = run[i];
                let q = run[(i + 1) % run.len()];
                ([p[0] as f64, p[1] as f64], [q[0] as f64, q[1] as f64])
            })
        })
    }

    /// The winding number of `p` (counter-clockwise positive, y up).
    pub fn winding(&self, p: [f64; 2]) -> i32 {
        let mut w = 0;
        for (a, b) in self.edges() {
            if a[1] <= p[1] {
                if b[1] > p[1] && cross(a, b, p) > 0.0 {
                    w += 1;
                }
            } else if b[1] <= p[1] && cross(a, b, p) < 0.0 {
                w -= 1;
            }
        }
        w
    }

    /// The distance from `p` to the nearest edge (infinity without edges).
    pub fn edge_distance(&self, p: [f64; 2]) -> f64 {
        self.edges()
            .map(|(a, b)| seg_distance(a, b, p))
            .fold(f64::INFINITY, f64::min)
    }

    /// The bounding box `[min_x, min_y, max_x, max_y]`, None when empty.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        let mut it = self.points.iter();
        let f = it.next()?;
        let mut b = [f[0] as f64, f[1] as f64, f[0] as f64, f[1] as f64];
        for p in it {
            b[0] = b[0].min(p[0] as f64);
            b[1] = b[1].min(p[1] as f64);
            b[2] = b[2].max(p[0] as f64);
            b[3] = b[3].max(p[1] as f64);
        }
        Some(b)
    }
}

/// D2D1_FILL_MODE membership: ALTERNATE (even-odd) or WINDING (non-zero).
pub fn inside(winding: i32, winding_rule: bool) -> bool {
    if winding_rule {
        winding != 0
    } else {
        winding & 1 != 0
    }
}

fn cross(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (p[0] - a[0]) * (b[1] - a[1])
}

fn seg_distance(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> f64 {
    let d = [b[0] - a[0], b[1] - a[1]];
    let l2 = d[0] * d[0] + d[1] * d[1];
    let t = if l2 > 0.0 {
        (((p[0] - a[0]) * d[0] + (p[1] - a[1]) * d[1]) / l2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let q = [a[0] + t * d[0] - p[0], a[1] + t * d[1] - p[1]];
    (q[0] * q[0] + q[1] * q[1]).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winding_of_a_square_and_a_hole() {
        let s = Shape {
            points: vec![
                [0.0, 0.0],
                [4.0, 0.0],
                [4.0, 4.0],
                [0.0, 4.0],
                [1.0, 1.0],
                [1.0, 3.0],
                [3.0, 3.0],
                [3.0, 1.0],
            ],
            lens: vec![4, 4],
        };
        assert_eq!(s.winding([0.5, 0.5]), 1);
        assert_eq!(s.winding([2.0, 2.0]), 0);
        assert_eq!(s.winding([5.0, 2.0]), 0);
        assert!((s.edge_distance([2.0, 2.0]) - 1.0).abs() < 1e-12);
        assert!(inside(-2, true) && !inside(-2, false));
    }

    #[test]
    fn rng_is_reproducible() {
        let (mut a, mut b) = (Rng::new(7, 3), Rng::new(7, 3));
        assert_eq!(a.next_u64(), b.next_u64());
        assert_ne!(Rng::new(7, 3).next_u64(), Rng::new(7, 4).next_u64());
    }
}
