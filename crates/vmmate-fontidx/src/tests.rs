//! The cases of docs/specs/controller-font-index.md section 7 that run without the Mac (FT-E1 to
//! FT-E9, FT-E11, FT-N2, FT-N3, FT-N5 to FT-N10) and the formats' own checks. FT-E10 runs on the
//! Mac in the controller (its host fonts) and here over the Linux host's fonts, with FONT-INV-5's
//! size items measured.

use super::*;
use crate::synth::*;

fn faces_of(font: &[u8]) -> Option<(u32, Vec<Vec<u8>>)> {
    sfnt::file_faces(&font, &sfnt::Budget::new(u64::MAX))
}

/// A deadline no test build reaches.
fn far() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(120)
}

fn replace(tables: &mut [([u8; 4], Vec<u8>)], tag: &[u8; 4], f: impl FnOnce(&mut Vec<u8>)) {
    f(&mut tables.iter_mut().find(|(t, _)| t == tag).unwrap().1);
}

#[test]
fn ft_e1_blob_keeps_the_tables_whole() {
    let t = ft_e1_tables(true);
    let font = sfnt(&t);
    let (declared, blobs) = faces_of(&font).unwrap();
    assert_eq!((declared, blobs.len()), (1, 1));
    let b = &blobs[0];
    assert_eq!(&b[..4], &[0, 1, 0, 0]);
    assert_eq!(tags(b), [*b"CFF ", *b"OS/2", *b"head", *b"hhea", *b"name"]);
    for tag in [b"head", b"hhea", b"OS/2"] {
        let orig = &t.iter().find(|(x, _)| x == tag).unwrap().1;
        assert_eq!(table(b, tag).unwrap(), orig.as_slice(), "{tag:?}");
    }
    assert_eq!(&table(b, b"OS/2").unwrap()[58..62], b"Test");
    assert_eq!(table(b, b"CFF ").unwrap(), &[1, 0, 4, 2]);
    // FONT-11: the name holds exactly IDs 1, 4 and 2 of the original (6, 1, 4, 2), in that order,
    // with platform, encoding, language and strings unchanged, and no ID 6
    let name = table(b, b"name").unwrap();
    assert_eq!(
        name_records(name),
        [
            (3, 1, 0x409, 1, utf16("Test")),
            (3, 1, 0x409, 4, utf16("Test Regular")),
            (1, 0, 0, 2, b"Regular".to_vec())
        ]
    );
    assert_eq!(&name[..6], &[0, 0, 0, 3, 0, 42]);
    assert_eq!(name.len(), 42 + 8 + 24 + 7);
    assert_eq!(b.len() as u64, font_11a_len(b));
    // search fields of a 5-table directory; tables 4-byte aligned; checksums kept
    assert_eq!(&b[4..12], &[0, 5, 0, 64, 0, 2, 0, 16]);
    for i in 0..5 {
        let r = &b[12 + 16 * i..28 + 16 * i];
        assert_eq!(u32::from_be_bytes(r[8..12].try_into().unwrap()) % 4, 0);
        assert_eq!(&r[4..8], &r[..4], "checksum as in the original");
    }
    assert_eq!(b.len() % 4, 0);
    // a short CFF table is copied whole
    let mut short = ft_e1_tables(false);
    short.push((*b"CFF ", vec![1, 0]));
    let (_, blobs) = faces_of(&sfnt(&short)).unwrap();
    assert_eq!(table(&blobs[0], b"CFF ").unwrap(), &[1, 0]);
    // OTTO is a single face too
    let (_, blobs) = faces_of(&sfnt_at(0, *b"OTTO", &t)).unwrap();
    assert_eq!(blobs.len(), 1);
}

#[test]
fn ft_e2_no_cff_no_cff_table() {
    let (_, blobs) = faces_of(&sfnt(&ft_e1_tables(false))).unwrap();
    assert_eq!(tags(&blobs[0]), [*b"OS/2", *b"head", *b"hhea", *b"name"]);
    assert_eq!(&blobs[0][4..12], &[0, 4, 0, 64, 0, 2, 0, 0]);
}

#[test]
fn ft_e3_ft_n2_refused_tables() {
    for tag in [
        b"EBLC", b"EBDT", b"EBSC", b"CBLC", b"CBDT", b"sbix", b"bloc", b"bdat", b"bhed", b"CFF2",
        b"fvar",
    ] {
        let mut t = ft_e1_tables(false);
        t.push((*tag, vec![0; 8]));
        assert!(faces_of(&sfnt(&t)).is_none(), "{tag:?}");
    }
}

#[test]
fn ft_e4_short_tables() {
    for (tag, len) in [
        (b"OS/2", 78),
        (b"OS/2", 85),
        (b"head", 53),
        (b"hhea", 35),
        (b"name", 5),
    ] {
        let mut t = ft_e1_tables(false);
        replace(&mut t, tag, |b| b.truncate(len));
        assert!(faces_of(&sfnt(&t)).is_none(), "{tag:?} {len}");
    }
    // OS/2 of version 1 (86 bytes) is enough
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"OS/2", |b| b.truncate(86));
    assert!(faces_of(&sfnt(&t)).is_some());
    // a missing required table
    for tag in [b"head", b"hhea", b"OS/2", b"name"] {
        let t: Vec<_> = ft_e1_tables(false)
            .into_iter()
            .filter(|(x, _)| x != tag)
            .collect();
        assert!(faces_of(&sfnt(&t)).is_none(), "{tag:?}");
    }
}

/// Set a field of the table record of `tag` in a one-face file (8: offset, 12: length).
fn poke_record(font: &mut [u8], tag: &[u8; 4], field: usize, v: u32) {
    let n = u16::from_be_bytes([font[4], font[5]]) as usize;
    let i = (0..n)
        .find(|&i| &font[12 + 16 * i..16 + 16 * i] == tag)
        .unwrap();
    font[12 + 16 * i + field..16 + 16 * i + field].copy_from_slice(&v.to_be_bytes());
}

#[test]
fn ft_e5_ft_n3_bad_directories() {
    let font = sfnt(&ft_e1_tables(false));
    let mut f = font.clone();
    poke_record(&mut f, b"head", 8, 0xFFFF_FFF0);
    assert!(faces_of(&f).is_none());
    let mut f = font.clone();
    poke_record(&mut f, b"cmap", 12, 0);
    assert!(faces_of(&f).is_none(), "zero-length table");
    let mut f = font.clone();
    poke_record(&mut f, b"cmap", 0, u32::from_be_bytes(*b"OS/2"));
    assert!(faces_of(&f).is_none(), "duplicate tag");
    let mut f = font.clone();
    poke_record(&mut f, b"name", 12, 0x7FFF_FFFF);
    assert!(faces_of(&f).is_none(), "past the end");
    // a name string past the table, a record array past it, a format 2 table
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"name", |b| {
        b[6 + 12 + 10..6 + 12 + 12].copy_from_slice(&0x0400u16.to_be_bytes())
    });
    assert!(faces_of(&sfnt(&t)).is_none());
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"name", |b| {
        b[2..4].copy_from_slice(&40u16.to_be_bytes())
    });
    assert!(faces_of(&sfnt(&t)).is_none());
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"name", |b| {
        b[0..2].copy_from_slice(&2u16.to_be_bytes())
    });
    assert!(faces_of(&sfnt(&t)).is_none());
    // format 1 with its language tags inside the table is fine
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"name", |b| {
        b[0..2].copy_from_slice(&1u16.to_be_bytes());
        let storage = u16::from_be_bytes([b[4], b[5]]) as usize;
        // one language tag record (length 2, offset 0) between the records and the strings
        b.splice(storage..storage, [0, 1, 0, 2, 0, 0]);
        b[4..6].copy_from_slice(&((storage + 6) as u16).to_be_bytes());
    });
    assert!(faces_of(&sfnt(&t)).is_some());
}

#[test]
fn ft_e6_not_fonts() {
    let font = sfnt(&ft_e1_tables(false));
    for bad in [
        font[..20].to_vec(),
        vec![0, 1, 0, 0],
        vec![],
        [b"wOFF".as_slice(), &[0; 60]].concat(),
        b"true\0\0\0\0".to_vec(),
        b"MZ\x90\0".to_vec(),
        b"ttcf\0\x01\0\0\0\0\0\0".to_vec(),
        [b"ttcf\0\x01\0\0".as_slice(), &257u32.to_be_bytes()].concat(),
    ] {
        assert!(faces_of(&bad).is_none(), "{bad:?}");
    }
}

