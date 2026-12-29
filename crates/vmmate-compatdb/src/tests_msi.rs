//! MSI summary reader (msi.rs) and its use by inspect/check_file: synthetic compound files
//! (both sector sizes, mini and regular streams, the directory past the inspected head), every
//! cap and malformed chain, code pages, and, with VMMATE_MSI_DIR set, real MSIs renamed.

use crate::inspect::inspect;
use crate::msi::{READ_BUDGET, Summary, summary, summary_of};

const END: u32 = 0xFFFF_FFFE;
const FREE: u32 = 0xFFFF_FFFF;
const FAT_SECT: u32 = 0xFFFF_FFFD;

/// A property set stream holding FMTID_SummaryInformation with `props` (pid, type, value bytes).
fn property_set(props: &[(u32, u16, Vec<u8>)]) -> Vec<u8> {
    let mut values = Vec::new();
    let mut index = Vec::new();
    let head = 8 + 8 * props.len();
    for (pid, vt, v) in props {
        index.push((*pid, (head + values.len()) as u32));
        values.extend_from_slice(&vt.to_le_bytes());
        values.extend_from_slice(&[0, 0]);
        values.extend_from_slice(v);
        while values.len() % 4 != 0 {
            values.push(0);
        }
    }
    let mut set = Vec::new();
    set.extend_from_slice(&((head + values.len()) as u32).to_le_bytes());
    set.extend_from_slice(&(props.len() as u32).to_le_bytes());
    for (pid, off) in index {
        set.extend_from_slice(&pid.to_le_bytes());
        set.extend_from_slice(&off.to_le_bytes());
    }
    set.extend_from_slice(&values);
    let mut s = vec![0xfe, 0xff, 0, 0, 6, 2, 0, 0];
    s.extend_from_slice(&[0u8; 16]);
    s.extend_from_slice(&1u32.to_le_bytes());
    s.extend_from_slice(&[
        0xe0, 0x85, 0x9f, 0xf2, 0xf9, 0x4f, 0x68, 0x10, 0xab, 0x91, 0x08, 0x00, 0x2b, 0x27, 0xb3,
        0xd9,
    ]);
    s.extend_from_slice(&48u32.to_le_bytes());
    s.extend_from_slice(&set);
    s
}

fn lpstr(s: &[u8]) -> Vec<u8> {
    let mut v = ((s.len() + 1) as u32).to_le_bytes().to_vec();
    v.extend_from_slice(s);
    v.push(0);
    v
}

fn i2(x: u16) -> Vec<u8> {
    let mut v = x.to_le_bytes().to_vec();
    v.extend_from_slice(&[0, 0]);
    v
}

/// A typical MSI summary.
fn msi_summary(codepage: u16, subject: &[u8]) -> Vec<u8> {
    property_set(&[
        (1, 2, i2(codepage)),
        (2, 0x1e, lpstr(b"Installation Database")),
        (3, 0x1e, lpstr(subject)),
        (4, 0x1e, lpstr(b"Example Corp")),
        (7, 0x1e, lpstr(b"x64;1033")),
        (9, 0x1e, lpstr(b"{11111111-2222-3333-4444-555555555555}")),
    ])
}

/// How [`cfb`] lays a file out.
#[derive(Clone, Copy)]
struct Layout {
    /// 9 (version 3) or 12 (version 4).
    shift: u32,
    /// Empty sectors before the directory (puts it far into the file).
    gap: u32,
    /// The stream goes into regular sectors even when small (as if it were >= 4096 bytes).
    regular: bool,
}

const V3: Layout = Layout {
    shift: 9,
    gap: 0,
    regular: false,
};

