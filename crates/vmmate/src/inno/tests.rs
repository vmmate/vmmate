use super::*;

/// A setup-0 block: ID, then an uncompressed header block (32-bit or 64-bit stored size) whose
/// strings are `strings`.
fn setup0(version: &str, strings: &[&str], size64: bool) -> Vec<u8> {
    let mut id = format!("Inno Setup Setup Data ({version})").into_bytes();
    id.resize(64, 0);
    let mut header = Vec::new();
    for s in strings {
        let w: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        header.extend_from_slice(&(w.len() as u32).to_le_bytes());
        header.extend_from_slice(&w);
    }
    header.extend_from_slice(&[0u8; 64]);
    let mut data = Vec::new();
    for chunk in header.chunks(4096) {
        data.extend_from_slice(&crc32(chunk).to_le_bytes());
        data.extend_from_slice(chunk);
    }
    let mut hdr = Vec::new();
    if size64 {
        hdr.extend_from_slice(&(data.len() as u64).to_le_bytes());
    } else {
        hdr.extend_from_slice(&(data.len() as u32).to_le_bytes());
    }
    hdr.push(0); // stored, not compressed
    let mut out = id;
    out.extend_from_slice(&crc32(&hdr).to_le_bytes());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&data);
    out
}

fn strings_with(allowed: &str, in64: &str) -> Vec<String> {
    let mut v: Vec<String> = (0..32).map(|i| format!("s{i}")).collect();
    v[0] = "App".into();
    v[30] = allowed.into();
    v[31] = in64.into();
    v
}

fn probe_with(version: &str, allowed: &str, in64: &str, size64: bool) -> Probe {
    let s = strings_with(allowed, in64);
    let refs: Vec<&str> = s.iter().map(String::as_str).collect();
    probe_setup0(&setup0(version, &refs, size64)).expect("probe")
}

#[test]
fn x64_only_installers_get_an_x64_host() {
    // VS Code 1.143 (6.4.0.1): x64 / x64; Pinta 3.1.2 (6.7.0): x64os / x64os
    let p = probe_with("6.4.0.1", "x64", "x64", false);
    assert_eq!((p.version, p.host), ((6, 4, 0), Host::X64));
    assert_eq!(p.allowed.as_deref(), Some("x64"));
    assert_eq!(probe_with("6.7.0", "x64os", "x64os", true).host, Host::X64);
}

#[test]
fn installers_that_admit_arm64_stay_native() {
    // TreeSize 4.8.1, Tux Paint, Notepad3, GIMP 3.2 (7.0.0.3), a 32-bit app (empty rules)
    for (a, b) in [
        ("x64compatible arm64", "x64compatible arm64"),
        ("x64compatible arm64", "x64compatible"),
        ("x64compatible", "x64compatible"),
        ("x64compatible", "x64os arm64"),
        ("", ""),
    ] {
        assert_eq!(
            probe_with("6.4.3", a, b, false).host,
            Host::Native,
            "{a} / {b}"
        );
    }
    assert_eq!(
        probe_with("7.0.0.3", "x64compatible", "x64os arm64", true).host,
        Host::Native
    );
}

#[test]
fn x64_only_64bit_mode_gets_an_x64_host() {
    // admitted everywhere, but 64-bit mode only on an x64 host: x64 files would land in 32-bit mode
    let p = probe_with("6.4.3", "x64compatible", "x64os", false);
    assert_eq!(p.host, Host::X64);
    assert!(p.why.contains("64BitMode"));
}

#[test]
fn before_6_3_the_exact_architecture_counts() {
    // Stellarium 26.3 (6.1.0), Greenshot (6.1.0), PeaZip (5.5.7): binary rule sets, x64 host
    let s = strings_with("", "");
    let refs: Vec<&str> = s.iter().map(String::as_str).collect();
    for v in ["6.1.0) (u", "5.5.7) (u", "6.0.0) (u"] {
        let p = probe_setup0(&setup0(v, &refs, false)).expect(v);
        assert_eq!(p.host, Host::X64, "{v}");
        assert_eq!(p.allowed, None);
    }
}