#[test]
fn ft_e7_collections_give_every_face() {
    let t = ft_e1_tables(false);
    let (declared, blobs) = faces_of(&ttc_same(2, &t)).unwrap();
    assert_eq!((declared, blobs.len()), (2, 2));
    assert_eq!(blobs[0], blobs[1]);
    assert_eq!(table(&blobs[0], b"OS/2").unwrap(), t[2].1.as_slice());
    // FONT-5: one face refused makes the whole file in-process
    let mut f = ttc_same(2, &t);
    let second = 12 + 4 * 2 + sfnt_at(20, [0, 1, 0, 0], &t).len();
    f.extend_from_slice(&sfnt_at(second, [0, 1, 0, 0], &[(*b"head", vec![0; 54])]));
    f[16..20].copy_from_slice(&(second as u32).to_be_bytes());
    assert!(faces_of(&f).is_none());
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmmate-fontidx-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn all(_: &Path) -> bool {
    true
}

#[test]
fn ft_e8_face_cache_layout_is_checked() {
    let d = tmp("e8");
    std::fs::write(d.join("a.ttf"), sfnt(&ft_e1_tables(true))).unwrap();
    let list = [
        b"/nonexistent/a.ttf".as_slice(),
        b"/System/Library/Fonts/Helvetica.ttc",
        d.join("a.ttf").as_os_str().as_bytes(),
        b"",
    ]
    .join(&0u8);
    let b = build_face_cache(&list, all).unwrap();
    assert!(faces::valid(&b));
    let recs = read_faces(&b);
    assert_eq!(recs.len(), 3);
    assert_eq!((recs[0].kind, recs[0].entries.len()), (0, 0));
    assert_eq!(recs[0].name, b"/nonexistent/a.ttf");
    assert_eq!(
        (
            recs[2].kind,
            recs[2].entries.len(),
            recs[2].entries[0].declared
        ),
        (1, 1, 1)
    );
    let corrupt = |f: &dyn Fn(&mut Vec<u8>)| {
        let mut c = b.clone();
        f(&mut c);
        faces::valid(&c)
    };
    assert!(!corrupt(&|c| c[8] ^= 1));
    assert!(!corrupt(&|c| c.truncate(c.len() - 4)));
    assert!(!corrupt(&|c| c[16 + 4] = 5));
    assert!(!corrupt(&|c| c[0] = b'X'));
    assert!(!corrupt(&|c| c[12] += 1));
    assert!(!faces::valid(&b[..15]));
    let _ = std::fs::remove_dir_all(&d);
}

fn data_dir(name: &str, files: &[(&str, Vec<u8>)]) -> PathBuf {
    let root = tmp(name);
    let fonts = root.join("share/wine/fonts");
    std::fs::create_dir_all(&fonts).unwrap();
    for (n, b) in files {
        std::fs::write(fonts.join(n), b).unwrap();
    }
    root
}

#[test]
fn ft_e9_index_layout_is_checked() {
    let root = data_dir(
        "e9",
        &[
            ("b.ttf", sfnt(&ft_e1_tables(false))),
            ("a.fon", b"MZ\x90\0".to_vec()),
        ],
    );
    let data = data_files(&root).unwrap();
    let host = tmp("e9h");
    std::fs::write(host.join("h.ttc"), ttc_same(2, &ft_e1_tables(true))).unwrap();
    let list = [
        b"/nonexistent/x.ttf".as_slice(),
        host.join("h.ttc").as_os_str().as_bytes(),
        b"",
    ]
    .join(&0u8);
    let built = build_index(data.as_ref(), &list, all, None);
    let b = built.bytes.unwrap();
    assert!(!built.degraded && !built.helper_ran);
    let (dir, data_recs, host_recs) = read_index(&b);
    assert_eq!(
        dir,
        std::fs::canonicalize(root.join("share/wine/fonts"))
            .unwrap()
            .as_os_str()
            .as_bytes()
    );
    // data files sorted by name; the .fon file and the missing host file in-process
    assert_eq!(
        data_recs
            .iter()
            .map(|r| (r.name.as_slice(), r.kind))
            .collect::<Vec<_>>(),
        [(b"a.fon".as_slice(), 0), (b"b.ttf".as_slice(), 1)]
    );
    assert_eq!(data_recs[1].entries.len(), 1);
    assert_eq!(data_recs[1].entries[0].metrics, None);
    assert_eq!(host_recs[0].kind, 0);
    assert_eq!(host_recs[1].entries.len(), 2);
    assert!(
        host_recs[1]
            .entries
            .iter()
            .all(|e| e.declared == 2 && e.face_type == 1)
    );
    // the type 1 payload is the face cache's blob
    let fc = build_face_cache(&list, all).unwrap();
    assert_eq!(
        read_faces(&fc)[1].entries[0].payload,
        host_recs[1].entries[0].payload
    );
    let corrupt = |f: &dyn Fn(&mut Vec<u8>)| {
        let mut c = b.clone();
        f(&mut c);
        index::valid(&c)
    };
    assert!(!corrupt(&|c| c[8] ^= 1));
    assert!(!corrupt(&|c| c.truncate(c.len() - 4)));
    assert!(!corrupt(&|c| c[8 + 4 * 9] = 81));
    assert!(!corrupt(&|c| c[12] = 2));
    // a kind of 5 in the first data record; a metrics index past the count
    let first = u32::from_le_bytes(b[24..28].try_into().unwrap()) as usize;
    assert!(!corrupt(&|c| c[first + 4] = 5));
    let rec = first + u32::from_le_bytes(b[first..first + 4].try_into().unwrap()) as usize;
    let nlen = u32::from_le_bytes(b[rec + 12..rec + 16].try_into().unwrap()) as usize;
    let entry = rec + (16 + nlen + 1).next_multiple_of(4);
    assert_eq!(
        u32::from_le_bytes(b[entry + 12..entry + 16].try_into().unwrap()),
        index::NO_METRICS
    );
    assert!(!corrupt(
        &|c| c[entry + 12..entry + 16].copy_from_slice(&0u32.to_le_bytes())
    ));
    assert!(!corrupt(&|c| c[entry + 4] = 4));
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&host);
}

#[test]
fn index_with_metrics_round_trips() {
    let mut m = [0u8; 80];
    m[0] = 16;
    let rec = |name: &[u8], faces| index::Record {
        name: name.to_vec(),
        faces,
    };
    let e = |t, m| index::Entry {
        face_type: t,
        declared: 1,
        metrics: m,
        payload: vec![7; 5],
    };
    let b = index::build(
        b"",
        &[rec(b"d.fon", Some(vec![e(2, Some(m)), e(2, None)]))],
        &[
            rec(b"/h.ttf", None),
            rec(b"/g.ttf", Some(vec![])),
            rec(b"/f.ttf", Some(vec![e(3, Some(m))])),
        ],
    )
    .unwrap();
    let (dir, d, h) = read_index(&b);
    assert!(dir.is_empty());
    assert_eq!(d[0].entries[0].metrics.as_deref(), Some(m.as_slice()));
    assert_eq!(d[0].entries[1].metrics, None);
    assert_eq!((h[0].kind, h[1].kind, h[1].entries.len()), (0, 1, 0));
    assert_eq!(h[2].entries[0].payload, vec![7; 5]);
    // metrics in the order the faces were written
    assert_eq!(u32::from_le_bytes(b[36..40].try_into().unwrap()), 2);
    // an index over the cap is not written
    let big = vec![e(3, None); 256];
    let mut huge: Vec<index::Record> = Vec::new();
    for i in 0..60 {
        let mut faces = big.clone();
        for f in &mut faces {
            f.payload = vec![1; 4096];
        }
        huge.push(rec(format!("/f{i}").as_bytes(), Some(faces)));
    }
    assert!(index::build(b"", &[], &huge).is_none());
}

