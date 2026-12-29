//! Installer intel: synthetic fixtures per installer kind and per need, malformed and truncated
//! input, and the vendor corpus (data/installer-corpus.json; SKIP when its files are absent).

use crate::installer_intel;
use crate::intel::{Intel, Step};

fn w16(v: &mut [u8], o: usize, x: u16) {
    v[o..o + 2].copy_from_slice(&x.to_le_bytes());
}
fn w32(v: &mut [u8], o: usize, x: u32) {
    v[o..o + 4].copy_from_slice(&x.to_le_bytes());
}
fn u16s(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

const X86: u16 = 0x14c;
const X64: u16 = 0x8664;
const ARM64: u16 = 0xaa64;

/// What goes into a test PE.
#[derive(Default)]
struct Spec<'a> {
    machine: u16,
    imports: &'a [&'a str],
    delay: &'a [&'a str],
    /// .NET metadata (the COR20 header points at it).
    metadata: Option<Vec<u8>>,
    /// Bytes at the end of \`.data\` (marker strings).
    extra: &'a [u8],
    /// More sections after \`.data\` (name, body); a \`.rsrc\` body is made by [\`rsrc\`] for its RVA.
    sections: Vec<(&'a [u8], Vec<u8>)>,
    rcdata: Vec<(&'a str, Vec<u8>)>,
    overlay: Vec<u8>,
}

/// Section i is at RVA 0x1000 + i * 0x40000.
fn sec_rva(i: usize) -> u32 {
    0x1000 + (i as u32) * 0x40000
}

/// A resource section at \`base\` with the RT_RCDATA resources named \`items\`.
fn rsrc(base: u32, items: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let n = items.len();
    let type_dir = 0x18usize;
    let lang0 = type_dir + 16 + 8 * n;
    let data0 = lang0 + 24 * n;
    let names0 = data0 + 16 * n;
    let mut names = Vec::new();
    let mut name_off = Vec::new();
    for (k, _) in items {
        name_off.push(names0 + names.len());
        names.extend_from_slice(&(k.len() as u16).to_le_bytes());
        names.extend_from_slice(&u16s(k));
    }
    let blobs0 = (names0 + names.len()).next_multiple_of(16);
    let mut v = vec![0u8; blobs0];
    w16(&mut v, 14, 1);
    w32(&mut v, 16, 10);
    w32(&mut v, 20, 0x8000_0000 | type_dir as u32);
    w16(&mut v, type_dir + 12, n as u16);
    let mut blobs = Vec::new();
    for (i, (_, data)) in items.iter().enumerate() {
        let e = type_dir + 16 + 8 * i;
        w32(&mut v, e, 0x8000_0000 | name_off[i] as u32);
        let l = lang0 + 24 * i;
        w32(&mut v, e + 4, 0x8000_0000 | l as u32);
        w16(&mut v, l + 14, 1);
        w32(&mut v, l + 16, 1033);
        let d = data0 + 16 * i;
        w32(&mut v, l + 20, d as u32);
        w32(&mut v, d, base + (blobs0 + blobs.len()) as u32);
        w32(&mut v, d + 4, data.len() as u32);
        blobs.extend_from_slice(data);
        blobs.resize(blobs.len().next_multiple_of(16), 0);
    }
    v[names0..names0 + names.len()].copy_from_slice(&names);
    v.extend_from_slice(&blobs);
    v
}

fn pe(s: Spec) -> Vec<u8> {
    let kind64 = s.machine != X86;
    // .data: import descriptors @0, delay descriptors @0x400, a zero thunk @0x800, module
    // handle @0x900, names @0xc00, COR20 @0x1000, metadata @0x1100, then extra
    let mut data = vec![0u8; 0x1100];
    let mut names = Vec::new();
    let name_rva = |names: &mut Vec<u8>, d: &str| {
        let r = 0x1000 + 0xc00 + names.len() as u32;
        names.extend_from_slice(d.as_bytes());
        names.push(0);
        r
    };
    for (i, d) in s.imports.iter().enumerate() {
        let r = name_rva(&mut names, d);
        w32(&mut data, i * 20 + 12, r);
        w32(&mut data, i * 20 + 16, 0x1800);
    }
    for (i, d) in s.delay.iter().enumerate() {
        let r = name_rva(&mut names, d);
        let o = 0x400 + i * 32;
        w32(&mut data, o, 1);
        w32(&mut data, o + 4, r);
        w32(&mut data, o + 8, 0x1900);
        w32(&mut data, o + 12, 0x1800);
        w32(&mut data, o + 16, 0x1800);
    }
    assert!(names.len() <= 0x400);
    data[0xc00..0xc00 + names.len()].copy_from_slice(&names);
    let mut dirs: Vec<(usize, u32, u32)> = Vec::new();
    if !s.imports.is_empty() {
        dirs.push((1, 0x1000, (s.imports.len() as u32 + 1) * 20));
    }
    if !s.delay.is_empty() {
        dirs.push((13, 0x1400, (s.delay.len() as u32 + 1) * 32));
    }
    if let Some(md) = &s.metadata {
        w32(&mut data, 0x1000, 72);
        w16(&mut data, 0x1004, 2);
        w16(&mut data, 0x1006, 5);
        w32(&mut data, 0x1008, 0x2100);
        w32(&mut data, 0x100c, md.len() as u32);
        w32(&mut data, 0x1010, 1);
        dirs.push((14, 0x2000, 72));
        data.extend_from_slice(md);
    }
    data.extend_from_slice(s.extra);
    let mut sections: Vec<(Vec<u8>, Vec<u8>)> = vec![(b".data".to_vec(), data)];
    for (n, b) in s.sections {
        sections.push((n.to_vec(), b));
    }
    if !s.rcdata.is_empty() {
        let base = sec_rva(sections.len());
        dirs.push((2, base, 0x1000));
        sections.push((b".rsrc".to_vec(), rsrc(base, &s.rcdata)));
    }
    let lfanew = 0x40usize;
    let opt_size: usize = if kind64 { 112 + 16 * 8 } else { 96 + 16 * 8 };
    let st = lfanew + 24 + opt_size;
    let mut v = vec![0u8; 0x400];
    v[0] = b'M';
    v[1] = b'Z';
    w32(&mut v, 0x3c, lfanew as u32);
    v[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
    let fh = lfanew + 4;
    w16(&mut v, fh, s.machine);
    w16(&mut v, fh + 2, sections.len() as u16);
    w16(&mut v, fh + 16, opt_size as u16);
    w16(&mut v, fh + 18, 0x22);
    let o = fh + 20;
    w16(&mut v, o, if kind64 { 0x20b } else { 0x10b });
    if kind64 {
        v[o + 24..o + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
    } else {
        w32(&mut v, o + 28, 0x40_0000);
    }
    w32(&mut v, o + 32, 0x1000);
    w32(&mut v, o + 36, 0x200);
    w32(&mut v, o + 56, sec_rva(sections.len()));
    w32(&mut v, o + 60, 0x400);
    w16(&mut v, o + 68, 2);
    let (nd, dd) = if kind64 { (108, 112) } else { (92, 96) };
    w32(&mut v, o + nd, 16);
    for &(i, rva, size) in &dirs {
        w32(&mut v, o + dd + i * 8, rva);
        w32(&mut v, o + dd + i * 8 + 4, size);
    }
    for (i, (name, body)) in sections.iter().enumerate() {
        let h = st + 40 * i;
        v[h..h + name.len()].copy_from_slice(name);
        let raw = body.len().next_multiple_of(0x200);
        w32(&mut v, h + 8, body.len().max(1) as u32);
        w32(&mut v, h + 12, sec_rva(i));
        w32(&mut v, h + 16, raw as u32);
        let at = v.len();
        w32(&mut v, h + 20, at as u32);
        v.resize(at + raw, 0);
        v[at..at + body.len()].copy_from_slice(body);
    }
    v.extend_from_slice(&s.overlay);
    v
}

fn spec<'a>() -> Spec<'a> {
    Spec {
        machine: X86,
        ..Spec::default()
    }
}

fn kind(i: &Intel) -> &'static str {
    i.installer.as_ref().map_or("", |i| i.kind)
}

fn silent(i: &Intel) -> Vec<Vec<String>> {
    let steps: &[Step] = i.installer.as_ref().map_or(&[], |i| &i.silent);
    steps
        .iter()
        .map(|s| {
            std::iter::once(s.program.clone())
                .chain(s.args.iter().cloned())
                .collect()
        })
        .collect()
}

fn needs(i: &Intel) -> Vec<(String, Option<String>)> {
    i.needs
        .iter()
        .map(|n| (n.id.clone(), n.version.clone()))
        .collect()
}

fn nsis_overlay(flags: u32) -> Vec<u8> {
    let mut o = Vec::new();
    o.extend_from_slice(&flags.to_le_bytes());
    o.extend_from_slice(b"\xef\xbe\xad\xdeNullsoftInst");
    o.extend_from_slice(&100u32.to_le_bytes());
    o.extend_from_slice(&200u32.to_le_bytes());
    o.resize(512, 0x5a);
    o
}

#[test]
fn nsis_kind_version_silent_and_uninstaller() {
    let b = pe(Spec {
        extra: b"<description>Nullsoft Install System v3.08</description>",
        overlay: nsis_overlay(0),
        ..spec()
    });
    let i = installer_intel(&b);
    assert_eq!(kind(&i), "nsis");
    let ins = i.installer.as_ref().unwrap();
    assert_eq!(ins.version.as_deref(), Some("3.08"));
    assert_eq!(ins.flavor, None);
    assert!(ins.sure);
    assert_eq!(silent(&i), vec![vec!["{file}", "/S"]]);
    assert!(
        i.needs.is_empty(),
        "an installer's own imports are not needs"
    );

    let u = installer_intel(&pe(Spec {
        overlay: nsis_overlay(1),
        ..spec()
    }));
    let ui = u.installer.as_ref().unwrap();
    assert_eq!(ui.flavor, Some("uninstaller"));
    assert_eq!(ui.version, None);
    // an uninstaller is never run unattended
    assert!(ui.silent.is_empty() && !ui.sure && ui.note.is_some());
    // a first header with unknown flag bits, or off a 512-byte boundary, is not NSIS
    assert_eq!(
        kind(&installer_intel(&pe(Spec {
            overlay: nsis_overlay(0x100),
            ..spec()
        }))),
        ""
    );
    let mut off = vec![0u8; 4];
    off.extend_from_slice(&nsis_overlay(0));
    assert_eq!(
        kind(&installer_intel(&pe(Spec {
            overlay: off,
            ..spec()
        }))),
        ""
    );
    // the marker text alone (a program that mentions NSIS) is not an installer
    let p = installer_intel(&pe(Spec {
        extra: b"NullsoftInst Nullsoft Install System v3.08",
        imports: &["KERNEL32.dll"],
        ..spec()
    }));
    assert_eq!(kind(&p), "");
}

#[test]
fn inno_versions_old_and_new() {
    // the SetupLdr offset table lives in the loader's resources
    let i = installer_intel(&pe(Spec {
        extra: b"\0\0Inno Setup Setup Data (6.3.0)\0",
        sections: vec![(
            b".rsrc",
            b"\0\0rDlPtS\xcd\xe6\xd7\x7b\x0b\x2a\x01\0\0\0".to_vec(),
        )],
        ..spec()
    }));
    assert_eq!(kind(&i), "inno");
    assert_eq!(
        i.installer.as_ref().unwrap().version.as_deref(),
        Some("6.3.0")
    );
    assert_eq!(
        silent(&i),
        vec![vec![
            "{file}",
            "/SP-",
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/NORESTART"
        ]]
    );
    // before 5.1.5: no offset table, the setup data starts right after the loader
    let i = installer_intel(&pe(Spec {
        overlay: b"Inno Setup Setup Data (5.1.2) (u)\0\0\0".to_vec(),
        ..spec()
    }));
    assert_eq!(kind(&i), "inno");
    assert_eq!(i.installer.unwrap().version.as_deref(), Some("5.1.2"));
    // the offset table's magic as data outside the resources (innoextract.exe, a stored
    // payload) is not an Inno loader (LOW-3)
    let i = installer_intel(&pe(Spec {
        extra: b"rDlPtS\xcd\xe6\xd7\x7b\x0b\x2a Inno Setup Setup Data (6.3.0)",
        ..spec()
    }));
    assert_eq!(kind(&i), "");
    // the ID text inside a program is not enough
    let i = installer_intel(&pe(Spec {
        extra: b"Inno Setup Setup Data (6.3.0)",
        ..spec()
    }));
    assert_eq!(kind(&i), "");
}

/// An Inno uninstaller (unins000.exe): a copy of Setup's main program (setup.tmp,
/// built from Setup.e32), never of the SetupLdr loader, so it has no SetupLdr offset table in
/// its resources and no setup data after it; its own data is the messages block appended at the
/// end ("Inno Setup Messages (6.5.0) (u)", issrc Shared.Struct.pas MessagesHdrID). The ID strings
/// Setup.e32 holds as constants are in its code. It is no installer, so never a sure one.
fn inno_uninstaller() -> Vec<u8> {
    pe(Spec {
        extra: b"Inno Setup Setup Data (6.5.0)\0Inno Setup Uninstall Log (b)\0Inno Setup Messages (6.5.0) (u)\0",
        sections: vec![(b".rsrc", b"\0\0\0\0".to_vec())],
        overlay: b"Inno Setup Messages (6.5.0) (u)\0\0\0\0\x87\x3e\x8e\x55".to_vec(),
        ..spec()
    })
}

#[test]
fn an_inno_uninstaller_is_not_a_sure_installer() {
    let i = installer_intel(&inno_uninstaller());
    assert!(
        i.installer
            .as_ref()
            .is_none_or(|x| !x.sure && x.silent.is_empty()),
        "{:?}",
        i.installer
    );
    assert_eq!(kind(&i), "");
}

#[test]
fn wix_burn_from_its_section() {
    let i = installer_intel(&pe(Spec {
        sections: vec![(b".wixburn", vec![0, 0x43, 0xf1, 0, 2, 0, 0, 0])],
        ..spec()
    }));
    assert_eq!(kind(&i), "wix-burn");
    assert_eq!(
        silent(&i),
        vec![vec!["{file}", "/install", "/quiet", "/norestart"]]
    );
}

/// An ISSetupStream (type 3) holding \`files\` (name, size of its data).
fn is_stream(files: &[(&str, usize)]) -> Vec<u8> {
    let mut v = b"ISSetupStream\0".to_vec();
    v.extend_from_slice(&(files.len() as u16).to_le_bytes());
    v.extend_from_slice(&3u32.to_le_bytes());
    v.resize(46, 0);
    for (name, size) in files {
        let n = u16s(name);
        v.extend_from_slice(&(n.len() as u32).to_le_bytes());
        v.extend_from_slice(&6u32.to_le_bytes());
        v.extend_from_slice(&[0, 0]);
        v.extend_from_slice(&(*size as u32).to_le_bytes());
        v.extend_from_slice(&[0; 8]);
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&n);
        v.resize(v.len() + size, 0xa5);
    }
    v
}

#[test]
fn installshield_flavours_from_the_stream_table() {
    let msi = installer_intel(&pe(Spec {
        overlay: is_stream(&[
            ("0x0409.ini", 300),
            ("Setup.ini", 2000),
            ("{3B949B20-D83D-49C4-B8D4-743A554AEFB0}.AceRedist.msi", 5000),
            ("vcredist_x86.exe", 7000),
            ("DYMO Label.msi", 9000),
        ]),
        ..spec()
    }));
    assert_eq!(kind(&msi), "installshield");
    let ins = msi.installer.as_ref().unwrap();
    assert_eq!(ins.flavor, Some("msi"));
    assert!(ins.sure);
    assert_eq!(silent(&msi), vec![vec!["{file}", "/s", "/v/qn"]]);
    assert_eq!(msi.bundled, vec!["AceRedist.msi", "vcredist_x86.exe"]);

    let script = installer_intel(&pe(Spec {
        overlay: is_stream(&[("setup.inx", 100), ("data1.hdr", 100), ("data1.cab", 1000)]),
        ..spec()
    }));
    let ins = script.installer.as_ref().unwrap();
    assert_eq!(ins.flavor, Some("installscript"));
    assert!(
        ins.silent.is_empty(),
        "InstallScript needs a recorded setup.iss: no guess"
    );
    assert!(ins.note.unwrap().contains("setup.iss"));

    let both = installer_intel(&pe(Spec {
        overlay: is_stream(&[("ISScript1150.msi", 100), ("App.msi", 100)]),
        ..spec()
    }));
    let ins = both.installer.as_ref().unwrap();
    assert_eq!(ins.flavor, Some("installscript-msi"));
    assert!(!ins.sure);

    // a table with an absurd entry stops there; an empty one gives a launcher without a flavour
    let mut bad = is_stream(&[("a.msi", 10)]);
    w32(&mut bad, 46, 0xffff_fff0);
    let i = installer_intel(&pe(Spec {
        overlay: bad,
        ..spec()
    }));
    assert_eq!(kind(&i), "installshield");
    assert_eq!(i.installer.as_ref().unwrap().flavor, None);
}

#[test]
fn installshield_entries_past_the_head_are_read_by_position() {
    // the main package's entry sits after 20 MiB of another file's data (DYMO: 87 MB in)
    let b = pe(Spec {
        overlay: is_stream(&[("big.cab", 20 << 20), ("Product.msi", 10)]),
        ..spec()
    });
    let i = installer_intel(&b);
    assert_eq!(i.installer.unwrap().flavor, Some("msi"));
}

/// A cabinet whose file table lists \`names\` (no data blocks).
fn cab(names: &[&str]) -> Vec<u8> {
    let mut v = vec![0u8; 44];
    v[..4].copy_from_slice(b"MSCF");
    w32(&mut v, 16, 44);
    w16(&mut v, 24, 0x0103);
    w16(&mut v, 26, 1);
    w16(&mut v, 28, names.len() as u16);
    for n in names {
        v.extend_from_slice(&[0; 16]);
        v.extend_from_slice(n.as_bytes());
        v.push(0);
    }
    let len = v.len() as u32;
    w32(&mut v, 8, len);
    v
}

#[test]
fn iexpress_directx_and_plain() {
    let dx = installer_intel(&pe(Spec {
        rcdata: vec![
            (
                "CABINET",
                cab(&["DXSETUP.exe", "dsetup.dll", "Jun2010_d3dx9_43_x86.cab"]),
            ),
            ("RUNPROGRAM", b"<None>\0".to_vec()),
        ],
        ..spec()
    }));
    assert_eq!(kind(&dx), "iexpress");
    assert_eq!(
        silent(&dx),
        vec![
            vec!["{file}", "/Q", "/T:{dir}"],
            vec!["{dir}\\DXSETUP.exe", "/silent"]
        ]
    );
    assert_eq!(dx.installer.as_ref().unwrap().runs, None);
    assert_eq!(dx.bundled, vec!["dxsetup.exe"]);

    let vc = installer_intel(&pe(Spec {
        rcdata: vec![
            ("RUNPROGRAM", b"msiexec /i vcredist.msi\0".to_vec()),
            ("CABINET", cab(&["vcredist.msi"])),
        ],
        ..spec()
    }));
    let ins = vc.installer.as_ref().unwrap();
    assert_eq!((ins.kind, ins.sure), ("iexpress", true));
    assert_eq!(ins.runs.as_deref(), Some("msiexec /i vcredist.msi"));
    // MED-3: RUNPROGRAM runs msiexec without /qn, so extract the package and install it quietly
    assert_eq!(
        silent(&vc),
        vec![
            vec!["{file}", "/Q", "/C", "/T:{dir}"],
            vec!["msiexec", "/i", "{dir}\\vcredist.msi", "/qn", "/norestart"]
        ]
    );
    for (run, names) in [
        (&b"msiexec /i other.msi\0"[..], &["vcredist.msi"][..]),
        (b"msiexec /i a.msi\0", &["a.msi", "b.msi"]),
        (
            b"install.exe vcredist.msi\0",
            &["vcredist.msi", "install.exe"],
        ),
        (b"msiexec /i \"a b.msi\"\0", &["a b.msi"]),
    ] {
        let i = installer_intel(&pe(Spec {
            rcdata: vec![("RUNPROGRAM", run.to_vec()), ("CABINET", cab(names))],
            ..spec()
        }));
        let ins = i.installer.as_ref().unwrap();
        assert!(!ins.sure, "{:?}", String::from_utf8_lossy(run));
        assert_eq!(silent(&i), vec![vec!["{file}", "/Q"]]);
    }
    let titled = installer_intel(&pe(Spec {
        rcdata: vec![
            ("RUNPROGRAM", b"msiexec /i vcredist.msi\0".to_vec()),
            ("CABINET", cab(&["vcredist.msi"])),
            (
                "TITLE",
                b"Microsoft Visual C++ 2005 Redistributable\0".to_vec(),
            ),
        ],
        ..spec()
    }));
    assert_eq!(
        titled.installer.unwrap().product.as_deref(),
        Some("Microsoft Visual C++ 2005 Redistributable")
    );

    let other = installer_intel(&pe(Spec {
        rcdata: vec![
            ("RUNPROGRAM", b"setup.exe\0".to_vec()),
            ("CABINET", cab(&["setup.exe"])),
        ],
        ..spec()
    }));
    let ins = other.installer.as_ref().unwrap();
    assert!(!ins.sure && ins.note.is_some());
}

#[test]
fn microsoft_chainer_box_and_sfx() {
    let ch = installer_intel(&pe(Spec {
        sections: vec![(
            b".rsrc",
            cab(&[
                "./Setup.exe",
                "./SetupEngine.dll",
                "./SetupUi.dll",
                "vc_red.msi",
            ]),
        )],
        ..spec()
    }));
    assert_eq!(kind(&ch), "ms-chainer");
    assert_eq!(silent(&ch), vec![vec!["{file}", "/q", "/norestart"]]);
    assert_eq!(ch.bundled, vec!["vc_red.msi"]);

    let sfx = installer_intel(&pe(Spec {
        sections: vec![(
            b".rsrc",
            cab(&[
                "install.exe",
                "install.res.1033.dll",
                "vc_red.msi",
                "vc_red.cab",
            ]),
        )],
        ..spec()
    }));
    assert_eq!(kind(&sfx), "ms-sfx");
    assert_eq!(silent(&sfx), vec![vec!["{file}", "/q"]]);

    let bx = installer_intel(&pe(Spec {
        sections: vec![(b".boxld01", vec![1])],
        ..spec()
    }));
    assert_eq!(kind(&bx), "ms-box");
}

#[test]
fn sevenzip_sfx_names_what_it_runs() {
    let mut o = b";!@Install@!UTF-8!\r\nTitle=\"Game\"\r\n;BeginPrompt=\"x\"\r\nRunProgram=\"Setup_Tmp.exe\"\r\n;!@InstallEnd@!".to_vec();
    o.extend_from_slice(b"7z\xbc\xaf\x27\x1c\0\x04");
    let i = installer_intel(&pe(Spec {
        overlay: o,
        ..spec()
    }));
    let ins = i.installer.as_ref().unwrap();
    assert_eq!(ins.kind, "7z-sfx");
    assert_eq!(ins.runs.as_deref(), Some("Setup_Tmp.exe"));
    assert!(ins.silent.is_empty() && !ins.sure);
    assert!(ins.note.unwrap().contains("not silent"), "{:?}", ins.note);
    let i = installer_intel(&pe(Spec {
        overlay: b"7z\xbc\xaf\x27\x1c\0\x04rest".to_vec(),
        ..spec()
    }));
    assert_eq!(kind(&i), "7z-sfx");
}

#[test]
fn vc_runtime_years_machines_and_delay_imports() {
    let i = installer_intel(&pe(Spec {
        machine: X64,
        imports: &[
            "KERNEL32.dll",
            "MSVCP140.dll",
            "VCRUNTIME140.dll",
            "VCRUNTIME140_1.dll",
            "mfc42.dll",
        ],
        delay: &["MSVCR90.dll", "mfc100u.dll"],
        ..spec()
    }));
    assert_eq!(
        needs(&i),
        vec![
            ("vcredist-x64".into(), Some("2015-2022".into())),
            ("vcredist2008-x64".into(), Some("2008".into())),
            ("vcredist2010-x64".into(), Some("2010".into())),
        ]
    );
    assert_eq!(
        i.needs[0].from,
        vec!["MSVCP140.dll", "VCRUNTIME140.dll", "VCRUNTIME140_1.dll"]
    );
    assert!(i.installer.is_none());

    let a = installer_intel(&pe(Spec {
        machine: ARM64,
        imports: &["vcruntime140.dll"],
        ..spec()
    }));
    assert_eq!(
        needs(&a),
        vec![("vcredist-arm64".into(), Some("2015-2022".into()))]
    );
    let x = installer_intel(&pe(Spec {
        imports: &[
            "msvcr80.dll",
            "MSVCR71.dll",
            "msvcp60.dll",
            "msvcrt.dll",
            "atl110.dll",
        ],
        ..spec()
    }));
    assert_eq!(
        needs(&x).into_iter().map(|n| n.0).collect::<Vec<_>>(),
        vec!["vcredist2005-x86", "vcredist2012-x86"],
        "msvcr70/71 have no redistributable package (LOW-4)"
    );
    let d = installer_intel(&pe(Spec {
        imports: &["MSVCP140D.dll", "ucrtbased.dll", "msvcr100d.dll"],
        ..spec()
    }));
    assert_eq!(
        needs(&d),
        vec![
            ("vc-debug-runtime".into(), Some("2015".into())),
            ("vc-debug-runtime".into(), Some("2010".into()))
        ]
        .into_iter()
        .take(1)
        .collect::<Vec<_>>(),
        "one debug-runtime need, with every DLL that shows it"
    );
    assert_eq!(d.needs[0].from, vec!["MSVCP140D.dll", "msvcr100d.dll"]);
}

#[test]
fn directx_physx_openal() {
    let i = installer_intel(&pe(Spec {
        imports: &[
            "d3d9.dll",
            "d3dx9_43.dll",
            "D3DCOMPILER_43.dll",
            "d3dcompiler_47.dll",
            "XINPUT1_3.dll",
            "xinput1_4.dll",
            "XAudio2_7.dll",
            "PhysXLoader.dll",
            "OpenAL32.dll",
            "d3dx9_99.dll",
        ],
        ..spec()
    }));
    assert_eq!(
        needs(&i).into_iter().map(|n| n.0).collect::<Vec<_>>(),
        vec!["directx-jun2010", "physx-legacy", "openal"]
    );
    assert_eq!(
        i.needs[0].from,
        vec![
            "d3dx9_43.dll",
            "D3DCOMPILER_43.dll",
            "XINPUT1_3.dll",
            "XAudio2_7.dll"
        ],
        "d3dcompiler_47 and xinput1_4 ship with Windows; d3dx9_99 does not exist"
    );
}

/// .NET metadata: the root with \`version\`, then \`text\` (strings and blobs).
fn metadata(version: &str, text: &[u8]) -> Vec<u8> {
    let mut v = b"BSJB".to_vec();
    v.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0, 0]);
    let len = (version.len() + 1).next_multiple_of(4);
    v.extend_from_slice(&(len as u32).to_le_bytes());
    v.extend_from_slice(version.as_bytes());
    v.resize(16 + len, 0);
    v.extend_from_slice(text);
    v
}

