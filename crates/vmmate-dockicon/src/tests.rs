use super::*;

/// An image of `w` x `h` with an opaque `gw` x `gh` block at (`gx`, `gy`) (and, if `shadow`,
/// a 25 % alpha band of `shadow` rows under it, like a Windows icon's own drop shadow).
fn glyph(w: u32, h: u32, gx: u32, gy: u32, gw: u32, gh: u32, shadow: u32) -> Image {
    let mut img = Image::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let o = ((y * w + x) * 4) as usize;
            if (gx..gx + gw).contains(&x) && (gy..gy + gh).contains(&y) {
                img.rgba[o..o + 4].copy_from_slice(&[200, 40, 40, 255]);
            } else if (gx..gx + gw).contains(&x) && (gy + gh..gy + gh + shadow).contains(&y) {
                img.rgba[o..o + 4].copy_from_slice(&[0, 0, 0, 64]);
            }
        }
    }
    img
}

fn fit_of(img: &Image, px: u32) -> (Rect, Fit) {
    let t = trim(img, TRIM_ALPHA).unwrap();
    let core = trim(img, CORE_ALPHA).unwrap();
    (
        t,
        fit_optical(t, core, img.w.max(img.h), px, 1.0, flat_art(img)),
    )
}

#[test]
fn the_grid_is_apples_824_of_1024() {
    assert_eq!(grid(1024), (100.0, 824.0));
    assert_eq!(grid(512), (50.0, 412.0));
    assert_eq!(grid(256), (25.0, 206.0));
    assert_eq!(grid(64), (6.0, 52.0));
    assert_eq!(grid(16), (1.0, 14.0));
}

#[test]
fn trimming_finds_the_glyph_not_the_padding() {
    let img = glyph(256, 256, 40, 60, 100, 120, 0);
    assert_eq!(
        trim(&img, 8),
        Some(Rect {
            x: 40,
            y: 60,
            w: 100,
            h: 120
        })
    );
    assert_eq!(trim(&Image::new(8, 8), 8), None);
}

/// The fit's trimmed bounding box is 60-65 % of the body for a square glyph, the aspect ratio
/// is kept, and the glyph stays inside the body with a margin.
#[test]
fn a_square_glyph_fills_about_five_eighths_of_the_body_undistorted() {
    // a 256 px image whose glyph is 200 x 190 with padding around it
    let img = glyph(256, 256, 28, 30, 200, 190, 0);
    for px in [64, 128, 256, 512, 1024] {
        let (t, f) = fit_of(&img, px);
        let (inset, body) = grid(px);
        let ratio = f.w.max(f.h) as f32 / body;
        if f.scale != 1.0 {
            assert!((0.60..=0.65).contains(&ratio), "{px}: {ratio}");
        }
        // a 256 px source on 512 and 1024: enlarged smoothly (Lanczos), never by doubling
        assert!(!f.nearest, "{px}");
        // no distortion: the drawn aspect equals the trimmed aspect within one pixel
        let want = t.w as f32 / t.h as f32;
        let got = f.w as f32 / f.h as f32;
        assert!(
            (got - want).abs() <= 1.0 / f.h.min(f.w) as f32 + 1e-3,
            "{px}: {got} vs {want}"
        );
        // margins: inside the body on every side
        assert!(f.x as f32 >= inset && f.y as f32 >= inset, "{px}");
        assert!(
            (f.x + f.w as i32) as f32 <= inset + body && (f.y + f.h as i32) as f32 <= inset + body
        );
        // centred
        let cx = f.x as f32 + f.w as f32 / 2.0;
        assert!((cx - px as f32 / 2.0).abs() <= 1.0, "{px}: {cx}");
    }
}