#[test]
fn ft_e11_damaged_fonts_never_panic() {
    let mut fonts = vec![
        sfnt(&ft_e1_tables(true)),
        sfnt(&ft_e1_tables(false)),
        ttc_same(2, &ft_e1_tables(false)),
    ];
    let mut t = ft_e1_tables(false);
    t.push((*b"EBDT", vec![0; 8]));
    fonts.push(sfnt(&t));
    for font in &fonts {
        for cut in 0..=font.len() {
            check_any(&font[..cut]);
        }
        // every byte of the directory and the name table, flipped
        let dir_end = 12 + 16 * u16::from_be_bytes([font[4], font[5]]) as usize;
        let mut spots: Vec<usize> = (0..dir_end.min(font.len())).collect();
        if let Some(n) = font.windows(4).position(|w| w == b"name") {
            let off = u32::from_be_bytes(font[n + 8..n + 12].try_into().unwrap()) as usize;
            let len = u32::from_be_bytes(font[n + 12..n + 16].try_into().unwrap()) as usize;
            spots.extend(off..(off + len).min(font.len()));
        }
        for i in spots {
            for flip in [0x01u8, 0x80, 0xFF] {
                let mut f = font.clone();
                f[i] ^= flip;
                check_any(&f);
            }
        }
    }
}

/// Whatever `font` is: in-process, or blobs that are themselves accepted one-face sfnts.
fn check_any(font: &[u8]) {
    if let Some((declared, blobs)) = faces_of(font) {
        assert!((1..=256).contains(&declared));
        for b in blobs {
            let (d, again) = faces_of(&b).expect("a blob passes the face rules itself");
            assert_eq!((d, again.len()), (1, 1));
        }
    }
}

#[test]
fn ft_n5_data_directory_listing() {
    let root = data_dir(
        "n5",
        &[
            ("z.ttf", sfnt(&ft_e1_tables(false))),
            ("notes.txt", b"hello".to_vec()),
            ("B.ttf", sfnt(&ft_e1_tables(false))),
        ],
    );
    let fonts = root.join("share/wine/fonts");
    std::fs::create_dir(fonts.join("sub")).unwrap();
    let elsewhere = root.join("elsewhere.ttf");
    std::fs::write(&elsewhere, sfnt(&ft_e1_tables(false))).unwrap();
    std::os::unix::fs::symlink(&elsewhere, fonts.join("link.ttf")).unwrap();
    std::os::unix::fs::symlink(root.join("gone.ttf"), fonts.join("dangling.ttf")).unwrap();
    let data = data_files(&root).unwrap().unwrap();
    let names: Vec<&[u8]> = data.1.iter().map(|d| d.name.as_slice()).collect();
    assert_eq!(
        names,
        [b"B.ttf".as_slice(), b"link.ttf", b"notes.txt", b"z.ttf"]
    );
    let b = build_index(Some(&data), b"", all, None).bytes.unwrap();
    let (_, recs, host) = read_index(&b);
    assert!(host.is_empty());
    assert_eq!(
        recs.iter().map(|r| r.kind).collect::<Vec<_>>(),
        [1, 1, 0, 1]
    );
    // no directory at all: no data files, an empty path
    let none = tmp("n5-none");
    assert_eq!(data_files(&none), Ok(None));
    let b = build_index(None, b"", all, None).bytes.unwrap();
    assert_eq!(read_index(&b).0, b"");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&none);
}

