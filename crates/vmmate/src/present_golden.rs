//! Golden set of the Dock icon pipeline (present-icon v2): synthetic `.ico`s of every kind a
//! Windows program ships, decoded by the controller's bounded decoder ([`super::icon_images`])
//! and rendered by vmmate-dockicon, each pinned by a coarse fingerprint of its 256 px light and
//! dark tiles (8 x 8 cells, 4 bits a channel; a renderer change moves them, a float rounding
//! difference between hosts does not). `VMMATE_ICON_GOLDEN_PRINT=1` prints the current lines for
//! `present_golden.txt`. `VMMATE_ICON_SHEET=<dir>` (the ignored `contact_sheet`) writes a contact
//! sheet of the set and of the programs in `VMMATE_ICON_SHEET_EXES` (host paths, `;`-separated);
//! rows without an icon show the presenter's monogram when `VMMATE_ICON_SHEET_MONOGRAM` names the
//! glyph PNG its test hook writes (`vmmate-present --monogram-glyph <name> <out.png>`).

use vmmate_dockicon::{Image, Tile};

/// Pixel colour of an artwork at (x, y) on a side x side canvas.
type Art = fn(u32, u32, u32) -> [u8; 4];

fn cov(d: f32) -> u8 {
    ((0.5 - d).clamp(0.0, 1.0) * 255.0) as u8
}

/// A blue disc with a white bar, anti-aliased (the classic 32 bpp icon).
fn badge(x: u32, y: u32, s: u32) -> [u8; 4] {
    let (fx, fy, r) = (
        x as f32 + 0.5 - s as f32 / 2.0,
        y as f32 + 0.5 - s as f32 / 2.0,
        s as f32 * 0.44,
    );
    let a = cov((fx * fx + fy * fy).sqrt() - r);
    if a == 0 {
        return [0; 4];
    }
    let bar = fx.abs() < s as f32 * 0.24 && fy.abs() < s as f32 * 0.08;
    if bar {
        [255, 255, 255, a]
    } else {
        [20, 110, 230, a]
    }
}

/// A 16 x 16 smiley in a few flat colours, enlarged by whole pixels (pixel art).
fn face(x: u32, y: u32, s: u32) -> [u8; 4] {
    let (gx, gy) = ((x * 16 / s) as i32, (y * 16 / s) as i32);
    let d = (gx - 8) * (gx - 8) + (gy - 8) * (gy - 8);
    if d > 49 {
        return [0; 4];
    }
    if d > 36 {
        return [120, 70, 0, 255];
    }
    if (gy == 5 || gy == 6) && (gx == 5 || gx == 10) {
        return [0, 0, 0, 255];
    }
    if (gy == 10 && (5..=10).contains(&gx)) || (gy == 9 && (gx == 4 || gx == 11)) {
        return [180, 30, 30, 255];
    }
    [255, 205, 40, 255]
}

/// Black and white (for 1 bpp): a window frame.
fn frame(x: u32, y: u32, s: u32) -> [u8; 4] {
    let (m, t) = (s / 8, s / 16);
    let inside = x >= m && y >= m && x < s - m && y < s - m;
    if !inside {
        return [0; 4];
    }
    let edge =
        x < m + t.max(1) || y < m + t.max(1) * 3 || x >= s - m - t.max(1) || y >= s - m - t.max(1);
    if edge {
        [0, 0, 0, 255]
    } else {
        [255, 255, 255, 255]
    }
}

