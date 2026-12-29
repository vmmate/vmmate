use crate::guid::Guid;
use crate::hr;
use crate::store::{IdType, MAX_BLOB, Store};
use crate::xrml;

const APP: &str = "{0ff1ce15-a989-479d-af46-f275c6370663}";
const SKU: &str = "{3AD61E22-E4FE-497F-BDB1-3E51BD872173}";
const PUB: &str = "{3c42d53b-20c5-42c6-9279-768cd35aa252}";
const PRIV: &str = "{8b085e63-33b5-47dc-80ed-79674f091a36}";
const PPD: &str = "{32757964-6b92-d375-42e1-fbbd7da16454}";

/// The shape of Office's `*_Grace-ul-oob.xrm-ms`: a licence group with a public and a private
/// licence of one SKU (synthetic: no Microsoft content).
fn ul_oob() -> Vec<u8> {
    format!(
        "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?><rg:licenseGroup xmlns:rg=\"urn:mpeg:mpeg21:2003:01-REL-R-NS\">\
<r:license xmlns:r=\"urn:mpeg:mpeg21:2003:01-REL-R-NS\" licenseId=\"{PUB}\" xmlns:tm=\"http://www.microsoft.com/DRM/XrML2/TM/v2\">\
<r:title>t</r:title><r:otherInfo><tm:infoTables><tm:infoList tag=\"#global\">\
<tm:infoStr name=\"licenseType\">msft:sl/EUL/GENERIC/PUBLIC</tm:infoStr>\
<tm:infoStr name=\"productSkuId\">{SKU}</tm:infoStr>\
<tm:infoStr name=\"applicationId\">{APP}</tm:infoStr>\
<tm:infoStr name=\"productName\">Office 16, A &amp; B &lt;edition&gt; &#x41;&#66;</tm:infoStr>\
<!-- a comment with > inside -->\
<tm:infoBin name=\"blob\">AAAA</tm:infoBin>\
</tm:infoList></tm:infoTables></r:otherInfo></r:license>\
<r:license xmlns:r=\"urn:mpeg:mpeg21:2003:01-REL-R-NS\" licenseId=\"{PRIV}\">\
<tm:infoStr name=\"licenseType\">msft:sl/EUL/GENERIC/PRIVATE</tm:infoStr>\
<tm:infoStr name=\"productSkuId\">{SKU}</tm:infoStr>\
</r:license></rg:licenseGroup>"
    )
    .into_bytes()
}

fn ppd() -> Vec<u8> {
    format!(
        "<?xml version=\"1.0\"?><r:license licenseId='{PPD}'><tm:infoStr name=\"licenseType\">msft:sl/PPD</tm:infoStr>\
<tm:infoStr name=\"applicationId\">{APP}</tm:infoStr></r:license>"
    )
    .into_bytes()
}

fn g(s: &str) -> Guid {
    Guid::parse(s).unwrap()
}