/// A compound file whose root holds `stream` named `name`. Sectors: the FAT sectors,
/// the mini FAT, the data (mini stream or the stream), `gap` empty sectors, the directory.
fn cfb(name: &str, stream: &[u8], l: Layout) -> Vec<u8> {
    let ss = 1usize << l.shift;
    let per = ss / 4;
    let mut stream = stream.to_vec();
    if l.regular {
        // a regular stream is one of at least the 4096-byte cutoff
        stream.resize(stream.len().max(4096), 0);
    }
    let data_sectors = if l.regular {
        stream.len().div_ceil(ss)
    } else {
        (stream.len().div_ceil(64) * 64).div_ceil(ss)
    }
    .max(1);
    let rest = 1 + data_sectors + l.gap as usize + 1;
    let mut nfat = 1;
    while nfat * per < nfat + rest {
        nfat += 1;
    }
    assert!(nfat <= 109, "header DIFAT only");
    let minifat = nfat as u32;
    let data = minifat + 1;
    let dir = data + data_sectors as u32 + l.gap;
    let total = dir as usize + 1;
    let mut fat = vec![FREE; nfat * per];
    for f in fat.iter_mut().take(nfat) {
        *f = FAT_SECT;
    }
    fat[minifat as usize] = END;
    for i in 0..data_sectors {
        fat[data as usize + i] = if i + 1 == data_sectors {
            END
        } else {
            data + i as u32 + 1
        };
    }
    fat[dir as usize] = END;
    assert!(total <= fat.len());
    let mut mini_fat = vec![FREE; per];
    let minis = stream.len().div_ceil(64);
    if !l.regular {
        for (i, m) in mini_fat.iter_mut().enumerate().take(minis) {
            *m = if i + 1 == minis { END } else { (i + 1) as u32 };
        }
    }
    let mut h = vec![0u8; 512];
    h[..8].copy_from_slice(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1");
    h[24..26].copy_from_slice(&0x3eu16.to_le_bytes());
    h[26..28].copy_from_slice(&(if l.shift == 9 { 3u16 } else { 4 }).to_le_bytes());
    h[28..30].copy_from_slice(&0xfffeu16.to_le_bytes());
    h[30..32].copy_from_slice(&(l.shift as u16).to_le_bytes());
    h[32..34].copy_from_slice(&6u16.to_le_bytes());
    h[44..48].copy_from_slice(&(nfat as u32).to_le_bytes());
    h[48..52].copy_from_slice(&dir.to_le_bytes());
    h[56..60].copy_from_slice(&4096u32.to_le_bytes());
    h[60..64].copy_from_slice(&minifat.to_le_bytes());
    h[64..68].copy_from_slice(&1u32.to_le_bytes());
    h[68..72].copy_from_slice(&END.to_le_bytes());
    for i in 0..109 {
        let v = if i < nfat { i as u32 } else { FREE };
        h[76 + 4 * i..80 + 4 * i].copy_from_slice(&v.to_le_bytes());
    }
    let mut f = h;
    f.resize(ss, 0);
    let words = |v: &[u32]| v.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
    f.extend_from_slice(&words(&fat));
    f.extend_from_slice(&words(&mini_fat));
    let mut body = stream.clone();
    body.resize(data_sectors * ss, 0);
    f.extend_from_slice(&body);
    f.resize(f.len() + l.gap as usize * ss, 0);
    let entry = |n: &str, kind: u8, start: u32, size: u64, child: u32| {
        let mut e = vec![0u8; 128];
        let u: Vec<u16> = n.encode_utf16().collect();
        for (i, c) in u.iter().enumerate() {
            e[2 * i..2 * i + 2].copy_from_slice(&c.to_le_bytes());
        }
        e[64..66].copy_from_slice(&((u.len() as u16 + 1) * 2).to_le_bytes());
        e[66] = kind;
        e[68..72].copy_from_slice(&FREE.to_le_bytes());
        e[72..76].copy_from_slice(&FREE.to_le_bytes());
        e[76..80].copy_from_slice(&child.to_le_bytes());
        e[116..120].copy_from_slice(&start.to_le_bytes());
        e[120..128].copy_from_slice(&size.to_le_bytes());
        e
    };
    let (root_start, root_size) = if l.regular {
        (END, 0)
    } else {
        (data, (minis * 64) as u64)
    };
    let mut d = entry("Root Entry", 5, root_start, root_size, 1);
    d.extend(entry(
        name,
        2,
        if l.regular { data } else { 0 },
        stream.len() as u64,
        FREE,
    ));
    d.resize(ss, 0);
    f.extend_from_slice(&d);
    assert_eq!(f.len(), (total + 1) * ss);
    f
}

fn msi(subject: &[u8], l: Layout) -> Vec<u8> {
    cfb("\u{5}SummaryInformation", &msi_summary(1252, subject), l)
}

fn expected(subject: &str) -> Summary {
    Summary {
        subject: Some(subject.into()),
        author: Some("Example Corp".into()),
        platform: Some("x64"),
        package_code: Some("{11111111-2222-3333-4444-555555555555}".into()),
    }
}

#[test]
fn reads_the_summary_from_both_sector_sizes_mini_and_regular() {
    for shift in [9, 12] {
        for regular in [false, true] {
            let l = Layout {
                shift,
                gap: 0,
                regular,
            };
            assert_eq!(
                summary_of(&msi(b"Inkscape", l)),
                Some(expected("Inkscape")),
                "shift {shift} regular {regular}"
            );
        }
    }
}

#[test]
fn inspect_gives_an_msi_its_product_name() {
    let f = inspect(&msi(b"Inkscape 1.4.4", V3));
    assert_eq!(f.format, "msi");
    assert_eq!(f.installer, Some("msi"));
    assert_eq!(f.product_name.as_deref(), Some("Inkscape 1.4.4"));
    assert_eq!(f.company_name.as_deref(), Some("Example Corp"));
    assert_eq!(f.machine.as_deref(), Some("x64"));
    assert!(f.package_code.is_some());
    // unresolved build-time placeholders name nothing
    for p in [&b"#Description"[..], b"[ProductName]", b"!(loc.Name)"] {
        assert_eq!(inspect(&msi(p, V3)).product_name, None);
    }
    // no summary: still an MSI
    let f = inspect(&cfb("Other", b"x", V3));
    assert_eq!((f.format, f.product_name), ("msi", None));
}

#[test]
fn text_is_cleaned_and_decoded_by_code_page() {
    let one = |cp: u16, s: &[u8]| {
        summary_of(&cfb("\u{5}SummaryInformation", &msi_summary(cp, s), V3)).and_then(|s| s.subject)
    };
    assert_eq!(
        one(1252, b"Acme\x99 Pro").as_deref(),
        Some("Acme\u{2122} Pro")
    );
    assert_eq!(
        one(65001, "Caf\u{e9}".as_bytes()).as_deref(),
        Some("Caf\u{e9}")
    );
    assert_eq!(one(932, b"\x83\x65\x83\x58\x83\x67").as_deref(), None);
    assert_eq!(one(932, b"Plain").as_deref(), Some("Plain"));
    // a bidi override and control characters never reach the name shown
    let f = inspect(&msi("Good\u{202e}exe.txt\x07".as_bytes(), Layout { ..V3 }));
    assert!(f.product_name.is_none() || !f.product_name.unwrap().contains('\u{202e}'));
    let f = inspect(&cfb(
        "\u{5}SummaryInformation",
        &msi_summary(65001, "Good\u{202e}txt.exe\x07".as_bytes()),
        V3,
    ));
    assert_eq!(f.product_name.as_deref(), Some("Goodtxt.exe"));
    // a wide string
    let mut w = 6u32.to_le_bytes().to_vec();
    for c in "Wide1".encode_utf16().chain([0]) {
        w.extend_from_slice(&c.to_le_bytes());
    }
    let s = property_set(&[(3, 0x1f, w)]);
    assert_eq!(
        summary_of(&cfb("\u{5}SummaryInformation", &s, V3)).and_then(|s| s.subject),
        Some("Wide1".into())
    );
}

#[test]
fn the_directory_past_the_head_is_read_from_the_file() {
    let l = Layout {
        shift: 12,
        gap: 900,
        regular: false,
    };
    let f = msi(b"Far Away", l);
    let head = &f[..f.len() / 2];
    assert_eq!(inspect(head).product_name, None);
    assert_eq!(summary_of(&f), Some(expected("Far Away")));
    let mut reads = 0u64;
    let mut read_at = |off: u64, buf: &mut [u8]| {
        reads += buf.len() as u64;
        let o = off as usize;
        match f.get(o..o + buf.len()) {
            Some(s) => {
                buf.copy_from_slice(s);
                true
            }
            None => false,
        }
    };
    assert_eq!(
        summary(&mut read_at, f.len() as u64),
        Some(expected("Far Away"))
    );
    // header, directory, FAT, mini FAT, one mini-stream sector
    assert!(reads <= 512 + 4 * 4096, "{reads}");
}

#[test]
#[cfg(unix)]
fn a_renamed_msi_past_the_head_is_checked_by_its_product_name() {
    let dir = std::env::temp_dir().join(format!("vmmate-compatdb-msi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // the directory 64 MiB + 256 KiB in: past the inspected head (as calibre's or Inkscape's)
    let l = Layout {
        shift: 12,
        gap: (crate::HEAD_MAX / 4096) as u32 + 64,
        regular: false,
    };
    let f = msi(b"Inkscape", l);
    assert!(f.len() > crate::HEAD_MAX);
    assert_eq!(inspect(&f[..crate::HEAD_MAX]).product_name, None);
    let p = dir.join("setup.msi");
    std::fs::write(&p, &f).unwrap();
    let c = crate::check_file_capped(crate::Db::bundled(), &p, 0).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let m = c.answer.matched.expect("matched by its product name");
    assert_eq!((m.id.as_str(), m.how), ("inkscape", "product_name"));
}

#[test]
fn malformed_files_are_refused() {
    let good = msi(b"Inkscape", V3);
    assert!(summary_of(&good).is_some());
    let set = |f: &mut Vec<u8>, at: usize, v: u32| f[at..at + 4].copy_from_slice(&v.to_le_bytes());
    // the directory's chain comes back to itself (FAT entry of the directory sector)
    let mut f = cfb("Other", b"x", V3);
    let dir = u32::from_le_bytes(f[48..52].try_into().unwrap());
    set(&mut f, 512 + 4 * dir as usize, dir);
    assert_eq!(summary_of(&f), None);
    // the mini FAT loops: mini sector 1 points back to 0 (the stream needs 9 mini sectors)
    let mut f = good.clone();
    set(&mut f, 1024 + 4, 0);
    assert_eq!(summary_of(&f), None);
    // a regular stream whose chain loops
    let l = Layout {
        regular: true,
        ..V3
    };
    let mut f = msi(b"Inkscape", l);
    set(&mut f, 512 + 4 * 2, 2);
    assert_eq!(
        u32::from_le_bytes(f[60..64].try_into().unwrap()),
        1,
        "layout"
    );
    assert_eq!(summary_of(&f), None);
    // the directory past the file's end
    let mut f = good.clone();
    set(&mut f, 48, 0x00ff_ffff);
    assert_eq!(summary_of(&f), None);
    // more FAT sectors than the file has sectors, too many DIFAT sectors, an odd sector size,
    // another mini cutoff, a bad byte order
    for (at, v) in [
        (44, 1_000_000u32),
        (72, 1 << 20),
        (30, 10),
        (56, 512),
        (28, 0xfeff),
    ] {
        let mut f = good.clone();
        if at == 30 || at == 28 {
            f[at..at + 2].copy_from_slice(&(v as u16).to_le_bytes());
        } else {
            set(&mut f, at, v);
        }
        assert_eq!(summary_of(&f), None, "header field {at}");
    }
    // the stream's size over the cap
    let mut f = good.clone();
    let d = 512 * (u32::from_le_bytes(f[48..52].try_into().unwrap()) as usize + 1);
    f[d + 128 + 120..d + 128 + 128].copy_from_slice(&(1u64 << 20).to_le_bytes());
    assert_eq!(summary_of(&f), None);
    // too many properties, a string longer than the stream, another FMTID
    let mut s = msi_summary(1252, b"X");
    set(&mut s, 48 + 4, 100_000);
    assert_eq!(summary_of(&cfb("\u{5}SummaryInformation", &s, V3)), None);
    let s = property_set(&[(3, 0x1e, 0xffff_fff0u32.to_le_bytes().to_vec())]);
    assert_eq!(
        summary_of(&cfb("\u{5}SummaryInformation", &s, V3)).and_then(|s| s.subject),
        None
    );
    let mut s = msi_summary(1252, b"X");
    s[30] ^= 1;
    assert_eq!(summary_of(&cfb("\u{5}SummaryInformation", &s, V3)), None);
    // truncated anywhere: never a panic
    for n in 0..good.len() {
        let _ = summary_of(&good[..n]);
    }
}

#[test]
fn every_read_stays_within_the_budget() {
    // a directory chain that never ends in a summary: every sector is a directory sector
    let ss = 4096usize;
    let n = 2000usize;
    let mut f = vec![0u8; ss * (n + 2)];
    let mut h = msi(b"X", Layout { shift: 12, ..V3 })[..512].to_vec();
    h[44..48].copy_from_slice(&1u32.to_le_bytes());
    h[48..52].copy_from_slice(&1u32.to_le_bytes());
    f[..512].copy_from_slice(&h);
    // FAT at sector 0: sector i -> i + 1
    for i in 1..1024u32 {
        let next = if (i as usize) < n { i + 1 } else { END };
        f[ss + 4 * i as usize..ss + 4 * i as usize + 4].copy_from_slice(&next.to_le_bytes());
    }
    let mut reads = 0u64;
    let mut read_at = |off: u64, buf: &mut [u8]| {
        reads += buf.len() as u64;
        let o = off as usize;
        match f.get(o..o + buf.len()) {
            Some(s) => {
                buf.copy_from_slice(s);
                true
            }
            None => false,
        }
    };
    let len = f.len() as u64;
    assert_eq!(summary(&mut read_at, len), None);
    assert!(reads <= READ_BUDGET + 512, "{reads}");
}

#[test]
fn mutations_never_panic() {
    let seeds = [
        msi(b"Inkscape", V3),
        msi(
            b"Inkscape",
            Layout {
                shift: 12,
                gap: 3,
                regular: true,
            },
        ),
    ];
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for seed in &seeds {
        for _ in 0..20_000 {
            let mut f = seed.clone();
            for _ in 0..4 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let i = (x as usize) % f.len();
                f[i] = (x >> 32) as u8;
            }
            let _ = summary_of(&f);
            let _ = inspect(&f);
        }
    }
}

/// Seeds for the fuzz target (fuzz/run-fuzz.sh): the synthetic layouts, written to
/// VMMATE_MSI_EMIT; nothing without the variable.
#[test]
fn emit_seeds() {
    let Some(dir) = std::env::var_os("VMMATE_MSI_EMIT") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).unwrap();
    for shift in [9, 12] {
        for regular in [false, true] {
            for gap in [0, 3] {
                let l = Layout {
                    shift,
                    gap,
                    regular,
                };
                std::fs::write(
                    dir.join(format!("synthetic-{shift}-{regular}-{gap}.msi")),
                    msi(b"Inkscape 1.4.4", l),
                )
                .unwrap();
            }
        }
    }
    for (name, f) in [
        (
            "package-9",
            full_msi(placeholder_summary(), tables(GEOGEBRA, 0, false), 9, 0),
        ),
        (
            "package-12-big",
            full_msi(placeholder_summary(), tables(GEOGEBRA, 0, true), 12, 1),
        ),
        (
            "package-12-long-refs",
            full_msi(
                placeholder_summary(),
                tables(GEOGEBRA, 70_000, false),
                12,
                0,
            ),
        ),
    ] {
        std::fs::write(dir.join(format!("synthetic-{name}.msi")), f).unwrap();
    }
}

/// The hand-back measurement: every MSI in VMMATE_MSI_DIR (the compat manifests' pinned
/// downloads), renamed to setup.msi, against the same file under its own name. Prints a table;
/// skipped without the variable.
#[test]
#[cfg(unix)]
fn real_msis_renamed() {
    let Some(src) = std::env::var_os("VMMATE_MSI_DIR") else {
        return;
    };
    let db = crate::Db::bundled();
    let tmp = std::path::Path::new(&src).join("renamed");
    let mut same = (0, 0, 0);
    for e in std::fs::read_dir(&src).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_none_or(|x| x != "msi") {
            continue;
        }
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let r = tmp.join("setup.msi");
        std::fs::hard_link(&p, &r).unwrap();
        let named = crate::check_file(db, &p).unwrap();
        let hashed = crate::check_file(db, &r).unwrap();
        let unhashed = crate::check_file_capped(db, &r, 0).unwrap();
        let show = |c: &crate::FileCheck| {
            format!(
                "{:?}/{}",
                c.answer.verdict,
                c.answer.matched.as_ref().map_or("-", |m| m.how)
            )
        };
        let f = {
            use std::io::Read;
            let mut head = Vec::new();
            std::fs::File::open(&p)
                .unwrap()
                .take(crate::HEAD_MAX as u64)
                .read_to_end(&mut head)
                .unwrap();
            inspect(&head)
        };
        let pkg = {
            use std::os::unix::fs::FileExt;
            let file = std::fs::File::open(&p).unwrap();
            let len = file.metadata().unwrap().len();
            let t0 = std::time::Instant::now();
            let mut read_at = |off: u64, buf: &mut [u8]| file.read_exact_at(buf, off).is_ok();
            let pkg = crate::msi::package(&mut read_at, len);
            (pkg, t0.elapsed())
        };
        println!(
            "MSI {:40} own={:28} renamed={:28} renamed-nohash={:28} subject(head)={:?} property={:?} {:?} read={:?}",
            p.file_name().unwrap().to_string_lossy(),
            show(&named),
            show(&hashed),
            show(&unhashed),
            f.product_name,
            pkg.0.as_ref().and_then(|p| p.product_name.clone()),
            pkg.0.as_ref().and_then(|p| p.product_version.clone()),
            pkg.1,
        );
        same.0 += 1;
        same.1 += usize::from(named.answer.verdict == hashed.answer.verdict);
        same.2 += usize::from(named.answer.verdict == unhashed.answer.verdict);
    }
    let _ = std::fs::remove_dir_all(&tmp);
    println!(
        "MSI total {} same-verdict renamed {} renamed-without-hash {}",
        same.0, same.1, same.2
    );
}

