use super::*;
use crate::{grid, png};

/// A `side` px image with an anti-aliased disc of colour `c` and radius `r` (pixels) at its
/// centre, and with `shadow` a soft 30 % halo ring of 8 px outside it.
fn disc(side: u32, r: f32, c: [u8; 3], shadow: bool) -> Image {
    let mut img = Image::new(side, side);
    let m = side as f32 / 2.0;
    for y in 0..side {
        for x in 0..side {
            let d = ((x as f32 + 0.5 - m).powi(2) + (y as f32 + 0.5 - m).powi(2)).sqrt();
            let a = (r + 0.5 - d).clamp(0.0, 1.0);
            let o = ((y * side + x) * 4) as usize;
            if a > 0.0 {
                img.rgba[o..o + 4].copy_from_slice(&[c[0], c[1], c[2], (a * 255.0).round() as u8]);
            } else if shadow && d < r + 8.0 {
                img.rgba[o..o + 4].copy_from_slice(&[0, 0, 0, 76]);
            }
        }
    }
    img
}

/// A `side` px two-colour checkerboard of `cell` px cells (pixel art), opaque.
fn checker(side: u32, cell: u32) -> Image {
    let mut img = Image::new(side, side);
    for y in 0..side {
        for x in 0..side {
            let o = ((y * side + x) * 4) as usize;
            let c = if (x / cell + y / cell).is_multiple_of(2) {
                [20, 160, 60, 255]
            } else {
                [240, 220, 40, 255]
            };
            img.rgba[o..o + 4].copy_from_slice(&c);
        }
    }
    img
}

/// The bounding box (w, h) of the red pixels of a render (the test glyphs are red).
fn red_box(img: &Image) -> (u32, u32) {
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for y in 0..img.h() {
        for x in 0..img.w() {
            let o = ((y * img.w() + x) * 4) as usize;
            let p = &img.rgba()[o..o + 4];
            if p[0] > 150 && p[1] < 90 && p[2] < 90 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    assert!(x0 != u32::MAX, "no glyph drawn");
    (x1 - x0 + 1, y1 - y0 + 1)
}

const RED: [u8; 3] = [220, 30, 30];

#[test]
fn sources_are_classed_by_what_they_are() {
    assert_eq!(classify(&checker(16, 2)), Class::PixelArt);
    assert_eq!(classify(&disc(256, 100.0, RED, false)), Class::FlatLogo);
    // a soft-edged 32 px disc is a flat logo too, not pixel art
    assert_eq!(classify(&disc(32, 12.0, RED, false)), Class::FlatLogo);
    // a gradient (every pixel another colour)
    let mut g = Image::new(96, 96);
    for (i, p) in g.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = ((i % 96) as u8, (i / 96) as u8);
        *p = [x.wrapping_mul(2), y.wrapping_mul(2), x.wrapping_add(y), 255];
    }
    assert_eq!(classify(&g), Class::Photo);
    // a large hard-edged image is not pixel art (the pixel-art rule is for small sources)
    assert_eq!(classify(&checker(128, 8)), Class::FlatLogo);
    // a small hard-edged image with many colours (a 48 px screenshot) is enlarged as pixels
    let mut shot = Image::new(48, 48);
    for (i, p) in shot.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *p = [(i * 7) as u8, (i * 13) as u8, (i * 3) as u8, 255];
    }
    assert_eq!(classify(&shot), Class::PixelArt);
}

#[test]
fn scale3x_triples_and_invents_no_colour() {
    let src = checker(8, 1);
    let up = scale3x(&src);
    assert_eq!((up.w(), up.h()), (24, 24));
    let colours: Vec<&[u8]> = src.rgba.chunks(4).collect();
    assert!(up.rgba.chunks(4).all(|p| colours.contains(&p)));
    // a flat image stays flat
    let flat = checker(6, 6);
    assert!(scale3x(&flat).rgba.chunks(4).all(|p| p == &flat.rgba[..4]));
}

#[test]
fn pixel_art_steps_are_the_smallest_product_of_twos_and_threes() {
    assert_eq!(chain(18.0, 16), vec![3, 3, 2]);
    assert_eq!(chain(1.3, 16), vec![2]);
    assert_eq!(chain(2.5, 16), vec![3]);
    assert_eq!(chain(4.0, 16), vec![2, 2]);
    // capped by the side: the largest product that fits
    assert_eq!(chain(4.0, 600), vec![2]);
    // pixel art enlarged keeps its own colours only
    let src = checker(16, 2);
    let up = upscale(&src, 290, 290, Class::PixelArt);
    assert!(up.w() >= 290 && up.w() <= 1536);
    let colours: Vec<&[u8]> = src.rgba.chunks(4).collect();
    assert!(up.rgba.chunks(4).all(|p| colours.contains(&p)));
}