#[test]
fn dotnet_framework_core_and_xna() {
    let f48 = installer_intel(&pe(Spec {
        imports: &["mscoree.dll"],
        metadata: Some(metadata(
            "v4.0.30319",
            b"\x01\x00\x1a.NETFramework,Version=v4.8\x01\x00",
        )),
        ..spec()
    }));
    assert_eq!(needs(&f48), vec![("dotnetfx".into(), Some("4.8".into()))]);
    let f2 = installer_intel(&pe(Spec {
        metadata: Some(metadata(
            "v2.0.50727",
            b"System.Windows.Forms\0Microsoft.Xna.Framework\0",
        )),
        ..spec()
    }));
    assert_eq!(
        needs(&f2),
        vec![
            ("dotnetfx".into(), Some("3.5".into())),
            ("xna31".into(), None)
        ]
    );
    let x4 = installer_intel(&pe(Spec {
        metadata: Some(metadata("v4.0.30319", b"Microsoft.Xna.Framework.Game\0")),
        ..spec()
    }));
    assert_eq!(
        needs(&x4),
        vec![
            ("dotnetfx".into(), Some("4.0".into())),
            ("xna40".into(), None)
        ]
    );
    let core = installer_intel(&pe(Spec {
        machine: X64,
        metadata: Some(metadata(
            "v4.0.30319",
            b".NETCoreApp,Version=v8.0\0System.Windows.Forms\0",
        )),
        ..spec()
    }));
    assert_eq!(
        needs(&core),
        vec![("dotnet-desktop-runtime".into(), Some("8.0".into()))]
    );
    // a COR20 header pointing outside the image gives nothing, not a panic
    let mut b = pe(Spec {
        metadata: Some(metadata("v4.0.30319", b"")),
        ..spec()
    });
    let p = b.windows(4).position(|w| w == b"BSJB").unwrap();
    b[p] = b'X';
    assert!(installer_intel(&b).needs.is_empty());
}