/// One stream of [`package_file`]: its bytes and the empty sectors laid before it.
struct Part {
    data: Vec<u8>,
    gap: usize,
}

/// One directory entry of [`package_file`]: `stream` indexes the parts (a stream entry).
struct Dir {
    name: Vec<u16>,
    kind: u8,
    stream: Option<usize>,
    left: u32,
    right: u32,
    child: u32,
    clsid: [u8; 16],
}

fn dir(name: &str, kind: u8, stream: Option<usize>) -> Dir {
    Dir {
        name: crate::intel_tests::encode_name(name),
        kind,
        stream,
        left: FREE,
        right: FREE,
        child: FREE,
        clsid: [0; 16],
    }
}

/// A compound file with every stream in regular sectors (a shorter one padded to the 4096-byte
/// cutoff):
/// the FAT sectors, then each part after its gap, then the directory.
fn package_file(parts: &[Part], dirs: &[Dir], shift: u32) -> Vec<u8> {
    package_file_at(parts, dirs, shift, parts.len())
}

/// [`package_file`] with the directory before part `dir_at` (`parts.len()`: after them all).
fn package_file_at(parts: &[Part], dirs: &[Dir], shift: u32, dir_at: usize) -> Vec<u8> {
    let ss = 1usize << shift;
    let per = ss / 4;
    let sizes: Vec<u64> = parts
        .iter()
        .map(|p| p.data.len().max(4096) as u64)
        .collect();
    let parts: Vec<(Vec<u8>, usize)> = parts
        .iter()
        .map(|p| {
            let mut d = p.data.clone();
            d.resize(d.len().max(4096).next_multiple_of(ss), 0);
            (d, p.gap)
        })
        .collect();
    let dir_sectors = (dirs.len() * 128).div_ceil(ss);
    let rest: usize = parts.iter().map(|(d, g)| d.len() / ss + g).sum::<usize>() + dir_sectors;
    let mut nfat = 1;
    while nfat * per < nfat + rest {
        nfat += 1;
    }
    assert!(nfat <= 109, "header DIFAT only");
    let mut fat = vec![FREE; nfat * per];
    for f in fat.iter_mut().take(nfat) {
        *f = FAT_SECT;
    }
    let chain = |fat: &mut [u32], at: usize, n: usize| {
        for i in 0..n {
            fat[at + i] = if i + 1 == n { END } else { (at + i + 1) as u32 };
        }
    };
    let mut starts = Vec::new();
    let mut first_dir = 0;
    let mut next = nfat;
    for (i, (d, gap)) in parts.iter().enumerate() {
        if i == dir_at {
            first_dir = next;
            chain(&mut fat, next, dir_sectors);
            next += dir_sectors;
        }
        next += gap;
        starts.push(next as u32);
        chain(&mut fat, next, d.len() / ss);
        next += d.len() / ss;
    }
    if dir_at >= parts.len() {
        first_dir = next;
        chain(&mut fat, next, dir_sectors);
    }
    let first_dir = first_dir as u32;
    let mut d = Vec::new();
    for e in dirs {
        let mut b = vec![0u8; 128];
        for (i, c) in e.name.iter().enumerate() {
            b[2 * i..2 * i + 2].copy_from_slice(&c.to_le_bytes());
        }
        b[64..66].copy_from_slice(&((e.name.len() as u16 + 1) * 2).to_le_bytes());
        b[66] = e.kind;
        b[68..72].copy_from_slice(&e.left.to_le_bytes());
        b[72..76].copy_from_slice(&e.right.to_le_bytes());
        b[76..80].copy_from_slice(&e.child.to_le_bytes());
        b[80..96].copy_from_slice(&e.clsid);
        let (start, size) = match e.stream {
            Some(i) => (starts[i], sizes[i]),
            None => (END, 0),
        };
        b[116..120].copy_from_slice(&start.to_le_bytes());
        b[120..128].copy_from_slice(&size.to_le_bytes());
        d.extend_from_slice(&b);
    }
    d.resize(dir_sectors * ss, 0);
    let mut h = vec![0u8; 512];
    h[..8].copy_from_slice(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1");
    h[24..26].copy_from_slice(&0x3eu16.to_le_bytes());
    h[26..28].copy_from_slice(&(if shift == 9 { 3u16 } else { 4 }).to_le_bytes());
    h[28..30].copy_from_slice(&0xfffeu16.to_le_bytes());
    h[30..32].copy_from_slice(&(shift as u16).to_le_bytes());
    h[32..34].copy_from_slice(&6u16.to_le_bytes());
    h[44..48].copy_from_slice(&(nfat as u32).to_le_bytes());
    h[48..52].copy_from_slice(&first_dir.to_le_bytes());
    h[56..60].copy_from_slice(&4096u32.to_le_bytes());
    h[60..64].copy_from_slice(&END.to_le_bytes());
    h[68..72].copy_from_slice(&END.to_le_bytes());
    for i in 0..109 {
        let v = if i < nfat { i as u32 } else { FREE };
        h[76 + 4 * i..80 + 4 * i].copy_from_slice(&v.to_le_bytes());
    }
    let mut f = h;
    f.resize(ss, 0);
    f.extend(fat.iter().flat_map(|w| w.to_le_bytes()));
    for (i, (p, gap)) in parts.iter().enumerate() {
        if i == dir_at {
            f.extend_from_slice(&d);
        }
        f.resize(f.len() + gap * ss, 0);
        f.extend_from_slice(p);
    }
    if dir_at >= parts.len() {
        f.extend_from_slice(&d);
    }
    f
}

/// The string pool, string data and Property table for `props`, after `filler` (at least
/// 1100) four-byte strings and, when `big`, one string of 70000 bytes (a two-pair pool entry).
/// 1100 filler rows come first, so each stream is past the 4096-byte cutoff (regular sectors,
/// as [`package_file`] lays them). Ids take 3 bytes when there are more than 65535 strings.
fn tables(props: &[(&str, &str)], filler: usize, big: bool) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut strs: Vec<Vec<u8>> = Vec::new();
    if big {
        strs.push(vec![b'B'; 70_000]);
    }
    strs.extend((0..filler.max(1100)).map(|_| b"xxxx".to_vec()));
    let fid = strs.len() as u32;
    let mut id = |s: &str| -> u32 {
        strs.push(s.as_bytes().to_vec());
        strs.len() as u32
    };
    let mut ids: Vec<(u32, u32)> = vec![(fid, fid); 1100];
    ids.extend(props.iter().map(|(k, v)| (id(k), id(v))));
    let long = strs.len() > 0xffff;
    let mut pool = (1252u32 | if long { 0x8000_0000 } else { 0 })
        .to_le_bytes()
        .to_vec();
    let mut data = Vec::new();
    for s in &strs {
        let n = s.len() as u32;
        if n > 0xffff {
            pool.extend_from_slice(&0u16.to_le_bytes());
            pool.extend_from_slice(&((n >> 16) as u16).to_le_bytes());
        }
        pool.extend_from_slice(&(n as u16).to_le_bytes());
        pool.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(s);
    }
    let rs = if long { 3 } else { 2 };
    let mut table = Vec::new();
    for col in 0..2 {
        for &(k, v) in &ids {
            table.extend_from_slice(&(if col == 0 { k } else { v }).to_le_bytes()[..rs]);
        }
    }
    (pool, data, table)
}