/// An opaque rounded square with a gradient and a white ring: the modern full-bleed tile.
fn tile(x: u32, y: u32, s: u32) -> [u8; 4] {
    let (fx, fy) = (
        x as f32 + 0.5 - s as f32 / 2.0,
        y as f32 + 0.5 - s as f32 / 2.0,
    );
    let (h, r) = (s as f32 / 2.0, s as f32 * 0.16);
    let (qx, qy) = ((fx.abs() - (h - r)).max(0.0), (fy.abs() - (h - r)).max(0.0));
    let a = cov((qx * qx + qy * qy).sqrt() - r);
    if a == 0 {
        return [0; 4];
    }
    let ring = ((fx * fx + fy * fy).sqrt() - s as f32 * 0.25).abs() < s as f32 * 0.05;
    let v = y as f32 / s as f32;
    if ring {
        [255, 255, 255, a]
    } else {
        [
            (250.0 - 60.0 * v) as u8,
            (90.0 + 30.0 * v) as u8,
            (40.0 + 120.0 * v) as u8,
            a,
        ]
    }
}

/// A white glyph (needs the graphite tile).
fn white(x: u32, y: u32, s: u32) -> [u8; 4] {
    let p = badge(x, y, s);
    [250, 250, 250, p[3]]
}

/// A wide banner (twice as wide as tall).
fn wide(x: u32, y: u32, s: u32) -> [u8; 4] {
    let (top, bottom) = (s / 4, s * 3 / 4);
    if y < top || y >= bottom || x < s / 16 || x >= s - s / 16 {
        return [0; 4];
    }
    if (x / (s / 8)).is_multiple_of(2) {
        [40, 160, 80, 255]
    } else {
        [240, 240, 240, 255]
    }
}

fn rgba(side: u32, art: Art) -> Vec<u8> {
    (0..side * side)
        .flat_map(|i| art(i % side, i / side, side))
        .collect()
}

/// A DIB of `art` (bottom-up, with its AND mask): 1, 4 or 8 bpp with a palette of the art's
/// opaque colours, 24 bpp, 32 bpp, or (`bitfields`) 32 bpp BI_BITFIELDS.
fn dib(side: u32, bpp: u16, art: Art, bitfields: bool) -> Vec<u8> {
    let px = rgba(side, art);
    let mut pal: Vec<[u8; 3]> = Vec::new();
    if bpp <= 8 {
        for p in px.chunks(4).filter(|p| p[3] >= 128) {
            let c = [p[0], p[1], p[2]];
            if !pal.contains(&c) {
                pal.push(c);
            }
        }
        assert!(pal.len() <= 1 << bpp, "{} colours for {bpp} bpp", pal.len());
        pal.resize(1 << bpp, [0, 0, 0]);
    }
    let mut d = vec![0u8; 40];
    d[0..4].copy_from_slice(&40u32.to_le_bytes());
    d[4..8].copy_from_slice(&side.to_le_bytes());
    d[8..12].copy_from_slice(&(side * 2).to_le_bytes());
    d[12..14].copy_from_slice(&1u16.to_le_bytes());
    d[14..16].copy_from_slice(&bpp.to_le_bytes());
    if bitfields {
        d[16..20].copy_from_slice(&3u32.to_le_bytes());
        for m in [0x00ff_0000u32, 0x0000_ff00, 0x0000_00ff] {
            d.extend_from_slice(&m.to_le_bytes());
        }
    }
    for c in &pal {
        d.extend_from_slice(&[c[2], c[1], c[0], 0]);
    }
    let stride = (side as usize * bpp as usize).div_ceil(32) * 4;
    for y in (0..side).rev() {
        let mut row = vec![0u8; stride];
        for x in 0..side {
            let o = ((y * side + x) * 4) as usize;
            let p = &px[o..o + 4];
            match bpp {
                32 => row[4 * x as usize..4 * x as usize + 4]
                    .copy_from_slice(&[p[2], p[1], p[0], p[3]]),
                24 => row[3 * x as usize..3 * x as usize + 3].copy_from_slice(&[p[2], p[1], p[0]]),
                _ => {
                    let i = pal
                        .iter()
                        .position(|c| *c == [p[0], p[1], p[2]])
                        .unwrap_or(0) as u8;
                    let per = 8 / bpp as usize;
                    let shift = 8 - bpp as usize * (x as usize % per + 1);
                    row[x as usize / per] |= i << shift;
                }
            }
        }
        d.extend_from_slice(&row);
    }
    let mstride = (side as usize).div_ceil(32) * 4;
    for y in (0..side).rev() {
        let mut row = vec![0u8; mstride];
        for x in 0..side {
            if px[((y * side + x) * 4 + 3) as usize] < 128 {
                row[x as usize / 8] |= 0x80 >> (x % 8);
            }
        }
        d.extend_from_slice(&row);
    }
    d
}

