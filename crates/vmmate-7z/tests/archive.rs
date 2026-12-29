//! End-to-end tests on hand-assembled 7z archives: header parsing, every supported coder
//! chain, SFX detection, extraction, and hostile inputs (paths, links, limits, fuzzing).

mod common;

use std::fs;
use std::sync::Arc;

use common::*;
use vmmate_7z::{Archive, Error, Limits};

const TEXT: &[u8] = include_bytes!("data/text.bin");
const TEXT_LZMA: &[u8] = include_bytes!("data/text_lc3lp0pb2.lzma");
const X86_LZMA2: &[u8] = include_bytes!("data/x86.bcj.lzma2");
const DELTA_LZMA2: &[u8] = include_bytes!("data/delta4.lzma2");

fn open(bytes: Vec<u8>) -> vmmate_7z::Result<Archive> {
    Archive::from_source(Arc::new(bytes), Limits::default())
}

fn open_with(bytes: Vec<u8>, limits: Limits) -> vmmate_7z::Result<Archive> {
    Archive::from_source(Arc::new(bytes), limits)
}

fn lzma_props() -> Vec<u8> {
    let mut p = vec![3 + 45 * 2];
    p.extend_from_slice(&(1u32 << 16).to_le_bytes());
    p
}

fn copy_archive() -> Builder {
    let a: &[u8] = b"hello, world\n";
    let b: &[u8] = b"second file";
    let c: &[u8] = &[0u8; 5000];
    let folder = FolderSpec::simple(coder(COPY, &[]), [a, b, c].concat(), &[a, b, c]);
    Builder::new(
        vec![folder],
        vec![
            dir("top"),
            file("top/a.txt"),
            file("top\\sub\\b.txt"),
            empty("top/empty.txt"),
            file("zeros.bin"),
        ],
    )
}

#[test]
fn copy_solid_folder_extracts_exactly() {
    let mut b = copy_archive();
    b.mtime = Some(133_000_000_000_000_000); // 2022-06-18
    let a = open(b.build()).unwrap();
    assert_eq!(a.archive_offset(), 0);
    assert!(a.sfx_config().is_none());
    assert_eq!(a.entries().len(), 5);
    assert_eq!(a.folder_methods(), vec!["Copy(00)".to_string()]);
    let t = TempDir::new("copy");
    let rep = a.extract(t.path()).unwrap();
    assert_eq!((rep.files, rep.dirs, rep.bytes), (4, 1, 13 + 11 + 5000));
    assert_eq!(
        tree(t.path()),
        vec![
            "top/",
            "top/a.txt",
            "top/empty.txt",
            "top/sub/",
            "top/sub/b.txt",
            "zeros.bin"
        ]
    );
    assert_eq!(
        fs::read(t.path().join("top/a.txt")).unwrap(),
        b"hello, world\n"
    );
    assert_eq!(
        fs::read(t.path().join("top/sub/b.txt")).unwrap(),
        b"second file"
    );
    assert_eq!(
        fs::read(t.path().join("zeros.bin")).unwrap(),
        vec![0u8; 5000]
    );
    assert_eq!(fs::read(t.path().join("top/empty.txt")).unwrap(), b"");
    let mt = fs::metadata(t.path().join("zeros.bin"))
        .unwrap()
        .modified()
        .unwrap();
    let secs = mt.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert_eq!(
        secs,
        (133_000_000_000_000_000u64 - 116_444_736_000_000_000) / 10_000_000
    );
    // Re-extracting over existing files replaces them.
    a.extract(t.path()).unwrap();
    assert!(a.test().is_ok());
}

#[test]
fn encoded_header_is_decoded() {
    let mut b = copy_archive();
    b.encode_header = true;
    let a = open(b.build()).unwrap();
    assert_eq!(a.entries().len(), 5);
    a.test().unwrap();
}

#[test]
fn lzma_folder_with_two_substreams() {
    let (x, y) = TEXT.split_at(3000);
    let folder = FolderSpec::simple(coder(LZMA, &lzma_props()), TEXT_LZMA.to_vec(), &[x, y]);
    let a =
        open(Builder::new(vec![folder], vec![file("x.txt"), file("dir/y.txt")]).build()).unwrap();
    let t = TempDir::new("lzma");
    a.extract(t.path()).unwrap();
    assert_eq!(fs::read(t.path().join("x.txt")).unwrap(), x);
    assert_eq!(fs::read(t.path().join("dir/y.txt")).unwrap(), y);
}

