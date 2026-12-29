use super::*;

const CHROME_MANIFEST: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<response protocol=\"3.0\">\r\n  <systemrequirements platform=\"win\" arch=\"x64\" min_os_version=\"6.1\"/>\r\n  <app appid=\"{8A69D345-D564-463C-AFF1-A69D9E530F96}\" status=\"ok\">";

fn req(arch: Option<&str>) -> Requirements {
    Requirements {
        platform: Some("win".into()),
        arch: arch.map(Into::into),
        min_os_version: Some("6.1".into()),
    }
}

fn msi_with(prefix: usize, body: &[u8], suffix: usize) -> Vec<u8> {
    let mut v = CFB_MAGIC.to_vec();
    v.extend((0..prefix).map(|i| (i * 7 + 3) as u8 & 0x3f));
    v.extend_from_slice(body);
    v.extend((0..suffix).map(|i| (i * 11 + 5) as u8 & 0x3f));
    v
}

#[test]
fn arch_lists_follow_chromium_without_the_guest_machine_api() {
    // (list, admitted on arm64, admitted on x86_64): manifest_util.cc IsArchitectureCompatible with
    // IsWow64GuestMachineSupported absent (Wine), its unit test's lists included
    for (list, arm64, x64) in [
        ("", true, true),
        ("x86", true, true),
        ("x64", false, true),
        ("x86_64", false, true),
        ("X64", false, true),
        ("arm64", true, false),
        ("x64,arm64", true, true),
        (" x64 , arm64 ", true, true),
        ("x86,x64,-arm64", false, true),
        ("-arm64", false, true),
        ("-x64", true, false),
        ("-x86_64", true, false),
        ("x64,-x64", false, false),
        ("unknown", false, false),
        ("ia64", false, false),
        (",,", true, true),
    ] {
        assert_eq!(
            arch_compatible(list, ARCH_ARM64),
            arm64,
            "{list:?} on arm64"
        );
        assert_eq!(
            arch_compatible(list, ARCH_X86_64),
            x64,
            "{list:?} on x86_64"
        );
    }
}

#[test]
fn only_a_list_that_refuses_arm64_and_admits_x64_needs_the_x64_host() {
    assert_eq!(host_for(&req(Some("x64"))), Host::X64);
    assert_eq!(host_for(&req(Some("x86,x64,-arm64"))), Host::X64);
    assert_eq!(host_for(&req(Some("-arm64"))), Host::X64);
    for native in [
        None,
        Some(""),
        Some("x86"),
        Some("arm64"),
        Some("x64,arm64"),
        Some("ia64"),
        Some("-x64"),
    ] {
        assert_eq!(host_for(&req(native)), Host::Native, "{native:?}");
    }
    let mac = Requirements {
        platform: Some("mac".into()),
        ..req(Some("x64"))
    };
    assert_eq!(host_for(&mac), Host::Native);
    let win_caps = Requirements {
        platform: Some("WIN".into()),
        ..req(Some("x64"))
    };
    assert_eq!(host_for(&win_caps), Host::X64);
    let no_platform = Requirements {
        platform: None,
        ..req(Some("x64"))
    };
    assert_eq!(host_for(&no_platform), Host::X64);
}

#[test]
fn the_switch_is_on_unless_0() {
    assert!(switch_on(None), "on by default");
    for v in ["1", "", "true", "on", "11", " 1"] {
        assert!(switch_on(Some(OsStr::new(v))), "{v:?}");
    }
    for v in ["0", " 0", "0\n"] {
        assert!(!switch_on(Some(OsStr::new(v))), "{v:?} is the kill switch");
    }
}

#[test]
fn the_package_is_the_argument_after_i_or_package() {
    let p = |a: &[&str]| msi_package(a).map(str::to_string);
    let msi = r"C:\apps\chrome\googlechromestandaloneenterprise64.msi";
    assert_eq!(
        p(&[
            "/i",
            msi,
            "/qn",
            "/norestart",
            "/l*v",
            r"C:\compat\setup.log"
        ])
        .as_deref(),
        Some(msi)
    );
    assert_eq!(p(&["/qn", "/I", msi]).as_deref(), Some(msi));
    assert_eq!(p(&["-i", msi]).as_deref(), Some(msi));
    assert_eq!(p(&["/package", msi]).as_deref(), Some(msi));
    assert_eq!(
        p(&["-PACKAGE", &format!("\"{msi}\"")]).as_deref(),
        Some(msi)
    );
    assert_eq!(p(&["/x", msi]), None);
    assert_eq!(p(&["/a", msi]), None);
    assert_eq!(p(&["/fa", msi]), None);
    assert_eq!(p(&["/i"]), None);
    assert_eq!(p(&["/i", "\"\""]), None);
    assert_eq!(p(&[]), None);
}

#[test]
fn the_tag_parser_reads_its_attributes() {
    let r =
        parse_tag(b"<systemrequirements platform=\"win\" arch=\"x64\" min_os_version=\"6.1\"/>")
            .unwrap();
    assert_eq!(r, req(Some("x64")));
    let r = parse_tag(
        b"<systemrequirements\r\n  arch = 'x86,x64,-arm64'\tplatform='win' extra=\"1\" >trailing",
    )
    .unwrap();
    assert_eq!(r.arch.as_deref(), Some("x86,x64,-arm64"));
    assert_eq!(r.platform.as_deref(), Some("win"));
    assert_eq!(r.min_os_version, None);
    assert_eq!(
        parse_tag(b"<systemrequirements/>"),
        Some(Requirements::default())
    );
    assert_eq!(
        parse_tag(b"<systemrequirements >"),
        Some(Requirements::default())
    );
    for bad in [
        &b"<systemrequirements arch=\"x64\""[..],
        b"<systemrequirementsx arch=\"x64\"/>",
        b"<systemrequirements arch=x64/>",
        b"<systemrequirements arch=\"x64/>",
        b"<systemrequirements =\"x64\"/>",
        b"<systemrequirements arch\"x64\"/>",
        b"<systemrequirements arch=\"x\x0164\"/>",
        b"<systemrequirements arch=\"\xc3\xa9\"/>",
        b"<systemrequirements arch=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"/>",
        b"<systemrequirements arch=\"x64\"\"/>",
        b"<response",
        b"",
    ] {
        assert_eq!(parse_tag(bad), None, "{:?}", String::from_utf8_lossy(bad));
    }
}