#[test]
fn ft_n6_same_inputs_same_file_then_a_new_fingerprint() {
    let root = data_dir("n6", &[("a.ttf", sfnt(&ft_e1_tables(false)))]);
    let home = tmp("n6-home");
    let host = tmp("n6-host");
    std::fs::write(host.join("h.ttf"), sfnt(&ft_e1_tables(true))).unwrap();
    let list = [host.join("h.ttf").as_os_str().as_bytes(), b""].join(&0u8);
    let one = current_index(
        &home,
        &root,
        7,
        || Some(list.clone()),
        all,
        None,
        far(),
        |_| {},
    );
    assert!(one.built);
    let p1 = one.path.unwrap();
    let bytes1 = std::fs::read(&p1).unwrap();
    let two = current_index(
        &home,
        &root,
        7,
        || panic!("not asked: reused"),
        all,
        None,
        far(),
        |_| {},
    );
    assert!(!two.built);
    assert_eq!(two.path.as_deref(), Some(p1.as_path()));
    // a rebuild from scratch gives the same bytes
    let data = data_files(&root).unwrap();
    assert_eq!(
        build_index(data.as_ref(), &list, all, None).bytes.unwrap(),
        bytes1
    );
    let name = p1.file_name().unwrap().to_str().unwrap().to_string();
    assert!(
        name.ends_with(&format!("-{INDEX_REVISION}.index"))
            && name.len() == 16 + 1 + 16 + 1 + 1 + 6
            && name.starts_with(&format!(
                "{:016x}-",
                engine_key(data.as_ref().map(|(d, _)| d.as_path()))
            )),
        "{name}"
    );
    // touching a data file (its modification time) gives a new fingerprint
    let f = std::fs::File::options()
        .write(true)
        .open(root.join("share/wine/fonts/a.ttf"))
        .unwrap();
    f.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
        .unwrap();
    let three = current_index(
        &home,
        &root,
        7,
        || Some(list.clone()),
        all,
        None,
        far(),
        |_| {},
    );
    assert!(three.built);
    assert_ne!(three.path.unwrap(), p1);
    // and so does the host font set's fingerprint
    let four = current_index(
        &home,
        &root,
        8,
        || Some(list.clone()),
        all,
        None,
        far(),
        |_| {},
    );
    assert!(four.built);
    // the face cache: the same file twice, a new one for another host fingerprint
    let a = current_faces(&home, 7, || Some(list.clone()), all, far()).unwrap();
    assert_eq!(
        current_faces(&home, 7, || panic!("reused"), all, far()).unwrap(),
        a
    );
    assert!(
        a.to_str()
            .unwrap()
            .ends_with(&format!("-{FACES_REVISION}.faces"))
    );
    assert_ne!(
        current_faces(&home, 9, || Some(list.clone()), all, far()).unwrap(),
        a
    );
    // a vanished file is rebuilt; a damaged one is not reused
    std::fs::remove_file(&a).unwrap();
    assert_eq!(
        current_faces(&home, 7, || Some(list.clone()), all, far()).unwrap(),
        a
    );
    // (a file this process has not seen yet: one it has seen is trusted while it exists)
    let fresh = home.join(format!(
        "cache/font-faces/{:016x}-{FACES_REVISION}.faces",
        faces_fingerprint(11)
    ));
    std::fs::write(&fresh, b"VMMFACE1").unwrap();
    assert_eq!(
        current_faces(&home, 11, || Some(list.clone()), all, far()).unwrap(),
        fresh
    );
    assert!(faces::valid(&std::fs::read(&fresh).unwrap()));
    for d in [root, home, host] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn ft_n7_over_the_cap_no_file() {
    // a host list repeating a large font: each blob carries a 1 MiB OS/2 table (copied whole)
    let host = tmp("n7");
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"OS/2", |b| b.resize(1 << 20, 0));
    std::fs::write(host.join("big.ttf"), sfnt(&t)).unwrap();
    let one = host.join("big.ttf");
    let mut list = Vec::new();
    for _ in 0..50 {
        list.extend_from_slice(one.as_os_str().as_bytes());
        list.push(0);
    }
    assert!(build_face_cache(&list, all).is_none());
    let home = tmp("n7-home");
    assert!(current_faces(&home, 1, || Some(list.clone()), all, far()).is_none());
    let none = tmp("n7-root");
    assert!(
        current_index(
            &home,
            &none,
            1,
            || Some(list.clone()),
            all,
            None,
            far(),
            |_| {}
        )
        .path
        .is_none()
    );
    // a smaller list fits
    let few: Vec<u8> = list[..(one.as_os_str().len() + 1) * 3].to_vec();
    assert!(build_face_cache(&few, all).is_some());
    for d in [host, home, none] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn ft_n8_host_paths_outside_the_sandbox_reads() {
    let inside = tmp("n8-in");
    let outside = tmp("n8-out");
    std::fs::write(inside.join("f.ttf"), sfnt(&ft_e1_tables(false))).unwrap();
    std::fs::write(outside.join("g.ttf"), sfnt(&ft_e1_tables(false))).unwrap();
    std::os::unix::fs::symlink(inside.join("f.ttf"), outside.join("link.ttf")).unwrap();
    std::os::unix::fs::symlink(outside.join("g.ttf"), inside.join("out.ttf")).unwrap();
    // the sandbox's read folder here: the directory "n8-in" (a canonical path, as FONT-1 checks)
    fn ok(p: &Path) -> bool {
        p.parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.contains("n8-in"))
    }
    let list = [
        outside.join("g.ttf").as_os_str().as_bytes(),
        outside.join("link.ttf").as_os_str().as_bytes(),
        inside.join("out.ttf").as_os_str().as_bytes(),
        inside.join("f.ttf").as_os_str().as_bytes(),
        b"",
    ]
    .join(&0u8);
    let recs = read_faces(&build_face_cache(&list, ok).unwrap());
    assert_eq!(
        recs.iter().map(|r| r.kind).collect::<Vec<_>>(),
        [0, 1, 0, 1]
    );
    // the record keeps the path as listed
    assert_eq!(
        recs[1].name,
        outside.join("link.ttf").as_os_str().as_bytes()
    );
    let _ = std::fs::remove_dir_all(&inside);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn fifo_and_directory_entries_stay_in_process() {
    let d = tmp("fifo");
    let fifo = d.join("pipe.ttf");
    let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
    std::fs::create_dir(d.join("dir.ttf")).unwrap();
    std::fs::write(d.join("empty.ttf"), b"").unwrap();
    let list = [
        fifo.as_os_str().as_bytes(),
        d.join("dir.ttf").as_os_str().as_bytes(),
        d.join("empty.ttf").as_os_str().as_bytes(),
        b"",
    ]
    .join(&0u8);
    let recs = read_faces(&build_face_cache(&list, all).unwrap());
    assert!(recs.iter().all(|r| r.kind == 0));
    let _ = std::fs::remove_dir_all(&d);
}

/// FT-E10's measure on the Linux host: the fonts fontconfig knows (when it is there), each file
/// read, the cache within its cap and valid, and the share that gets faces printed. FONT-INV-4's
/// 80 % bound is asserted on the Mac (the controller's test over `hostfonts::list()`).
#[test]
fn shared_directories_cannot_multiply_blob_bytes() {
    // every face of a 256-face collection points at one directory with a 1 MiB OS/2 table (copied
    // whole): the file's blobs would be 256 MiB, so it stays in-process before most copies are made
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"OS/2", |b| b.resize(1 << 20, 0));
    let f = ttc_same(256, &t);
    let start = std::time::Instant::now();
    assert!(faces_of(&f).is_none());
    let offs = sfnt::face_offsets(&f.as_slice()).unwrap();
    assert!(sfnt::face_blobs(&f.as_slice(), &offs, &sfnt::Budget::new(u64::MAX)).is_none());
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    // the same face 16 times stays under the budget
    let (declared, blobs) = faces_of(&ttc_same(16, &t)).unwrap();
    assert_eq!((declared, blobs.len()), (16, 16));
    // in the index the file is in-process (kind 0)
    let root = data_dir("shared-dirs", &[("big.ttc", f)]);
    let data = data_files(&root).unwrap();
    let idx = build_index(data.as_ref(), b"", all, None).bytes.unwrap();
    let (_, d, _) = read_index(&idx);
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].kind, 0);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_helper_file_that_cannot_run_is_degraded_and_in_the_fingerprint() {
    // IDX-6 (HB-12): an existing helper file that cannot be started gives the no-helper index,
    // degraded (CACHE-3); CACHE-2: the file's size and time are in the fingerprint
    let home = tmp("badhelper-home");
    let root = data_dir("badhelper", &[("a.ttf", sfnt(&ft_e1_tables(false)))]);
    let h = home.join("not-a-helper");
    std::fs::write(&h, b"x").unwrap();
    let build = || {
        current_index(
            &home,
            &root,
            1,
            || Some(Vec::new()),
            all,
            Some(&h),
            far(),
            |_| {},
        )
    };
    let one = build();
    assert!(one.built && one.path.is_some() && one.degraded && !one.helper_ran);
    let (_, d, _) = read_index(&std::fs::read(one.path.as_ref().unwrap()).unwrap());
    assert_eq!(d[0].kind, 1);
    // reused within the hour (CACHE-3)
    assert!(!build().built);
    std::fs::write(&h, b"xy").unwrap();
    let three = build();
    assert!(three.built && three.path.is_some() && three.path != one.path);
    // a missing helper file: the no-helper index, not degraded
    let gone = home.join("no-such-helper");
    let four = current_index(
        &home,
        &root,
        1,
        || Some(Vec::new()),
        all,
        Some(&gone),
        far(),
        |_| {},
    );
    assert!(four.built && !four.degraded && four.path.is_some());
    for d in [home, root] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn clean_room_tag_is_in_both_fingerprints() {
    // section 4.3, format tag: the same other inputs with and without it differ
    assert_eq!(CLEAN_ROOM_TAG, b"vmmate-clean-room-fc-1");
    assert_eq!(CLEAN_ROOM_TAG.len(), 22);
    assert_ne!(faces_fingerprint(7), faces_fingerprint_tagged(None, 7));
    assert_ne!(
        index_fingerprint(7, None, None),
        index_fingerprint_tagged(None, 7, None, None)
    );
    // a valid cache written under the untagged name is never reused
    let home = tmp("tag-home");
    let host = tmp("tag-host");
    std::fs::write(host.join("a.ttf"), sfnt(&ft_e1_tables(false))).unwrap();
    let mut list = host.join("a.ttf").as_os_str().as_bytes().to_vec();
    list.push(0);
    let other = current_faces_tagged(None, &home, 7, || Some(list.clone()), all, far()).unwrap();
    let ours = current_faces(&home, 7, || Some(list.clone()), all, far()).unwrap();
    assert_ne!(ours, other);
    assert!(other.exists());
    for d in [home, host] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Set the modification time of `p` (a link itself, not its target) to `ago` seconds ago.
fn set_age(p: &Path, ago: u64) {
    let d = (std::time::SystemTime::now() - std::time::Duration::from_secs(ago))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let ts = libc::timespec {
        tv_sec: d.as_secs() as libc::time_t,
        tv_nsec: d.subsec_nanos() as _,
    };
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let times = [ts, ts];
    // SAFETY: `c` is a NUL-terminated path and `times` two timespecs, both alive for the call.
    let r = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    assert_eq!(r, 0);
}

/// A file named `name` in `dir`, modified `ago` seconds ago.
fn aged(dir: &Path, name: &str, ago: u64) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, b"x").unwrap();
    set_age(&p, ago);
    p
}