#[test]
fn wide_and_tall_glyphs_have_their_own_rule() {
    // 2:1 wide: the long side gets LONG_FILL, more than a square's, the short side stays small
    let wide = glyph(256, 256, 0, 64, 256, 128, 0);
    let (_, f) = fit_of(&wide, 256);
    let (_, body) = grid(256);
    let long = f.w as f32 / body;
    assert!((long - LONG_FILL).abs() < 0.01, "{long}");
    assert!(f.h as f32 / body <= SQUARE_FILL);
    assert!(f.w.abs_diff(2 * f.h) <= 1);
    // tall: the same, turned
    let tall = glyph(256, 256, 64, 0, 128, 256, 0);
    let (_, g) = fit_of(&tall, 256);
    assert_eq!((g.w, g.h), (f.h, f.w));
    // a very wide glyph (4:1) is limited by its long side, still undistorted
    let banner = glyph(256, 256, 0, 96, 256, 64, 0);
    let (_, b) = fit_of(&banner, 256);
    assert!(b.w as f32 / body <= LONG_FILL + 0.01);
    assert!(b.w.abs_diff(4 * b.h) <= 2);
}

#[test]
fn small_art_is_doubled_when_that_fills_else_enlarged_smoothly_to_the_minimum_fill() {
    // a 32 px icon: 1:1 on a 64 canvas, 2x on 128, 4x on the Retina Dock's 256 (whole-pixel
    // doubling reaches the fill there)
    let old = glyph(32, 32, 1, 1, 30, 30, 0);
    let (_, f64_) = fit_of(&old, 64);
    assert_eq!((f64_.scale, f64_.nearest, f64_.w), (1.0, false, 30));
    let (_, f128) = fit_of(&old, 128);
    assert_eq!((f128.scale, f128.nearest, f128.w), (2.0, true, 60));
    let (_, f256) = fit_of(&old, 256);
    assert_eq!((f256.scale, f256.nearest, f256.w), (4.0, true, 120));
    // past the 8x doubling cap (1024), or where no power of two fills (48 px on 256): smooth
    // enlarging to at least MIN_FILL of the body
    let filled = |f: Fit, px: u32| f.w.max(f.h) as f32 >= MIN_FILL * grid(px).1 - 1.0;
    let (_, f1024) = fit_of(&old, 1024);
    assert!(!f1024.nearest && filled(f1024, 1024), "{f1024:?}");
    let (_, f) = fit_of(&glyph(48, 48, 0, 0, 48, 48, 0), 256);
    assert!(!f.nearest && filled(f, 256), "{f:?}");
    // anti-aliased art (partial alpha) or many colours: 2x doubling at most on the Dock's
    // 16 and 32 px entries; filled smoothly above them
    let mut soft = glyph(32, 32, 1, 1, 30, 30, 0);
    soft.rgba[3] = 128;
    assert!(!flat_art(&soft));
    for px in [64, 128, 256, 512, 1024] {
        let (_, f) = fit_of(&soft, px);
        assert!(!f.nearest || f.scale <= 2.0, "{px}: {f:?}");
        assert!(filled(f, px), "{px}: {f:?}");
    }
    let tiny = glyph(16, 16, 0, 0, 16, 16, 0);
    let (_, f) = fit_of(&tiny, 32);
    assert!(f.scale <= 2.0 && f.scale.fract() == 0.0, "{f:?}");
    // the enlarged tile: Lanczos keeps the art's colour inside and a soft edge
    let up = lanczos3(&soft, 120, 120, 4.0);
    assert_eq!((up.w, up.h), (120, 120));
    assert!(near(
        &up.rgba()[(60 * 120 + 60) * 4..][..4],
        &[200, 40, 40, 255]
    ));
    let mut many = glyph(32, 32, 0, 0, 32, 32, 0);
    for (i, p) in many.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        p[0] = (i % 64) as u8;
    }
    assert!(!flat_art(&many));
    assert!(flat_art(&old));
    // a 64 px icon is never upscaled at all
    let mid = glyph(64, 64, 0, 0, 64, 64, 0);
    let (_, f) = fit_of(&mid, 1024);
    assert!(!f.nearest && filled(f, 1024), "{f:?}");
}

