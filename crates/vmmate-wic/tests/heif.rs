// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! The HEIF box walk: synthetic files (boxes only, no HEVC data) for what it finds
//! and refuses, and the decoder through a fake hardware hook (the real one, ImageIO, is tested
//! in crates/vmmate-media `imageio` and under the module harness).

use std::sync::atomic::{AtomicUsize, Ordering};
use vmmate_wic::codec::heif::{self, Op, Parsed};
use vmmate_wic::codec::{self, Error, Kind};
use vmmate_wic::fmt::Fmt;

fn bx(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(ty);
    v.extend_from_slice(body);
    v
}

fn full(ty: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = ((u32::from(version) << 24) | flags).to_be_bytes().to_vec();
    b.extend_from_slice(body);
    bx(ty, &b)
}

fn infe(id: u16, ty: &[u8; 4]) -> Vec<u8> {
    let mut b = id.to_be_bytes().to_vec();
    b.extend_from_slice(&[0, 0]);
    b.extend_from_slice(ty);
    b.push(0);
    full(b"infe", 2, 0, &b)
}

fn reference(kind: &[u8; 4], from: u16, to: &[u16]) -> Vec<u8> {
    let mut b = from.to_be_bytes().to_vec();
    b.extend_from_slice(&(to.len() as u16).to_be_bytes());
    for t in to {
        b.extend_from_slice(&t.to_be_bytes());
    }
    bx(kind, &b)
}

/// A file: items (id, type), references, properties, associations (item, [(essential, index)]).
struct File {
    major: [u8; 4],
    handler: [u8; 4],
    primary: u16,
    items: Vec<(u16, [u8; 4])>,
    refs: Vec<Vec<u8>>,
    props: Vec<Vec<u8>>,
    assoc: Vec<(u16, Vec<(bool, u8)>)>,
    /// boxes written twice (`meta`, or `meta`'s children, or `iprp`'s): refused (wic-heif2)
    twice: Vec<[u8; 4]>,
    /// the item ids `iloc` lists, in order (None: every item once)
    iloc_ids: Option<Vec<u16>>,
}