#[test]
fn damaged_or_foreign_data_is_none() {
    let s = strings_with("x64", "x64");
    let refs: Vec<&str> = s.iter().map(String::as_str).collect();
    let mut b = setup0("6.4.3", &refs, false);
    let n = b.len();
    b[n - 100] ^= 1; // a chunk CRC fails
    assert_eq!(probe_setup0(&b), None);
    assert_eq!(probe_setup0(b"not inno"), None);
    // an unknown identifier: not an architecture expression (no probe: the native answer)
    let unk = strings_with("x64 or riscv", "");
    let r: Vec<&str> = unk.iter().map(String::as_str).collect();
    assert_eq!(probe_setup0(&setup0("6.4.3", &r, false)), None);
}

#[test]
fn encryption_header_of_6_5_is_skipped() {
    // 6.5+: CRC + 49 bytes before the block header
    let s = strings_with("x64", "x64");
    let refs: Vec<&str> = s.iter().map(String::as_str).collect();
    let plain = setup0("6.5.0", &refs, false);
    let mut b = plain[..64].to_vec();
    let enc = [0u8; 49];
    b.extend_from_slice(&crc32(&enc).to_le_bytes());
    b.extend_from_slice(&enc);
    b.extend_from_slice(&plain[64..]);
    assert_eq!(probe_setup0(&b).expect("probe").host, Host::X64);
}

#[test]
fn expressions() {
    use Host::*;
    for (e, native, x64) in [
        ("x64", false, true),
        ("x64os", false, true),
        ("x64compatible", true, true),
        ("arm64", true, false),
        ("x64compatible and not arm64", false, true),
        ("x64 or arm64", true, true),
        ("x64os arm64", true, true),
        ("(x86compatible) and not (x64os or arm64)", false, false),
        ("not x64", true, false),
        ("win64", true, true),
        ("", true, true),
    ] {
        assert_eq!(eval(e, Native), Some(native), "{e} native");
        assert_eq!(eval(e, X64), Some(x64), "{e} x64");
    }
    for bad in ["x64 and", "(x64", "x64)", "itanium", "x64; rm"] {
        assert_eq!(eval(bad, Native), None, "{bad}");
    }
}

#[test]
fn offset_table_versions() {
    let mut t = TABLE_MAGIC.to_vec();
    t.extend_from_slice(&1u32.to_le_bytes());
    for v in [100u32, 200, 300, 400, 0x1234, 0, 0] {
        t.extend_from_slice(&v.to_le_bytes());
    }
    assert_eq!(setup0_offset(&t), Some(0x1234));

    // version 2 table (64-bit offsets, Inno Setup 6.5+): TotalSize, OffsetEXE (u64),
    // UncompressedSizeEXE, CRCEXE (u32), Offset0, Offset1 (u64), padding and TableCRC (u32)
    let mut t2 = TABLE_MAGIC.to_vec();
    t2.extend_from_slice(&2u32.to_le_bytes());
    t2.extend_from_slice(&0x0000_0002_0000_1000u64.to_le_bytes());
    t2.extend_from_slice(&0x0000_0000_0001_0000u64.to_le_bytes());
    t2.extend_from_slice(&0x0002_0000u32.to_le_bytes());
    t2.extend_from_slice(&0x1234_5678u32.to_le_bytes());
    let off0 = 0x0000_0001_0004_5678u64;
    t2.extend_from_slice(&off0.to_le_bytes());
    t2.extend_from_slice(&0x0000_0001_8000_9abcu64.to_le_bytes());
    for v in [0x0000_0003u32, 0x9abc_def0] {
        t2.extend_from_slice(&v.to_le_bytes());
    }
    assert_eq!(setup0_offset(&t2), Some(off0));
}