/// Pixels along the middle row whose alpha is between clear and opaque (an edge's ramp).
fn ramp(img: &Image) -> usize {
    let y = img.h() / 2;
    (0..img.w())
        .filter(|&x| {
            let a = img.rgba()[((y * img.w() + x) * 4 + 3) as usize];
            a > 10 && a < 245
        })
        .count()
}

#[test]
fn an_enlarged_flat_logo_keeps_a_crisp_edge() {
    let c = disc(32, 13.0, RED, false);
    let up = upscale(&c, 480, 480, classify(&c));
    assert_eq!((up.w(), up.h()), (480, 480));
    // two edges on the row, each about 1.5 px wide (a plain resample: about 15 px each)
    assert!(ramp(&up) <= 6, "ramp {}", ramp(&up));
    let plain = lanczos3(&c, 480, 480, 480.0 / c.w() as f32);
    assert!(
        ramp(&plain) >= 3 * ramp(&up).max(1),
        "plain ramp {}",
        ramp(&plain)
    );
}

#[test]
fn soft_art_keeps_its_soft_edges() {
    // a disc with a soft halo: the halo is content, not an edge to sharpen
    let src = disc(48, 12.0, RED, true);
    let up = upscale(&src, 480, 480, Class::Photo);
    assert!(ramp(&up) > 20, "ramp {}", ramp(&up));
}

#[test]
fn small_or_padded_art_is_drawn_big() {
    let px = 512;
    let (_, body) = grid(px);
    let ideal = ART_FILL * ART_SAFE * body;
    // a 32 px only icon, a 16 px only icon, a 256 px canvas with a 40 px glyph in its middle
    let mut padded = Image::new(256, 256);
    let g = disc(40, 19.0, RED, false);
    for y in 0..40 {
        let s = (y * 40 * 4) as usize;
        let d = (((y + 108) * 256 + 108) * 4) as usize;
        padded.rgba[d..d + 160].copy_from_slice(&g.rgba[s..s + 160]);
    }
    for src in [
        disc(32, 15.0, RED, false),
        disc(16, 7.0, RED, false),
        padded,
    ] {
        let out = render_art(&[src], px, false).unwrap();
        let (w, h) = red_box(&out);
        let long = w.max(h) as f32;
        assert!(
            long >= ideal * 0.95 && long <= ideal * OPTICAL_MAX * 1.05,
            "long side {long} vs ideal {ideal}"
        );
    }
}

#[test]
fn the_largest_image_is_enlarged_and_a_large_enough_one_shrunk_least() {
    let big = disc(256, 120.0, RED, false);
    let mid = disc(128, 60.0, RED, false);
    let small = disc(32, 15.0, RED, false);
    let srcs = [small.clone(), big.clone(), mid.clone()];
    // 1024: everything is enlarged, the 256 px least
    assert_eq!(choose_art(&srcs, 1024, false).unwrap().0, 1);
    // 128: the drawn glyph is about 64 px; the 128 px image shrinks least
    assert_eq!(choose_art(&srcs, 128, false).unwrap().0, 2);
    // 16 and 32: the artist's own small image (classic choice), still drawn
    assert!(render_art(&srcs, 16, false).is_some());
    assert!(render_art(&srcs, 32, false).is_some());
}

#[test]
fn an_opaque_square_fills_the_body() {
    let mut sq = Image::new(48, 48);
    sq.rgba
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .for_each(|p| *p = [RED[0], RED[1], RED[2], 255]);
    assert!(full_bleed(std::slice::from_ref(&sq)));
    assert!(!full_bleed(&[disc(48, 20.0, RED, false)]));
    // a square with a bite out of one side (an overflowing part) is a glyph, not a tile
    let mut bitten = sq.clone();
    for y in 10..38 {
        for x in 44..48 {
            bitten.rgba[((y * 48 + x) * 4 + 3) as usize] = 0;
        }
    }
    bitten.rgba[((24 * 48 + 47) * 4 + 3) as usize] = 255;
    assert!(!full_bleed(&[bitten]));
    let px = 512;
    let out = render_art(&[sq], px, false).unwrap();
    let (inset, body) = grid(px);
    let (w, _) = red_box(&out);
    assert!(w as f32 >= body - 2.0, "{w} of {body}");
    // a point well inside the squircle near its corner is the art's colour
    let at = (inset + body * 0.12) as u32;
    let o = ((at * px + at) * 4) as usize;
    assert_eq!(&out.rgba()[o..o + 3], &RED[..]);
}