impl File {
    /// one 64x48 hvc1 item, with `extra` properties after hvcC and ispe
    fn simple(extra: Vec<Vec<u8>>) -> File {
        let mut props = vec![bx(b"hvcC", &[1; 23]), ispe(64, 48)];
        let n = props.len() + extra.len();
        props.extend(extra);
        File {
            major: *b"heic",
            handler: *b"pict",
            primary: 1,
            items: vec![(1, *b"hvc1")],
            refs: vec![],
            props,
            assoc: vec![(1, (1..=n as u8).map(|i| (i == 1, i)).collect())],
            twice: vec![],
            iloc_ids: None,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        // twice: the second time with the data's real offset (the boxes' sizes do not change)
        let first = self.bytes_at(0);
        self.bytes_at(first.len() - 16)
    }

    /// iloc version 0, 4-byte offsets and lengths: every item one 4-byte extent at `data`
    fn iloc(&self, data: usize) -> Vec<u8> {
        let mut b = vec![0x44, 0x00];
        let items: Vec<u16> = self
            .iloc_ids
            .clone()
            .unwrap_or_else(|| self.items.iter().map(|&(id, _)| id).collect());
        b.extend_from_slice(&(items.len() as u16).to_be_bytes());
        for (k, id) in items.iter().enumerate() {
            b.extend_from_slice(&id.to_be_bytes());
            b.extend_from_slice(&[0, 0, 0, 1]);
            b.extend_from_slice(&((data + 4 * (k % 4)) as u32).to_be_bytes());
            b.extend_from_slice(&4u32.to_be_bytes());
        }
        full(b"iloc", 0, 0, &b)
    }

    fn bytes_at(&self, data: usize) -> Vec<u8> {
        let mut meta = self.meta(data);
        // a box of `twice` again right after itself
        let twice = |boxes: &mut Vec<u8>, ty: &[u8; 4]| {
            let mut at = 0;
            while at + 8 <= boxes.len() {
                let n = u32::from_be_bytes(boxes[at..at + 4].try_into().unwrap()) as usize;
                if &boxes[at + 4..at + 8] == ty {
                    let copy = boxes[at..at + n].to_vec();
                    boxes.splice(at + n..at + n, copy);
                    return true;
                }
                at += n;
            }
            false
        };
        for ty in self.twice.iter().filter(|t| *t != b"meta") {
            if !twice(&mut meta.1, ty) {
                // inside iprp (ipco, ipma): its size grows by the copy
                let at = meta.1.windows(4).position(|w| w == b"iprp").unwrap() - 4;
                let n = u32::from_be_bytes(meta.1[at..at + 4].try_into().unwrap()) as usize;
                let mut iprp = meta.1[at + 8..at + n].to_vec();
                assert!(twice(&mut iprp, ty), "{ty:?}");
                meta.1.splice(at..at + n, bx(b"iprp", &iprp));
            }
        }
        let mut top = [bx(b"ftyp", &meta.0), full(b"meta", 0, 0, &meta.1)].concat();
        if self.twice.contains(b"meta") {
            let m = top[meta_at(&top)..].to_vec();
            top.extend(m);
        }
        [top, bx(b"mdat", &[0; 8]), vec![0; 8]].concat()
    }

    /// (ftyp's body, meta's body)
    fn meta(&self, data: usize) -> (Vec<u8>, Vec<u8>) {
        let mut ftyp = self.major.to_vec();
        ftyp.extend_from_slice(&[0, 0, 0, 0]);
        ftyp.extend_from_slice(b"mif1heic");
        let mut meta = Vec::new();
        let mut h = vec![0, 0, 0, 0];
        h.extend_from_slice(&self.handler);
        h.extend_from_slice(&[0; 13]);
        meta.extend(full(b"hdlr", 0, 0, &h));
        meta.extend(full(b"pitm", 0, 0, &self.primary.to_be_bytes()));
        let mut iinf = (self.items.len() as u16).to_be_bytes().to_vec();
        for (id, ty) in &self.items {
            iinf.extend(infe(*id, ty));
        }
        meta.extend(full(b"iinf", 0, 0, &iinf));
        if !self.refs.is_empty() {
            meta.extend(full(b"iref", 0, 0, &self.refs.concat()));
        }
        let mut ipma = (self.assoc.len() as u32).to_be_bytes().to_vec();
        for (item, a) in &self.assoc {
            ipma.extend_from_slice(&item.to_be_bytes());
            ipma.push(a.len() as u8);
            for &(e, i) in a {
                ipma.push(if e { 0x80 } else { 0 } | i);
            }
        }
        let iprp = [
            bx(b"ipco", &self.props.concat()),
            full(b"ipma", 0, 0, &ipma),
        ]
        .concat();
        meta.extend(bx(b"iprp", &iprp));
        meta.extend(self.iloc(data));
        (ftyp, meta)
    }
}

/// Where the `meta` box starts (after `ftyp`).
fn meta_at(b: &[u8]) -> usize {
    u32::from_be_bytes(b[..4].try_into().unwrap()) as usize
}

fn ispe(w: u32, h: u32) -> Vec<u8> {
    full(b"ispe", 0, 0, &[w.to_be_bytes(), h.to_be_bytes()].concat())
}

#[test]
fn finds_size_transform_alpha_icc() {
    let f = File::simple(vec![]).bytes();
    assert!(heif::sniff(&f));
    let p = heif::parse(&f).expect("parse");
    assert_eq!(
        p,
        Parsed {
            coded: (64, 48),
            ops: vec![],
            alpha: false,
            icc: None
        }
    );

    // irot 3 (EXIF 6), then imir: displayed size swapped, ops in ipma order
    let f = File::simple(vec![bx(b"irot", &[3]), bx(b"imir", &[0])]).bytes();
    let p = heif::parse(&f).unwrap();
    assert_eq!(p.ops, vec![Op::Rot(3), Op::Mirror(0)]);
    assert_eq!(p.size(), (48, 64));
    // irot 0 is no op
    assert!(
        heif::parse(&File::simple(vec![bx(b"irot", &[0])]).bytes())
            .unwrap()
            .ops
            .is_empty()
    );

    // an ICC profile
    let icc = b"ICC-PROFILE-BYTES";
    let f = File::simple(vec![bx(b"colr", &[b"prof".as_slice(), icc].concat())]).bytes();
    let p = heif::parse(&f).unwrap();
    assert_eq!(&f[p.icc.clone().unwrap()], icc);
    // nclx is no profile
    let f = File::simple(vec![bx(b"colr", b"nclx\0\x01\0\x0d\0\x01\x80")]).bytes();
    assert_eq!(heif::parse(&f).unwrap().icc, None);

    // an alpha plane: item 2 with auxl -> 1 and the alpha URN
    let mut a = File::simple(vec![]);
    a.items.push((2, *b"hvc1"));
    a.refs.push(reference(b"auxl", 2, &[1]));
    a.props
        .push(full(b"auxC", 0, 0, b"urn:mpeg:hevc:2015:auxid:1\0"));
    a.assoc
        .push((2, vec![(true, 1), (true, a.props.len() as u8)]));
    assert!(heif::parse(&a.bytes()).unwrap().alpha);
    // a depth map is not alpha
    let n = a.props.len();
    a.props[n - 1] = full(b"auxC", 0, 0, b"urn:mpeg:hevc:2015:auxid:2\0");
    assert!(!heif::parse(&a.bytes()).unwrap().alpha);
}

#[test]
fn grids() {
    let mut g = File::simple(vec![]);
    g.primary = 10;
    g.items = vec![(1, *b"hvc1"), (2, *b"hvc1"), (10, *b"grid")];
    g.refs.push(reference(b"dimg", 10, &[1, 2]));
    g.props.push(ispe(1000, 48));
    g.assoc = vec![
        (1, vec![(true, 1), (false, 2)]),
        (2, vec![(true, 1), (false, 2)]),
        (10, vec![(false, 3)]),
    ];
    assert_eq!(heif::parse(&g.bytes()).unwrap().coded, (1000, 48));
    // a tile that is not HEVC (AVIF's av01, JPEG items): not ours
    g.items[1].1 = *b"av01";
    assert_eq!(heif::parse(&g.bytes()), Err(Error::Unsupported));
    // a grid without tiles
    g.refs.clear();
    assert!(heif::parse(&g.bytes()).is_err());
}

#[test]
fn refusals() {
    let ok = File::simple(vec![]);
    let parse = |f: &File| heif::parse(&f.bytes());
    // AVIF / JPEG primary items
    for ty in [b"av01", b"jpeg"] {
        let mut f = File::simple(vec![]);
        f.items[0].1 = *ty;
        assert_eq!(parse(&f), Err(Error::Unsupported));
    }
    // not a still image
    let mut f = File::simple(vec![]);
    f.handler = *b"vide";
    assert_eq!(parse(&f), Err(Error::Unsupported));
    // not a HEIF brand
    let mut f = File::simple(vec![]);
    f.major = *b"avif";
    assert!(!heif::sniff(&f.bytes()));
    assert_eq!(parse(&f), Err(Error::Unsupported));
    // a crop, an unknown essential property (an unknown non-essential one is fine)
    // a crop: the frame is the crop (integer sizes, not past ispe, before any rotation)
    let clap = |wn: u32, wd: u32, hn: u32, hd: u32| {
        let b: Vec<u8> = [wn, wd, hn, hd, 0, 1, 0, 1]
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        bx(b"clap", &b)
    };
    assert_eq!(
        parse(&File::simple(vec![clap(63, 1, 47, 1)]))
            .unwrap()
            .coded,
        (63, 47)
    );
    assert_eq!(
        parse(&File::simple(vec![clap(63, 1, 47, 1), bx(b"irot", &[1])]))
            .unwrap()
            .size(),
        (47, 63)
    );
    assert_eq!(
        parse(&File::simple(vec![clap(127, 2, 47, 1)])),
        Err(Error::Unsupported)
    );
    assert_eq!(
        parse(&File::simple(vec![clap(65, 1, 47, 1)])),
        Err(Error::Corrupt)
    );
    assert_eq!(
        parse(&File::simple(vec![clap(63, 0, 47, 1)])),
        Err(Error::Unsupported)
    );
    assert_eq!(
        parse(&File::simple(vec![bx(b"irot", &[1]), clap(63, 1, 47, 1)])),
        Err(Error::Unsupported)
    );
    let mut f = File::simple(vec![bx(b"xyzw", &[0; 4])]);
    assert!(parse(&f).is_ok());
    let last = f.assoc[0].1.len() - 1;
    f.assoc[0].1[last].0 = true;
    assert_eq!(parse(&f), Err(Error::Unsupported));
    // sizes: zero, too large, missing ispe, a property index past ipco
    let mut f = File::simple(vec![]);
    f.props[1] = ispe(0, 48);
    assert_eq!(parse(&f), Err(Error::Corrupt));
    f.props[1] = ispe(70000, 48);
    assert_eq!(parse(&f), Err(Error::TooBig));
    let mut f = File::simple(vec![]);
    f.assoc[0].1.pop();
    assert_eq!(parse(&f), Err(Error::Corrupt));
    let mut f = File::simple(vec![]);
    f.assoc[0].1.push((false, 9));
    assert_eq!(parse(&f), Err(Error::Corrupt));
    // the primary item missing from iinf, duplicate item ids
    let mut f = File::simple(vec![]);
    f.primary = 7;
    assert_eq!(parse(&f), Err(Error::Corrupt));
    let mut f = File::simple(vec![]);
    f.items.push((1, *b"hvc1"));
    assert_eq!(parse(&f), Err(Error::Corrupt));
    // a box ImageIO and we could each take a different copy of: two `meta`,
    // two of a `meta` child, two `ipco`/`ipma`, an item twice in `iloc`; each copy alone is fine
    for ty in [
        b"meta", b"hdlr", b"pitm", b"iinf", b"iprp", b"iloc", b"ipco", b"ipma",
    ] {
        let mut f = File::simple(vec![]);
        f.twice = vec![*ty];
        assert_eq!(parse(&f), Err(Error::Corrupt), "{ty:?}");
    }
    let mut f = File::simple(vec![]);
    f.iloc_ids = Some(vec![1, 1]);
    assert_eq!(parse(&f), Err(Error::Corrupt));
    // a grid whose second tile is missing from iloc while the grid item is listed twice: as many
    // entries as a complete file (what the entry count accepted), still refused
    let mut f = File::simple(vec![]);
    f.items = vec![(1, *b"grid"), (2, *b"hvc1"), (3, *b"hvc1")];
    f.refs = vec![reference(b"dimg", 1, &[2, 3])];
    assert!(parse(&f).is_ok());
    f.iloc_ids = Some(vec![1, 2]);
    assert_eq!(parse(&f), Err(Error::Corrupt));
    f.iloc_ids = Some(vec![1, 1, 2]);
    assert_eq!(parse(&f), Err(Error::Corrupt));
    f.iloc_ids = Some(vec![3, 1, 2]);
    assert!(parse(&f).is_ok());
    // the coded data cut off (a truncated download): refused, not decoded as garbage
    let b = ok.bytes();
    assert!(heif::parse(&b).is_ok());
    assert_eq!(heif::parse(&b[..b.len() - 14]), Err(Error::Corrupt));
    // every truncation and single-byte change: an answer, never a panic
    let b = ok.bytes();
    for n in 0..b.len() {
        let _ = heif::parse(&b[..n]);
        for v in [0u8, 0x7f, 0xff] {
            let mut m = b.clone();
            m[n] = v;
            let _ = heif::parse(&m);
        }
    }
}

static CALLS: AtomicUsize = AtomicUsize::new(0);

/// Fills the stored picture with its pixel index (B = index, G = row, R = column, A = 200).
fn fake(bytes: &[u8], w: u32, h: u32, out: &mut [u8], stride: usize) -> bool {
    CALLS.fetch_add(1, Ordering::SeqCst);
    assert!(heif::sniff(bytes));
    assert!(stride >= w as usize * 4 && out.len() >= stride * (h as usize - 1) + w as usize * 4);
    for y in 0..h as usize {
        for x in 0..w as usize {
            out[y * stride + x * 4..][..4].copy_from_slice(&[
                (y * w as usize + x) as u8,
                y as u8,
                x as u8,
                200,
            ]);
        }
    }
    true
}

#[test]
fn decodes_through_the_hook_with_transform() {
    heif::set_hw(fake);
    assert_eq!(Kind::sniff(&File::simple(vec![]).bytes()), Some(Kind::Heif));
    let f = codec::decode(Kind::Heif, &File::simple(vec![]).bytes()).expect("decode");
    assert_eq!(
        (f.info.width, f.info.height, f.info.fmt),
        (64, 48, Fmt::Bgr32)
    );
    assert_eq!(&f.pixels[4 * 65..4 * 66], &[65, 1, 1, 200]);
    // orientation 6 (irot 3): displayed 48x64; displayed (0, 0) is stored (0, 47)
    let f = codec::decode(Kind::Heif, &File::simple(vec![bx(b"irot", &[3])]).bytes()).unwrap();
    assert_eq!((f.info.width, f.info.height), (48, 64));
    assert_eq!(&f.pixels[..4], &[(47 * 64) as u8, 47, 0, 200]);
    // displayed (47, 0) is stored (0, 0); displayed (0, 63) is stored (63, 47)
    assert_eq!(&f.pixels[47 * 4..48 * 4], &[0, 0, 0, 200]);
    assert_eq!(
        &f.pixels[63 * f.stride..63 * f.stride + 4],
        &[(47 * 64 + 63) as u8, 47, 63, 200]
    );
    // alpha: 32bppBGRA
    let mut a = File::simple(vec![]);
    a.items.push((2, *b"hvc1"));
    a.refs.push(reference(b"auxl", 2, &[1]));
    a.props.push(full(
        b"auxC",
        0,
        0,
        b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha\0",
    ));
    a.assoc
        .push((2, vec![(a.props.len() as u8 == 0, a.props.len() as u8)]));
    assert_eq!(
        codec::decode(Kind::Heif, &a.bytes()).unwrap().info.fmt,
        Fmt::Bgra32
    );
    assert!(CALLS.load(Ordering::SeqCst) >= 3);
}

/// ImageIO-written files (tests/engine/wic/heif-corpus.c output in VMMATE_WIC_HEIF_CORPUS): every
/// one parses, with the size and transform its name says; halves of them do not.
#[test]
fn corpus_files() {
    let Ok(dir) = std::env::var("VMMATE_WIC_HEIF_CORPUS") else {
        return;
    };
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_none_or(|x| x != "heic") {
            continue;
        }
        let b = std::fs::read(&p).unwrap();
        let r = heif::parse(&b).unwrap_or_else(|e| panic!("{}: {e:?}", p.display()));
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(r.ops.is_empty(), !name.contains("orient"), "{name}");
        assert_eq!(r.alpha, name.contains("alpha"), "{name}");
        if name.contains("orient6") {
            assert_eq!((r.ops.clone(), r.size()), (vec![Op::Rot(3)], (480, 640)));
            assert!(r.icc.is_some(), "Display P3 profile");
        }
        assert!(heif::parse(&b[..b.len() / 2]).is_err(), "{name} half");
        n += 1;
    }
    assert!(n > 0);
}