fn png(side: u32, art: Art) -> Vec<u8> {
    vmmate_dockicon::png(&Image::from_rgba(side, side, rgba(side, art)).unwrap()).unwrap()
}

/// An `.ico` of (directory side, bpp, image bytes) entries; `Bad` entries point outside.
enum E {
    Img(u32, u16, Vec<u8>),
    Bad,
}

fn ico(entries: Vec<E>) -> Vec<u8> {
    let n = entries.len();
    let mut out = vec![0, 0, 1, 0];
    out.extend_from_slice(&(n as u16).to_le_bytes());
    let mut off = 6 + 16 * n;
    let mut data = Vec::new();
    for e in &entries {
        match e {
            E::Img(side, bpp, b) => {
                let s = if *side >= 256 { 0 } else { *side as u8 };
                out.extend_from_slice(&[s, s, 0, 0, 1, 0]);
                out.extend_from_slice(&bpp.to_le_bytes());
                out.extend_from_slice(&(b.len() as u32).to_le_bytes());
                out.extend_from_slice(&(off as u32).to_le_bytes());
                off += b.len();
                data.extend_from_slice(b);
            }
            E::Bad => {
                out.extend_from_slice(&[32, 32, 0, 0, 1, 0, 32, 0]);
                out.extend_from_slice(&0x7fff_fff0u32.to_le_bytes());
                out.extend_from_slice(&0x7fff_fff0u32.to_le_bytes());
            }
        }
    }
    out.extend_from_slice(&data);
    out
}

/// The golden cases: (name, .ico bytes).
pub(crate) fn cases() -> Vec<(&'static str, Vec<u8>)> {
    let d32 = |s, art| E::Img(s, 32, dib(s, 32, art, false));
    vec![
        (
            "1bpp-32-mask",
            ico(vec![E::Img(32, 1, dib(32, 1, frame, false))]),
        ),
        (
            "4bpp-16-32-48-pixelart",
            ico([16, 32, 48]
                .map(|s| E::Img(s, 4, dib(s, 4, face, false)))
                .into()),
        ),
        (
            "8bpp-32-48",
            ico([32, 48]
                .map(|s| E::Img(s, 8, dib(s, 8, face, false)))
                .into()),
        ),
        (
            "24bpp-48-and-mask",
            ico(vec![E::Img(48, 24, dib(48, 24, badge, false))]),
        ),
        (
            "32bpp-16-32-48-256bmp",
            ico([16, 32, 48, 256].map(|s| d32(s, badge)).into()),
        ),
        (
            "png256-plus-small",
            ico(vec![
                E::Img(256, 32, png(256, badge)),
                d32(32, badge),
                d32(16, badge),
            ]),
        ),
        ("16-only", ico(vec![d32(16, badge)])),
        (
            "full-tile-png256",
            ico(vec![
                E::Img(256, 32, png(256, tile)),
                d32(48, tile),
                d32(32, tile),
                d32(16, tile),
            ]),
        ),
        (
            "white-glyph-png256",
            ico(vec![E::Img(256, 32, png(256, white))]),
        ),
        ("wide-png256", ico(vec![E::Img(256, 32, png(256, wide))])),
        (
            "bitfields-32bpp-48",
            ico(vec![E::Img(48, 32, dib(48, 32, badge, true))]),
        ),
        (
            "corrupt-plus-valid-32",
            ico(vec![E::Bad, E::Img(64, 32, vec![1, 2, 3]), d32(32, badge)]),
        ),
        (
            "corrupt-only",
            ico(vec![
                E::Bad,
                E::Img(
                    48,
                    32,
                    [&[0x89u8, b'P', b'N', b'G', 13, 10, 26, 10][..], b"broken"].concat(),
                ),
            ]),
        ),
    ]
}