#[test]
fn ft_p1_pruning_by_engine_and_age() {
    let home = tmp("ft-p1");
    let dir = home.join("cache/font-index");
    std::fs::create_dir_all(&dir).unwrap();
    let other = tmp("ft-p1-outside");
    let day = 24 * 3600;
    let (ka, kb, kc) = (
        format!(
            "{:016x}",
            engine_key(Some(Path::new("/engine/a/share/wine/fonts")))
        ),
        format!(
            "{:016x}",
            engine_key(Some(Path::new("/engine/b/share/wine/fonts")))
        ),
        format!("{:016x}", engine_key(None)),
    );
    assert!(ka != kb && kb != kc && ka != kc);
    let mut fp = 0u64;
    let mut idx = |engine: &str, degraded: bool, ago: u64| {
        fp += 1;
        let d = if degraded { "-degraded" } else { "" };
        aged(&dir, &format!("{engine}-{fp:016x}-1{d}.index"), ago)
    };
    // engines A and B: files of 1, 3, 8 and 10 days, complete and degraded
    let mut files = Vec::new();
    for k in [&ka, &kb] {
        for degraded in [false, true] {
            for days in [1, 3, 8, 10] {
                files.push((k.clone(), degraded, days, idx(k, degraded, days * day + 60)));
            }
        }
    }
    let kd = format!(
        "{:016x}",
        engine_key(Some(Path::new("/engine/d/share/wine/fonts")))
    );
    let d_older = idx(&kd, false, 10 * day);
    let d_newest = idx(&kd, false, 8 * day);
    let old_format = aged(&dir, &format!("{:016x}-1.index", 7), 8 * day);
    let tmp_2h = aged(&dir, &format!(".{ka}-{:016x}-1-42.tmp", 9), 2 * 3600);
    let tmp_10m = aged(&dir, &format!(".{ka}-{:016x}-1-43.tmp", 9), 600);
    let target = aged(&other, "target.index", 30 * day);
    let link = dir.join("link.index");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    set_age(&link, 8 * day);
    let recent_other = aged(&dir, "notes.txt", 3600);
    // write a new index for A
    let new_a = idx(&ka, false, 0);
    prune(&dir, "index", &new_a);
    let exists = |p: &PathBuf| std::fs::symlink_metadata(p).is_ok();
    for (k, degraded, days, p) in &files {
        // A's newest complete is the new file; its newest degraded and B's newest of both kinds
        // are the 1-day files; the 3-day files stay too (under 7 days); older ones go
        assert_eq!(exists(p), *days <= 3, "{k} degraded={degraded} {days} days");
    }
    // a group whose newest file is old keeps it
    assert!(exists(&d_newest) && !exists(&d_older));
    assert!(exists(&new_a) && exists(&tmp_10m) && exists(&recent_other));
    assert!(!exists(&old_format) && !exists(&tmp_2h) && !exists(&link));
    assert!(target.exists());

    // engine C: 70 files aged 2 to 6 days; then a new index for A
    let cs: Vec<PathBuf> = (0..70u64)
        .map(|i| idx(&kc, i % 2 == 1, 2 * day + i * (4 * day / 70)))
        .collect();
    let new_a2 = idx(&ka, false, 0);
    let before: Vec<(PathBuf, std::time::SystemTime)> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| (e.path(), e.metadata().unwrap().modified().unwrap()))
        .collect();
    prune(&dir, "index", &new_a2);
    let left: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| !p.file_name().unwrap().to_str().unwrap().ends_with(".tmp"))
        .collect();
    assert_eq!(left.len(), 64);
    // the newest of each group stay: C's youngest complete and degraded, A's and B's
    assert!(exists(&cs[0]) && exists(&cs[1]) && exists(&new_a2) && exists(&recent_other));
    // what went is older than everything that stays and could have gone
    let protected = |p: &PathBuf| {
        [&cs[0], &cs[1], &new_a2, &recent_other, &d_newest].contains(&p)
            || files
                .iter()
                .any(|(k, d, days, f)| f == p && *days == 1 && (*d || *k == kb))
    };
    let gone_newest = before
        .iter()
        .filter(|(p, _)| !exists(p))
        .map(|(_, t)| *t)
        .max()
        .unwrap();
    assert!(
        before
            .iter()
            .filter(|(p, _)| exists(p) && !protected(p) && !p.to_str().unwrap().ends_with(".tmp"))
            .all(|(_, t)| *t >= gone_newest)
    );
    for d in [home, other] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn pruning_never_leaves_its_directory() {
    // verify V1, section 4.3 step 6: files a link leads to are never deleted
    let day = 24 * 3600;
    let target = tmp("prune-target");
    let victims = [
        aged(&target, "old.txt", 30 * day),
        aged(&target, &format!("{:016x}-{:016x}-1.index", 1, 2), 30 * day),
        aged(&target, &format!("{:016x}-{:016x}-1.index", 1, 3), 20 * day),
    ];
    let untouched = || victims.iter().all(|v| v.exists());
    // font-index is a link
    let home = tmp("prune-link-index");
    std::fs::create_dir_all(home.join("cache")).unwrap();
    std::os::unix::fs::symlink(&target, home.join("cache/font-index")).unwrap();
    let dir = home.join("cache/font-index");
    prune(&dir, "index", &dir.join("x.index"));
    assert!(untouched());
    // cache is a link
    let home2 = tmp("prune-link-cache");
    let real = tmp("prune-real-cache");
    std::os::unix::fs::symlink(&target, real.join("font-index")).unwrap();
    std::os::unix::fs::symlink(&real, home2.join("cache")).unwrap();
    let dir2 = home2.join("cache/font-index");
    prune(&dir2, "index", &dir2.join("x.index"));
    assert!(untouched());
    // the directory is swapped for a link between listing and deleting: the old files of the
    // directory that was listed go, the link's target is untouched
    let home3 = tmp("prune-swap");
    let dir3 = home3.join("cache/font-index");
    std::fs::create_dir_all(&dir3).unwrap();
    let mine = [
        aged(&dir3, "old.txt", 30 * day),
        aged(&dir3, &format!("{:016x}-{:016x}-1.index", 1, 2), 30 * day),
        aged(
            &dir3,
            &format!("{:016x}-{:016x}-1-degraded.index", 1, 3),
            20 * day,
        ),
    ];
    let keep = aged(&dir3, &format!("{:016x}-{:016x}-1.index", 1, 4), 0);
    let (d, t, moved) = (dir3.clone(), target.clone(), home3.join("cache/listed"));
    let m = moved.clone();
    AFTER_LIST.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || {
            std::fs::rename(&d, &m).unwrap();
            std::os::unix::fs::symlink(&t, &d).unwrap();
        }));
    });
    prune(&dir3, "index", &keep);
    assert!(untouched());
    let listed = |p: &PathBuf| moved.join(p.file_name().unwrap());
    assert!(!listed(&mine[0]).exists() && !listed(&mine[1]).exists());
    assert!(listed(&mine[2]).exists() && listed(&keep).exists());
    for d in [target, home, home2, real, home3] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn reads_are_bounded_per_build() {
    // 256 faces whose directories all point at one 1 MiB name table: every face
    // reads the table again, so a small read budget runs out and nothing is written
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"name", |b| b.resize(1 << 20, 0));
    let count = 256usize;
    let base = 12 + 4 * count;
    let one = sfnt_at(base, [0, 1, 0, 0], &t);
    let dir = 12 + 16 * t.len();
    let mut f = b"ttcf".to_vec();
    f.extend_from_slice(&[0, 1, 0, 0]);
    f.extend_from_slice(&(count as u32).to_be_bytes());
    f.extend_from_slice(&(base as u32).to_be_bytes());
    for k in 0..count - 1 {
        f.extend_from_slice(&((base + one.len() + k * dir) as u32).to_be_bytes());
    }
    f.extend_from_slice(&one);
    for _ in 0..count - 1 {
        f.extend_from_slice(&one[..dir]);
    }
    let reads = sfnt::Budget::new(16 << 20);
    let src = sfnt::Charged {
        src: &f.as_slice(),
        budget: &reads,
    };
    let offs = sfnt::face_offsets(&src).unwrap();
    let _ = sfnt::face_blobs(&src, &offs, &sfnt::Budget::new(u64::MAX));
    assert!(reads.over());
    // a build reads at most MAX_BUILD_READS in all
    let root = data_dir("reads", &[("big.ttc", f)]);
    let data = data_files(&root).unwrap();
    let b = build_index(data.as_ref(), b"", all, None);
    assert!(b.bytes.is_some());
    let _ = std::fs::remove_dir_all(root);
}

static LOGGED: std::sync::Mutex<Vec<(bool, u64)>> = std::sync::Mutex::new(Vec::new());