#[test]
fn a_glyph_with_its_own_shadow_sits_higher() {
    let shadowed = glyph(256, 256, 48, 48, 160, 160, 16);
    let plain = glyph(256, 256, 48, 48, 160, 160, 0);
    for px in [256, 512] {
        let (t, b) = fit_of(&shadowed, px);
        let (_, a) = fit_of(&plain, px);
        // the plain glyph's core is centred
        assert!(((a.y as f32 + a.h as f32 / 2.0) - px as f32 / 2.0).abs() <= 1.0);
        // the shadowed one's core (the top 160 of its 176 rows) sits above the centre by about
        // half its shadow: a slight bias, never more than 4 % of the canvas
        let k = b.h as f32 / t.h as f32;
        let core_mid = b.y as f32 + 80.0 * k;
        let up = px as f32 / 2.0 - core_mid;
        assert!((up - 8.0 * k).abs() <= 1.0, "{px}: {up}");
        assert!(up <= px as f32 * 0.04);
    }
}

#[test]
fn each_size_uses_the_best_native_image() {
    // an icon with 16, 32, 48 and 256 images
    let set: Vec<Image> = [16u32, 32, 48, 256]
        .iter()
        .map(|&s| glyph(s, s, 0, 0, s, s, 0))
        .collect();
    let pick = |px| choose(&set, px).unwrap().0;
    assert_eq!(set[pick(32)].w, 16, "16 px image 1:1 on a 32 canvas");
    assert_eq!(set[pick(64)].w, 32, "32 px image 1:1 on a 64 canvas");
    // the Dock's usual sizes take the 256 px art scaled down, not a doubled 32
    assert_eq!(set[pick(128)].w, 256);
    assert_eq!(set[pick(256)].w, 256);
    assert_eq!(set[pick(1024)].w, 256);
}

#[test]
fn tiles_are_squircles_on_the_grid() {
    let set = vec![glyph(256, 256, 28, 28, 200, 200, 0)];
    let t = render_tile(&set, 1024, Tile::Graphite).unwrap();
    let a = |x: u32, y: u32| t.rgba[((y * 1024 + x) * 4 + 3) as usize];
    // the body spans 100..924 on the axes
    assert_eq!(a(512, 101), 255);
    assert_eq!(a(101, 512), 255);
    assert!(a(512, 97) < 60, "only shadow above the body");
    // corners are cut (continuous curve), the canvas corner is clear
    assert!(a(104, 104) < 128);
    assert_eq!(a(0, 0), 0);
    // a shadow below the body
    assert!(a(512, 930) > 0);
    assert!(render_tile(&set, 8, Tile::Graphite).is_none());
    assert!(render_tile(&[Image::new(4, 4)], 64, Tile::Graphite).is_none());
}

#[test]
fn the_icns_has_every_size_rendered_at_its_own_size() {
    let set = vec![
        glyph(48, 48, 4, 4, 40, 40, 0),
        glyph(256, 256, 20, 20, 216, 216, 0),
    ];
    let b = icns(&set, Tile::Auto).unwrap();
    assert_eq!(&b[..4], b"icns");
    assert_eq!(
        u32::from_be_bytes(b[4..8].try_into().unwrap()) as usize,
        b.len()
    );
    let mut o = 8;
    let mut seen = Vec::new();
    while o < b.len() {
        let kind: [u8; 4] = b[o..o + 4].try_into().unwrap();
        let len = u32::from_be_bytes(b[o + 4..o + 8].try_into().unwrap()) as usize;
        let data = &b[o + 8..o + len];
        assert_eq!(&data[..8], b"\x89PNG\r\n\x1a\n");
        let w = u32::from_be_bytes(data[16..20].try_into().unwrap());
        seen.push((kind, w));
        o += len;
    }
    let want: Vec<([u8; 4], u32)> = ICNS_SIZES.iter().map(|(k, p)| (**k, *p)).collect();
    assert_eq!(seen, want);
}

