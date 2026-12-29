//! 4x4 matrices for the fixed-function layer: column-major `[f32; 16]` like GL
//! (`m[col * 4 + row]`), built in f64 where GL specifies doubles (glOrtho, glFrustum).

pub type Mat = [f32; 16];

pub const IDENTITY: Mat = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

/// `a * b` (b applied first).
pub fn mul(a: &Mat, b: &Mat) -> Mat {
    let mut r = [0.0f32; 16];
    for c in 0..4 {
        for row in 0..4 {
            let mut s = 0.0;
            for k in 0..4 {
                s += a[k * 4 + row] * b[c * 4 + k];
            }
            r[c * 4 + row] = s;
        }
    }
    r
}

/// `m * v`.
pub fn transform(m: &Mat, v: [f32; 4]) -> [f32; 4] {
    let mut r = [0.0f32; 4];
    for (row, out) in r.iter_mut().enumerate() {
        *out = m[row] * v[0] + m[4 + row] * v[1] + m[8 + row] * v[2] + m[12 + row] * v[3];
    }
    r
}

pub fn transpose(m: &Mat) -> Mat {
    let mut r = [0.0f32; 16];
    for c in 0..4 {
        for row in 0..4 {
            r[c * 4 + row] = m[row * 4 + c];
        }
    }
    r
}

pub fn translate(x: f32, y: f32, z: f32) -> Mat {
    let mut m = IDENTITY;
    m[12] = x;
    m[13] = y;
    m[14] = z;
    m
}

pub fn scale(x: f32, y: f32, z: f32) -> Mat {
    let mut m = IDENTITY;
    m[0] = x;
    m[5] = y;
    m[10] = z;
    m
}

/// glRotate: `angle` degrees about (x, y, z).
pub fn rotate(angle: f32, x: f32, y: f32, z: f32) -> Mat {
    let len = (x * x + y * y + z * z).sqrt();
    if len == 0.0 {
        return IDENTITY;
    }
    let (x, y, z) = (x / len, y / len, z / len);
    let (s, c) = angle.to_radians().sin_cos();
    let t = 1.0 - c;
    [
        x * x * t + c,
        y * x * t + z * s,
        x * z * t - y * s,
        0.0,
        x * y * t - z * s,
        y * y * t + c,
        y * z * t + x * s,
        0.0,
        x * z * t + y * s,
        y * z * t - x * s,
        z * z * t + c,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
    ]
}

pub fn ortho(l: f64, r: f64, b: f64, t: f64, n: f64, f: f64) -> Mat {
    let mut m = IDENTITY;
    m[0] = (2.0 / (r - l)) as f32;
    m[5] = (2.0 / (t - b)) as f32;
    m[10] = (-2.0 / (f - n)) as f32;
    m[12] = (-(r + l) / (r - l)) as f32;
    m[13] = (-(t + b) / (t - b)) as f32;
    m[14] = (-(f + n) / (f - n)) as f32;
    m
}

pub fn frustum(l: f64, r: f64, b: f64, t: f64, n: f64, f: f64) -> Mat {
    let mut m = [0.0f32; 16];
    m[0] = (2.0 * n / (r - l)) as f32;
    m[5] = (2.0 * n / (t - b)) as f32;
    m[8] = ((r + l) / (r - l)) as f32;
    m[9] = ((t + b) / (t - b)) as f32;
    m[10] = (-(f + n) / (f - n)) as f32;
    m[11] = -1.0;
    m[14] = (-2.0 * f * n / (f - n)) as f32;
    m
}

/// The normal matrix: inverse transpose of the upper-left 3x3 of `m`, column-major
/// `[f32; 9]` (GLSL mat3). Singular matrices give the plain 3x3.
pub fn normal_matrix(m: &Mat) -> [f32; 9] {
    let col = |c: usize| [m[c * 4], m[c * 4 + 1], m[c * 4 + 2]];
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let (a0, a1, a2) = (col(0), col(1), col(2));
    let (c0, c1, c2) = (cross(a1, a2), cross(a2, a0), cross(a0, a1));
    let det = a0[0] * c0[0] + a0[1] * c0[1] + a0[2] * c0[2];
    if det == 0.0 {
        return [
            a0[0], a0[1], a0[2], a1[0], a1[1], a1[2], a2[0], a2[1], a2[2],
        ];
    }
    let i = 1.0 / det;
    [
        c0[0] * i,
        c0[1] * i,
        c0[2] * i,
        c1[0] * i,
        c1[1] * i,
        c1[2] * i,
        c2[0] * i,
        c2[1] * i,
        c2[2] * i,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: &[f32], b: &[f32]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5)
    }

    #[test]
    fn matrices_match_the_gl_spec() {
        // glOrtho(0, 8, 0, 8, -1, 1) maps (8, 8) to (1, 1).
        let o = ortho(0.0, 8.0, 0.0, 8.0, -1.0, 1.0);
        assert!(close(
            &transform(&o, [8.0, 8.0, 0.0, 1.0]),
            &[1.0, 1.0, 0.0, 1.0]
        ));
        // T * S scales first: (1, 1) -> (2, 3) -> (3, 5).
        let m = mul(&translate(1.0, 2.0, 0.0), &scale(2.0, 3.0, 1.0));
        assert!(close(
            &transform(&m, [1.0, 1.0, 0.0, 1.0]),
            &[3.0, 5.0, 0.0, 1.0]
        ));
        // 90 degrees about z: x axis to y axis.
        let r = rotate(90.0, 0.0, 0.0, 1.0);
        assert!(close(
            &transform(&r, [1.0, 0.0, 0.0, 1.0]),
            &[0.0, 1.0, 0.0, 1.0]
        ));
        // Frustum: the near plane's corner lands on the NDC corner after the divide.
        let f = frustum(-1.0, 1.0, -1.0, 1.0, 1.0, 10.0);
        let p = transform(&f, [1.0, 1.0, -1.0, 1.0]);
        assert!(close(
            &[p[0] / p[3], p[1] / p[3], p[2] / p[3]],
            &[1.0, 1.0, -1.0]
        ));
        // Normal matrix of a non-uniform scale is the inverse scale.
        let n = normal_matrix(&scale(2.0, 4.0, 1.0));
        assert!(close(&n, &[0.5, 0.0, 0.0, 0.0, 0.25, 0.0, 0.0, 0.0, 1.0]));
        assert!(close(&transpose(&transpose(&m)), &m));
    }
}