#[test]
fn a_build_finished_in_the_background_is_logged() {
    // The launch gives up at once; the build logs from its own thread when it is done
    let home = tmp("bglog-home");
    let root = data_dir("bglog", &[("a.ttf", sfnt(&ft_e1_tables(false)))]);
    let log = |o: &IndexOutcome| LOGGED.lock().unwrap().push((o.built, o.build_ms));
    let t = std::time::Instant::now();
    let o = current_index(&home, &root, 4, || Some(Vec::new()), all, None, t, log);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    if o.pending {
        while LOGGED.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    // logged exactly once, by whichever side had the result
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(LOGGED.lock().unwrap().len(), 1);
    assert!(LOGGED.lock().unwrap()[0].0);
    let again = current_index(&home, &root, 4, || Some(Vec::new()), all, None, far(), log);
    assert!(again.path.is_some() && !again.built);
    for d in [home, root] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn a_launch_does_not_wait_past_its_deadline_or_behind_another_build() {
    let home = tmp("late-home");
    let host = tmp("late-host");
    std::fs::write(host.join("a.ttf"), sfnt(&ft_e1_tables(false))).unwrap();
    let mut list = host.join("a.ttf").as_os_str().as_bytes().to_vec();
    list.push(0);
    // a deadline already past: no file for this launch, the build goes on and stores it
    let t = std::time::Instant::now();
    assert!(current_faces(&home, 3, || Some(list.clone()), all, t).is_none());
    assert!(t.elapsed() < std::time::Duration::from_secs(1));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let p = loop {
        if let Some(p) = current_faces(&home, 3, || Some(list.clone()), all, deadline) {
            break p;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(faces::valid(&std::fs::read(&p).unwrap()));
    // another build for the same home in progress (one per home): this launch goes on at once,
    // without its index
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let first = off_path(
        &home,
        std::time::Instant::now(),
        move |_| wait.recv().is_ok(),
        |_| {},
    );
    assert!(matches!(first, Waited::Late));
    let t = std::time::Instant::now();
    let none = tmp("late-root");
    let o = current_index(
        &home,
        &none,
        3,
        || Some(list.clone()),
        all,
        None,
        far(),
        |_| {},
    );
    assert!(o.pending && o.degraded && o.path.is_none());
    assert!(t.elapsed() < std::time::Duration::from_secs(1));
    go.send(()).unwrap();
    // once it is done the home is free again
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while current_index(
        &home,
        &none,
        3,
        || Some(list.clone()),
        all,
        None,
        far(),
        |_| {},
    )
    .pending
    {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = std::fs::remove_dir_all(none);
    for d in [home, host] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn no_host_font_list_no_index() {
    let home = tmp("nolist-home");
    let none = tmp("nolist-root");
    let o = current_index(&home, &none, 1, || None, all, None, far(), |_| {});
    assert!(o.path.is_none() && !o.built);
    assert!(!home.join("cache/font-index").exists());
    for d in [home, none] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn linux_host_fonts_build_and_check() {
    let Ok(out) = std::process::Command::new("fc-list")
        .arg("--format=%{file}\n")
        .output()
    else {
        return;
    };
    let mut paths: Vec<&[u8]> = out
        .stdout
        .split(|&b| b == b'\n')
        .filter(|p| p.first() == Some(&b'/'))
        .collect();
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        return;
    }
    let mut list = paths.join(&0u8);
    list.push(0);
    let b = build_face_cache(&list, all).expect("within the cap");
    assert!(faces::valid(&b));
    let recs = read_faces(&b);
    let with = recs.iter().filter(|r| r.kind == 1).count();
    eprintln!("linux host fonts: {with} of {} files get faces", recs.len());
    let data = data_files(Path::new("/usr")).unwrap();
    let idx = build_index(data.as_ref(), &list, all, None)
        .bytes
        .expect("within the cap");
    assert!(index::valid(&idx));
    let (_, d, h) = read_index(&idx);
    eprintln!(
        "index: {} data files ({} with faces), {} host files",
        d.len(),
        d.iter().filter(|r| r.kind == 1).count(),
        h.len()
    );
    // FT-E10 and FONT-INV-5 items 1 and 2 on this host's fonts
    let (faces, bytes) = type1_payloads(&idx);
    let avg = bytes as f64 / faces.max(1) as f64;
    eprintln!(
        "FONT-INV-5: {faces} type 1 faces, {bytes} payload bytes, {avg:.0} bytes per face; index {} bytes",
        idx.len()
    );
    assert!(faces > 0);
    assert!(bytes <= 768 * faces, "{avg:.0} bytes per type 1 face");
    assert!(idx.len() <= 768 << 10, "index {} bytes", idx.len());
}

/// The number of an index's type 1 entries and their payload bytes (FONT-INV-5 item 1).
fn type1_payloads(idx: &[u8]) -> (u64, u64) {
    let (_, d, h) = read_index(idx);
    d.iter()
        .chain(&h)
        .flat_map(|r| &r.entries)
        .filter(|e| e.face_type == 1)
        .fold((0, 0), |(n, b), e| (n + 1, b + e.payload.len() as u64))
}

#[test]
fn fingerprints_cover_their_inputs() {
    let d = DataFile {
        name: b"a".to_vec(),
        ino: 1,
        size: 2,
        mtime: (3, 4),
    };
    let dir = PathBuf::from("/x");
    let base = index_fingerprint(1, Some(&(dir.clone(), vec![d.clone()])), None);
    let changed = [
        index_fingerprint(2, Some(&(dir.clone(), vec![d.clone()])), None),
        index_fingerprint(1, Some(&(PathBuf::from("/y"), vec![d.clone()])), None),
        index_fingerprint(
            1,
            Some(&(
                dir.clone(),
                vec![DataFile {
                    ino: 9,
                    ..d.clone()
                }],
            )),
            None,
        ),
        index_fingerprint(
            1,
            Some(&(
                dir.clone(),
                vec![DataFile {
                    size: 9,
                    ..d.clone()
                }],
            )),
            None,
        ),
        index_fingerprint(
            1,
            Some(&(
                dir.clone(),
                vec![DataFile {
                    mtime: (3, 5),
                    ..d.clone()
                }],
            )),
            None,
        ),
        index_fingerprint(
            1,
            Some(&(
                dir.clone(),
                vec![DataFile {
                    name: b"b".to_vec(),
                    ..d.clone()
                }],
            )),
            None,
        ),
        index_fingerprint(1, Some(&(dir.clone(), vec![])), None),
        index_fingerprint(1, None, None),
        index_fingerprint(1, Some(&(dir.clone(), vec![d.clone()])), Some((1, (0, 0)))),
        degraded_fingerprint(base, 1),
    ];
    for c in changed {
        assert_ne!(c, base);
    }
    assert_ne!(degraded_fingerprint(base, 1), degraded_fingerprint(base, 2));
    assert_ne!(faces_fingerprint(1), faces_fingerprint(2));
}

/// UTF-16BE bytes of \`s\`.
fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

/// A \`name\` table's records: platform, encoding, language, name ID and the string's bytes.
fn name_records(name: &[u8]) -> Vec<(u16, u16, u16, u16, Vec<u8>)> {
    let g = |o: usize| u16::from_be_bytes([name[o], name[o + 1]]);
    let storage = g(4) as usize;
    (0..g(2) as usize)
        .map(|i| {
            let r = 6 + 12 * i;
            let (len, off) = (g(r + 8) as usize, g(r + 10) as usize);
            (
                g(r),
                g(r + 2),
                g(r + 4),
                g(r + 6),
                name[storage + off..storage + off + len].to_vec(),
            )
        })
        .collect()
}

/// FONT-11a's length of a blob: 12 + 16 per table plus each table's length padded to 4; also
/// checks that tables follow each other in record order with only zero padding between them, and
/// that the name's storage holds no byte no record points at.
fn font_11a_len(b: &[u8]) -> u64 {
    let n = u16::from_be_bytes([b[4], b[5]]) as usize;
    let mut at = 12 + 16 * n;
    let mut total = at as u64;
    for i in 0..n {
        let r = &b[12 + 16 * i..28 + 16 * i];
        let off = u32::from_be_bytes(r[8..12].try_into().unwrap()) as usize;
        let len = u32::from_be_bytes(r[12..16].try_into().unwrap()) as usize;
        assert_eq!(off, at, "tables in record order, packed");
        let end = off + len;
        assert!(
            b[end..end.next_multiple_of(4)].iter().all(|&x| x == 0),
            "zero padding"
        );
        at = end.next_multiple_of(4);
        total += len.next_multiple_of(4) as u64;
    }
    let name = table(b, b"name").unwrap();
    let g = |o: usize| u16::from_be_bytes([name[o], name[o + 1]]) as usize;
    let count = g(2);
    assert_eq!(g(0), 0, "format 0");
    assert_eq!(g(4), 6 + 12 * count, "stringOffset");
    let mut used = vec![false; name.len() - g(4)];
    for i in 0..count {
        let (len, off) = (g(6 + 12 * i + 8), g(6 + 12 * i + 10));
        used[off..off + len].iter_mut().for_each(|u| *u = true);
    }
    assert!(used.iter().all(|&u| u), "no string byte without a record");
    total
}

#[test]
fn ft_n9_only_name_ids_1_2_and_4_are_kept() {
    // IDs 0 to 6, 16 and 17 in 13 languages on platforms 1 and 3; records (3,1,0x409) ID 1 and
    // (3,1,0x809) ID 1 share one string
    let langs3: [u16; 7] = [0x409, 0x809, 0x407, 0x40C, 0x410, 0x411, 0x804];
    let langs1: [u16; 6] = [0, 1, 2, 3, 11, 33];
    let mut strings: Vec<Vec<u8>> = Vec::new();
    let mut recs: Vec<(u16, u16, u16, u16, usize)> = Vec::new();
    for (p, e, langs) in [(1u16, 0u16, &langs1[..]), (3, 1, &langs3[..])] {
        for &l in langs {
            for id in [0u16, 1, 2, 3, 4, 5, 6, 16, 17] {
                let s = if p == 3 {
                    utf16(&format!("n{id}-{l:x}"))
                } else {
                    format!("m{id}-{l}").into_bytes()
                };
                let k = if (p, l, id) == (3, 0x809, 1) {
                    recs.iter()
                        .position(|r| (r.0, r.2, r.3) == (3, 0x409, 1))
                        .map(|i| recs[i].4)
                        .unwrap()
                } else {
                    strings.push(s);
                    strings.len() - 1
                };
                recs.push((p, e, l, id, k));
            }
        }
    }
    let name_of = |format: u16, tagged: Option<u16>| {
        let mut offs = Vec::new();
        let mut store = Vec::new();
        for s in &strings {
            offs.push(store.len());
            store.extend_from_slice(s);
        }
        let tag = utf16("en-x-test");
        let tag_off = store.len();
        store.extend_from_slice(&tag);
        let tail = if format == 1 { 2 + 4 } else { 0 };
        let mut t = Vec::new();
        for v in [
            format,
            recs.len() as u16,
            (6 + 12 * recs.len() + tail) as u16,
        ] {
            t.extend_from_slice(&v.to_be_bytes());
        }
        for &(p, e, l, id, k) in &recs {
            let l = if tagged == Some(id) && (p, l) == (3, 0x409) {
                0x8000
            } else {
                l
            };
            for v in [p, e, l, id, strings[k].len() as u16, offs[k] as u16] {
                t.extend_from_slice(&v.to_be_bytes());
            }
        }
        if format == 1 {
            for v in [1u16, tag.len() as u16, tag_off as u16] {
                t.extend_from_slice(&v.to_be_bytes());
            }
        }
        t.extend_from_slice(&store);
        t
    };
    let expect: Vec<(u16, u16, u16, u16, Vec<u8>)> = recs
        .iter()
        .filter(|r| matches!(r.3, 1 | 2 | 4))
        .map(|&(p, e, l, id, k)| (p, e, l, id, strings[k].clone()))
        .collect();
    assert_eq!(expect.len(), 13 * 3);
    for (format, tagged, accepted) in [(0, None, true), (1, Some(6), true), (1, Some(4), false)] {
        let mut t = ft_e1_tables(false);
        replace(&mut t, b"name", |b| *b = name_of(format, tagged));
        let got = faces_of(&sfnt(&t));
        if !accepted {
            assert!(
                got.is_none(),
                "a language-tag reference on a kept record: in-process"
            );
            continue;
        }
        let (_, blobs) = got.unwrap();
        let b = &blobs[0];
        let name = table(b, b"name").unwrap();
        assert_eq!(name_records(name), expect, "format {format}");
        // the shared string is stored once
        let unique: usize = {
            let mut s: Vec<&Vec<u8>> = expect.iter().map(|r| &r.4).collect();
            s.sort();
            s.dedup();
            s.iter().map(|x| x.len()).sum()
        };
        assert_eq!(name.len(), 6 + 12 * expect.len() + unique);
        assert_eq!(b.len() as u64, font_11a_len(b));
    }
}

#[test]
fn ft_n10_no_other_table_reaches_the_blob() {
    let mut t = ft_e1_tables(false);
    for tag in [
        b"glyf", b"loca", b"hmtx", b"maxp", b"post", b"DSIG", b"GSUB",
    ] {
        t.push((*tag, vec![7; 40]));
    }
    let (_, blobs) = faces_of(&sfnt(&t)).unwrap();
    let b = &blobs[0];
    assert_eq!(tags(b), [*b"OS/2", *b"head", *b"hhea", *b"name"]);
    assert_eq!(b.len() as u64, font_11a_len(b));
    // with CFF there are five tables, the CFF one its 4-byte header
    t.push((*b"CFF ", vec![1, 0, 4, 2, 9, 9, 9, 9]));
    let (_, blobs) = faces_of(&sfnt(&t)).unwrap();
    assert_eq!(
        tags(&blobs[0]),
        [*b"CFF ", *b"OS/2", *b"head", *b"hhea", *b"name"]
    );
    assert_eq!(blobs[0].len() as u64, font_11a_len(&blobs[0]));
}
#[test]
fn a_kept_name_record_array_past_16_bits_is_not_accepted() {
    // 5461 kept records need a stringOffset of 65538, which
    // does not fit 16 bits (FONT-11: the face is not accepted); 5460 need 65526 and fit
    let name_with = |count: u16| {
        let mut t = Vec::new();
        for v in [0u16, count, 0] {
            t.extend_from_slice(&v.to_be_bytes());
        }
        for _ in 0..count {
            for v in [3u16, 1, 0x409, 1, 0, 0] {
                t.extend_from_slice(&v.to_be_bytes());
            }
        }
        t
    };
    for (count, accepted) in [(5461u16, false), (5460, true)] {
        let mut t = ft_e1_tables(false);
        replace(&mut t, b"name", |b| *b = name_with(count));
        let got = faces_of(&sfnt(&t));
        assert_eq!(got.is_some(), accepted, "{count} records");
        if let Some((_, blobs)) = got {
            let name = table(&blobs[0], b"name").unwrap();
            assert_eq!(&name[2..6], &[0x15, 0x54, 0xFF, 0xF6]);
            assert_eq!(blobs[0].len() as u64, font_11a_len(&blobs[0]));
        }
    }
}

#[test]
fn diag_why_names_the_refusing_rule() {
    use sfnt::{FileWhy, Refusal};
    let one = |font: &[u8]| match sfnt::why(&font) {
        FileWhy::Faces { faces, .. } => {
            assert_eq!(faces.len(), 1);
            faces[0].1.clone()
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(one(&sfnt(&ft_e1_tables(true))), []);
    assert_eq!(
        sfnt::why(&sfnt(&ft_e1_tables(true)).as_slice()),
        FileWhy::Faces {
            faces: vec![(0, vec![])],
            blobs_over: false
        }
    );
    type Tables = Vec<([u8; 4], Vec<u8>)>;
    let mut cases: Vec<(Tables, Refusal)> = Vec::new();
    for tag in [b"sbix", b"bdat", b"bloc", b"fvar"] {
        let mut t = ft_e1_tables(false);
        t.push((*tag, vec![0; 8]));
        cases.push((t, Refusal::Refused(*tag)));
    }
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"OS/2", |b| b.truncate(78));
    cases.push((t, Refusal::Short(*b"OS/2", 78)));
    let mut t = ft_e1_tables(false);
    t.retain(|(x, _)| x != b"hhea");
    cases.push((t, Refusal::Missing(*b"hhea")));
    let mut t = ft_e1_tables(false);
    t.push((*b"OS/2", vec![0; 96]));
    cases.push((t, Refusal::DuplicateTag));
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"name", |b| {
        *b = name_table(&[(3, 1, 0x409, 1, b"\0T"), (3, 1, 0x8000, 4, b"\0T")])
    });
    cases.push((t, Refusal::LanguageTag));
    let mut t = ft_e1_tables(false);
    replace(&mut t, b"name", |b| {
        b[0..2].copy_from_slice(&2u16.to_be_bytes())
    });
    cases.push((t, Refusal::Name));
    for (t, want) in cases {
        let font = sfnt(&t);
        assert_eq!(one(&font), [want], "{want}");
        // the diagnostic and the rule agree: check gives the first refusal, accept its ok()
        assert_eq!(sfnt::check(&font.as_slice(), 0).err(), Some(want));
        assert!(sfnt::accept(&font.as_slice(), 0).is_none());
        let item5 = matches!(want, Refusal::Refused(_));
        assert_eq!(sfnt::why(&font.as_slice()).item5_alone(), item5, "{want}");
        assert!(faces_of(&font).is_none());
    }
    // a table past the end of the file
    let mut font = sfnt(&ft_e1_tables(false));
    font.truncate(font.len() - 8);
    let r = one(&font);
    assert!(
        !r.is_empty() && r.iter().all(|x| matches!(x, Refusal::TableBounds(_))),
        "{r:?}"
    );
    // a collection member with another version
    let mut ttc = ttc_same(2, &ft_e1_tables(false));
    ttc[20..24].copy_from_slice(b"true");
    match sfnt::why(&ttc.as_slice()) {
        FileWhy::Faces { faces, .. } => {
            assert_eq!(faces.len(), 2);
            assert!(
                faces
                    .iter()
                    .all(|(_, r)| *r == [Refusal::Version(*b"true")])
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        sfnt::why(&ttc_same(0, &ft_e1_tables(false)).as_slice()),
        FileWhy::Collection
    );
    assert_eq!(
        sfnt::why(&b"MZ\0\0 not a font".as_slice()),
        FileWhy::NotSfnt
    );
    assert_eq!(sfnt::why(&b"".as_slice()), FileWhy::NotSfnt);
    // every refusal prints with a rule id
    for r in [
        Refusal::Directory,
        Refusal::Version(*b"true"),
        Refusal::TableBounds(*b"glyf"),
        Refusal::Refused(*b"sbix"),
        Refusal::DuplicateTag,
        Refusal::Missing(*b"head"),
        Refusal::Short(*b"OS/2", 78),
        Refusal::Large(*b"name", 9 << 20),
        Refusal::Name,
        Refusal::LanguageTag,
        Refusal::NameSize,
    ] {
        let s = r.to_string();
        assert!(s.starts_with("FONT-") || s.starts_with("MAX_TABLE"), "{s}");
    }
}

fn entry(face_type: u32, metrics: Option<u8>, payload: &[u8]) -> index::Entry {
    index::Entry {
        face_type,
        declared: 1,
        metrics: metrics.map(|m| [m; index::METRICS_SIZE]),
        payload: payload.to_vec(),
    }
}

fn rec(name: &[u8], faces: Option<Vec<index::Entry>>) -> index::Record {
    index::Record {
        name: name.to_vec(),
        faces,
    }
}

#[test]
fn diag_splice_takes_the_listed_records_byte_for_byte() {
    let base = index::build(
        b"/engine/fonts",
        &[rec(b"d.ttf", Some(vec![entry(1, Some(1), b"data")]))],
        &[
            rec(b"/A.ttc", None),
            rec(b"/B.ttf", Some(vec![entry(1, Some(2), b"blob-b")])),
            rec(b"/C.ttf", None),
            rec(b"/D.ttf", Some(vec![entry(3, Some(3), b"ft-d")])),
        ],
    )
    .unwrap();
    let other = index::build(
        b"/other/fonts",
        &[rec(b"/A.ttc", Some(vec![entry(1, Some(9), b"no")]))],
        &[
            rec(b"/Z.ttf", Some(vec![entry(1, Some(7), b"z")])),
            rec(
                b"/A.ttc",
                Some(vec![
                    entry(1, Some(4), b"a-face-0"),
                    entry(3, None, b"a1"),
                    entry(1, Some(5), b"a-face-2!"),
                ]),
            ),
            rec(b"/C.ttf", Some(vec![entry(1, None, b"c")])),
        ],
    )
    .unwrap();
    let names = [
        b"/A.ttc".to_vec(),
        b"/C.ttf".to_vec(),
        b"/Q.ttf".to_vec(),
        b"/D.ttf".to_vec(),
    ];
    let (out, missing) = index::splice(&base, &other, &names).unwrap();
    assert!(index::valid(&out));
    assert_eq!(missing, [b"/Q.ttf".to_vec(), b"/D.ttf".to_vec()]);
    let (bd, bdata, bhost) = read_index(&base);
    let (_, _, ohost) = read_index(&other);
    let (dir, data, host) = read_index(&out);
    assert_eq!((dir, data), (bd, bdata));
    assert_eq!(host[0], ohost[1]);
    assert_eq!(host[1], bhost[1]);
    assert_eq!(host[2], ohost[2]);
    assert_eq!(host[3], bhost[3]);
    // byte for byte, apart from the metrics index words, which point into the new array in face
    // order: d (0), A face 0 (1), A face 2 (2), B (3), D (4)
    let lo = index::layout(&other).unwrap();
    let ln = index::layout(&out).unwrap();
    let a_old = &other[lo.records[2].range.clone()];
    let a_new = &out[ln.records[1].range.clone()];
    assert_eq!(a_old.len(), a_new.len());
    let le = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let mut e = (16 + 6 + 1usize).next_multiple_of(4);
    let mut mi = Vec::new();
    for _ in 0..3 {
        mi.push(le(a_new, e + 12));
        e += le(a_new, e) as usize;
    }
    assert_eq!(mi, [1, index::NO_METRICS, 2]);
    let mask = |b: &[u8]| {
        let mut b = b.to_vec();
        let mut e = (16 + 6 + 1usize).next_multiple_of(4);
        for _ in 0..3 {
            b[e + 12..e + 16].fill(0);
            e += le(&b, e) as usize;
        }
        b
    };
    assert_eq!(mask(a_old), mask(a_new));
    assert_eq!(
        &out[ln.records[3].range.clone()],
        &other[lo.records[3].range.clone()]
    );
    // nothing listed: the unit's index comes back unchanged
    assert_eq!(index::splice(&base, &other, &[]).unwrap().0, base);
    // a damaged input is refused
    let mut bad = other.clone();
    bad[0] = b'X';
    assert_eq!(
        index::splice(&base, &bad, &names),
        Err(index::SpliceError::Other)
    );
    assert_eq!(
        index::splice(&bad, &other, &names),
        Err(index::SpliceError::Base)
    );
}

#[test]
fn diag_every_refusal_is_listed_and_item_5_alone_is_selected() {
    use sfnt::Refusal;
    // sbix and fvar and a short OS/2: all three listed, in check's order; not item 5 alone
    let mut t = ft_e1_tables(false);
    t.push((*b"sbix", vec![0; 8]));
    t.push((*b"fvar", vec![0; 8]));
    replace(&mut t, b"OS/2", |b| b.truncate(78));
    let font = sfnt(&t);
    assert_eq!(
        sfnt::refusals(&font.as_slice(), 0),
        [
            Refusal::Refused(*b"sbix"),
            Refusal::Refused(*b"fvar"),
            Refusal::Short(*b"OS/2", 78)
        ]
    );
    assert_eq!(
        sfnt::check(&font.as_slice(), 0).err(),
        Some(Refusal::Refused(*b"sbix"))
    );
    assert!(!sfnt::why(&font.as_slice()).item5_alone());
    // sbix and bdat only: item 5 alone
    let mut t = ft_e1_tables(false);
    t.push((*b"sbix", vec![0; 8]));
    t.push((*b"bdat", vec![0; 8]));
    let font = sfnt(&t);
    assert_eq!(sfnt::refusals(&font.as_slice(), 0).len(), 2);
    assert!(sfnt::why(&font.as_slice()).item5_alone());
    // a collection of such faces is item 5 alone
    assert!(sfnt::why(&ttc_same(3, &t).as_slice()).item5_alone());
    // accepted, or refused by a language tag as well: not item 5 alone
    assert!(!sfnt::why(&sfnt(&ft_e1_tables(false)).as_slice()).item5_alone());
    let mut t2 = t.clone();
    replace(&mut t2, b"name", |b| {
        *b = name_table(&[(3, 1, 0x8000, 4, b"\0T")])
    });
    let font = sfnt(&t2);
    assert_eq!(
        sfnt::refusals(&font.as_slice(), 0),
        [
            Refusal::Refused(*b"sbix"),
            Refusal::Refused(*b"bdat"),
            Refusal::LanguageTag
        ]
    );
    assert!(!sfnt::why(&font.as_slice()).item5_alone());
    // a table outside the file is listed and not read
    let mut f = sfnt(&t);
    let n = f.len();
    f.truncate(n - 4);
    let r = sfnt::refusals(&f.as_slice(), 0);
    assert!(
        r.iter().any(|x| matches!(x, Refusal::TableBounds(_))),
        "{r:?}"
    );
    assert!(!sfnt::why(&f.as_slice()).item5_alone());
    // every truncation: no panic, and no refusal exactly when accepted
    let font = sfnt(&t2);
    for len in 0..=font.len() {
        let cut = &font[..len];
        assert_eq!(
            sfnt::refusals(&cut, 0).is_empty(),
            sfnt::accept(&cut, 0).is_some()
        );
        let _ = sfnt::why(&cut);
    }
    let font = sfnt(&ft_e1_tables(true));
    for len in 0..=font.len() {
        let cut = &font[..len];
        let r = sfnt::refusals(&cut, 0);
        assert_eq!(r.is_empty(), sfnt::accept(&cut, 0).is_some());
        assert_eq!(r.first().copied(), sfnt::check(&cut, 0).err());
    }
}