#[test]
fn a_manifest_is_found_at_any_offset_and_chunk_size() {
    for chunk in [1, 7, 19, 64, 511, 512, 513, 1000, 4096] {
        for prefix in [0, 1, 100, 500, 511, 512, 513, 999, 1500, 4093] {
            let v = msi_with(prefix, CHROME_MANIFEST.as_bytes(), 50);
            let got = scan_chunked(&v[8..], u64::MAX, chunk);
            assert_eq!(got, Some(req(Some("x64"))), "chunk {chunk} prefix {prefix}");
        }
    }
    let v = msi_with(3 << 20, CHROME_MANIFEST.as_bytes(), 1 << 20);
    assert_eq!(scan_msi(&v[..], SCAN_LIMIT), Some(req(Some("x64"))));
}

#[test]
fn a_manifest_at_the_very_end_is_found() {
    let m = "<response protocol=\"3.0\"><systemrequirements arch=\"x64\"/>";
    for chunk in [3, 64, 4096] {
        let v = msi_with(777, m.as_bytes(), 0);
        let got = scan_chunked(&v[8..], u64::MAX, chunk).map(|r| r.arch);
        assert_eq!(got, Some(Some("x64".into())), "chunk {chunk}");
    }
}

#[test]
fn a_tag_without_a_response_before_it_is_not_a_manifest() {
    let lone = "<systemrequirements platform=\"win\" arch=\"x64\"/>";
    assert_eq!(
        scan_msi(&msi_with(100, lone.as_bytes(), 100)[..], SCAN_LIMIT),
        None
    );
    let far = format!("<response protocol=\"3.0\">{}{lone}", " ".repeat(MAX_PRE));
    assert_eq!(
        scan_msi(&msi_with(100, far.as_bytes(), 100)[..], SCAN_LIMIT),
        None
    );
    let near = format!(
        "<response protocol=\"3.0\">{}{lone}",
        " ".repeat(MAX_PRE - 30)
    );
    assert!(scan_msi(&msi_with(100, near.as_bytes(), 100)[..], SCAN_LIMIT).is_some());
}

#[test]
fn a_broken_tag_is_skipped_for_the_next_manifest() {
    let two = format!("<response><systemrequirements arch=x64/>{CHROME_MANIFEST}");
    assert_eq!(
        scan_msi(&msi_with(10, two.as_bytes(), 10)[..], SCAN_LIMIT),
        Some(req(Some("x64")))
    );
}

#[test]
fn only_a_compound_file_is_read_and_only_up_to_the_limit() {
    let v = msi_with(1000, CHROME_MANIFEST.as_bytes(), 10);
    let mut not_cfb = v.clone();
    not_cfb[0] = b'M';
    assert_eq!(scan_msi(&not_cfb[..], SCAN_LIMIT), None);
    assert_eq!(scan_msi(&v[..4], SCAN_LIMIT), None);
    assert_eq!(scan_msi(&v[..], 1000), None);
    assert!(scan_msi(&v[..], v.len() as u64).is_some());
}

#[test]
fn random_bytes_never_panic() {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let pieces: [&[u8]; 6] = [
        b"<response",
        b"<systemrequirements",
        b" arch=\"",
        b"x64",
        b"\"/>",
        b"'",
    ];
    for round in 0..400 {
        let mut v = CFB_MAGIC.to_vec();
        let len = (next() % 3000) as usize;
        while v.len() < len {
            let r = next();
            if r % 5 == 0 {
                v.extend_from_slice(pieces[(r >> 8) as usize % pieces.len()]);
            } else {
                v.push((r >> 16) as u8);
            }
        }
        let chunk = 1 + (next() % 700) as usize;
        let _ = scan_chunked(&v[8..], u64::MAX, chunk);
        let _ = scan_msi(&v[..], next() % 4000);
        let start = (next() as usize) % v.len().max(1);
        let _ = parse_tag(&v[start..]);
        assert!(round < 400);
    }
}

/// The real package (`VMMATE_OMAHA_TEST_MSI=<path to googlechromestandaloneenterprise64.msi>`, sha256
/// 55edacd3..., Chrome 157.0.8103.39): x64 only, so it needs the x64 host.
#[test]
#[ignore = "needs VMMATE_OMAHA_TEST_MSI (the 162 MiB Chrome enterprise MSI)"]
fn the_chrome_enterprise_msi_needs_the_x64_host() {
    let path = std::env::var_os("VMMATE_OMAHA_TEST_MSI").expect("VMMATE_OMAHA_TEST_MSI");
    let t = std::time::Instant::now();
    let r = scan_msi(std::fs::File::open(path).unwrap(), SCAN_LIMIT).expect("a manifest");
    println!("{r:?} in {:?}", t.elapsed());
    assert_eq!(r, req(Some("x64")));
    assert_eq!(host_for(&r), Host::X64);
}