#[test]
fn png_round_trips_through_zlib() {
    #[link(name = "z")]
    unsafe extern "C" {
        fn uncompress(d: *mut u8, dl: *mut c_ulong, s: *const u8, sl: c_ulong) -> c_int;
    }
    let img = glyph(5, 3, 1, 1, 2, 1, 1);
    let p = png(&img).unwrap();
    // IHDR, sRGB, IDAT
    let idat_at = p.windows(4).position(|w| w == b"IDAT").unwrap();
    let len = u32::from_be_bytes(p[idat_at - 4..idat_at].try_into().unwrap()) as usize;
    let z = &p[idat_at + 4..idat_at + 4 + len];
    let mut raw = vec![0u8; 3 * (1 + 5 * 4)];
    let mut n = raw.len() as c_ulong;
    // SAFETY: raw has n writable bytes, z is z.len() readable bytes.
    let rc = unsafe { uncompress(raw.as_mut_ptr(), &mut n, z.as_ptr(), z.len() as c_ulong) };
    assert_eq!(rc, 0);
    assert_eq!(n as usize, raw.len());
    // undo the filters and compare
    let stride = 20;
    let mut prev = vec![0u8; stride];
    for (y, row) in raw.chunks_exact(stride + 1).enumerate() {
        let mut cur = vec![0u8; stride];
        for i in 0..stride {
            let a = if i >= 4 { cur[i - 4] } else { 0 };
            let b = prev[i];
            let c = if i >= 4 { prev[i - 4] } else { 0 };
            let pred = match row[0] {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((a as u16 + b as u16) / 2) as u8,
                _ => {
                    let p = a as i16 + b as i16 - c as i16;
                    let (pa, pb, pc) = (
                        (p - a as i16).abs(),
                        (p - b as i16).abs(),
                        (p - c as i16).abs(),
                    );
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
            };
            cur[i] = row[1 + i].wrapping_add(pred);
        }
        assert_eq!(&cur[..], &img.rgba[y * stride..(y + 1) * stride]);
        prev = cur;
    }
}

#[test]
fn auto_picks_a_light_tint_for_dark_glyphs_and_graphite_for_white_ones() {
    let red = glyph(64, 64, 0, 0, 64, 64, 0);
    assert!(matches!(auto_tile(&[red]), Tile::Light(c) if c[0] > c[1] && c[0] > c[2]));
    let mut white = Image::new(32, 32);
    white
        .rgba
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .for_each(|p| *p = [250, 250, 250, 255]);
    assert_eq!(auto_tile(&[white]), Tile::Graphite);
}

#[test]
fn bgra_input_is_swapped_and_bounded() {
    let i = Image::from_bgra(1, 1, &[1, 2, 3, 4]).unwrap();
    assert_eq!(i.rgba, vec![3, 2, 1, 4]);
    assert!(Image::from_bgra(2, 2, &[0; 8]).is_none());
    assert!(Image::from_bgra(0, 2, &[]).is_none());
    assert!(Image::from_rgba(2000, 1, vec![0; 8000]).is_none());
}

#[test]
fn scale2x_keeps_edges_sharp_and_colours_exact() {
    // a diagonal: Scale2x makes a smooth staircase of the same two colours, never a mix
    let mut img = Image::new(3, 3);
    for (x, y) in [(0, 0), (1, 1), (2, 2), (1, 0), (2, 0), (2, 1)] {
        let o = ((y * 3 + x) * 4) as usize;
        img.rgba[o..o + 4].copy_from_slice(&[10, 20, 30, 255]);
    }
    let up = scale2x(&img);
    assert_eq!((up.w(), up.h()), (6, 6));
    for p in up.rgba().as_chunks::<4>().0 {
        assert!(*p == [10, 20, 30, 255] || *p == [0, 0, 0, 0], "{p:?}");
    }
    // flat areas just double
    let flat = glyph(4, 4, 0, 0, 4, 4, 0);
    assert!(
        scale2x(&flat)
            .rgba()
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [200, 40, 40, 255])
    );
    // a rendered pixel-art tile shows the art's own colour at the glyph's centre
    let art = glyph(32, 32, 4, 4, 24, 24, 0);
    let t = render_tile(&[art], 256, Tile::Graphite).unwrap();
    let c = (128 * 256 + 128) * 4;
    assert_eq!(&t.rgba()[c..c + 4], &[200, 40, 40, 255]);
}