/// Folder of two coders: `filter` (in 0, out 0) <- LZMA2 (in 1, out 1) <- pack stream.
fn filter_folder(filter: &[u8], fprops: &[u8], packed: &[u8], size: u64, crc: u32) -> FolderSpec {
    FolderSpec {
        coders: vec![coder(filter, fprops), coder(LZMA2, &[16])],
        bind_pairs: vec![(0, 1)],
        packed: vec![1],
        pack_streams: vec![packed.to_vec()],
        unpack_sizes: vec![size, size],
        substreams: vec![(size, crc)],
    }
}

#[test]
fn bcj_and_delta_chains_over_lzma2() {
    let f1 = filter_folder(BCJ, &[], X86_LZMA2, 30_000, 0xdf48_a835);
    let f2 = filter_folder(DELTA, &[3], DELTA_LZMA2, 32_000, 0x061d_6d41);
    let a = open(Builder::new(vec![f1, f2], vec![file("code.bin"), file("samples.raw")]).build())
        .unwrap();
    assert_eq!(
        a.folder_methods(),
        vec!["BCJ(03030103)+LZMA2(21)", "Delta(03)+LZMA2(21)"]
    );
    let t = TempDir::new("chain");
    a.extract(t.path()).unwrap();
    assert_eq!(
        crc32(&fs::read(t.path().join("code.bin")).unwrap()),
        0xdf48_a835
    );
    assert_eq!(
        crc32(&fs::read(t.path().join("samples.raw")).unwrap()),
        0x061d_6d41
    );
}

#[test]
fn sfx_stub_is_skipped_and_config_parsed() {
    let mut exe =
        b"MZ\x90\x00 fake PE stub 7z but not a header 7z\xBC\xAF\x27\x1C\x00\x04 bogus".to_vec();
    exe.extend_from_slice(
        b";!@Install@!UTF-8!\r\nTitle=\"T\"\r\nRunProgram=\"setup.exe /x\"\r\n;!@InstallEnd@!",
    );
    let off = exe.len() as u64;
    exe.extend_from_slice(&copy_archive().build());
    let a = open(exe).unwrap();
    assert_eq!(a.archive_offset(), off);
    let cfg = a.sfx_config().unwrap();
    assert_eq!(cfg.get("RunProgram"), Some("setup.exe /x"));
    assert_eq!(cfg.get("Title"), Some("T"));
    a.test().unwrap();
}

#[test]
fn not_an_archive() {
    assert!(matches!(
        open(b"MZ just a program".to_vec()),
        Err(Error::NotArchive)
    ));
    assert!(matches!(open(Vec::new()), Err(Error::NotArchive)));
    let mut bytes = copy_archive().build();
    bytes[12] ^= 1; // start header CRC no longer matches
    assert!(matches!(open(bytes), Err(Error::NotArchive)));
}

#[test]
fn header_and_data_crc_errors() {
    let bytes = copy_archive().build();
    let mut h = bytes.clone();
    let last = h.len() - 3;
    h[last] ^= 0x40; // inside the next header
    assert!(matches!(open(h), Err(Error::Crc(_))));
    let mut d = bytes;
    d[32 + 3] ^= 1; // inside the first file's data
    let a = open(d).unwrap();
    assert!(matches!(a.test(), Err(Error::Crc(_))));
}

#[test]
fn unsupported_coders_are_refused() {
    let aes = FolderSpec::simple(coder(AES, &[1, 2, 3]), vec![0; 16], &[&[0u8; 16]]);
    let a = open(Builder::new(vec![aes], vec![file("secret")]).build()).unwrap();
    match a.test() {
        Err(Error::Unsupported(m)) => assert!(m.contains("AES"), "{m}"),
        other => panic!("{other:?}"),
    }
    let ppmd = FolderSpec::simple(coder(PPMD, &[6, 0, 0, 0, 1]), vec![0; 16], &[&[0u8; 16]]);
    let a = open(Builder::new(vec![ppmd], vec![file("p")]).build()).unwrap();
    assert!(matches!(
        a.extract(TempDir::new("ppmd").path()),
        Err(Error::Unsupported(_))
    ));
}

fn one_file(name: &str, attrib: Option<u32>) -> Vec<u8> {
    let d: &[u8] = b"payload";
    let folder = FolderSpec::simple(coder(COPY, &[]), d.to_vec(), &[d]);
    let mut f = file(name);
    f.attrib = attrib;
    Builder::new(vec![folder], vec![f]).build()
}