/// 8 x 8 cells of a tile, each its mean premultiplied RGBA at 4 bits a channel, as hex.
fn fingerprint(img: &Image) -> String {
    let (w, n) = (img.w(), 8u32);
    let mut out = String::new();
    for cy in 0..n {
        for cx in 0..n {
            let mut acc = [0f64; 4];
            let (x0, x1, y0, y1) = (cx * w / n, (cx + 1) * w / n, cy * w / n, (cy + 1) * w / n);
            for y in y0..y1 {
                for x in x0..x1 {
                    let o = ((y * w + x) * 4) as usize;
                    let p = &img.rgba()[o..o + 4];
                    let a = p[3] as f64 / 255.0;
                    for k in 0..3 {
                        acc[k] += p[k] as f64 * a;
                    }
                    acc[3] += p[3] as f64;
                }
            }
            let cnt = ((x1 - x0) * (y1 - y0)) as f64;
            for v in acc {
                out.push(
                    char::from_digit(((v / cnt) / 16.0).round().min(15.0) as u32, 16).unwrap(),
                );
            }
        }
    }
    out
}

fn renders(ico: &[u8]) -> Option<(Vec<Image>, Tile, Tile)> {
    let imgs = super::icon_images(ico);
    if imgs.is_empty() {
        return None;
    }
    let light = vmmate_dockicon::auto_tile(&imgs);
    let dark = vmmate_dockicon::auto_dark_tile(&imgs);
    Some((imgs, light, dark))
}

#[test]
fn golden_icons_render_as_pinned() {
    let pinned: Vec<(&str, &str, &str)> = include_str!("present_golden.txt")
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let mut it = l.split(' ');
            (
                it.next().unwrap(),
                it.next().unwrap_or(""),
                it.next().unwrap_or(""),
            )
        })
        .collect();
    let print = std::env::var_os("VMMATE_ICON_GOLDEN_PRINT").is_some();
    let mut bad = Vec::new();
    for (name, ico) in cases() {
        let got = match renders(&ico) {
            None => ("none".to_string(), "none".to_string()),
            Some((imgs, light, dark)) => (
                fingerprint(&vmmate_dockicon::render_tile(&imgs, 256, light).unwrap()),
                fingerprint(&vmmate_dockicon::render_tile(&imgs, 256, dark).unwrap()),
            ),
        };
        if print {
            println!("{name} {} {}", got.0, got.1);
            continue;
        }
        let Some((_, l, d)) = pinned.iter().find(|p| p.0 == name) else {
            bad.push(format!("{name}: not pinned"));
            continue;
        };
        let close = |a: &str, b: &str| {
            a == b
                || a.len() == b.len()
                    && a.chars().zip(b.chars()).all(|(x, y)| {
                        (x.to_digit(16).unwrap_or(99) as i32 - y.to_digit(16).unwrap_or(0) as i32)
                            .abs()
                            <= 1
                    })
        };
        if !close(&got.0, l) || !close(&got.1, d) {
            bad.push(format!("{name}: {} {}", got.0, got.1));
        }
    }
    assert!(
        bad.is_empty(),
        "changed renders (VMMATE_ICON_GOLDEN_PRINT=1 to re-pin):
{}",
        bad.join(
            "
"
        )
    );
}