fn near(a: &[u8], b: &[u8]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 1)
}

#[test]
fn a_full_tile_fills_the_body_and_a_disc_does_not() {
    // an opaque 256 px rounded square (radius 40): full tile
    let mut sq = Image::new(256, 256);
    for y in 0..256i32 {
        for x in 0..256i32 {
            let (dx, dy) = ((x - 127).abs() - 88, (y - 127).abs() - 88);
            if dx <= 0 || dy <= 0 || dx * dx + dy * dy <= 40 * 40 {
                let o = ((y * 256 + x) * 4) as usize;
                sq.rgba[o..o + 4].copy_from_slice(&[30, 120, 220, 255]);
            }
        }
    }
    assert!(full_tile(std::slice::from_ref(&sq)));
    let t = render_tile(std::slice::from_ref(&sq), 256, Tile::Auto).unwrap();
    let (inset, _) = grid(256);
    // the body's middle and a point near its left edge are the art, not a tile colour
    for (x, y) in [(128u32, 128u32), (inset as u32 + 6, 128)] {
        let o = ((y * 256 + x) * 4) as usize;
        assert!(
            near(&t.rgba()[o..o + 4], &[30, 120, 220, 255]),
            "({x}, {y}) {:?}",
            &t.rgba()[o..o + 4]
        );
    }
    // never enlarged: on a 1024 canvas (body 824) the 256 px art stays 256 px across
    let big = render_tile(std::slice::from_ref(&sq), 1024, Tile::Auto).unwrap();
    let row = 512u32;
    let art: Vec<u32> = (0..1024u32)
        .filter(|&x| {
            let o = ((row * 1024 + x) * 4) as usize;
            near(&big.rgba()[o..o + 4], &[30, 120, 220, 255])
        })
        .collect();
    assert!((250..=257).contains(&art.len()), "{}", art.len());
    // a disc, a 32 px icon, a glyph with padding: not full tiles
    let mut disc = Image::new(256, 256);
    for y in 0..256i32 {
        for x in 0..256i32 {
            if (x - 128) * (x - 128) + (y - 128) * (y - 128) <= 127 * 127 {
                let o = ((y * 256 + x) * 4) as usize;
                disc.rgba[o..o + 4].copy_from_slice(&[30, 120, 220, 255]);
            }
        }
    }
    assert!(!full_tile(&[disc]));
    assert!(!full_tile(&[glyph(32, 32, 0, 0, 32, 32, 0)]));
    assert!(
        !full_tile(&[glyph(256, 256, 88, 88, 80, 80, 0)]),
        "a small square glyph"
    );
    // an opaque square drawn with a margin of its own is the app's tile
    assert!(full_tile(&[glyph(256, 256, 28, 28, 200, 200, 0)]));
}

#[test]
fn dark_tiles_are_graphite_unless_the_glyph_is_too_dark() {
    let red = glyph(256, 256, 40, 40, 176, 176, 0);
    assert_eq!(auto_dark_tile(std::slice::from_ref(&red)), Tile::Graphite);
    let mut black = glyph(256, 256, 40, 40, 176, 176, 0);
    for p in black.rgba.as_chunks_mut::<4>().0.iter_mut() {
        if p[3] > 0 {
            *p = [10, 10, 12, 255];
        }
    }
    assert!(matches!(auto_dark_tile(&[black]), Tile::Light(_)));
}