#[test]
fn path_escapes_are_rejected_and_nothing_is_written_outside() {
    let outer = TempDir::new("escape");
    let dest = outer.path().join("dest");
    fs::create_dir(&dest).unwrap();
    for name in [
        "../evil.txt",
        "a/../../evil.txt",
        "..\\evil.txt",
        "/tmp/evil.txt",
        "\\evil.txt",
        "C:\\evil.txt",
        "C:evil.txt",
        "ok.txt:ads",
        "",
    ] {
        let a = open(one_file(name, None)).unwrap();
        match a.extract(&dest) {
            Err(Error::UnsafePath(_)) => {}
            other => panic!("{name:?}: {other:?}"),
        }
        assert!(matches!(a.test(), Err(Error::UnsafePath(_))), "{name:?}");
    }
    assert_eq!(tree(outer.path()), vec!["dest/"]);
}

#[test]
fn symlink_and_reparse_entries_are_never_created() {
    let t = TempDir::new("links");
    // Unix symlink mode in the high word (0x8000 = unix extension flag).
    let a = open(one_file("link", Some(0x8000 | (0o120777 << 16)))).unwrap();
    let rep = a.extract(t.path()).unwrap();
    assert_eq!(rep.skipped, vec!["link".to_string()]);
    // Windows reparse point attribute.
    let a = open(one_file("junction", Some(0x400 | 0x10))).unwrap();
    let rep = a.extract(t.path()).unwrap();
    assert_eq!(rep.skipped, vec!["junction".to_string()]);
    assert!(tree(t.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn preexisting_symlinks_in_destination_are_not_followed() {
    let outer = TempDir::new("prelink");
    let dest = outer.path().join("dest");
    let victim = outer.path().join("victim");
    fs::create_dir(&dest).unwrap();
    fs::create_dir(&victim).unwrap();
    std::os::unix::fs::symlink(&victim, dest.join("top")).unwrap();
    let a = open(copy_archive().build()).unwrap();
    assert!(matches!(a.extract(&dest), Err(Error::UnsafePath(_))));
    std::os::unix::fs::symlink(victim.join("x"), dest.join("zeros.bin")).unwrap();
    let only = open(one_file("zeros.bin", None)).unwrap();
    assert!(matches!(only.extract(&dest), Err(Error::UnsafePath(_))));
    assert!(
        tree(&victim).is_empty(),
        "nothing written through the links"
    );
}

#[test]
fn limits_are_enforced() {
    let bytes = copy_archive().build();
    let small = Limits {
        max_total_size: 100,
        ..Limits::default()
    };
    assert!(matches!(
        open_with(bytes.clone(), small).unwrap().test(),
        Err(Error::Limit(_))
    ));
    let few = Limits {
        max_files: 3,
        ..Limits::default()
    };
    assert!(matches!(
        open_with(bytes.clone(), few),
        Err(Error::Limit(_))
    ));
    let short = Limits {
        max_name_len: 5,
        ..Limits::default()
    };
    assert!(matches!(open_with(bytes, short), Err(Error::Limit(_))));
    let (x, y) = TEXT.split_at(3000);
    let mut big_dict = lzma_props();
    big_dict[1..5].copy_from_slice(&(1u32 << 30).to_le_bytes());
    let folder = FolderSpec::simple(coder(LZMA, &big_dict), TEXT_LZMA.to_vec(), &[x, y]);
    let bytes = Builder::new(vec![folder], vec![file("x"), file("y")]).build();
    // Window = min(dict, unpack size): fine with defaults, refused under a tiny dict limit.
    open(bytes.clone()).unwrap().test().unwrap();
    let mem = Limits {
        max_memory: 4096,
        ..Limits::default()
    };
    assert!(matches!(
        open_with(bytes.clone(), mem).unwrap().test(),
        Err(Error::Limit(_))
    ));
    let tiny = Limits {
        max_dict_size: 4096,
        ..Limits::default()
    };
    assert!(matches!(
        open_with(bytes, tiny).unwrap().test(),
        Err(Error::Limit(_))
    ));
}

#[test]
fn declared_sizes_cannot_exceed_folder() {
    // Substream sizes larger than the folder: corrupt, not a panic or over-read.
    let a: &[u8] = b"abc";
    let mut folder = FolderSpec::simple(coder(COPY, &[]), a.to_vec(), &[a, a]);
    folder.unpack_sizes = vec![3];
    let bytes = Builder::new(vec![folder], vec![file("a"), file("b")]).build();
    assert!(open(bytes).and_then(|a| a.test()).is_err());
    // Folder claims more than its pack stream holds.
    let mut folder = FolderSpec::simple(coder(COPY, &[]), a.to_vec(), &[a]);
    folder.unpack_sizes = vec![30];
    folder.substreams = vec![(30, 0)];
    let bytes = Builder::new(vec![folder], vec![file("a")]).build();
    assert!(open(bytes).unwrap().test().is_err());
}

fn fuzz_corpus() -> Vec<Vec<u8>> {
    let (x, y) = TEXT.split_at(4000);
    let lz = FolderSpec::simple(coder(LZMA, &lzma_props()), TEXT_LZMA.to_vec(), &[x, y]);
    let mut enc = copy_archive();
    enc.encode_header = true;
    vec![
        copy_archive().build(),
        enc.build(),
        Builder::new(vec![lz], vec![file("x"), dir("d"), file("d/y")]).build(),
        Builder::new(
            vec![filter_folder(BCJ, &[], X86_LZMA2, 30_000, 0xdf48_a835)],
            vec![file("c")],
        )
        .build(),
        Builder::new(
            vec![filter_folder(DELTA, &[3], DELTA_LZMA2, 32_000, 0x061d_6d41)],
            vec![file("s")],
        )
        .build(),
    ]
}

fn mutate(rng: &mut Prng, v: &mut Vec<u8>) {
    // Bias edits towards the header (the tail) and the start header.
    for _ in 0..1 + rng.below(6) {
        if v.is_empty() {
            return;
        }
        let len = v.len();
        let i = match rng.below(3) {
            0 => rng.below(len),
            1 => len - 1 - rng.below(len.min(300)),
            _ => rng.below(len.min(40)),
        };
        match rng.below(6) {
            0 => v[i] ^= 1 << rng.below(8),
            1 => v[i] = rng.next() as u8,
            2 => v[i] = [0x00, 0xFF, 0x7F, 0x80, 0x01][rng.below(5)],
            3 => v.truncate(i),
            4 => v.insert(i, rng.next() as u8),
            _ => {
                v.remove(i);
            }
        }
    }
}

/// Recompute the start header CRCs so mutations reach the header parser instead of being
/// rejected at the signature check.
fn fix_start_header(v: &mut [u8]) {
    if v.len() < 32 {
        return;
    }
    let next_off = u64::from_le_bytes(v[12..20].try_into().unwrap());
    let next_size = u64::from_le_bytes(v[20..28].try_into().unwrap());
    if let Some(start) = next_off.checked_add(32)
        && let Some(end) = start.checked_add(next_size)
        && end <= v.len() as u64
    {
        let c = crc32(&v[start as usize..end as usize]);
        v[28..32].copy_from_slice(&c.to_le_bytes());
    }
    let c = crc32(&v[12..32]);
    v[8..12].copy_from_slice(&c.to_le_bytes());
}

#[test]
fn fuzz_archives_never_panic_or_escape() {
    let corpus = fuzz_corpus();
    let mut rng = Prng::new(0x5eed);
    let outer = TempDir::new("fuzz");
    let dest = outer.path().join("dest");
    fs::create_dir(&dest).unwrap();
    let limits = Limits {
        max_total_size: 1 << 24,
        max_files: 10_000,
        max_dict_size: 1 << 22,
        ..Limits::default()
    };
    let (mut opened, mut tested_ok) = (0, 0);
    for iter in 0..20_000 {
        let mut v = corpus[rng.below(corpus.len())].clone();
        if rng.below(3) == 0 {
            // Packed data only (header intact): drives corrupt streams into the decoders.
            let data_len = u64::from_le_bytes(v[12..20].try_into().unwrap()) as usize;
            for _ in 0..1 + rng.below(4) {
                let i = 32 + rng.below(data_len);
                v[i] ^= 1 << rng.below(8);
            }
        } else {
            mutate(&mut rng, &mut v);
            if rng.below(4) != 0 {
                fix_start_header(&mut v);
            }
        }
        let Ok(a) = open_with(v, limits.clone()) else {
            continue;
        };
        opened += 1;
        if iter % 8 == 0 {
            let _ = a.extract(&dest);
        } else if a.test().is_ok() {
            tested_ok += 1;
        }
    }
    // Everything stayed inside dest.
    assert_eq!(
        tree(outer.path())
            .iter()
            .filter(|p| !p.starts_with("dest"))
            .count(),
        0
    );
    assert!(
        opened > 7000,
        "mutations should mostly reach the parser: {opened}"
    );
    eprintln!("fuzz: {opened} opened, {tested_ok} tested ok");
}