/// A package: root (entry 0) -> summary, pool, data, Property as a right-sibling chain; the
/// tables `gap` sectors after the summary.
fn full_msi(summary: Vec<u8>, t: (Vec<u8>, Vec<u8>, Vec<u8>), shift: u32, gap: usize) -> Vec<u8> {
    full_msi_at(summary, t, shift, gap, 4)
}

/// [`full_msi`] with the directory before part `dir_at` (1: right after the summary).
fn full_msi_at(
    summary: Vec<u8>,
    t: (Vec<u8>, Vec<u8>, Vec<u8>),
    shift: u32,
    gap: usize,
    dir_at: usize,
) -> Vec<u8> {
    let parts = [
        Part {
            data: summary,
            gap: 0,
        },
        Part { data: t.0, gap },
        Part { data: t.1, gap: 0 },
        Part { data: t.2, gap: 0 },
    ];
    let mut root = dir("Root Entry", 5, None);
    root.child = 1;
    root.clsid = crate::msi::MSI_CLSID;
    let mut dirs = vec![root];
    for (i, n) in [
        "\u{5}SummaryInformation",
        "!_StringPool",
        "!_StringData",
        "!Property",
    ]
    .iter()
    .enumerate()
    {
        let mut d = dir(n, 2, Some(i));
        d.right = if i < 3 { i as u32 + 2 } else { FREE };
        dirs.push(d);
    }
    package_file_at(&parts, &dirs, shift, dir_at)
}