fn temp_store(tag: &str) -> Store {
    let d = std::env::temp_dir().join(format!("vmmate-sppc-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    Store::new(d)
}

#[test]
fn guid_parse_and_format() {
    let s = g(SKU);
    assert_eq!(s.d1, 0x3ad6_1e22);
    assert_eq!(s.d2, 0xe4fe);
    assert_eq!(s.d4, [0xbd, 0xb1, 0x3e, 0x51, 0xbd, 0x87, 0x21, 0x73]);
    assert_eq!(s.braced(), SKU);
    assert_eq!(Guid::parse("3ad61e22-e4fe-497f-bdb1-3e51bd872173"), Some(s));
    for bad in [
        "",
        "{}",
        "{3AD61E22-E4FE-497F-BDB1-3E51BD87217}",
        "{3AD61E22xE4FE-497F-BDB1-3E51BD872173}",
        "{3AD61E22-E4FE-497F-BDB1-3E51BD87217G}",
        "{ééééééé-E4FE-497F-BDB1-3E51BD872173}",
    ] {
        assert_eq!(Guid::parse(bad), None, "{bad}");
    }
    let a = Guid::named(b"x", b"1");
    assert_eq!(a, Guid::named(b"x", b"1"));
    assert_ne!(a, Guid::named(b"x", b"2"));
    assert_ne!(a, Guid::named(b"y", b"1"));
    assert_eq!(a.d3 >> 12, 8);
}

#[test]
fn xrml_licence_group() {
    let l = xrml::parse(&ul_oob()).unwrap();
    assert_eq!(l.len(), 2);
    assert_eq!(l[0].id, g(PUB));
    assert_eq!(l[0].guid("productSkuId"), Some(g(SKU)));
    assert_eq!(l[0].guid("APPLICATIONID"), Some(g(APP)));
    assert_eq!(
        l[0].get("productName"),
        Some("Office 16, A & B <edition> AB")
    );
    assert_eq!(l[0].get("blob"), None, "infoBin is not an infoStr");
    assert_eq!(l[1].id, g(PRIV));
    assert_eq!(l[1].get("applicationId"), None);
}

#[test]
fn xrml_utf16_and_rejects() {
    let text = String::from_utf8(ppd()).unwrap();
    let mut b = vec![0xff, 0xfe];
    b.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    let l = xrml::parse(&b).unwrap();
    assert_eq!(l[0].id, g(PPD));
    // without the BOM
    let l = xrml::parse(&b[2..]).unwrap();
    assert_eq!(l[0].guid("applicationId"), Some(g(APP)));
    for bad in [
        &b""[..],
        b"hello",
        b"<r:license>",
        b"<r:license licenseId=\"nope\">",
        b"<licenseGroup licenseId=\"{3c42d53b-20c5-42c6-9279-768cd35aa252}\">",
        b"<r:license licenseId=\"{3c42d53b",
    ] {
        assert!(
            xrml::parse(bad).is_none(),
            "{:?}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn xrml_entities() {
    assert_eq!(xrml::unescape("a&amp;b&lt;&gt;&quot;&apos;"), "a&b<>\"'");
    assert_eq!(xrml::unescape("&#65;&#x42;&#X43;"), "ABC");
    assert_eq!(
        xrml::unescape("&bogus; & &#xFFFFFFFF; &#;&"),
        "&bogus; & &#xFFFFFFFF; &#;&"
    );
}

#[test]
fn xrml_bounds() {
    // more infoStr pairs than kept, a too-long value
    let mut s = format!("<r:license licenseId=\"{PUB}\">");
    for i in 0..(xrml::MAX_INFO + 10) {
        s.push_str(&format!("<tm:infoStr name=\"n{i}\">v</tm:infoStr>"));
    }
    s.push_str(&format!(
        "<tm:infoStr name=\"long\">{}</tm:infoStr>",
        "x".repeat(xrml::MAX_VALUE + 1)
    ));
    let l = xrml::parse(s.as_bytes()).unwrap();
    assert_eq!(l[0].info.len(), xrml::MAX_INFO);
    assert_eq!(l[0].get("long"), None);
    // a tag without '>' anywhere: ends the scan, no hang
    let s = format!("<r:license licenseId=\"{PUB}\"><tm:infoStr name=\"a\"");
    let l = xrml::parse(s.as_bytes()).unwrap();
    assert!(l[0].info.is_empty());
}

/// Untrusted input: random mutations and truncations of a real-shaped licence never panic or hang.
#[test]
fn xrml_mutations() {
    let base = ul_oob();
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for i in 0..4000 {
        let mut b = base.clone();
        let n = 1 + (next() % 8) as usize;
        for _ in 0..n {
            let p = (next() as usize) % b.len();
            match next() % 4 {
                0 => b[p] = next() as u8,
                1 => b[p] = *b"<>\"'&=/:".get((next() % 8) as usize).unwrap_or(&b'<'),
                2 => {
                    b.remove(p);
                }
                _ => b.insert(p, next() as u8),
            }
        }
        if i % 7 == 0 {
            let cut = (next() as usize) % b.len();
            b.truncate(cut);
        }
        let _ = xrml::parse(&b);
    }
}

#[test]
fn store_install_and_queries() {
    let s = temp_store("q");
    let f1 = s.install_license(&ul_oob()).unwrap();
    assert_eq!(
        s.install_license(&ul_oob()).unwrap(),
        f1,
        "same file, same id"
    );
    let f2 = s.install_license(&ppd()).unwrap();
    assert_ne!(f1, f2);
    assert_eq!(
        s.install_license(b"not a licence"),
        Err(hr::SL_E_INVALID_LICENSE)
    );
    assert_eq!(
        s.install_license(&vec![b'<'; MAX_BLOB + 1]),
        Err(hr::SL_E_INVALID_LICENSE)
    );
    assert_eq!(s.install_license(b""), Err(hr::E_INVALIDARG));

    let snap = s.snapshot();
    use IdType::*;
    let (app, sku) = (g(APP), g(SKU));
    assert_eq!(
        snap.slid_list(Application, None, Application),
        Ok(vec![app])
    );
    assert_eq!(snap.slid_list(ProductSku, None, ProductSku), Ok(vec![sku]));
    assert_eq!(
        snap.slid_list(Application, Some(&app), ProductSku),
        Ok(vec![sku])
    );
    assert_eq!(
        snap.slid_list(ProductSku, Some(&sku), Application),
        Ok(vec![app])
    );
    assert_eq!(
        snap.slid_list(ProductSku, Some(&sku), LicenseFile),
        Ok(vec![f1])
    );
    assert_eq!(
        snap.slid_list(ProductSku, Some(&sku), Pkey),
        Err(hr::SL_E_VALUE_NOT_FOUND)
    );
    let mut lic = vec![g(PUB), g(PRIV)];
    lic.sort();
    assert_eq!(
        snap.slid_list(ProductSku, Some(&sku), License),
        Ok(lic.clone())
    );
    assert_eq!(snap.slid_list(LicenseFile, Some(&f1), License), Ok(lic));
    assert_eq!(
        snap.slid_list(License, Some(&g(PPD)), LicenseFile),
        Ok(vec![f2])
    );
    assert_eq!(
        snap.slid_list(License, Some(&g(PUB)), ProductSku),
        Err(hr::SL_E_NOT_SUPPORTED)
    );
    assert_eq!(
        snap.slid_list(Application, Some(&sku), ProductSku),
        Err(hr::SL_E_VALUE_NOT_FOUND)
    );
    assert_eq!(
        snap.slid_list(StoreToken, None, Pkey),
        Err(hr::SL_E_NOT_SUPPORTED)
    );
    assert_eq!(
        snap.slid_list(AllLicenseFiles, None, LicenseFile)
            .map(|v| v.len()),
        Ok(2)
    );
    assert_eq!(
        snap.slid_list(AllLicenses, None, License).map(|v| v.len()),
        Ok(3)
    );

    assert_eq!(
        snap.license_info(&g(PUB), "licenseType").as_deref(),
        Ok("msft:sl/EUL/GENERIC/PUBLIC")
    );
    assert_eq!(
        snap.license_info(&g(PUB), "nothing"),
        Err(hr::SL_E_VALUE_NOT_FOUND)
    );
    assert_eq!(
        snap.license_info(&sku, "licenseType"),
        Err(hr::SL_E_VALUE_NOT_FOUND)
    );

    // honesty: an installed SKU is never granted, an unknown one is not installed
    assert_eq!(snap.consume_right(&app, None), hr::SL_E_RIGHT_NOT_GRANTED);
    assert_eq!(
        snap.consume_right(&app, Some(&sku)),
        hr::SL_E_RIGHT_NOT_GRANTED
    );
    assert_eq!(
        snap.consume_right(&sku, None),
        hr::SL_E_PRODUCT_SKU_NOT_INSTALLED
    );
    let st = crate::status_of(sku);
    assert_eq!(
        (st.status, st.reason, st.grace_minutes),
        (0, hr::SL_E_RIGHT_NOT_GRANTED, 0)
    );

    s.uninstall_license(&f1).unwrap();
    assert_eq!(s.uninstall_license(&f1), Err(hr::SL_E_VALUE_NOT_FOUND));
    assert_eq!(
        s.snapshot().slid_list(ProductSku, None, ProductSku),
        Err(hr::SL_E_VALUE_NOT_FOUND)
    );
    let _ = std::fs::remove_dir_all(s.dir());
}

#[test]
fn store_cache_sees_replaced_file() {
    let s = temp_store("c");
    let f = s.install_license(&ppd()).unwrap();
    assert_eq!(s.snapshot().files.len(), 1);
    // another process replaces the file's content (same name): parsed again
    let p = s.dir().join(format!("{}.xrm-ms", f.file_stem()));
    std::fs::write(&p, ul_oob()).unwrap();
    let snap = s.snapshot();
    assert_eq!(snap.files[0].1.len(), 2);
    // junk in the store is ignored
    std::fs::write(s.dir().join("junk.xrm-ms"), b"x").unwrap();
    std::fs::write(
        s.dir()
            .join(format!("{}.xrm-ms", Guid::named(b"j", b"").file_stem())),
        b"garbage",
    )
    .unwrap();
    assert_eq!(s.snapshot().files.len(), 1);
    let _ = std::fs::remove_dir_all(s.dir());
}

#[test]
fn store_pkeys_record_only_partial() {
    let s = temp_store("k");
    // a made-up key in the 5x5 format (not a real product key)
    let key = "AAAAA-BBBBB-CCCCC-DDDDD-EFGHJ";
    let id = s.install_pkey("msft:rm/algorithm/pkey/2009", key).unwrap();
    assert_eq!(
        s.install_pkey("msft:rm/algorithm/pkey/2009", &key.to_lowercase())
            .unwrap(),
        id
    );
    let text = std::fs::read_to_string(s.dir().join(format!("{}.pkey", id.file_stem()))).unwrap();
    assert!(
        !text.contains("AAAAA") && !text.contains("DDDDD"),
        "the key itself is never stored: {text}"
    );
    assert_eq!(
        text.lines().count(),
        2,
        "only alg= and partial=, no key hash: {text}"
    );
    // the id is salted per store: another store gives the same key another id
    let s2 = temp_store("k2");
    assert_ne!(
        s2.install_pkey("msft:rm/algorithm/pkey/2009", key).unwrap(),
        id
    );
    let _ = std::fs::remove_dir_all(s2.dir());
    assert_eq!(
        s.pkey_info(&id, "PartialProductKey").as_deref(),
        Ok("EFGHJ")
    );
    assert_eq!(
        s.pkey_info(&id, "DigitalPID"),
        Err(hr::SL_E_VALUE_NOT_FOUND)
    );
    assert_eq!(
        s.pkey_info(&id, "ProductSkuId"),
        Err(hr::SL_E_VALUE_NOT_FOUND)
    );
    assert_eq!(
        s.pkey_info(&g(SKU), "PartialProductKey"),
        Err(hr::SL_E_PKEY_NOT_INSTALLED)
    );
    assert_eq!(s.install_pkey("", key), Err(hr::E_INVALIDARG));
    assert_eq!(s.install_pkey("a", "x\ny"), Err(hr::E_INVALIDARG));
    assert_eq!(s.install_pkey("a", &"x".repeat(300)), Err(hr::E_INVALIDARG));
    s.uninstall_pkey(&id).unwrap();
    assert_eq!(s.uninstall_pkey(&id), Err(hr::SL_E_PKEY_NOT_INSTALLED));
    let _ = std::fs::remove_dir_all(s.dir());
}

#[test]
fn handles_are_checked() {
    let h = crate::handles::open().unwrap();
    assert!(crate::handles::valid(h));
    assert!(!crate::handles::valid(h + 1));
    assert!(!crate::handles::valid(0));
    assert!(crate::handles::close(h));
    assert!(!crate::handles::close(h));
    assert!(!crate::handles::valid(h));
}

/// Office's own licence files, when a local Office base is present (never committed).
#[test]
fn real_office_licences_parse() {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let dir = std::path::Path::new(&home).join(
        ".vmmate/bases/excel-m365-excel3/drive_c/Program Files/Microsoft Office/root/Licenses16",
    );
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };
    let (mut files, mut lics) = (0, 0);
    for e in rd.flatten().take(400) {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("xrm-ms") {
            continue;
        }
        let b = std::fs::read(&p).unwrap();
        let l = xrml::parse(&b).unwrap_or_else(|| panic!("{p:?} not parsed"));
        files += 1;
        lics += l.len();
    }
    eprintln!("parsed {files} Office licence files, {lics} licences");
}

#[cfg(unix)]
#[test]
fn store_writes_never_follow_planted_links() {
    let s = temp_store("l");
    std::fs::create_dir_all(s.dir()).unwrap();
    let outside = s.dir().with_extension("outside");
    std::fs::write(&outside, b"keep").unwrap();
    // a link planted at the name the next install writes, and at the salt
    let id = Guid::named(b"license-file", &ppd());
    let name = format!("{}.xrm-ms", id.file_stem());
    std::os::unix::fs::symlink(&outside, s.dir().join(&name)).unwrap();
    std::os::unix::fs::symlink(&outside, s.dir().join("salt")).unwrap();
    assert_eq!(s.install_license(&ppd()), Ok(id));
    s.install_pkey("a", "AAAAA-BBBBB-CCCCC-DDDDD-EFGHJ")
        .unwrap();
    assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
    let _ = std::fs::remove_file(&outside);
    let _ = std::fs::remove_dir_all(s.dir());
}

#[test]
fn parse_cache_is_capped() {
    for i in 0..3u64 {
        let lic = std::sync::Arc::new(Vec::new());
        crate::store::cache_insert(
            std::path::PathBuf::from(format!("/cap/{i}")),
            20 << 20,
            None,
            lic,
        );
    }
    assert!(crate::store::cache_bytes() <= 32 << 20);
}

#[test]
fn store_key_ids_idempotent_under_concurrency() {
    let s = std::sync::Arc::new(temp_store("race"));
    let key = "AAAAA-BBBBB-CCCCC-DDDDD-EFGHJ";
    let ids: Vec<Guid> = (0..8)
        .map(|_| {
            let s = s.clone();
            std::thread::spawn(move || s.install_pkey("a", key).unwrap())
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect();
    assert!(ids.iter().all(|i| *i == ids[0]), "{ids:?}");
    // another Store on the same directory (another process) reads the published salt
    let s2 = Store::new(s.dir().to_path_buf());
    assert_eq!(s2.install_pkey("a", key).unwrap(), ids[0]);
    assert_eq!(s.pkeys().len(), 1);
    // no temporary file is left behind
    let left: Vec<_> = std::fs::read_dir(s.dir())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("tmp-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let _ = std::fs::remove_dir_all(s.dir());
}

#[test]
fn store_salt_damaged_is_replaced() {
    let s = temp_store("salt");
    std::fs::create_dir_all(s.dir()).unwrap();
    std::fs::write(s.dir().join("salt"), b"short").unwrap();
    let id = s
        .install_pkey("a", "AAAAA-BBBBB-CCCCC-DDDDD-EFGHJ")
        .unwrap();
    assert_eq!(std::fs::read(s.dir().join("salt")).unwrap().len(), 32);
    assert_eq!(
        s.install_pkey("a", "AAAAA-BBBBB-CCCCC-DDDDD-EFGHJ")
            .unwrap(),
        id
    );
    let _ = std::fs::remove_dir_all(s.dir());
}

#[test]
fn bounded_reads_and_trace_pruning() {
    let s = temp_store("prune");
    let d = s.dir().to_path_buf();
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("big"), vec![0u8; 100]).unwrap();
    assert!(crate::store::read_bounded(&d.join("big"), 99).is_err());
    assert_eq!(
        crate::store::read_bounded(&d.join("big"), 100)
            .unwrap()
            .len(),
        100
    );
    for i in 0..10 {
        std::fs::write(d.join(format!("trace-{i}.log")), vec![b'x'; 10]).unwrap();
    }
    std::fs::write(d.join("keep.txt"), b"k").unwrap();
    crate::store::prune_traces(&d, 4, 1000);
    let n = |d: &std::path::Path| {
        std::fs::read_dir(d)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("trace-"))
            .count()
    };
    assert_eq!(n(&d), 4);
    crate::store::prune_traces(&d, 100, 25);
    assert_eq!(n(&d), 2, "the byte cap keeps 2 x 10 bytes under 25");
    assert!(d.join("keep.txt").exists());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn snapshot_evicts_deleted_files() {
    let s = temp_store("evict");
    let id = s.install_license(&ppd()).unwrap();
    assert_eq!(s.snapshot().files.len(), 1);
    // another process removes the file: the next snapshot drops its cache entry
    std::fs::remove_file(s.dir().join(format!("{}.xrm-ms", id.file_stem()))).unwrap();
    assert_eq!(s.snapshot().files.len(), 0);
    assert!(crate::store::cache_has_dir(s.dir()) == 0);
    let _ = std::fs::remove_dir_all(s.dir());
}

#[test]
fn active_plugins_is_our_own_module_and_grants_nothing() {
    let p = r"C:\windows\system32\sppc.dll";
    for name in ["ActivePlugins", "activeplugins"] {
        assert_eq!(
            crate::service_value(name, (10, 0, 19045), Some(p)).as_deref(),
            Some(p)
        );
    }
    // no module path: not found
    assert_eq!(
        crate::service_value("ActivePlugins", (10, 0, 19045), None),
        None
    );
    assert_eq!(
        crate::service_value("ActivePlugins", (10, 0, 19045), Some("")),
        None
    );
    // the licensing state does not depend on it
    let st = crate::status_of(crate::Guid::default());
    assert_eq!(st.status, crate::store::SL_LICENSING_STATUS_UNLICENSED);
    assert_eq!((st.grace_minutes, st.total_grace_days), (0, 0));
}

#[test]
fn service_data_has_the_documented_types_and_terminators() {
    let p = r"C:\windows\system32\sppc.dll";
    let ver = (10, 0, 19045);
    let (ty, w) = crate::service_data("ACTIVEPLUGINS", ver, Some(p)).unwrap();
    assert_eq!(ty, 7, "SL_DATA_MULTI_SZ");
    assert_eq!(w.len(), p.len() + 2, "one path, its NUL and the list's NUL");
    assert_eq!(w[p.len()..], [0, 0]);
    let entries: Vec<String> = w[..w.len() - 2]
        .split(|&c| c == 0)
        .map(|e| String::from_utf16(e).unwrap())
        .collect();
    assert_eq!(entries, [p]);
    for none in [None, Some(""), Some("C:\\a\0b")] {
        assert_eq!(crate::service_data("ActivePlugins", ver, none), None);
    }

    let (ty, w) = crate::service_data("Version", ver, Some(p)).unwrap();
    assert_eq!(ty, 1, "SL_DATA_SZ");
    assert_eq!(String::from_utf16(&w).unwrap(), "10.0.19045.0\0");
}

/// Every installed product's licence state, right and grace time.
fn licence_state(s: &Store) -> Vec<(Guid, u32, u32, u32, u32, u64, u32)> {
    let snap = s.snapshot();
    snap.skus(None, None)
        .into_iter()
        .map(|sku| {
            let st = crate::status_of(sku);
            (
                sku,
                st.status,
                st.grace_minutes,
                st.total_grace_days,
                st.reason,
                st.validity_expiration,
                snap.consume_right(&g(APP), Some(&sku)),
            )
        })
        .collect()
}

#[test]
fn asking_for_active_plugins_changes_no_licence_state() {
    let s = temp_store("plugins");
    s.install_license(&ul_oob()).unwrap();
    let before = licence_state(&s);
    assert_eq!(
        before,
        [(
            g(SKU),
            crate::store::SL_LICENSING_STATUS_UNLICENSED,
            0,
            0,
            hr::SL_E_RIGHT_NOT_GRANTED,
            0,
            hr::SL_E_RIGHT_NOT_GRANTED
        )]
    );
    assert!(crate::service_data("ActivePlugins", (10, 0, 19045), Some(r"C:\a.dll")).is_some());
    assert_eq!(licence_state(&s), before);
    let _ = std::fs::remove_dir_all(s.dir());
}

/// Through the code behind the export: the test program holds the running code, so its own path is
/// the answer.
#[cfg(windows)]
#[test]
fn active_plugins_names_the_module_that_runs_the_code() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(p: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }
    let name: Vec<u16> = "ActivePlugins\0".encode_utf16().collect();
    let h = crate::handles::open().unwrap();
    let (mut ty, mut cb, mut out) = (0u32, 0u32, core::ptr::null_mut::<u8>());
    // SAFETY: a NUL-terminated name and live out pointers.
    let r = unsafe { crate::imp::service_info(h, name.as_ptr(), &mut ty, &mut cb, &mut out) };
    assert_eq!((r, ty), (Some(hr::S_OK), crate::SL_DATA_MULTI_SZ));
    // SAFETY: cb bytes in a LocalAlloc block, freed once after the copy.
    let w = unsafe {
        let w = core::slice::from_raw_parts(out.cast::<u16>(), cb as usize / 2).to_vec();
        LocalFree(out.cast());
        w
    };
    assert!(crate::handles::close(h));
    let path = w.strip_suffix(&[0, 0]).expect("two terminators");
    assert!(!path.contains(&0), "one entry");
    let exe = std::env::current_exe().unwrap();
    assert!(
        String::from_utf16(path)
            .unwrap()
            .eq_ignore_ascii_case(exe.to_str().unwrap())
    );
}

#[test]
fn service_information_has_the_os_version_and_no_activation_service_values() {
    assert_eq!(
        crate::service_value("Version", (10, 0, 19045), None).as_deref(),
        Some("10.0.19045.0")
    );
    assert_eq!(
        crate::service_value("version", (6, 1, 7601), None).as_deref(),
        Some("6.1.7601.0")
    );
    for name in [
        "KeyManagementServiceCurrentCount",
        "KeyManagementServiceName",
        "",
        "Versions",
    ] {
        const PLUGIN: Option<&str> = Some(r"C:\windows\system32\sppc.dll");
        assert_eq!(
            crate::service_value(name, (10, 0, 19045), PLUGIN),
            None,
            "{name}"
        );
    }
}

#[test]
fn sku_information_comes_from_the_installed_licences() {
    let s = temp_store("skuinfo");
    assert_eq!(
        s.snapshot().sku_info(&g(SKU), "productName"),
        Err(hr::SL_E_PRODUCT_SKU_NOT_INSTALLED)
    );
    let f = s.install_license(&ul_oob()).unwrap();
    let snap = s.snapshot();
    assert_eq!(snap.sku_info(&g(SKU), "fileId"), Ok(f.braced()));
    assert_eq!(
        snap.sku_info(&g(SKU), "productName").as_deref(),
        Ok("Office 16, A & B <edition> AB")
    );
    assert_eq!(
        snap.sku_info(&g(SKU), "nope"),
        Err(hr::SL_E_VALUE_NOT_FOUND)
    );
    assert_eq!(
        snap.sku_info(&g(APP), "productName"),
        Err(hr::SL_E_PRODUCT_SKU_NOT_INSTALLED)
    );
}
