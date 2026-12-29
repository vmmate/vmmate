// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Region tests: every operation against a pixel model (the same point set) and the canonical
//! y-x banded form the X11 code produces (maximal spans per band, equal adjacent bands merged),
//! over seeded random regions. The rectangle-for-rectangle oracle against `server/region.c`
//! itself is `regiondiff` (docs/perf/tools/regiondiff/regiondiff.c, run by hand) and the ignored test `regiondiff_sequence` below.

use super::*;

const W: i32 = 48;
const H: i32 = 40;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: i32) -> i32 {
        (self.next() % n as u64) as i32
    }
}

type Bits = [[bool; W as usize]; H as usize];

fn bits(r: &Region) -> Bits {
    let mut b = [[false; W as usize]; H as usize];
    for x in r.rects() {
        for y in x.top.max(0)..x.bottom.min(H) {
            for xx in x.left.max(0)..x.right.min(W) {
                b[y as usize][xx as usize] = true;
            }
        }
    }
    b
}

/// The canonical banded rectangles of a pixel set.
fn canonical(b: &Bits) -> Vec<Rect> {
    let spans = |row: &[bool; W as usize]| {
        let mut v = Vec::new();
        let mut x = 0;
        while x < W {
            if row[x as usize] {
                let s = x;
                while x < W && row[x as usize] {
                    x += 1;
                }
                v.push((s, x));
            } else {
                x += 1;
            }
        }
        v
    };
    let mut out: Vec<Rect> = Vec::new();
    let mut y = 0;
    while y < H {
        let s = spans(&b[y as usize]);
        if s.is_empty() {
            y += 1;
            continue;
        }
        let mut y2 = y + 1;
        while y2 < H && spans(&b[y2 as usize]) == s {
            y2 += 1;
        }
        for (l, r) in s {
            out.push(Rect::new(l, y, r, y2));
        }
        y = y2;
    }
    out
}

fn random_rect(rng: &mut Rng) -> Rect {
    let l = rng.below(W - 1);
    let t = rng.below(H - 1);
    Rect::new(l, t, l + 1 + rng.below(W - l), t + 1 + rng.below(H - t))
}

/// A random region built from unions of rectangles (always canonical, like the server's).
fn random_region(rng: &mut Rng) -> Region {
    let mut r = Region::new();
    for _ in 0..rng.below(6) {
        let mut x = Region::new();
        x.set_rect(&random_rect(rng));
        r = r.union(&x).unwrap();
    }
    r
}

fn check(r: &Region, want: &Bits, what: &str) {
    let got = bits(r);
    assert_eq!(&got, want, "{what}: point set");
    assert_eq!(r.rects(), canonical(want).as_slice(), "{what}: banded form");
    // extents never smaller than the rectangles' bounding box
    for x in r.rects() {
        assert!(
            x.left >= r.extents.left
                && x.right <= r.extents.right
                && x.top >= r.extents.top
                && x.bottom <= r.extents.bottom,
            "{what}: extents {:?} do not cover {:?}",
            r.extents,
            x
        );
    }
}

#[test]
fn operations_match_the_pixel_model_and_banded_form() {
    let mut rng = Rng(0x5eed_1234_5678_9abc);
    for _ in 0..4000 {
        let a = random_region(&mut rng);
        let b = random_region(&mut rng);
        let (ba, bb) = (bits(&a), bits(&b));
        let mut and = [[false; W as usize]; H as usize];
        let mut or = and;
        let mut sub = and;
        for y in 0..H as usize {
            for x in 0..W as usize {
                and[y][x] = ba[y][x] && bb[y][x];
                or[y][x] = ba[y][x] || bb[y][x];
                sub[y][x] = ba[y][x] && !bb[y][x];
            }
        }
        check(&a.intersect(&b).unwrap(), &and, "intersect");
        check(&a.union(&b).unwrap(), &or, "union");
        check(&a.subtract(&b).unwrap(), &sub, "subtract");
        // offsets keep the shape
        let mut o = a.clone();
        o.offset(3, -2);
        o.offset(-3, 2);
        assert_eq!(o.rects(), a.rects());
        assert_eq!(o.extents, a.extents);
        // point queries
        for _ in 0..8 {
            let (x, y) = (rng.below(W), rng.below(H));
            assert_eq!(a.contains(x, y), ba[y as usize][x as usize]);
        }
    }
}

#[test]
fn extents_follow_the_c_code() {
    let mut a = Region::new();
    a.set_rect(&Rect::new(0, 0, 10, 10));
    let mut b = Region::new();
    b.set_rect(&Rect::new(20, 20, 30, 30));
    // disjoint intersection: empty, all-zero extents
    let i = a.intersect(&b).unwrap();
    assert!(i.is_empty());
    assert_eq!(i.extents, Rect::EMPTY);
    // subtracting a disjoint region copies the source, extents included
    let s = a.subtract(&b).unwrap();
    assert_eq!(s.rects(), a.rects());
    assert_eq!(s.extents, a.extents);
    // union keeps the sources' combined extents
    let u = a.union(&b).unwrap();
    assert_eq!(u.extents, Rect::new(0, 0, 30, 30));
    // an empty rectangle makes an empty region; the reply data of one is one empty rectangle
    let mut e = Region::new();
    e.set_rect(&Rect::new(5, 5, 5, 9));
    assert!(e.is_empty());
    assert_eq!(e.reply_rects(), &[Rect::EMPTY]);
}