const GEOGEBRA: &[(&str, &str)] = &[
    ("UpgradeCode", "{00000000-0000-0000-0000-000000000000}"),
    ("Manufacturer", "International GeoGebra Institute"),
    ("ProductName", "GeoGebra Classic"),
    ("ProductVersion", "6.0.870.0"),
    ("ALLUSERS", "1"),
];

/// A summary whose Subject is a placeholder and whose Author is empty.
fn placeholder_summary() -> Vec<u8> {
    property_set(&[
        (1, 2, i2(1252)),
        (3, 0x1e, lpstr(b"#Description")),
        (4, 0x1e, lpstr(b"")),
        (7, 0x1e, lpstr(b"x64;1033")),
    ])
}

#[test]
fn a_placeholder_subject_takes_the_property_tables_name_and_version() {
    for shift in [9, 12] {
        let f = full_msi(placeholder_summary(), tables(GEOGEBRA, 0, false), shift, 0);
        let p = crate::msi::package_of(&f).expect("package");
        assert_eq!(p.product_name.as_deref(), Some("GeoGebra Classic"));
        assert_eq!(p.product_version.as_deref(), Some("6.0.870.0"));
        let facts = inspect(&f);
        assert_eq!(facts.format, "msi");
        assert_eq!(facts.product_name.as_deref(), Some("GeoGebra Classic"));
        assert_eq!(facts.product_version.as_deref(), Some("6.0.870.0"));
        assert_eq!(
            facts.company_name.as_deref(),
            Some("International GeoGebra Institute")
        );
        assert_eq!(facts.machine.as_deref(), Some("x64"));
    }
    // the table's name comes before a real Subject (Temurin's lacks "JRE"); Author before
    // Manufacturer
    let f = full_msi(
        msi_summary(1252, b"GeoGebra Installer"),
        tables(GEOGEBRA, 0, false),
        9,
        0,
    );
    let facts = inspect(&f);
    assert_eq!(facts.product_name.as_deref(), Some("GeoGebra Classic"));
    assert_eq!(facts.company_name.as_deref(), Some("Example Corp"));
    // no table: the Subject
    assert_eq!(
        inspect(&msi(b"GeoGebra Installer", V3))
            .product_name
            .as_deref(),
        Some("GeoGebra Installer")
    );
    assert_eq!(facts.product_version.as_deref(), Some("6.0.870.0"));
}