/// The fuzz target's seeds for duplicate boxes and `iloc` entries: with
/// VMMATE_WIC_HEIF_SEEDS=<dir> (e.g. crates/vmmate-wic/fuzz/corpus/heif) they are written there.
#[test]
fn duplicate_box_seeds() {
    let mut seeds: Vec<(String, Vec<u8>)> = Vec::new();
    for ty in [
        b"meta", b"hdlr", b"pitm", b"iinf", b"iprp", b"iloc", b"ipco", b"ipma",
    ] {
        let mut f = File::simple(vec![bx(b"irot", &[1])]);
        f.twice = vec![*ty];
        seeds.push((format!("dup-{}", String::from_utf8_lossy(ty)), f.bytes()));
    }
    let mut f = File::simple(vec![]);
    f.items = vec![(1, *b"grid"), (2, *b"hvc1"), (3, *b"hvc1")];
    f.refs = vec![reference(b"dimg", 1, &[2, 3])];
    for (name, ids) in [
        ("iloc-dup-grid", vec![1, 1, 2]),
        ("iloc-dup-tile", vec![1, 2, 2, 3]),
        ("iloc-ok-grid", vec![3, 1, 2]),
    ] {
        f.iloc_ids = Some(ids);
        seeds.push((name.into(), f.bytes()));
    }
    for (name, b) in &seeds {
        assert!(heif::sniff(b), "{name}");
        assert_eq!(
            heif::parse(b).is_ok(),
            name.starts_with("iloc-ok"),
            "{name}"
        );
    }
    if let Some(dir) = std::env::var_os("VMMATE_WIC_HEIF_SEEDS") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, b) in &seeds {
            std::fs::write(dir.join(format!("seed-{name}")), b).unwrap();
        }
    }
}