/// `mirror_region` as CX 26.3's server has it: the swap saves `rects[j]` instead of `rects[i]`,
/// so a band with two or more rectangles gets its last one twice and loses its first (Wine
/// bug; the port keeps it, the replies must match the server's).
#[test]
fn mirror_matches_the_servers_swap() {
    let r = Region::from_rects(&[
        Rect::new(0, 0, 2, 1),
        Rect::new(4, 0, 5, 1),
        Rect::new(1, 1, 3, 2),
    ])
    .unwrap();
    let mut m = r.clone();
    m.mirror(&Rect::new(0, 0, 10, 5));
    assert_eq!(
        m.rects(),
        &[
            Rect::new(5, 0, 6, 1),
            Rect::new(5, 0, 6, 1),
            Rect::new(7, 1, 9, 2)
        ]
    );
    // one rectangle per band mirrors cleanly and back
    let r = Region::from_rects(&[Rect::new(0, 0, 2, 1), Rect::new(1, 1, 3, 2)]).unwrap();
    let mut m = r.clone();
    m.mirror(&Rect::new(0, 0, 10, 5));
    assert_eq!(m.rects(), &[Rect::new(8, 0, 10, 1), Rect::new(7, 1, 9, 2)]);
    m.mirror(&Rect::new(0, 0, 10, 5));
    assert_eq!(m.rects(), r.rects());
}

#[test]
fn overflow_is_reported_not_truncated() {
    // a comb of CAP + 1 columns in one band
    let mut r = Region::new();
    for i in 0..(CAP as i32 + 1) {
        let mut x = Region::new();
        x.set_rect(&Rect::new(2 * i, 0, 2 * i + 1, 1));
        match r.union(&x) {
            Ok(u) => r = u,
            Err(Overflow) => {
                assert_eq!(r.len(), CAP);
                return;
            }
        }
    }
    panic!("no overflow at {} rectangles", r.len());
}

/// The same sequence as `regiondiff.c` (the wineserver's `server/region.c` compiled alone with
/// stub headers): `VMMATE_REGIONDIFF_OUT=<file> cargo test -p vmmate-server --lib
/// regiondiff_sequence -- --ignored`, then compare the file with the C program's output.
#[test]
#[ignore]
fn regiondiff_sequence() {
    use std::fmt::Write as _;
    struct G(u64);
    impl G {
        fn below(&mut self, n: i32) -> i32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as i32
        }
        fn rect(&mut self) -> Rect {
            let left = self.below(200) - 50;
            let top = self.below(160) - 40;
            let right = left + self.below(120) - 5;
            let bottom = top + self.below(100) - 5;
            Rect::new(left, top, right, bottom)
        }
    }
    fn dump(o: &mut String, what: &str, r: &Region) {
        let e = r.extents;
        write!(
            o,
            "{what} {} [{},{},{},{}]",
            r.len(),
            e.left,
            e.top,
            e.right,
            e.bottom
        )
        .unwrap();
        for x in r.rects() {
            write!(o, " {},{},{},{}", x.left, x.top, x.right, x.bottom).unwrap();
        }
        o.push('\n');
    }
    let mut g = G(0x9e37_79b9_7f4a_7c15);
    let mut out = String::new();
    let mut acc = Region::new();
    let mut x = Region::new();
    for i in 0..20000 {
        let op = g.below(8);
        let mut rc = g.rect();
        x.set_rect(&rc);
        if g.below(3) == 0 {
            let mut y = Region::new();
            rc = g.rect();
            y.set_rect(&rc);
            x = x.union(&y).unwrap();
        }
        match op {
            0 | 1 => acc = acc.union(&x).unwrap(),
            2 => dump(&mut out, "and", &acc.intersect(&x).unwrap()),
            3 | 4 => acc = acc.subtract(&x).unwrap(),
            5 => dump(&mut out, "rsub", &x.subtract(&acc).unwrap()),
            6 => {
                let dx = g.below(7) - 3;
                let dy = g.below(7) - 3;
                acc.offset(dx, dy);
            }
            _ => {
                let k = g.below(4);
                if k == 0 {
                    acc.set_rect(&rc);
                } else if k == 1 {
                    acc = acc.intersect(&x).unwrap();
                } else {
                    dump(&mut out, "or", &x.union(&acc).unwrap());
                }
            }
        }
        if acc.len() > 200 {
            acc.set_rect(&rc);
        }
        dump(&mut out, "acc", &acc);
        if i % 97 == 0 {
            let mut m = acc.clone();
            m.mirror(&Rect::new(0, 0, 300, 300));
            dump(&mut out, "mirror", &m);
        }
        if i % 13 == 0 {
            let px = g.below(200) - 50;
            let py = g.below(160) - 40;
            writeln!(out, "pt {}", acc.contains(px, py) as i32).unwrap();
        }
    }
    let path = std::env::var("VMMATE_REGIONDIFF_OUT").unwrap_or_else(|_| "/dev/null".into());
    std::fs::write(path, out).unwrap();
}