#[test]
fn string_ids_over_64k_and_a_long_string_are_read() {
    for (filler, big) in [(70_000, false), (0, true), (70_000, true)] {
        let f = full_msi(placeholder_summary(), tables(GEOGEBRA, filler, big), 12, 0);
        let p = crate::msi::package_of(&f).expect("package");
        assert_eq!(
            (p.product_name.as_deref(), p.product_version.as_deref()),
            (Some("GeoGebra Classic"), Some("6.0.870.0")),
            "filler {filler} big {big}"
        );
    }
}

#[test]
fn only_the_wanted_strings_are_read() {
    let f = full_msi(
        placeholder_summary(),
        tables(GEOGEBRA, 70_000, false),
        12,
        0,
    );
    let mut reads = 0u64;
    let mut read_at = |off: u64, buf: &mut [u8]| {
        reads += buf.len() as u64;
        let o = off as usize;
        match f.get(o..o + buf.len()) {
            Some(s) => {
                buf.copy_from_slice(s);
                true
            }
            None => false,
        }
    };
    assert!(crate::msi::package(&mut read_at, f.len() as u64).is_some());
    // the pool (280 KB) and the table are read whole; of the 70 KB of string data only a few
    // keys and values, plus the FAT sectors the chains pass
    let pool = 4 + 4 * (70_000 + 10) as u64 + 1100 * 6;
    assert!(reads < pool + 40 * 4096, "{reads}");
}