/// The pinned compat-v1 installers, when this Mac has them in the scripts' cache (skipped
/// elsewhere): the real formats (LZMA headers, 6.4 to 7.0, the 6.5+ encryption header).
#[test]
fn pinned_installers_when_cached() {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let dl = Path::new(&home).join("Library/Caches/vmmate-scripts/dl");
    for (sha, name, host, allowed) in [
        (
            "7cb4c13a1b20c8bba749604a28198585fc45c64a01e5c819c300a42079696519",
            "VSCodeUserSetup-x64-1.143.1.exe",
            Host::X64,
            Some("x64"),
        ),
        (
            "6c5c9252716a0a6860a25b3184a171045e8d4fca7b15ff3beb635bbe48bb16f6",
            "Pinta-x86_64.exe",
            Host::X64,
            Some("x64os"),
        ),
        (
            "d800f1765539194a088cd06b2b8a73c40c4a1001425f2a892f495a53db9da2de",
            "TreeSizeFreeSetup.exe",
            Host::Native,
            Some("x64compatible arm64"),
        ),
        (
            "06d0444e02bca3ad9703e08a641270576c1df581088eb3e7549870887e039cd8",
            "stellarium-26.3-qt6-win64.exe",
            Host::X64,
            Some("x64"),
        ),
        (
            "5d6ec298fb30c010351c100d85dec0fa6f2188833f2bc8edf594d785d9aa478a",
            "Greenshot-INSTALLER-1.3.328-RELEASE.exe",
            Host::X64,
            Some(""),
        ),
    ] {
        let p = dl.join(sha).join(name);
        if !p.is_file() {
            continue;
        }
        let got = probe(&p).unwrap_or_else(|| panic!("{name}: no probe"));
        assert_eq!(
            (got.host, got.allowed.as_deref()),
            (host, allowed),
            "{name}"
        );
    }
}

/// Review finding (inst-v1b): a crafted expression must not recurse without bound.
#[test]
fn deep_or_long_expressions_are_refused() {
    let parens = "(".repeat(200_000);
    assert_eq!(eval(&parens, Host::Native), None);
    let nots = format!("{}x64", "not ".repeat(100_000));
    assert_eq!(eval(&nots, Host::Native), None);
    let long = "x64 ".repeat(MAX_TOKENS + 1);
    assert_eq!(eval(&long, Host::Native), None);
    // within the limits still evaluated
    let ok = format!(
        "{}x64{}",
        "(".repeat(MAX_DEPTH - 1),
        ")".repeat(MAX_DEPTH - 1)
    );
    assert_eq!(eval(&ok, Host::X64), Some(true));
    assert_eq!(
        eval(&format!("{}x64", "not ".repeat(MAX_DEPTH)), Host::X64),
        Some(true)
    );
    assert_eq!(
        eval(&format!("{}x64", "not ".repeat(MAX_DEPTH + 1)), Host::X64),
        None
    );
    // a header rule that deep: no probe (the native answer), no stack overflow
    let deep = strings_with(&"(".repeat(200_000), "");
    let r: Vec<&str> = deep.iter().map(String::as_str).collect();
    assert_eq!(probe_setup0(&setup0("6.4.3", &r, false)), None);
}