#[test]
fn the_backplate_is_made_of_the_arts_colours_and_keeps_contrast() {
    let blue = disc(128, 60.0, [30, 90, 220], false);
    let (top, bottom) = art_plate(std::slice::from_ref(&blue), false);
    assert!(
        top[2] > top[0] && bottom[2] > bottom[0],
        "tinted blue: {top:?} {bottom:?}"
    );
    assert!(rel_luma(top) > 0.7, "light");
    let (dtop, _) = art_plate(std::slice::from_ref(&blue), true);
    assert!(rel_luma(dtop) < 0.2, "deep");
    // a white glyph on the light appearance gets the deep plate, a black one on the dark the light
    let white = disc(128, 60.0, [250, 250, 250], false);
    assert!(rel_luma(art_plate(&[white], false).0) < 0.2);
    let black = disc(128, 60.0, [5, 5, 5], false);
    assert!(rel_luma(art_plate(&[black], true).0) > 0.7);
}

#[test]
fn art_renders_every_size_deterministically() {
    let srcs = [disc(256, 120.0, RED, false), disc(32, 15.0, RED, false)];
    assert!(render_art(&srcs, 8, false).is_none());
    assert!(render_art(&srcs, 2048, false).is_none());
    assert!(render_art(&[], 256, false).is_none());
    assert!(
        render_art(&[Image::new(32, 32)], 256, false).is_none(),
        "no pixels"
    );
    let a = render_art(&srcs, 256, false).unwrap();
    assert_eq!(a, render_art(&srcs, 256, false).unwrap());
    assert_ne!(a, render_art(&srcs, 256, true).unwrap());
    let icns = icns_art(&srcs, false).unwrap();
    assert_eq!(&icns[..4], b"icns");
    assert_eq!(
        u32::from_be_bytes(icns[4..8].try_into().unwrap()) as usize,
        icns.len()
    );
    let entries = icns.windows(4).filter(|w| *w == b"\x89PNG").count();
    assert_eq!(entries, crate::ICNS_SIZES.len());
    assert!(png(&a).is_some());
}

/// Every art path on degenerate sources (1x1, 1xN, Nx1, 2x2, one pixel in a large canvas;
/// opaque, two-colour, translucent, empty): no panic, and every render is the size asked for.
#[test]
fn tiny_and_thin_sources_render() {
    let fill = |w: u32, h: u32, f: &dyn Fn(u32, u32) -> [u8; 4]| {
        let mut img = Image::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let o = ((y * w + x) * 4) as usize;
                img.rgba[o..o + 4].copy_from_slice(&f(x, y));
            }
        }
        img
    };
    let shapes = [
        (1, 1),
        (1, 2),
        (2, 1),
        (1, 7),
        (7, 1),
        (2, 2),
        (3, 1),
        (1, 3),
        (2, 5),
        (5, 2),
        (3, 3),
        (4, 4),
        (1, 256),
        (256, 1),
    ];
    let looks: [&dyn Fn(u32, u32) -> [u8; 4]; 4] = [
        &|_, _| [200, 30, 30, 255],
        &|x, y| {
            if (x + y) % 2 == 0 {
                [0, 0, 0, 255]
            } else {
                [250, 250, 250, 255]
            }
        },
        &|_, _| [30, 90, 200, 128],
        &|_, _| [0, 0, 0, 0],
    ];
    let mut cases: Vec<Image> = Vec::new();
    for (w, h) in shapes {
        for f in looks {
            cases.push(fill(w, h, f));
        }
    }
    for (w, h, x, y) in [
        (64, 64, 0, 0),
        (64, 64, 31, 31),
        (256, 256, 255, 255),
        (48, 1, 47, 0),
    ] {
        cases.push(fill(w, h, &|i, j| {
            if (i, j) == (x, y) {
                [200, 30, 30, 255]
            } else {
                [0, 0, 0, 0]
            }
        }));
    }
    for img in &cases {
        let class = classify(img);
        let s3 = scale3x(img);
        assert_eq!((s3.w(), s3.h()), (img.w() * 3, img.h() * 3));
        for c in [Class::PixelArt, Class::FlatLogo, Class::Photo, class] {
            for (w, h) in [(1, 1), (img.w() * 5, img.h() * 5), (37, 3)] {
                let u = upscale(img, w, h, c);
                let grows = w > img.w() || h > img.h();
                if !grows {
                    assert_eq!((u.w(), u.h()), (img.w(), img.h()));
                } else if c == Class::PixelArt {
                    assert!(u.w() >= img.w() && u.h() >= img.h());
                } else {
                    assert_eq!((u.w(), u.h()), (w, h));
                }
            }
        }
        let one = std::slice::from_ref(img);
        let _ = full_bleed(one);
        let _ = art_plate(one, false);
        let _ = art_plate(one, true);
        for px in [16, 32, 128] {
            for dark in [false, true] {
                if let Some(r) = render_art(one, px, dark) {
                    assert_eq!((r.w(), r.h()), (px, px));
                }
            }
        }
        // a tiny image beside a normal one (the largest is the normal one)
        let _ = render_art(&[img.clone(), checker(32, 4)], 64, false);
    }
    let _ = icns_art(std::slice::from_ref(&cases[0]), false);
}