#[test]
fn dotnet_apphost_runtimeconfig() {
    let host = |json: &[u8]| {
        let mut extra = b"DOTNET_ROOT\0hostfxr.dll\0".to_vec();
        extra.extend_from_slice(json);
        installer_intel(&pe(Spec {
            machine: X64,
            extra: &extra,
            ..spec()
        }))
    };
    assert_eq!(
        needs(&host(br#"{"runtimeOptions":{"tfm": "net8.0","framework":{"name": "Microsoft.WindowsDesktop.App"}}}"#)),
        vec![("dotnet-desktop-runtime".into(), Some("8.0".into()))]
    );
    assert_eq!(
        needs(&host(br#"{"runtimeOptions":{"tfm":"net10.0"}}"#)),
        vec![("dotnet-runtime".into(), Some("10.0".into()))]
    );
    assert!(
        host(br#"{"runtimeOptions":{"tfm":"net8.0","includedFrameworks":[]}}"#)
            .needs
            .is_empty()
    );
}

pub(crate) fn encode_name(s: &str) -> Vec<u16> {
    let m = |c: u8| -> u16 {
        match c {
            b'0'..=b'9' => u16::from(c - b'0'),
            b'A'..=b'Z' => u16::from(c - b'A') + 10,
            b'a'..=b'z' => u16::from(c - b'a') + 36,
            b'.' => 62,
            _ => 63,
        }
    };
    let (table, rest) = match s.strip_prefix('!') {
        Some(r) => (true, r.as_bytes()),
        None => return s.encode_utf16().collect(),
    };
    let mut out = Vec::new();
    if table {
        out.push(0x4840);
    }
    for pair in rest.chunks(2) {
        out.push(match pair {
            [a, b] => 0x3800 + m(*a) + (m(*b) << 6),
            [a] => 0x4800 + m(*a),
            _ => unreachable!(),
        });
    }
    out
}

/// A Windows Installer package (CFB v3, every stream in the mini stream).
fn msi(props: &[(&str, &str)], summary: &[(u32, &str)], long_refs: bool) -> Vec<u8> {
    // string pool: id 1.. in order of first use
    let mut strs: Vec<String> = Vec::new();
    let id = |s: &str, strs: &mut Vec<String>| -> u32 {
        if let Some(p) = strs.iter().position(|x| x == s) {
            return p as u32 + 1;
        }
        strs.push(s.to_string());
        strs.len() as u32
    };
    let ids: Vec<(u32, u32)> = props
        .iter()
        .map(|(k, v)| (id(k, &mut strs), id(v, &mut strs)))
        .collect();
    let mut pool = (1252u32 | if long_refs { 0x8000_0000 } else { 0 })
        .to_le_bytes()
        .to_vec();
    let mut sdata = Vec::new();
    for s in &strs {
        pool.extend_from_slice(&(s.len() as u16).to_le_bytes());
        pool.extend_from_slice(&1u16.to_le_bytes());
        sdata.extend_from_slice(s.as_bytes());
    }
    let rs = if long_refs { 3 } else { 2 };
    let mut table = Vec::new();
    for col in 0..2 {
        for &(k, v) in &ids {
            let x = if col == 0 { k } else { v };
            table.extend_from_slice(&x.to_le_bytes()[..rs]);
        }
    }
    let mut si = vec![0u8; 48];
    w16(&mut si, 0, 0xfffe);
    w32(&mut si, 24, 1);
    w32(&mut si, 44, 48);
    // FMTID_SummaryInformation
    si[28..44].copy_from_slice(&[
        0xe0, 0x85, 0x9f, 0xf2, 0xf9, 0x4f, 0x68, 0x10, 0xab, 0x91, 0x08, 0x00, 0x2b, 0x27, 0xb3,
        0xd9,
    ]);
    let mut sec = vec![0u8; 8 + 8 * summary.len()];
    w32(&mut sec, 4, summary.len() as u32);
    for (i, (pid, val)) in summary.iter().enumerate() {
        let off = sec.len() as u32;
        w32(&mut sec, 8 + 8 * i, *pid);
        w32(&mut sec, 12 + 8 * i, off);
        sec.extend_from_slice(&30u32.to_le_bytes());
        sec.extend_from_slice(&(val.len() as u32 + 1).to_le_bytes());
        sec.extend_from_slice(val.as_bytes());
        sec.push(0);
        sec.resize(sec.len().next_multiple_of(4), 0);
    }
    let n = sec.len() as u32;
    w32(&mut sec, 0, n);
    si.extend_from_slice(&sec);
    let streams: Vec<(String, Vec<u8>)> = vec![
        ("\u{5}SummaryInformation".into(), si),
        ("!_StringPool".into(), pool),
        ("!_StringData".into(), sdata),
        ("!Property".into(), table),
    ];
    // mini stream and mini FAT
    let mut mini = Vec::new();
    let mut minifat: Vec<u32> = Vec::new();
    let mut starts = Vec::new();
    for (_, s) in &streams {
        let first = (mini.len() / 64) as u32;
        let n = s.len().div_ceil(64).max(1);
        starts.push(first);
        for k in 0..n {
            minifat.push(if k + 1 == n {
                0xffff_fffe
            } else {
                first + k as u32 + 1
            });
        }
        mini.extend_from_slice(s);
        mini.resize(
            mini.len()
                .next_multiple_of(64)
                .max((first as usize + n) * 64),
            0,
        );
    }
    let mini_secs = mini.len().div_ceil(512);
    mini.resize(mini_secs * 512, 0);
    // sectors: 0 FAT, 1-2 directory, 3 mini FAT, 4.. mini stream
    let mut fat = vec![0xffff_fffdu32, 2, 0xffff_fffe, 0xffff_fffe];
    for k in 0..mini_secs {
        fat.push(if k + 1 == mini_secs {
            0xffff_fffe
        } else {
            5 + k as u32
        });
    }
    fat.resize(128, 0xffff_ffff);
    let mut dirs = vec![0u8; 1024];
    let entry = |i: usize, name: &[u16], kind: u8, start: u32, size: u32, dirs: &mut Vec<u8>| {
        let e = i * 128;
        for (k, c) in name.iter().enumerate() {
            w16(dirs, e + 2 * k, *c);
        }
        w16(dirs, e + 0x40, ((name.len() + 1) * 2) as u16);
        dirs[e + 0x42] = kind;
        w32(dirs, e + 0x44, 0xffff_ffff);
        w32(dirs, e + 0x48, 0xffff_ffff);
        w32(dirs, e + 0x4c, if kind == 5 { 1 } else { 0xffff_ffff });
        w32(dirs, e + 0x74, start);
        w32(dirs, e + 0x78, size);
    };
    entry(
        0,
        &u16s("Root Entry")
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect::<Vec<_>>(),
        5,
        4,
        mini.len() as u32,
        &mut dirs,
    );
    for (i, (name, s)) in streams.iter().enumerate() {
        entry(
            i + 1,
            &encode_name(name),
            2,
            starts[i],
            s.len() as u32,
            &mut dirs,
        );
    }
    let mut h = vec![0u8; 512];
    h[..8].copy_from_slice(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1");
    w16(&mut h, 0x18, 0x3e);
    w16(&mut h, 0x1a, 3);
    w16(&mut h, 0x1c, 0xfffe);
    w16(&mut h, 0x1e, 9);
    w16(&mut h, 0x20, 6);
    w32(&mut h, 0x2c, 1);
    w32(&mut h, 0x30, 1);
    w32(&mut h, 0x38, 4096);
    w32(&mut h, 0x3c, 3);
    w32(&mut h, 0x40, 1);
    w32(&mut h, 0x44, 0xffff_fffe);
    for i in 0..109 {
        w32(&mut h, 0x4c + 4 * i, if i == 0 { 0 } else { 0xffff_ffff });
    }
    // the root's children as a tree: each stream the right sibling of the one before
    for i in 1..streams.len() {
        w32(&mut dirs, i * 128 + 0x48, i as u32 + 1);
    }
    let mut v = h;
    dirs[0x50..0x60].copy_from_slice(&crate::msi::MSI_CLSID);
    v.extend(fat.iter().flat_map(|x| x.to_le_bytes()));
    v.extend_from_slice(&dirs);
    let mut mf: Vec<u8> = minifat.iter().flat_map(|x| x.to_le_bytes()).collect();
    mf.resize(512, 0xff);
    v.extend_from_slice(&mf);
    v.extend_from_slice(&mini);
    v
}

fn inkscape_msi(long_refs: bool) -> Vec<u8> {
    msi(
        &[
            ("UpgradeCode", "{00000000-0000-0000-0000-000000000000}"),
            ("ProductName", "Inkscape"),
            ("ProductVersion", "1.4.2"),
            ("Manufacturer", "Inkscape Project"),
            ("ALLUSERS", "1"),
        ],
        &[
            (3, "Inkscape"),
            (4, "Inkscape"),
            (7, "x64;1033"),
            (18, "WiX Toolset (4.0.4.0)"),
        ],
        long_refs,
    )
}

#[test]
fn msi_summary_and_property_table() {
    for long_refs in [false, true] {
        let i = installer_intel(&inkscape_msi(long_refs));
        let ins = i.installer.expect("msi");
        assert_eq!(ins.kind, "msi");
        assert_eq!(ins.version.as_deref(), Some("WiX Toolset (4.0.4.0)"));
        assert_eq!(ins.product.as_deref(), Some("Inkscape"));
        assert_eq!(ins.product_version.as_deref(), Some("1.4.2"));
        assert_eq!(ins.manufacturer.as_deref(), Some("Inkscape Project"));
        assert_eq!(ins.platform.as_deref(), Some("x64"));
        assert!(ins.sure);
        assert_eq!(
            ins.silent,
            vec![Step {
                program: "msiexec".into(),
                args: ["/i", "{file}", "/qn", "/norestart"]
                    .map(String::from)
                    .to_vec(),
            }]
        );
    }
    // only the summary: the product name falls back to its subject
    let i = installer_intel(&msi(&[], &[(3, "Tool"), (7, "Intel;1033")], false));
    let ins = i.installer.unwrap();
    assert_eq!(
        (ins.product.as_deref(), ins.platform.as_deref()),
        (Some("Tool"), Some("x86"))
    );
}

#[test]
fn msi_stream_name_decoding() {
    for n in ["!_StringPool", "!Property", "!_Columns", "!a"] {
        assert_eq!(crate::msi::decode_name(&encode_name(n)).as_deref(), Some(n));
    }
}

#[test]
fn msi_loops_and_lies_end_cleanly() {
    let good = inkscape_msi(false);
    // the directory's chain points at itself: read once, no loop
    let mut b = good.clone();
    w32(&mut b, 512 + 4 * 2, 2);
    let _ = installer_intel(&b);
    // every FAT entry pointing at sector 4 (a cycle through the mini stream)
    let mut b = good.clone();
    for i in 4..20 {
        w32(&mut b, 512 + 4 * i, 4);
    }
    let _ = installer_intel(&b);
    // absurd counts and sizes
    let mut b = good.clone();
    w32(&mut b, 0x2c, u32::MAX);
    w32(&mut b, 0x40, u32::MAX);
    w32(&mut b, 0x48, u32::MAX);
    let i = installer_intel(&b);
    assert_eq!(kind(&i), "msi", "still an MSI, with less detail");
    let mut b = good;
    for e in 0..5 {
        w32(&mut b, 1024 + e * 128 + 0x78, u32::MAX);
    }
    let _ = installer_intel(&b);
    // a bare signature
    let i = installer_intel(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1");
    assert_eq!(kind(&i), "msi");
    assert!(
        !i.installer.as_ref().unwrap().sure,
        "unreadable: never sure (MED-1)"
    );
    assert_eq!(
        i.installer.unwrap().note.map(|n| &n[..27]),
        Some("package tables not readable")
    );
}

/// Every fixture above, cut at many lengths and with bytes flipped: never a panic.
#[test]
fn truncated_and_corrupted_inputs_never_panic() {
    let mut all = [
        pe(Spec {
            extra: b"Nullsoft Install System v3.08",
            overlay: nsis_overlay(0),
            ..spec()
        }),
        pe(Spec {
            overlay: is_stream(&[("a.msi", 100), ("setup.inx", 50)]),
            ..spec()
        }),
        pe(Spec {
            rcdata: vec![
                ("CABINET", cab(&["DXSETUP.exe"])),
                ("RUNPROGRAM", b"x\0".to_vec()),
            ],
            ..spec()
        }),
        pe(Spec {
            sections: vec![(b".rsrc", cab(&["install.exe", "a.msi"]))],
            ..spec()
        }),
        pe(Spec {
            machine: X64,
            imports: &["msvcp140.dll", "d3dx9_43.dll"],
            delay: &["openal32.dll"],
            metadata: Some(metadata(
                "v4.0.30319",
                b".NETFramework,Version=v4.8 Microsoft.Xna.Framework",
            )),
            ..spec()
        }),
        inkscape_msi(false),
    ];
    let mut x: u32 = 0x1234_5678;
    for f in all.iter_mut() {
        let len = f.len();
        let step = (len / 300).max(1);
        for n in (0..len).step_by(step) {
            let _ = installer_intel(&f[..n]);
        }
        for _ in 0..300 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let p = x as usize % len;
            let old = f[p];
            f[p] = (x >> 8) as u8;
            let _ = installer_intel(f);
            f[p] = old;
        }
    }
}

#[cfg(unix)]
#[test]
fn file_entry_point_matches_bytes_and_refuses_links() {
    let dir = std::env::temp_dir().join(format!("vmmate-compatdb-intel-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let b = pe(Spec {
        overlay: is_stream(&[("big.cab", 20 << 20), ("App.msi", 10)]),
        ..spec()
    });
    let p = dir.join("setup.exe");
    std::fs::write(&p, &b).unwrap();
    assert_eq!(
        crate::installer_intel_file(&p).unwrap(),
        installer_intel(&b)
    );
    let m = dir.join("pkg.msi");
    std::fs::write(&m, inkscape_msi(true)).unwrap();
    assert_eq!(
        crate::installer_intel_file(&m).unwrap(),
        installer_intel(&inkscape_msi(true))
    );
    let l = dir.join("link.exe");
    std::os::unix::fs::symlink(&p, &l).unwrap();
    assert!(crate::installer_intel_file(&l).is_err());
    assert!(crate::installer_intel_file(&dir).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_switch_is_named_and_off_by_default() {
    assert_eq!(crate::intel::SWITCH, "VMMATE_INSTALLER_INTEL");
    if std::env::var_os(crate::intel::SWITCH).is_none() {
        assert!(!crate::intel::enabled());
    }
}

/// The vendor corpus (data/installer-corpus.json), when \`VMMATE_INSTALLER_CORPUS\` names a
/// directory scripts/installer-corpus.py filled; each absent file is a SKIP.
#[cfg(unix)]
#[test]
fn installer_corpus() {
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../data/installer-corpus.json")).unwrap();
    let files = manifest["files"].as_array().unwrap();
    let with_expect = files.iter().filter(|f| f.get("expect").is_some()).count();
    let Some(dir) = std::env::var_os("VMMATE_INSTALLER_CORPUS") else {
        println!("installer corpus: 0 checked, {with_expect} SKIP (VMMATE_INSTALLER_CORPUS unset)");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let (mut checked, mut skipped) = (0, 0);
    let mut failures = Vec::new();
    for f in files {
        let Some(exp) = f.get("expect") else { continue };
        let name = f["file"].as_str().unwrap();
        let path = dir.join(name);
        let Ok(bytes) = std::fs::read(&path) else {
            println!("SKIP {name}");
            skipped += 1;
            continue;
        };
        let mut h = vmmate_crypto::hash::Hasher::new(vmmate_crypto::hash::Alg::Sha256);
        h.update(&bytes);
        let hex: String = h.finish()[..32]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hex, f["sha256"].as_str().unwrap(), "{name}: pin");
        drop(bytes);
        let got = crate::installer_intel_file(&path).unwrap();
        let ins = got.installer.as_ref();
        let mut bad = |what: &str, want: &serde_json::Value, have: serde_json::Value| {
            if *want != have {
                failures.push(format!("{name}: {what}: want {want}, got {have}"));
            }
        };
        let s = |o: Option<&str>| o.map_or(serde_json::Value::Null, |s| s.into());
        let so = |o: &Option<String>| s(o.as_deref());
        if let Some(w) = exp.get("kind") {
            bad("kind", w, s(ins.map(|i| i.kind)));
        }
        for (k, v) in [
            ("version", ins.and_then(|i| i.version.clone())),
            ("product", ins.and_then(|i| i.product.clone())),
            (
                "product_version",
                ins.and_then(|i| i.product_version.clone()),
            ),
            ("platform", ins.and_then(|i| i.platform.clone())),
            ("runs", ins.and_then(|i| i.runs.clone())),
        ] {
            if let Some(w) = exp.get(k) {
                bad(k, w, so(&v));
            }
        }
        if let Some(w) = exp.get("flavor") {
            bad("flavor", w, s(ins.and_then(|i| i.flavor)));
        }
        if let Some(w) = exp.get("silent") {
            bad("silent", w, serde_json::json!(silent(&got)));
        }
        if let Some(w) = exp.get("needs") {
            bad("needs", w, serde_json::json!(needs(&got)));
        }
        if let Some(w) = exp.get("bundled").and_then(|b| b.as_array()) {
            for b in w {
                if !got.bundled.iter().any(|g| Some(g.as_str()) == b.as_str()) {
                    failures.push(format!("{name}: bundled lacks {b} ({:?})", got.bundled));
                }
            }
        }
        checked += 1;
    }
    println!("installer corpus: {checked} checked, {skipped} SKIP");
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn names_from_the_file_are_made_safe_to_show() {
    let i = installer_intel(&pe(Spec {
        overlay: is_stream(&[("vcredist\u{202e}exe.x86\u{7}.exe", 10), ("A.msi", 10)]),
        ..spec()
    }));
    assert_eq!(i.bundled, vec!["vcredistexe.x86.exe"]);
}

/// An OLE file that is not an installer package (a Word or Outlook
/// file, a patch, a transform) never gets msiexec; a package without the class is a guess.
#[test]
fn only_an_msi_class_is_an_installer_package() {
    let good = inkscape_msi(false);
    let root_clsid = 1024 + 0x50;
    assert!(installer_intel(&good).installer.unwrap().sure);
    for clsid in [
        // Word document {00020906-0000-0000-C000-000000000046}
        [
            0x06, 0x09, 0x02, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46,
        ],
        // patch .msp {000C1086-...}, transform .mst {000C1082-...}
        [
            0x86, 0x10, 0x0c, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46,
        ],
        [
            0x82, 0x10, 0x0c, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46,
        ],
    ] {
        let mut b = good.clone();
        b[root_clsid..root_clsid + 16].copy_from_slice(&clsid);
        assert_eq!(installer_intel(&b), Intel::default());
    }
    let mut b = good.clone();
    b[root_clsid..root_clsid + 16].fill(0);
    let ins = installer_intel(&b).installer.unwrap();
    assert_eq!((ins.kind, ins.sure), ("msi", false));
    assert_eq!(ins.product_version.as_deref(), Some("1.4.2"));
    // no class and no product version: an ordinary compound document
    let mut b = msi(&[], &[(3, "Letter")], false);
    b[root_clsid..root_clsid + 16].fill(0);
    assert_eq!(installer_intel(&b), Intel::default());
}

/// MED-4: a framework-dependent apphost keeps its runtimeconfig beside it; without one in the
/// file there is no need to report (the controller reads the sibling file).
#[test]
fn apphost_without_runtimeconfig_reports_nothing() {
    let i = installer_intel(&pe(Spec {
        machine: X64,
        extra: b"DOTNET_ROOT\0hostfxr.dll\0You must install .NET\0",
        ..spec()
    }));
    assert!(i.needs.is_empty() && i.installer.is_none());
}

/// LOW-4: the Windows 8 SDK's d3dcompiler/d3dcsx 44-46 are app-local, not DirectX June 2010.
#[test]
fn sdk_compilers_are_not_the_directx_redist() {
    let i = installer_intel(&pe(Spec {
        imports: &["d3dcompiler_46.dll", "D3DCSX_44.dll", "msvcr71.dll"],
        ..spec()
    }));
    assert!(i.needs.is_empty(), "{:?}", i.needs);
}

/// LOW-6: a reproducible synthetic seed set for the installer_intel fuzz target, written when
/// VMMATE_WRITE_FUZZ_SEEDS names a directory (fuzz/seeds/installer_intel is the committed copy).
#[test]
fn write_fuzz_seeds() {
    let Some(dir) = std::env::var_os("VMMATE_WRITE_FUZZ_SEEDS") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let seeds: Vec<(&str, Vec<u8>)> = vec![
        ("nsis", pe(Spec { extra: b"Nullsoft Install System v3.08", overlay: nsis_overlay(0), ..spec() })),
        ("inno", pe(Spec {
            extra: b"Inno Setup Setup Data (6.3.0)\0",
            sections: vec![(b".rsrc", b"rDlPtS\xcd\xe6\xd7\x7b\x0b\x2a".to_vec())],
            ..spec()
        })),
        ("inno-old", pe(Spec { overlay: b"Inno Setup Setup Data (5.1.2) (u)\0".to_vec(), ..spec() })),
        ("inno-unins", inno_uninstaller()),
        ("burn", pe(Spec { sections: vec![(b".wixburn", vec![0, 0x43, 0xf1, 0])], ..spec() })),
        ("installshield", pe(Spec { overlay: is_stream(&[("a.msi", 64), ("setup.inx", 64), ("ISScript.msi", 8)]), ..spec() })),
        ("iexpress", pe(Spec {
            rcdata: vec![
                ("CABINET", cab(&["vcredist.msi", "DXSETUP.exe"])),
                ("RUNPROGRAM", b"msiexec /i vcredist.msi\0".to_vec()),
                ("TITLE", b"t\0".to_vec()),
            ],
            ..spec()
        })),
        ("chainer", pe(Spec { sections: vec![(b".rsrc", cab(&["SetupEngine.dll", "SetupUi.dll", "install.exe", "a.msi"]))], ..spec() })),
        ("sfx7z", pe(Spec { overlay: b";!@Install@!UTF-8!\r\nRunProgram=\"a.exe\"\r\n;!@InstallEnd@!7z\xbc\xaf\x27\x1c".to_vec(), ..spec() })),
        ("program", pe(Spec {
            machine: X64,
            imports: &["msvcp140.dll", "d3dx9_43.dll", "physxloader.dll"],
            delay: &["openal32.dll", "msvcr90.dll"],
            metadata: Some(metadata("v4.0.30319", b".NETFramework,Version=v4.8 Microsoft.Xna.Framework")),
            ..spec()
        })),
        ("apphost", pe(Spec { machine: X64, extra: br#"DOTNET_ROOT hostfxr {"tfm": "net8.0"}"#, ..spec() })),
        ("msi", inkscape_msi(false)),
        ("msi-long-refs", inkscape_msi(true)),
    ];
    for (n, b) in seeds {
        std::fs::write(dir.join(n), b).unwrap();
    }
}

/// runtimes-auto: the controller maps a missing DLL to its redistributable through this one list.
#[test]
fn redist_for_dll_families() {
    use crate::redist_for_dll;
    for d in [
        "d3dx9_24",
        "D3DX9_43.dll",
        "d3dx10",
        "d3dx10_33.dll",
        "d3dx10_43",
        "d3dx11_42",
        "d3dx11_43",
        "d3dcompiler_33",
        "d3dcompiler_43.dll",
        "d3dcsx_42",
        "xinput1_1",
        "xinput1_2",
        "XInput1_3.DLL",
        "xaudio2_0",
        "xaudio2_7",
        "x3daudio1_0",
        "x3daudio1_7",
        "xapofx1_5",
        "xactengine2_0",
        "xactengine2_10",
        "xactengine3_7",
    ] {
        assert_eq!(redist_for_dll(d), Some("directx-jun2010"), "{d}");
    }
    for d in [
        "PhysXLoader.dll",
        "physxloader64",
        "PhysXCore",
        "physxcooking64.dll",
    ] {
        assert_eq!(redist_for_dll(d), Some("physx-legacy"), "{d}");
    }
    assert_eq!(redist_for_dll("OpenAL32.dll"), Some("openal"));
    for d in [
        "d3dx9_23",
        "d3dx9_44",
        "d3dx10_32",
        "d3dx11_41",
        "d3dcompiler_44",
        "d3dcompiler_46",
        "d3dcompiler_47",
        "d3dcsx_44",
        "xinput1_4",
        "xinput9_1_0",
        "xaudio2_8",
        "xaudio2_9",
        "x3daudio1_8",
        "xactengine2_11",
        "xactengine3_8",
        "xactengine",
        "d3d9",
        "openal",
        "soft_oal",
        "physx3_x86",
        "msvcr71",
        "",
        ".dll",
        "d3dx9_",
        "d3dx9_4x",
    ] {
        assert_eq!(redist_for_dll(d), None, "{d}");
    }
}

/// The program needs keep their ids through the shared list (XACT imports included).
#[test]
fn program_needs_through_redist_for_dll() {
    let i = installer_intel(&pe(Spec {
        imports: &["xactengine3_7.dll", "PhysXLoader.dll"],
        delay: &["OpenAL32.dll"],
        ..spec()
    }));
    let ids: Vec<String> = needs(&i).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, ["directx-jun2010", "physx-legacy", "openal"]);
}