#[test]
fn golden_icons_keep_their_rules() {
    let all: std::collections::HashMap<_, _> = cases().into_iter().collect();
    let imgs = |n: &str| super::icon_images(&all[n]);
    // every case but the corrupt one yields a complete .icns, light and dark
    for (name, ico) in &all {
        let icns = super::program_icns(ico);
        if *name == "corrupt-only" {
            assert!(icns.is_none() && super::program_icns_dark(ico).is_none());
            continue;
        }
        let icns = icns.unwrap_or_else(|| panic!("{name}"));
        assert_eq!(&icns[..4], b"icns");
        for (t, _) in vmmate_dockicon::ICNS_SIZES {
            assert!(
                icns.windows(4).any(|w| w == t),
                "{name}: {}",
                String::from_utf8_lossy(t)
            );
        }
        assert!(super::program_icns_dark(ico).is_some(), "{name} dark");
    }
    // the decoder took every format: 1/4/8/24/32 bpp, AND masks, PNG, bitfields
    assert_eq!(imgs("1bpp-32-mask").len(), 1);
    assert_eq!(imgs("4bpp-16-32-48-pixelart").len(), 3);
    assert_eq!(imgs("32bpp-16-32-48-256bmp")[0].w(), 256);
    assert_eq!(imgs("bitfields-32bpp-48")[0].w(), 48);
    assert_eq!(imgs("corrupt-plus-valid-32").len(), 1);
    // small art fills at least MIN_FILL of the body above the Dock's 32 px entry (smoothly
    // where doubling falls short); the 16 and 32 px entries only double by whole pixels, and
    // anti-aliased art at most 2x
    for n in [
        "4bpp-16-32-48-pixelart",
        "1bpp-32-mask",
        "16-only",
        "corrupt-plus-valid-32",
    ] {
        for px in [64, 128, 256, 512, 1024] {
            let (_, _, f) = vmmate_dockicon::choose(&imgs(n), px).unwrap();
            let body = vmmate_dockicon::grid(px).1;
            assert!(
                f.w.max(f.h) as f32 >= vmmate_dockicon::MIN_FILL * body - 1.0,
                "{n} {px}: {f:?}"
            );
        }
        for px in [16, 32] {
            let (_, _, f) = vmmate_dockicon::choose(&imgs(n), px).unwrap();
            assert!(
                f.scale <= 1.0 || (f.nearest && f.scale.log2().fract() == 0.0),
                "{n} {px}: {f:?}"
            );
        }
    }
    let (_, _, f) = vmmate_dockicon::choose(&imgs("16-only"), 32).unwrap();
    assert!(f.scale <= 2.0, "16-only: {f:?}");
    // the full tile fills its body; the white glyph gets graphite; the 256 px PNG is used at 256
    assert!(vmmate_dockicon::full_tile(&imgs("full-tile-png256")));
    assert!(!vmmate_dockicon::full_tile(&imgs("png256-plus-small")));
    assert_eq!(
        vmmate_dockicon::auto_tile(&imgs("white-glyph-png256")),
        Tile::Graphite
    );
    let (i, _, _) = vmmate_dockicon::choose(&imgs("png256-plus-small"), 256).unwrap();
    assert_eq!(imgs("png256-plus-small")[i].w(), 256);
}

/// Contact sheet rows: 16, 32, 64, 128 and 256 px light tiles on a light background, then 128
/// and 256 px dark tiles on a dark one.
const SHEET_SIZES: [(u32, bool); 7] = [
    (16, false),
    (32, false),
    (64, false),
    (128, false),
    (256, false),
    (128, true),
    (256, true),
];