/// Wine's stock window icons are recognised at any size from their fingerprints (an image built
/// from each), and art is not.
#[test]
fn wine_stock_icons_are_recognised_and_art_is_not() {
    for hex in WINE_STOCK {
        let nib: Vec<u32> = hex.chars().map(|c| c.to_digit(16).unwrap()).collect();
        for side in [32u32, 64] {
            let mut img = Image::new(side, side);
            let cell = side / 8;
            for y in 0..side {
                for x in 0..side {
                    let c = (((y / cell) * 8 + x / cell) * 4) as usize;
                    let a = nib[c + 3] * 16 + 8;
                    let o = ((y * side + x) * 4) as usize;
                    for k in 0..3 {
                        let v = if nib[c + 3] == 0 {
                            0
                        } else {
                            (nib[c + k] * 16 + 8) * 255 / a
                        };
                        img.rgba[o + k] = v.min(255) as u8;
                    }
                    img.rgba[o + 3] = if nib[c + 3] == 0 { 0 } else { a as u8 };
                }
            }
            assert!(wine_stock_icon(&img), "{hex} at {side}");
        }
    }
    assert!(!wine_stock_icon(&disc(64, 24.0, RED, false)));
    assert!(!wine_stock_icon(&checker(32, 4)));
    assert!(!wine_stock_icon(&Image::new(48, 48)));
    assert!(!wine_stock_icon(&Image::new(4, 4)));
}

/// The stroke font draws every character it has, and a monogram is its letter in the name's
/// colour; a letter outside the font gives none.
#[test]
fn monograms_draw_the_initial_in_a_stable_colour() {
    assert_eq!(crate::monogram_letter("notepad"), "N");
    assert_eq!(crate::monogram_letter("  7-Zip"), "7");
    assert_eq!(crate::monogram_letter("\u{5fae}\u{4fe1}"), "\u{5fae}");
    assert_eq!(crate::monogram_letter("(+)"), "W");
    assert_eq!(
        crate::monogram_colour("GOG GALAXY"),
        crate::monogram_colour("GOG GALAXY")
    );
    let g = crate::monogram_glyph("N", [255, 0, 0], 512).unwrap();
    let t = trim(&g, 128).unwrap();
    assert!(t.h > 250 && t.w > 150, "{t:?}");
    assert!(crate::monogram_glyph("\u{5fae}", [255, 0, 0], 512).is_none());
    assert!(crate::monogram_glyph("N", [255, 0, 0], 8).is_none());
    for c in "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-+.,:'_/()%?".chars() {
        assert!(crate::in_font(c), "{c}");
        let g = crate::monogram_glyph(&c.to_string(), [0, 0, 0], 64).unwrap();
        assert!(trim(&g, 128).is_some(), "{c} draws nothing");
    }
    let n = [crate::monogram_glyph("N", crate::monogram_colour("Notepad"), 512).unwrap()];
    assert_eq!(render_art(&n, 512, false).unwrap().w(), 512);
    assert!(art_fill(&n, 512).unwrap() >= 0.75);
    let mut buf = vec![0u8; 200 * 20 * 4];
    let t = crate::Text {
        x: 2.0,
        y: 2.0,
        cap: 12.0,
        weight: 0.14,
        colour: [0, 0, 0],
        max_w: 196.0,
    };
    crate::draw_text(&mut buf, 200, 20, "Hello 42% (ok)", &t);
    assert!(buf.chunks(4).any(|p| p[3] > 200));
    crate::draw_text(&mut buf[..10], 200, 20, "X", &t);
}