#[test]
#[cfg(unix)]
fn a_property_table_past_the_head_gives_the_version() {
    let dir = std::env::temp_dir().join(format!("vmmate-compatdb-prop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let gap = crate::HEAD_MAX / 4096 + 64;
    let f = full_msi(placeholder_summary(), tables(GEOGEBRA, 0, false), 12, gap);
    assert!(f.len() > crate::HEAD_MAX);
    let head = inspect(&f[..crate::HEAD_MAX]);
    assert_eq!((head.product_name, head.product_version), (None, None));
    let p = dir.join("setup.msi");
    std::fs::write(&p, &f).unwrap();
    let c = crate::check_file_capped(crate::Db::bundled(), &p, 0).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let m = c.answer.matched.expect("matched by its product name");
    assert_eq!((m.id.as_str(), m.how), ("geogebra", "product_name"));
}

/// A real Subject in the head and the Property table past it: the whole file's ProductName wins,
/// as it does when both are in the head.
#[test]
#[cfg(unix)]
fn a_property_name_past_the_head_replaces_the_subject() {
    let dir = std::env::temp_dir().join(format!("vmmate-compatdb-subj-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let gap = crate::HEAD_MAX / 4096 + 64;
    // the summary and the directory in the head, the tables past it
    let f = full_msi_at(
        msi_summary(1252, b"Example Installer"),
        tables(GEOGEBRA, 0, false),
        12,
        gap,
        1,
    );
    assert!(f.len() > crate::HEAD_MAX);
    let head = inspect(&f[..crate::HEAD_MAX]);
    assert_eq!(head.product_name.as_deref(), Some("Example Installer"));
    assert_eq!(head.product_version, None);
    let p = dir.join("setup.msi");
    std::fs::write(&p, &f).unwrap();
    let c = crate::check_file_capped(crate::Db::bundled(), &p, 0).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let m = c.answer.matched.expect("matched by its product name");
    assert_eq!((m.id.as_str(), m.how), ("geogebra", "product_name"));
}

#[test]
fn another_class_is_no_installer() {
    let good = full_msi(
        msi_summary(1252, b"Inkscape"),
        tables(GEOGEBRA, 0, false),
        9,
        0,
    );
    assert_eq!(inspect(&good).format, "msi");
    let first_dir = u32::from_le_bytes(good[48..52].try_into().unwrap()) as usize;
    let root = (first_dir + 1) * 512 + 80;
    for clsid in [
        // Word {00020906-...}, patch .msp {000C1086-...}, transform .mst {000C1082-...}
        [
            0x06, 0x09, 0x02, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46,
        ],
        [
            0x86, 0x10, 0x0c, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46,
        ],
        [
            0x82, 0x10, 0x0c, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46,
        ],
    ] {
        let mut f = good.clone();
        f[root..root + 16].copy_from_slice(&clsid);
        let facts = inspect(&f);
        assert_eq!((facts.format, facts.installer), ("other", None));
        assert_eq!(facts.product_name, None);
    }
    // no class: still a package
    let mut f = good.clone();
    f[root..root + 16].fill(0);
    assert_eq!(
        inspect(&f).product_name.as_deref(),
        Some("GeoGebra Classic")
    );
}

/// A substorage's own summary, earlier in directory order, is never the package's.
#[test]
fn a_substorages_summary_is_not_the_packages() {
    let parts = [
        Part {
            data: msi_summary(1252, b"Nested Thing"),
            gap: 0,
        },
        Part {
            data: msi_summary(1252, b"Real Product"),
            gap: 0,
        },
    ];
    let mut root = dir("Root Entry", 5, None);
    root.child = 1;
    let mut storage = dir("Nested", 1, None);
    storage.child = 2;
    storage.right = 3;
    let dirs = [
        root,
        storage,
        dir("\u{5}SummaryInformation", 2, Some(0)),
        dir("\u{5}SummaryInformation", 2, Some(1)),
    ];
    let f = package_file(&parts, &dirs, 9);
    assert_eq!(
        summary_of(&f).and_then(|s| s.subject).as_deref(),
        Some("Real Product")
    );
    // an orphan entry the tree never reaches is not read either
    let mut dirs = dirs;
    dirs[1].right = FREE;
    let f = package_file(&parts, &dirs, 9);
    assert_eq!(summary_of(&f), None);
    // the root is entry 0: a storage there is no package
    dirs[0].kind = 1;
    assert_eq!(
        crate::msi::package_of(&package_file(&parts, &dirs, 9)),
        None
    );
}

#[test]
fn a_tree_that_loops_ends() {
    let parts = [Part {
        data: msi_summary(1252, b"X"),
        gap: 0,
    }];
    let mut root = dir("Root Entry", 5, None);
    root.child = 1;
    let mut a = dir("A", 2, Some(0));
    a.left = 2;
    a.right = 1;
    let mut b = dir("B", 2, Some(0));
    b.left = 1;
    b.right = 2;
    let f = package_file(&parts, &[root, a, b], 9);
    assert_eq!(summary_of(&f), None);
    assert!(crate::msi::package_of(&f).is_some_and(|p| p.summary.is_none()));
}

#[test]
fn package_mutations_never_panic_and_stay_in_budget() {
    let seeds = [
        full_msi(placeholder_summary(), tables(GEOGEBRA, 0, false), 9, 0),
        full_msi(placeholder_summary(), tables(GEOGEBRA, 0, true), 12, 2),
    ];
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    for seed in &seeds {
        for _ in 0..3000 {
            let mut f = seed.clone();
            for _ in 0..4 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let i = (x as usize) % f.len();
                f[i] = (x >> 32) as u8;
            }
            let mut reads = 0u64;
            let mut read_at = |off: u64, buf: &mut [u8]| {
                reads += buf.len() as u64;
                let o = off as usize;
                match f.get(o..o + buf.len()) {
                    Some(s) => {
                        buf.copy_from_slice(s);
                        true
                    }
                    None => false,
                }
            };
            let _ = crate::msi::package(&mut read_at, f.len() as u64);
            assert!(reads <= READ_BUDGET, "{reads}");
            let _ = inspect(&f);
        }
    }
}