/// Review finding (inst-v1b): the guest's file is opened without following links below the
/// environment's drive_c, and only a regular file is read (a FIFO would block the controller).
#[test]
fn probe_under_refuses_links_and_fifos() {
    let td = std::env::temp_dir().join(format!("vmm-inno-{}", crate::env::new_id()));
    let root = td.join("drive_c");
    std::fs::create_dir_all(root.join("dl")).unwrap();
    // a host file the link points at: a whole (minimal) x64-only Inno installer
    let st = strings_with("x64", "x64");
    let refs: Vec<&str> = st.iter().map(String::as_str).collect();
    let mut exe = b"MZ\0\0.itext\0".to_vec();
    exe.extend_from_slice(TABLE_MAGIC);
    exe.extend_from_slice(&1u32.to_le_bytes());
    exe.extend_from_slice(&[0u8; 16]);
    let off0 = (exe.len() + 8) as u32;
    exe.extend_from_slice(&off0.to_le_bytes());
    exe.extend_from_slice(&[0u8; 4]);
    exe.extend_from_slice(&setup0("6.4.3", &refs, false));
    let host_file = td.join("host.exe");
    std::fs::write(&host_file, &exe).unwrap();
    assert_eq!(probe(&host_file).expect("whole file").host, Host::X64);
    std::fs::write(root.join("dl/real.exe"), &exe).unwrap();
    assert_eq!(
        probe_under(&root, Path::new("dl/real.exe")).map(|p| p.host),
        Some(Host::X64)
    );
    std::os::unix::fs::symlink(&host_file, root.join("dl/link.exe")).unwrap();
    std::os::unix::fs::symlink(&td, root.join("out")).unwrap();
    let fifo = root.join("dl/fifo.exe");
    let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: c is NUL-terminated
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let t = std::time::Instant::now();
    assert_eq!(probe_under(&root, Path::new("dl/fifo.exe")), None);
    assert_eq!(probe(&fifo), None);
    assert!(t.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(probe_under(&root, Path::new("dl/link.exe")), None);
    assert_eq!(probe_under(&root, Path::new("out/host.exe")), None);
    assert_eq!(probe_under(&root, Path::new("../host.exe")), None);
    assert_eq!(probe(&root.join("dl/link.exe")), None);
    // a regular file under the root is read (not Inno: None, but through probe_file)
    std::fs::write(root.join("dl/plain.exe"), b"MZ").unwrap();
    assert_eq!(probe_under(&root, Path::new("dl/plain.exe")), None);
    std::fs::remove_dir_all(&td).unwrap();
}

/// A 6.0-6.2 header: 30 strings, 4 AnsiStrings, then the binary part with the two sets.
fn header_6_1(allowed: u8, in64: u8, slices: u32) -> Vec<u8> {
    let s = strings_with("", "");
    let mut refs: Vec<&str> = s.iter().map(String::as_str).take(30).collect();
    refs.extend(["", "", "", ""]);
    let mut b = setup0("6.1.0) (u", &refs, false);
    // setup0 put 64 zero bytes after the strings in the stored header: rebuild the tail
    let mut header = Vec::new();
    for s in &refs {
        let w: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        header.extend_from_slice(&(w.len() as u32).to_le_bytes());
        header.extend_from_slice(&w);
    }
    header.extend_from_slice(&[0u8; 16 * 4 + 2 * 10 + 8 + 1 + 8 + 1 + 20 + 8 + 8]);
    header.extend_from_slice(&slices.to_le_bytes());
    header.extend_from_slice(&[0, 0, 2, 3, 0, 0, 4, allowed, in64, 1, 1]);
    header.extend_from_slice(&[0u8; 64]);
    b.truncate(64);
    let mut data = Vec::new();
    for chunk in header.chunks(4096) {
        data.extend_from_slice(&crc32(chunk).to_le_bytes());
        data.extend_from_slice(chunk);
    }
    let mut hdr = (data.len() as u32).to_le_bytes().to_vec();
    hdr.push(0);
    b.extend_from_slice(&crc32(&hdr).to_le_bytes());
    b.extend_from_slice(&hdr);
    b.extend_from_slice(&data);
    b
}

/// Review finding (inst-v1b): Inno 6.0-6.2 rules come from the header's architecture sets, so
/// an installer that admits ARM64 keeps the native answer.
#[test]
fn sets_of_6_0_to_6_2() {
    let x64 = SET_X64;
    let arm = SET_ARM64;
    let host = |a, b| probe_setup0(&header_6_1(a, b, 1)).expect("probe").host;
    assert_eq!(host(x64, x64), Host::X64); // Stellarium
    assert_eq!(host(0, x64), Host::X64); // Greenshot: 32-bit mode on ARM64
    assert_eq!(host(0, 0), Host::Native); // no rules (Unigine Heaven)
    assert_eq!(host(x64 | arm, x64 | arm), Host::Native);
    assert_eq!(host(SET_X86 | x64 | arm, 0), Host::Native);
    let p = probe_setup0(&header_6_1(x64 | arm, x64, 1)).unwrap();
    assert_eq!(p.host, Host::X64); // admits ARM64 but only in 32-bit mode there
    assert_eq!(p.allowed.as_deref(), Some("x64 arm64"));
    // insane neighbours: the old answer (x64 host), no sets
    let p = probe_setup0(&header_6_1(arm, arm, 0)).unwrap();
    assert_eq!((p.host, p.allowed), (Host::X64, None));
    let p = probe_setup0(&header_6_1(0x81, 0, 1)).unwrap();
    assert_eq!((p.host, p.allowed), (Host::X64, None));
}