fn sheet_row(rows: &mut Vec<(String, Vec<Image>)>, name: String, ico: &[u8]) {
    if let Some(dir) = std::env::var_os("VMMATE_ICON_SHEET") {
        let icns = std::path::Path::new(&dir).join("icns");
        let _ = std::fs::create_dir_all(&icns);
        let stem: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        if let (Some(l), Some(d)) = (super::program_icns(ico), super::program_icns_dark(ico)) {
            let _ = std::fs::write(icns.join(format!("{stem}.icns")), l);
            let _ = std::fs::write(icns.join(format!("{stem}-dark.icns")), d);
        }
    }
    let Some((imgs, light, dark)) = renders(ico).or_else(|| {
        // no icon: the presenter's monogram (its glyph, from its --monogram-glyph test hook)
        let png = std::fs::read(std::env::var_os("VMMATE_ICON_SHEET_MONOGRAM")?).ok()?;
        let g = crate::apps::icon::decode_png(&png)?;
        let imgs = vec![Image::from_rgba(g.w, g.h, g.px)?];
        let (l, d) = (
            vmmate_dockicon::auto_tile(&imgs),
            vmmate_dockicon::auto_dark_tile(&imgs),
        );
        Some((imgs, l, d))
    }) else {
        rows.push((
            format!("{name} (no icon, no monogram glyph given)"),
            Vec::new(),
        ));
        return;
    };
    let tiles = SHEET_SIZES
        .iter()
        .filter_map(|&(px, d)| {
            vmmate_dockicon::render_tile(&imgs, px, if d { dark } else { light })
        })
        .collect();
    rows.push((name, tiles));
}

#[test]
#[ignore = "writes a contact sheet: VMMATE_ICON_SHEET=<dir> [VMMATE_ICON_SHEET_EXES=a.exe;b.exe]"]
fn contact_sheet() {
    let dir =
        std::path::PathBuf::from(std::env::var_os("VMMATE_ICON_SHEET").expect("VMMATE_ICON_SHEET"));
    std::fs::create_dir_all(&dir).unwrap();
    let mut rows = Vec::new();
    let corpus = dir.join("corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    for (name, ico) in cases() {
        std::fs::write(corpus.join(format!("{name}.ico")), &ico).unwrap();
        sheet_row(&mut rows, name.to_string(), &ico);
    }
    for exe in std::env::var("VMMATE_ICON_SHEET_EXES")
        .unwrap_or_default()
        .split(';')
        .filter(|s| !s.is_empty())
    {
        let bytes = std::fs::read(exe).unwrap_or_default();
        let ico = vmmate_pe::Pe::parse(&bytes)
            .ok()
            .and_then(|pe| vmmate_pe::resource::icon_ico(&pe));
        let name = std::path::Path::new(exe)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        sheet_row(&mut rows, name, &ico.unwrap_or_default());
    }
    let gap = 12u32;
    let w = SHEET_SIZES.iter().map(|s| s.0 + gap).sum::<u32>() + gap;
    let row_h = 256 + gap;
    let h = row_h * rows.len() as u32 + gap;
    let mut px = vec![0u8; (w * h * 4) as usize];
    let split = SHEET_SIZES.iter().take(5).map(|s| s.0 + gap).sum::<u32>() + gap / 2;
    for y in 0..h {
        for x in 0..w {
            let o = ((y * w + x) * 4) as usize;
            let bg = if x < split { 236 } else { 30 };
            px[o..o + 4].copy_from_slice(&[bg, bg, bg + 2, 255]);
        }
    }
    let mut legend = String::new();
    for (r, (name, tiles)) in rows.iter().enumerate() {
        legend.push_str(&format!(
            "row {}: {name}
",
            r + 1
        ));
        let mut x0 = gap;
        for t in tiles {
            let y0 = gap + r as u32 * row_h + (256 - t.h()) / 2;
            for y in 0..t.h() {
                for x in 0..t.w() {
                    let s = ((y * t.w() + x) * 4) as usize;
                    let d = (((y0 + y) * w + x0 + x) * 4) as usize;
                    let a = t.rgba()[s + 3] as u32;
                    for k in 0..3 {
                        px[d + k] = ((t.rgba()[s + k] as u32 * a + px[d + k] as u32 * (255 - a))
                            / 255) as u8;
                    }
                }
            }
            x0 += t.w() + gap;
        }
    }
    std::fs::write(
        dir.join("contact-sheet.png"),
        vmmate_dockicon::png_rgba(w, h, &px).unwrap(),
    )
    .unwrap();
    std::fs::write(dir.join("contact-sheet.txt"), legend).unwrap();
}
