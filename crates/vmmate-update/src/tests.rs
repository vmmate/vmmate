//! Tests over the whole path: hostile archives against the extractor, ad-hoc signed mini
//! bundles through stage / install / rollback / confirm, and the feed and download checks
//! against a loopback HTTP server in this process. (The Developer ID and notarization path
//! runs in scripts/test-updater.sh: the signing identity is not used from unit tests.)

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::crypto::TestSigner;
use crate::zip::{Limits, extract};
use crate::*;

// ---------------------------------------------------------------- scratch directories

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!(
            "vmmate-update-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Tmp(std::fs::canonicalize(&p).unwrap())
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = Command::new("/bin/chmod")
            .args(["-R", "u+w"])
            .arg(&self.0)
            .status();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------- a zip writer for tests

unsafe extern "C" {
    fn compression_encode_buffer(
        dst: *mut u8,
        dst_size: usize,
        src: *const u8,
        src_size: usize,
        scratch: *mut std::ffi::c_void,
        alg: i32,
    ) -> usize;
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; data.len() + 1024];
    // SAFETY: buffers are valid for the sizes given; a NULL scratch is allowed.
    let n = unsafe {
        compression_encode_buffer(
            out.as_mut_ptr(),
            out.len(),
            data.as_ptr(),
            data.len(),
            std::ptr::null_mut(),
            crate::sys::COMPRESSION_ZLIB,
        )
    };
    assert!(n > 0);
    out.truncate(n);
    out
}

#[derive(Clone)]
struct E {
    name: String,
    mode: u32,
    data: Vec<u8>,
    deflate: bool,
    made_by: u16,
    flags: u16,
    mtime: Option<u32>,
    local_name: Option<String>,
}

fn file(name: &str, data: &[u8]) -> E {
    E {
        name: name.into(),
        mode: 0o100644,
        data: data.to_vec(),
        deflate: false,
        made_by: 3 << 8 | 30,
        flags: 0,
        mtime: Some(1_790_000_000),
        local_name: None,
    }
}
fn dir(name: &str) -> E {
    E {
        mode: 0o040755,
        ..file(&format!("{}/", name.trim_end_matches('/')), b"")
    }
}
fn link(name: &str, target: &str) -> E {
    E {
        mode: 0o120755,
        ..file(name, target.as_bytes())
    }
}

/// (archive bytes, offsets of each entry's data)
fn build(entries: &[E]) -> (Vec<u8>, Vec<usize>) {
    let mut out = Vec::new();
    let mut cen = Vec::new();
    let mut data_offs = Vec::new();
    for e in entries {
        let crc = crate::sys::crc32_update(0, &e.data);
        let (method, body) = if e.deflate {
            (8u16, deflate(&e.data))
        } else {
            (0u16, e.data.clone())
        };
        let extra: Vec<u8> = match e.mtime {
            Some(t) => {
                let mut x = vec![0x55, 0x58, 8, 0];
                x.extend_from_slice(&t.to_le_bytes());
                x.extend_from_slice(&t.to_le_bytes());
                x
            }
            None => vec![],
        };
        let off = out.len() as u32;
        let lname = e.local_name.clone().unwrap_or_else(|| e.name.clone());
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&e.flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0x21, 0]); // time, date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(lname.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(lname.as_bytes());
        data_offs.push(out.len());
        out.extend_from_slice(&body);

        cen.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cen.extend_from_slice(&e.made_by.to_le_bytes());
        cen.extend_from_slice(&20u16.to_le_bytes());
        cen.extend_from_slice(&e.flags.to_le_bytes());
        cen.extend_from_slice(&method.to_le_bytes());
        cen.extend_from_slice(&[0, 0, 0x21, 0]);
        cen.extend_from_slice(&crc.to_le_bytes());
        cen.extend_from_slice(&(body.len() as u32).to_le_bytes());
        cen.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
        cen.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        cen.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        cen.extend_from_slice(&0u16.to_le_bytes()); // comment
        cen.extend_from_slice(&0u16.to_le_bytes()); // disk
        cen.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        cen.extend_from_slice(&(e.mode << 16).to_le_bytes());
        cen.extend_from_slice(&off.to_le_bytes());
        cen.extend_from_slice(e.name.as_bytes());
        cen.extend_from_slice(&extra);
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&cen);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cen.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    (out, data_offs)
}

fn lim() -> Limits {
    Limits {
        top: "vmmate.app".into(),
        max_entries: 1000,
        max_total: 1 << 20,
    }
}

/// Extract `bytes` into a fresh `<tmp>/x/dest`; returns the result and the tmp dir.
fn try_extract(bytes: &[u8], l: &Limits) -> (Result<crate::zip::Summary, String>, Tmp) {
    let t = Tmp::new("zip");
    let z = t.0.join("a.zip");
    std::fs::write(&z, bytes).unwrap();
    let dest = t.0.join("x/dest");
    std::fs::create_dir_all(&dest).unwrap();
    let f = std::fs::File::open(&z).unwrap();
    let r = extract(&f, bytes.len() as u64, &dest, l);
    (r, t)
}

fn good_entries() -> Vec<E> {
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    vec![
        dir("vmmate.app"),
        dir("vmmate.app/Contents"),
        E {
            mode: 0o100755,
            deflate: true,
            ..file("vmmate.app/Contents/MacOS/vmmate", &big)
        },
        file(
            "vmmate.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine.app/Contents/MacOS/wine",
            b"loader",
        ),
        link(
            "vmmate.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine",
            "wine.app/Contents/MacOS/wine",
        ),
        dir("vmmate.app/Contents/Resources/wine/bin"),
        link(
            "vmmate.app/Contents/Resources/wine/bin/wine",
            "../lib/wine/aarch64-unix/wine",
        ),
        E {
            mode: 0o104755, // set-uid: never kept
            ..file("vmmate.app/Contents/Resources/tool", b"#!")
        },
        file("__MACOSX/vmmate.app/._x", b"appledouble"),
        file(
            "vmmate.app/Contents/._Info.plist",
            b"\x00\x05\x16\x07inline appledouble",
        ),
        dir("__MACOSX"),
    ]
}

#[test]
fn a_release_shaped_archive_extracts() {
    let (bytes, _) = build(&good_entries());
    let (r, t) = try_extract(&bytes, &lim());
    let s = r.unwrap();
    assert_eq!((s.files, s.links, s.skipped), (3, 2, 3));
    let app = t.0.join("x/dest/vmmate.app");
    let m = std::fs::read(app.join("Contents/MacOS/vmmate")).unwrap();
    assert_eq!(m.len(), 300_000);
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = std::fs::metadata(app.join("Contents/MacOS/vmmate")).unwrap();
    assert_eq!(meta.permissions().mode() & 0o7777, 0o755);
    assert_eq!(meta.mtime(), 1_790_000_000, "mtime from the UX extra field");
    let tool = std::fs::metadata(app.join("Contents/Resources/tool")).unwrap();
    assert_eq!(tool.permissions().mode() & 0o7777, 0o755, "set-uid dropped");
    assert_eq!(
        std::fs::read(app.join("Contents/Resources/wine/bin/wine")).unwrap(),
        b"loader",
        "a link chain resolves inside the bundle"
    );
    assert!(!t.0.join("x/dest/__MACOSX").exists());
}

/// `why` is "<what the case is>: <a substring the error must contain>".
fn refused(entries: &[E], why: &str) {
    let (bytes, _) = build(entries);
    let (r, t) = try_extract(&bytes, &lim());
    let e = r.expect_err(why);
    let want = why.rsplit(": ").next().unwrap();
    assert!(e.contains(want), "{why}: got {e:?}");
    // nothing was written outside the destination
    let outside: Vec<_> = std::fs::read_dir(t.0.join("x"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        outside,
        vec![std::ffi::OsString::from("dest")],
        "{why}: {e}"
    );
    assert!(!t.0.join("evil").exists(), "{why}");
}

#[test]
fn path_escapes_are_refused() {
    let base = || vec![dir("vmmate.app")];
    for (name, why) in [
        ("vmmate.app/../evil", "dot-dot: bad path component"),
        ("vmmate.app/../../evil", "dot-dot twice: bad path component"),
        ("/tmp/evil", "absolute: bad path component"),
        ("vmmate.app/./x", "dot: bad path component"),
        ("vmmate.app//x", "empty component: bad path component"),
        ("vmmate.app\\..\\evil", "backslash: bad path component"),
        ("other/x", "outside the top directory: outside vmmate.app"),
        ("vmmate.app/caf\u{e9}", "non-ASCII: not printable ASCII"),
        (
            "vmmate.app/a\u{1}b",
            "control character: not printable ASCII",
        ),
    ] {
        let mut v = base();
        v.push(file(name, b"x"));
        refused(&v, why);
    }
}

#[test]
fn symlink_escapes_are_refused() {
    let base = || {
        vec![
            dir("vmmate.app"),
            dir("vmmate.app/Contents"),
            file("vmmate.app/Contents/f", b"x"),
        ]
    };
    for (entries, why) in [
        (
            vec![link("vmmate.app/Contents/l", "../../evil")],
            "escape: leaves the bundle",
        ),
        (
            vec![link("vmmate.app/Contents/l", "../..")],
            "parent of the bundle: leaves the bundle",
        ),
        (
            vec![link("vmmate.app/l", "..")],
            "parent: leaves the bundle",
        ),
        (
            vec![link("vmmate.app/Contents/l", "..")],
            "parent dir: link to a parent directory",
        ),
        (
            vec![link("vmmate.app/Contents/l", ".")],
            "itself: link to a directory itself",
        ),
        (
            vec![link("vmmate.app/Contents/l", "/etc/passwd")],
            "absolute: not a plain relative path",
        ),
        (
            vec![link("vmmate.app/Contents/l", "missing")],
            "dangling: not in the archive",
        ),
        (
            vec![link("vmmate.app/Contents/l", "")],
            "empty: not a plain relative path",
        ),
        (
            vec![link("vmmate.app/Contents/l", "..//Contents/f")],
            "double slash: empty component",
        ),
        (
            vec![link("vmmate.app/Contents/l", "f/")],
            "trailing slash: passes through a file or link",
        ),
        (
            vec![
                link("vmmate.app/Contents/d", "../Contents"),
                link("vmmate.app/Contents/l", "d/f"),
            ],
            "through a link: passes through a file or link",
        ),
        (
            vec![
                link("vmmate.app/Contents/up", "../Contents"),
                file("vmmate.app/Contents/up/x", b"x"),
            ],
            "a file below a link: below a file or link",
        ),
        (
            vec![
                link("vmmate.app/Contents/a", "b"),
                link("vmmate.app/Contents/b", "a"),
            ],
            "loop: link loop",
        ),
        (
            vec![link("vmmate.app/Contents/l", "f/../../../evil")],
            "through a file: passes through a file or link",
        ),
    ] {
        let mut v = base();
        v.extend(entries);
        refused(&v, why);
    }
}

#[test]
fn malformed_archives_are_refused() {
    let good = good_entries();
    // duplicates, also by case
    let mut v = good.clone();
    v.push(file("vmmate.app/Contents/MacOS/VMMATE", b"x"));
    refused(&v, "case duplicate: duplicate entry");
    // a file where a directory is needed
    let mut v = good.clone();
    v.push(file("vmmate.app/Contents/MacOS/vmmate/x", b"x"));
    refused(&v, "below a file: below a file or link");
    // encrypted, unsupported method, not Unix, device node
    let mut v = good.clone();
    v[2].flags = 1;
    refused(&v, "encrypted: encrypted entries");
    let mut v = good.clone();
    v[4].made_by = 0;
    refused(&v, "not Unix: not made on Unix");
    let mut v = good.clone();
    v[4].mode = 0o020644;
    refused(&v, "device: unsupported file type");
    let mut v = good.clone();
    v[4].mode = 0o040755;
    refused(&v, "directory type without a slash: unsupported file type");
    // local header name differs from the index
    let mut v = good.clone();
    v[4].local_name = Some("vmmate.app/Contents/MacOS/other".into());
    refused(&v, "local/central mismatch: disagrees with the index");
    // too big when unpacked
    let (bytes, _) = build(&good);
    let small = Limits {
        max_total: 1000,
        ..lim()
    };
    assert!(try_extract(&bytes, &small).0.is_err(), "size cap");
    let few = Limits {
        max_entries: 3,
        ..lim()
    };
    assert!(try_extract(&bytes, &few).0.is_err(), "entry cap");
}

#[test]
fn damaged_bytes_are_refused() {
    let entries = vec![
        dir("vmmate.app"),
        file("vmmate.app/a", &[7u8; 5000]),
        E {
            deflate: true,
            ..file("vmmate.app/b", &[9u8; 50_000])
        },
    ];
    let (bytes, offs) = build(&entries);
    assert!(try_extract(&bytes, &lim()).0.is_ok());
    // a flipped data byte: CRC-32 mismatch (stored) / corrupt stream or CRC (deflated)
    for off in [offs[1] + 10, offs[2] + 3] {
        let mut b = bytes.clone();
        b[off] ^= 0x55;
        assert!(try_extract(&b, &lim()).0.is_err(), "flip at {off}");
    }
    // truncated anywhere: refused, never a partial success
    for cut in [
        1usize,
        22,
        100,
        bytes.len() / 2,
        bytes.len() - 23,
        bytes.len() - 1,
    ] {
        let b = &bytes[..bytes.len() - cut];
        assert!(try_extract(b, &lim()).0.is_err(), "cut {cut}");
    }
    // garbage
    assert!(
        try_extract(b"not a zip at all, definitely not", &lim())
            .0
            .is_err()
    );
    assert!(try_extract(&[], &lim()).0.is_err());
    // the index claims more bytes than the data inflates to
    let mut b = bytes.clone();
    let cd = b.len() - 22;
    let cd_off = u32::from_le_bytes(b[cd + 16..cd + 20].try_into().unwrap()) as usize;
    // second central entry (file a): uncompressed size at +24
    let second = cd_off + 46 + "vmmate.app/".len() + 12;
    let usz = second + 24;
    let v = u32::from_le_bytes(b[usz..usz + 4].try_into().unwrap());
    b[usz..usz + 4].copy_from_slice(&(v + 1).to_le_bytes());
    assert!(try_extract(&b, &lim()).0.is_err(), "size mismatch");
    // ZIP64 markers
    let mut b = bytes.clone();
    let n = b.len();
    b[n - 12..n - 8].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
    assert!(try_extract(&b, &lim()).0.is_err(), "zip64 size");
}

#[test]
fn the_destination_must_be_empty() {
    let (bytes, _) = build(&good_entries());
    let t = Tmp::new("nonempty");
    let z = t.0.join("a.zip");
    std::fs::write(&z, &bytes).unwrap();
    let dest = t.0.join("dest");
    std::fs::create_dir_all(dest.join("vmmate.app")).unwrap();
    let f = std::fs::File::open(&z).unwrap();
    assert!(extract(&f, bytes.len() as u64, &dest, &lim()).is_err());
}

#[test]
fn a_planted_link_in_the_destination_is_not_followed() {
    // Even if the destination gained a link after the emptiness check, O_NOFOLLOW refuses it.
    let (bytes, _) = build(&[dir("vmmate.app"), file("vmmate.app/a", b"x")]);
    let t = Tmp::new("planted");
    let dest = t.0.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::create_dir_all(t.0.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(t.0.join("elsewhere"), dest.join("vmmate.app")).unwrap();
    let z = t.0.join("a.zip");
    std::fs::write(&z, &bytes).unwrap();
    let f = std::fs::File::open(&z).unwrap();
    assert!(extract(&f, bytes.len() as u64, &dest, &lim()).is_err());
    assert!(!t.0.join("elsewhere/a").exists());
}

// ---------------------------------------------------------------- mini bundles (ad hoc)

const TEST_ID: &str = "com.oleg.vmmate.updatetest";

/// An ad hoc, hardened-runtime signed `vmmate.app` at `dir`, version `short`/`build`.
fn bundle(dir: &Path, short: &str, build: u64) -> PathBuf {
    let app = dir.join("vmmate.app");
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    std::fs::create_dir_all(app.join("Contents/Resources")).unwrap();
    // Any Mach-O will do as the main executable: this test binary.
    std::fs::copy(
        std::env::current_exe().unwrap(),
        app.join("Contents/MacOS/vmmate-statusbar"),
    )
    .unwrap();
    std::fs::write(
        app.join("Contents/Resources/notes.txt"),
        format!("build {build}\n"),
    )
    .unwrap();
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>vmmate-statusbar</string>
<key>CFBundleIdentifier</key><string>{TEST_ID}</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>{short}</string>
<key>CFBundleVersion</key><string>{build}</string>
</dict></plist>
"#
        ),
    )
    .unwrap();
    let st = Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--options",
            "runtime",
            "--timestamp=none",
        ])
        .arg(&app)
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "{}",
        String::from_utf8_lossy(&st.stderr)
    );
    app
}

fn adhoc_policy() -> Policy {
    Policy {
        identifier: TEST_ID.into(),
        team_id: String::new(),
        developer_id: false,
        notarized: false,
        hardened_runtime: true,
        network: false,
    }
}

fn zip_of(app: &Path, out: &Path) {
    let st = Command::new("/usr/bin/ditto")
        .args(["-c", "-k", "--sequesterRsrc", "--keepParent"])
        .arg(app)
        .arg(out)
        .status()
        .unwrap();
    assert!(st.success());
}

fn v(s: &str, b: u64) -> AppVersion {
    AppVersion::parse(s, &b.to_string()).unwrap()
}

struct Setup {
    t: Tmp,
    installed: PathBuf,
    zip: PathBuf,
}

fn setup(new_build: u64) -> Setup {
    let t = Tmp::new("install");
    let apps = t.0.join("Applications");
    std::fs::create_dir_all(&apps).unwrap();
    let installed = bundle(&apps, "0.1.0", 100);
    let build_dir = t.0.join("build");
    std::fs::create_dir_all(&build_dir).unwrap();
    let newer = bundle(&build_dir, "0.1.1", new_build);
    let zip = t.0.join("vmmate-new.zip");
    zip_of(&newer, &zip);
    Setup { t, installed, zip }
}

fn stage_it(s: &Setup, want: &AppVersion) -> Result<Staged, String> {
    let f = std::fs::File::open(&s.zip).unwrap();
    let len = f.metadata().unwrap().len();
    install::stage(&f, len, &s.installed, want, 1 << 30, &adhoc_policy())
}

fn staging_dirs(apps: &Path) -> Vec<String> {
    std::fs::read_dir(apps)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(install::STAGING_PREFIX))
        .collect()
}

#[test]
fn install_swaps_and_a_failed_check_rolls_back() {
    let s = setup(200);
    let apps = s.installed.parent().unwrap().to_path_buf();
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);

    // 1. a failing check after the swap: the old app is back, nothing left over
    let staged = stage_it(&s, &want).unwrap();
    let fail = |_: &Path| -> Result<(), String> { Err("injected".into()) };
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: Some(&fail),
    };
    let e =
        install::install(staged, &s.installed, &v("0.1.0", 100), &journal, &checks).unwrap_err();
    assert!(e.contains("injected") && e.contains("put back"), "{e}");
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 100);
    assert!(staging_dirs(&apps).is_empty());
    assert!(!journal.exists());

    // 2. success: the new app is in place, the old one kept as the backup, journal Swapped
    let staged = stage_it(&s, &want).unwrap();
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(staged, &s.installed, &v("0.1.0", 100), &journal, &checks).unwrap();
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 200);
    assert_eq!(AppVersion::of_bundle(&j.backup()).unwrap().build, 100);
    assert_eq!(Journal::read(&journal).unwrap().state, State::Swapped);

    // 3. the old app (wrong build) does not confirm; the new one does, once
    assert_eq!(
        install::confirm(&journal, &s.installed, &v("0.1.0", 100)),
        Startup::Nothing
    );
    assert_eq!(
        install::confirm(&journal, &s.installed, &v("0.1.1", 200)),
        Startup::Updated {
            from: "0.1.0".into(),
            to: "0.1.1".into()
        }
    );
    assert_eq!(Journal::read(&journal).unwrap().state, State::Confirmed);
}

#[test]
fn a_rollback_is_reported_once_and_cleaned_up() {
    let s = setup(300);
    let apps = s.installed.parent().unwrap().to_path_buf();
    let journal = s.t.0.join("home/update/journal.json");
    let staged = stage_it(&s, &v("0.1.1", 300)).unwrap();
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(staged, &s.installed, &v("0.1.0", 100), &journal, &checks).unwrap();
    // what the finisher does when the new app never starts
    install::swap(&j.backup(), &j.app).unwrap();
    let mut rb = j.clone();
    rb.state = State::RolledBack;
    rb.reason = "the new version did not start".into();
    rb.write(&journal).unwrap();
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 100);
    match install::confirm(&journal, &s.installed, &v("0.1.0", 100)) {
        Startup::RolledBack { version, reason } => {
            assert_eq!(version, "0.1.0");
            assert!(reason.contains("did not start"));
        }
        o => panic!("{o:?}"),
    }
    assert!(!journal.exists());
    assert!(staging_dirs(&apps).is_empty());
    assert_eq!(
        install::confirm(&journal, &s.installed, &v("0.1.0", 100)),
        Startup::Nothing
    );

    // Stuck: the journal says Swapped but the old version is at the path and the swapping
    // process is gone (a crash before the swap): the next start cleans up.
    let staged = stage_it(&s, &v("0.1.1", 300)).unwrap();
    let mut stuck = j.clone();
    stuck.dir = staged.dir.clone();
    stuck.state = State::Swapped;
    stuck.pid = 999_999; // not running
    stuck.write(&journal).unwrap();
    assert_eq!(
        install::confirm(&journal, &s.installed, &v("0.1.0", 100)),
        Startup::Nothing
    );
    assert!(!journal.exists() && !staged.dir.exists());
    assert!(staging_dirs(&apps).is_empty());
}

#[test]
fn staging_refuses_a_wrong_version_or_a_tampered_app() {
    let s = setup(400);
    let apps = s.installed.parent().unwrap().to_path_buf();
    // the feed names another build than the archive holds
    let e = stage_it(&s, &v("0.1.1", 401)).unwrap_err();
    assert!(e.contains("feed says"), "{e}");
    assert!(staging_dirs(&apps).is_empty());

    // a resource changed after signing: the seal breaks
    let t2 = Tmp::new("tamper");
    let st = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&s.zip)
        .arg(&t2.0)
        .status()
        .unwrap();
    assert!(st.success());
    std::fs::write(
        t2.0.join("vmmate.app/Contents/Resources/notes.txt"),
        "evil\n",
    )
    .unwrap();
    let z2 = s.t.0.join("tampered.zip");
    zip_of(&t2.0.join("vmmate.app"), &z2);
    let f = std::fs::File::open(&z2).unwrap();
    let len = f.metadata().unwrap().len();
    let e = install::stage(
        &f,
        len,
        &s.installed,
        &v("0.1.1", 400),
        1 << 30,
        &adhoc_policy(),
    )
    .unwrap_err();
    assert!(e.contains("signature"), "{e}");
    assert!(staging_dirs(&apps).is_empty());

    // a policy for another team refuses even a well-signed app
    let f = std::fs::File::open(&s.zip).unwrap();
    let len = f.metadata().unwrap().len();
    let mut other = adhoc_policy();
    other.team_id = "ABCDE12345".into();
    assert!(install::stage(&f, len, &s.installed, &v("0.1.1", 400), 1 << 30, &other).is_err());
    let mut other = adhoc_policy();
    other.identifier = "com.example.other".into();
    assert!(install::stage(&f, len, &s.installed, &v("0.1.1", 400), 1 << 30, &other).is_err());
}

#[test]
fn an_app_this_user_cannot_change_is_refused_first() {
    let s = setup(500);
    use std::os::unix::fs::PermissionsExt;
    let apps = s.installed.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&apps, std::fs::Permissions::from_mode(0o555)).unwrap();
    let e = install::can_replace(&s.installed).unwrap_err();
    std::fs::set_permissions(&apps, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(e.contains("can't change"), "{e}");
    assert!(
        install::can_replace(Path::new(
            "/private/var/folders/x/AppTranslocation/y/vmmate.app"
        ))
        .is_err()
    );
}

#[test]
fn journals_never_name_other_directories() {
    let mut j = Journal {
        state: State::Swapped,
        app: "/Applications/vmmate.app".into(),
        dir: "/Applications/.vmmate-update-1-2-3".into(),
        from_version: "0.1.0".into(),
        from_build: 1,
        to_version: "0.1.1".into(),
        to_build: 2,
        pid: 1,
        pid_start: 0,
        reason: String::new(),
        at: 0,
        protocol: 0,
        txn: String::new(),
        rollback: false,
        app_pid: 0,
        app_start: 0,
        beat: 0,
        failed: String::new(),
    };
    assert!(j.sane());
    j.dir = "/Users/me".into();
    assert!(!j.sane());
    j.dir = "/tmp/.vmmate-update-1".into();
    assert!(!j.sane(), "not next to the app");
    assert!(install::remove_staging(Path::new("/Users")).is_err());
}

// ---------------------------------------------------------------- feed + download over HTTP

type Routes = Arc<Mutex<HashMap<String, (Vec<u8>, Option<usize>)>>>;

/// A loopback HTTP/1.0 server: path -> (body, Content-Length to claim).
fn serve() -> (String, Routes) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
    let r2 = routes.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let mut line = String::new();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            if rd.read_line(&mut line).is_err() {
                continue;
            }
            loop {
                let mut h = String::new();
                if rd.read_line(&mut h).unwrap_or(0) <= 2 {
                    break;
                }
            }
            let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
            let hit = r2.lock().unwrap().get(&path).cloned();
            match hit {
                Some((body, claim)) => {
                    let _ = write!(
                        s,
                        "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n",
                        claim.unwrap_or(body.len())
                    );
                    let _ = s.write_all(&body);
                }
                None => {
                    let _ = write!(s, "HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                }
            }
            let _ = s.flush();
        }
    });
    (base, routes)
}

fn cfg(t: &Tmp, base: &str, key: &TestSigner) -> Config {
    Config {
        feed_url: format!("{base}/u/feed.json"),
        keys: vec![key.public.clone()],
        compatdb_keys: vec![],
        expect: Expect {
            product: "vmmate".into(),
            channel: "release".into(),
            bundle_id: TEST_ID.into(),
            team_id: "FK4W6G9MQH".into(),
            allow_loopback_http: true,
        },
        policy: adhoc_policy(),
        state_dir: t.0.join("home/update"),
    }
}

fn signed_feed(
    key: &TestSigner,
    seq: u64,
    archive: &[u8],
    build: u64,
    claim_size: Option<u64>,
) -> Vec<u8> {
    let now = install::now_s();
    let payload = json!({
        "format": 1, "product": "vmmate", "channel": "release", "sequence": seq,
        "issued_at": now - 60, "expires_at": now + 30 * 86400,
        "release": {
            "version": "0.1.1", "build": build, "url": "vmmate-new.zip",
            "size": claim_size.unwrap_or(archive.len() as u64),
            "sha256": crate::sys::hex(&crate::sys::sha256(archive)),
            "installed_size": 1u64 << 30, "bundle_id": TEST_ID, "team_id": "FK4W6G9MQH",
            "min_macos": "15.0", "notes": "test"
        }
    })
    .to_string();
    serde_json::to_vec(&json!({
        "vmmate_feed": 1, "key_id": key.public.id(),
        "signature": crate::sys::hex(&key.sign(payload.as_bytes())), "payload": payload
    }))
    .unwrap()
}

#[test]
fn check_download_and_install_over_loopback_http() {
    let s = setup(600);
    let key = TestSigner::generate().unwrap();
    let (base, routes) = serve();
    let c = cfg(&s.t, &base, &key);
    let archive = std::fs::read(&s.zip).unwrap();
    let cur = v("0.1.0", 100);
    let now = install::now_s();

    // feed sequence 3 offers build 600
    routes.lock().unwrap().insert(
        "/u/feed.json".into(),
        (signed_feed(&key, 3, &archive, 600, None), None),
    );
    routes
        .lock()
        .unwrap()
        .insert("/u/vmmate-new.zip".into(), (archive.clone(), None));
    let Check::Available { feed } = check(&c, &cur, now).unwrap() else {
        panic!("no update offered")
    };
    assert_eq!(Remembered::load(&c.state_dir).unwrap().sequence, 3);
    let dl = download(&c, &feed.release, &|_, _| {}, &|| false).unwrap();
    let staged = prepare(&c, &dl, &feed.release, &s.installed).unwrap();
    dl.discard();
    let checks = install::Checks {
        policy: &c.policy,
        run_controller: false,
        extra: None,
    };
    install::install(staged, &s.installed, &cur, &c.journal_path(), &checks).unwrap();
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 600);

    // replay: an older (validly signed) feed is refused once sequence 3 was seen
    routes.lock().unwrap().insert(
        "/u/feed.json".into(),
        (signed_feed(&key, 2, &archive, 700, None), None),
    );
    let e = check(&c, &cur, now).unwrap_err();
    assert!(e.contains("older than one already seen"), "{e}");

    // tampered feed bytes
    let mut bad = signed_feed(&key, 4, &archive, 700, None);
    let i = bad.windows(5).position(|w| w == b"0.1.1").unwrap();
    bad[i + 4] = b'9';
    routes
        .lock()
        .unwrap()
        .insert("/u/feed.json".into(), (bad, None));
    let e = check(&c, &cur, now).unwrap_err();
    assert!(e.contains("signature"), "{e}");

    // a feed claiming a different size: the download is refused (hash and size)
    routes.lock().unwrap().insert(
        "/u/feed.json".into(),
        (
            signed_feed(&key, 5, &archive, 700, Some(archive.len() as u64 + 1)),
            None,
        ),
    );
    let Check::Available { feed } = check(&c, &cur, now).unwrap() else {
        panic!()
    };
    let e = download(&c, &feed.release, &|_, _| {}, &|| false).unwrap_err();
    assert!(e.contains("bytes") || e.contains("sha256"), "{e}");

    // a different archive than the feed's hash names
    let mut other = archive.clone();
    let n = other.len();
    other[n / 2] ^= 1;
    routes.lock().unwrap().insert(
        "/u/feed.json".into(),
        (signed_feed(&key, 6, &archive, 700, None), None),
    );
    routes
        .lock()
        .unwrap()
        .insert("/u/vmmate-new.zip".into(), (other, None));
    let Check::Available { feed } = check(&c, &cur, now).unwrap() else {
        panic!()
    };
    let e = download(&c, &feed.release, &|_, _| {}, &|| false).unwrap_err();
    assert!(e.contains("sha256"), "{e}");

    // truncated transfer: the server announces the full length and sends half
    routes.lock().unwrap().insert(
        "/u/vmmate-new.zip".into(),
        (archive[..archive.len() / 2].to_vec(), Some(archive.len())),
    );
    let e = download(&c, &feed.release, &|_, _| {}, &|| false).unwrap_err();
    assert!(!e.is_empty());
    assert!(
        std::fs::read_dir(c.state_dir.join("download"))
            .unwrap()
            .next()
            .is_none(),
        "nothing left behind"
    );

    // not configured: no key, or the placeholder address
    let mut nk = cfg(&s.t, &base, &key);
    nk.keys.clear();
    assert!(check(&nk, &cur, now).unwrap_err().contains("signing key"));
    let mut ph = cfg(&s.t, &base, &key);
    ph.feed_url = "https://downloads.vmmate.invalid/appcast.json".into();
    assert!(check(&ph, &cur, now).unwrap_err().contains("address"));
}

/// The local file:// transport (scripts/test-update-rc.sh: rc N -> rc N+1 from a feed directory
/// on this Mac): check, download and install with the same verification as over HTTPS; refused
/// without the local-test flag.
#[test]
fn check_download_and_install_from_a_file_url() {
    let s = setup(600);
    let key = TestSigner::generate().unwrap();
    let www = s.t.0.join("www");
    std::fs::create_dir_all(&www).unwrap();
    let archive = std::fs::read(&s.zip).unwrap();
    std::fs::write(
        www.join("feed.json"),
        signed_feed(&key, 3, &archive, 600, None),
    )
    .unwrap();
    std::fs::write(www.join("vmmate-new.zip"), &archive).unwrap();
    let mut c = cfg(&s.t, "http://127.0.0.1:9", &key);
    c.feed_url = format!("file://{}/feed.json", www.display());
    let cur = v("0.1.0", 100);
    let now = install::now_s();
    let Check::Available { feed } = check(&c, &cur, now).unwrap() else {
        panic!("no update offered")
    };
    let dl = download(&c, &feed.release, &|_, _| {}, &|| false).unwrap();
    let staged = prepare(&c, &dl, &feed.release, &s.installed).unwrap();
    dl.discard();
    let checks = install::Checks {
        policy: &c.policy,
        run_controller: false,
        extra: None,
    };
    install::install(staged, &s.installed, &cur, &c.journal_path(), &checks).unwrap();
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 600);

    // the shipped configuration never reads a file URL
    let mut off = c.clone();
    off.expect.allow_loopback_http = false;
    assert!(check(&off, &cur, now).unwrap_err().contains("https"));
}

// ---------------------------------------------------------------- fix-ctl (review U1-U3)

/// U1: losing or damaging `state.json` must not reset the replay floor: the floor is kept in a
/// second file, each file is rebuilt from the other, and update checks go on.
#[test]
fn a_lost_or_damaged_state_keeps_replay_protection_and_recovers() {
    let t = Tmp::new("floor");
    let key = TestSigner::generate().unwrap();
    let (base, routes) = serve();
    let c = cfg(&t, &base, &key);
    let cur = v("0.1.0", 100);
    let now = install::now_s();
    let archive = b"not used".to_vec();
    let feed = |seq| (signed_feed(&key, seq, &archive, 50, None), None);
    routes
        .lock()
        .unwrap()
        .insert("/u/feed.json".into(), feed(7));
    check(&c, &cur, now).unwrap();
    let state = c.state_dir.join("state.json");
    // state.json lost: an older feed is still a replay
    std::fs::remove_file(&state).unwrap();
    routes
        .lock()
        .unwrap()
        .insert("/u/feed.json".into(), feed(6));
    let e = check(&c, &cur, now).unwrap_err();
    assert!(e.contains("older than one already seen"), "{e}");
    // state.json damaged: rebuilt from the floor file (still a replay floor of 7), checks go on
    std::fs::write(&state, b"{garbage").unwrap();
    routes
        .lock()
        .unwrap()
        .insert("/u/feed.json".into(), feed(6));
    let e = check(&c, &cur, now).unwrap_err();
    assert!(e.contains("older than one already seen"), "{e}");
    assert_eq!(Remembered::load(&c.state_dir).unwrap().sequence, 7);
    assert!(serde_json::from_slice::<Remembered>(&std::fs::read(&state).unwrap()).is_ok());
    routes
        .lock()
        .unwrap()
        .insert("/u/feed.json".into(), feed(8));
    check(&c, &cur, now).unwrap();
    // the floor file damaged: rebuilt from state.json
    std::fs::write(c.state_dir.join("sequence"), b"x").unwrap();
    routes
        .lock()
        .unwrap()
        .insert("/u/feed.json".into(), feed(7));
    assert!(
        check(&c, &cur, now)
            .unwrap_err()
            .contains("older than one already seen")
    );
    assert_eq!(
        std::fs::read_to_string(c.state_dir.join("sequence"))
            .unwrap()
            .trim(),
        "8"
    );
    // a state with a field this build does not know is not damaged
    std::fs::write(&state, br#"{"sequence": 9, "future": 1}"#).unwrap();
    assert_eq!(Remembered::load(&c.state_dir).unwrap().sequence, 9);
    // both damaged: the build's own floor, files rewritten, checks go on
    std::fs::write(&state, b"{garbage").unwrap();
    std::fs::write(c.state_dir.join("sequence"), b"x").unwrap();
    assert_eq!(
        Remembered::load(&c.state_dir).unwrap().sequence,
        keys::SEQUENCE_FLOOR
    );
    assert!(serde_json::from_slice::<Remembered>(&std::fs::read(&state).unwrap()).is_ok());
    // the compiled-in floor bounds a fresh state
    assert_eq!(Remembered::effective_floor(0), keys::SEQUENCE_FLOOR);
}

/// U2: the feed override and loopback HTTP are test plumbing: a release configuration ignores
/// `VMMATE_UPDATE_FEED`.
#[test]
fn a_release_build_ignores_the_feed_override() {
    let home = Path::new("/nonexistent-home");
    let url = "http://127.0.0.1:9/feed.json";
    let c = Config::release_with(home, Some(url.into()), false);
    assert_eq!(c.feed_url, keys::FEED_URL);
    assert!(!c.expect.allow_loopback_http);
    let c = Config::release_with(home, Some(url.into()), true);
    assert_eq!(c.feed_url, url);
    assert!(c.expect.allow_loopback_http);
    assert!(
        !Config::release_with(home, None, true)
            .expect
            .allow_loopback_http
    );
}

/// U3: a journal's pid that was reused by another process (a reboot in between) is not the
/// swapping app: its start time differs.
#[test]
fn a_reused_journal_pid_is_not_the_swapping_app() {
    let me = std::process::id();
    let start = install::process_start(me).unwrap();
    let mut j = Journal {
        state: State::Swapped,
        app: "/Applications/vmmate.app".into(),
        dir: "/Applications/.vmmate-update-1-2-3".into(),
        from_version: "0.1.0".into(),
        from_build: 1,
        to_version: "0.1.1".into(),
        to_build: 2,
        pid: me,
        pid_start: start,
        reason: String::new(),
        at: 0,
        protocol: 0,
        txn: String::new(),
        rollback: false,
        app_pid: 0,
        app_start: 0,
        beat: 0,
        failed: String::new(),
    };
    assert!(j.swapper_alive(), "this process with its own start time");
    j.pid_start += 1;
    assert!(!j.swapper_alive(), "a reused pid: another start time");
    j.pid = 999_999;
    assert!(!j.swapper_alive());
    // an old journal without a start time: the pid alone (as before)
    j.pid = me;
    j.pid_start = 0;
    assert!(j.swapper_alive());

    // confirm() cleans up a stuck journal whose pid was reused
    let s = setup(300);
    let journal = s.t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let staged = stage_it(&s, &v("0.1.1", 300)).unwrap();
    let mut stuck = j.clone();
    stuck.app = s.installed.clone();
    stuck.dir = staged.dir.clone();
    stuck.from_build = 100;
    stuck.to_build = 300;
    stuck.pid = me; // alive, but not the process that swapped
    stuck.pid_start = start + 1;
    stuck.write(&journal).unwrap();
    assert_eq!(
        install::confirm(&journal, &s.installed, &v("0.1.0", 100)),
        Startup::Nothing
    );
    assert!(!journal.exists() && !staged.dir.exists());
}

/// Security audit H1: a revoked key stays revoked when either state file is lost or damaged.
#[test]
fn revoked_keys_survive_losing_either_state_file() {
    let d = std::env::temp_dir().join(format!("vmu-revoked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let mut m = Remembered {
        sequence: 4,
        ..Default::default()
    };
    m.add_revoked(&[
        "00112233aabbccdd".to_string(),
        "00112233aabbccdd".to_string(),
    ]);
    m.save(&d).unwrap();
    assert_eq!(
        Remembered::load(&d).unwrap().revoked_keys,
        vec!["00112233aabbccdd"]
    );
    std::fs::remove_file(d.join("state.json")).unwrap();
    assert_eq!(
        Remembered::load(&d).unwrap().revoked_keys,
        vec!["00112233aabbccdd"]
    );
    // the state file rebuilt it; now the own file damaged: state.json still holds it
    std::fs::write(d.join("revoked"), b"garbage\n").unwrap();
    let l = Remembered::load(&d).unwrap();
    assert_eq!(l.revoked_keys, vec!["00112233aabbccdd"]);
    assert_eq!(
        std::fs::read_to_string(d.join("revoked")).unwrap(),
        "00112233aabbccdd\n"
    );
    let _ = std::fs::remove_dir_all(&d);
}

// ---------------------------------------------------------------- protocol 2 (P3)

#[test]
fn protocol_0_journal_parses_and_begins_like_confirm() {
    let t = Tmp::new("legacy-p0");
    let apps = t.0.join("Applications");
    let staging = apps.join(".vmmate-update-legacy-1");
    std::fs::create_dir_all(&apps).unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    let installed = matching_bundle(&apps, "0.1.1", 200, install::MAIN_EXE);
    let journal = t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    // Exact JSON shape written by rc builds before protocol 2 (no new fields).
    let legacy = json!({
        "state": "swapped",
        "app": installed,
        "dir": staging,
        "from_version": "0.1.0",
        "from_build": 100,
        "to_version": "0.1.1",
        "to_build": 200,
        "pid": 999_999,
        "pid_start": 0,
        "reason": "",
        "at": install::now_s(),
    });
    std::fs::write(&journal, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();

    let parsed = Journal::read(&journal).unwrap();
    assert_eq!(parsed.protocol, 0);
    assert!(parsed.txn.is_empty());
    assert!(!parsed.rollback);
    assert_eq!((parsed.app_pid, parsed.app_start, parsed.beat), (0, 0, 0));
    assert!(parsed.failed.is_empty());

    assert_eq!(
        install::begin(&journal, &installed, &v("0.1.1", 200), None),
        Startup::Updated {
            from: "0.1.0".into(),
            to: "0.1.1".into(),
        }
    );
    assert_eq!(Journal::read(&journal).unwrap().state, State::Confirmed);
}

#[test]
fn protocol_2_begin_beat_commit_failure_and_recover() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let staged = stage_it(&s, &want).unwrap();
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(staged, &s.installed, &v("0.1.0", 100), &journal, &checks).unwrap();
    assert_eq!(j.protocol, install::PROTOCOL);
    assert_eq!(j.txn.len(), 32);
    assert!(
        j.txn
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );

    // begin records app_pid only when launched_txn matches; mismatched Some returns Nothing
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            None,
            install::installed_candidate_version_matches,
        ),
        Startup::Pending {
            from: "0.1.0".into(),
            to: "0.1.1".into(),
            txn: j.txn.clone(),
            registered: false,
        }
    );
    assert_eq!(Journal::read(&journal).unwrap().app_pid, 0);
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some("wrong"),
            install::installed_candidate_version_matches,
        ),
        Startup::Nothing
    );
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some(""),
            install::installed_candidate_version_matches,
        ),
        Startup::Nothing
    );
    assert_eq!(Journal::read(&journal).unwrap().app_pid, 0);
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some(&j.txn),
            install::installed_candidate_version_matches,
        ),
        Startup::Pending {
            from: "0.1.0".into(),
            to: "0.1.1".into(),
            txn: j.txn.clone(),
            registered: true,
        }
    );
    let after_begin = Journal::read(&journal).unwrap();
    assert_eq!(after_begin.app_pid, std::process::id());
    assert_eq!(
        after_begin.app_start,
        install::process_start(std::process::id()).unwrap()
    );

    // wrong txn changes nothing for beat, report_failure, commit
    install::beat(&journal, "wrong");
    assert_eq!(Journal::read(&journal).unwrap().beat, 0);
    install::report_failure(&journal, "wrong", "bad");
    assert!(Journal::read(&journal).unwrap().failed.is_empty());
    assert!(!install::commit_with(
        &journal,
        "wrong",
        install::installed_candidate_version_matches,
    ));
    assert_eq!(Journal::read(&journal).unwrap().state, State::Swapped);

    // beat increments
    install::beat(&journal, &j.txn);
    install::beat(&journal, &j.txn);
    assert_eq!(Journal::read(&journal).unwrap().beat, 2);

    // report_failure keeps the first reason and caps at 300 chars; begin then returns Recover with txn
    let long_reason = "x".repeat(350);
    install::report_failure(&journal, &j.txn, &long_reason);
    install::report_failure(&journal, &j.txn, "second reason");
    let after_fail = Journal::read(&journal).unwrap();
    assert_eq!(after_fail.failed.len(), 300);
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some(&j.txn),
            install::installed_candidate_version_matches,
        ),
        Startup::Recover { txn: j.txn.clone() }
    );
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            None,
            install::installed_candidate_version_matches,
        ),
        Startup::Recover { txn: j.txn.clone() }
    );

    // commit after rollback=true returns false and leaves state Swapped
    let mut rb = after_fail;
    rb.failed.clear();
    rb.rollback = true;
    rb.write(&journal).unwrap();
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some(&j.txn),
            install::installed_candidate_version_matches,
        ),
        Startup::Recover { txn: j.txn.clone() }
    );
    assert!(!install::commit_with(
        &journal,
        &j.txn,
        install::installed_candidate_version_matches,
    ));
    assert_eq!(Journal::read(&journal).unwrap().state, State::Swapped);
    assert!(j.dir.exists());

    // commit with finisher lock held keeps staging + journal
    rb.rollback = false;
    rb.write(&journal).unwrap();
    let fin = install::finisher_lock(&journal).unwrap();
    assert!(install::finisher_running(&journal));
    assert!(install::commit_with(
        &journal,
        &j.txn,
        install::installed_candidate_version_matches,
    ));
    assert_eq!(Journal::read(&journal).unwrap().state, State::Confirmed);
    assert!(j.dir.exists());
    assert!(journal.exists());
    drop(fin);
    assert!(!install::finisher_running(&journal));

    // commit without finisher lock removes staging + journal
    rb.state = State::Swapped;
    rb.rollback = false;
    rb.write(&journal).unwrap();
    assert!(install::commit_with(
        &journal,
        &j.txn,
        install::installed_candidate_version_matches,
    ));
    assert!(!j.dir.exists());
    assert!(!journal.exists());
}

#[test]
fn lock_journal_times_out_while_held() {
    let t = Tmp::new("jlock");
    let journal = t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let held = install::lock_journal(&journal).unwrap();
    assert!(install::lock_journal_for(&journal, std::time::Duration::from_millis(50)).is_err());
    drop(held);
    assert!(install::lock_journal_for(&journal, std::time::Duration::from_millis(50)).is_ok());
}

fn short_timing() -> Timing {
    Timing {
        confirm_timeout: std::time::Duration::from_secs(5),
        gone_grace: std::time::Duration::from_secs(1),
        hang_after: std::time::Duration::from_secs(1),
        startup_cap: std::time::Duration::from_secs(10),
        settle: std::time::Duration::from_secs(1),
    }
}

#[test]
fn rollback_v2_yields_to_concurrent_confirmed() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();
    // Simulate a running finisher when commit() wins the race: staging and journal stay for
    // rollback_v2 to observe Confirmed and clean up without swapping back.
    let fin = install::finisher_lock(&journal).unwrap();
    assert!(install::commit_with(
        &journal,
        &j.txn,
        install::installed_candidate_version_matches,
    ));
    drop(fin);
    assert_eq!(Journal::read(&journal).unwrap().state, State::Confirmed);
    assert!(j.dir.exists());

    assert_eq!(
        install::rollback_v2(
            &journal,
            &j.txn,
            "stale timeout".into(),
            Launch::Exec,
            &short_timing(),
        ),
        Ok(State::Confirmed)
    );
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 200);
    assert!(!j.dir.exists());
    assert!(!journal.exists());
}

#[test]
fn stale_txn_after_cleanup_and_reinstall_is_inert() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j1 = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();

    // Second install before rollback/cleanup must be refused (including rollback pending/failed).
    assert!(
        install::install(
            stage_it(&s, &want).unwrap(),
            &s.installed,
            &v("0.1.0", 100),
            &journal,
            &checks,
        )
        .is_err()
    );
    let mut owed = j1.clone();
    owed.rollback = true;
    owed.failed = "its self-test failed".into();
    owed.write(&journal).unwrap();
    assert!(
        install::install(
            stage_it(&s, &want).unwrap(),
            &s.installed,
            &v("0.1.0", 100),
            &journal,
            &checks,
        )
        .is_err()
    );

    // Restore the first backup and finish the transaction via cleanup.
    install::swap(&j1.backup(), &j1.app).unwrap();
    let mut rb = owed;
    rb.state = State::RolledBack;
    rb.reason = "its self-test failed".into();
    rb.write(&journal).unwrap();
    assert!(matches!(
        install::begin_with(
            &journal,
            &s.installed,
            &v("0.1.0", 100),
            None,
            install::installed_candidate_version_matches,
        ),
        Startup::RolledBack { .. }
    ));
    assert!(!journal.exists());
    assert!(!j1.dir.exists());
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 100);

    // Re-install the same target version: gets a fresh txn.
    let j2 = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();
    assert_ne!(j1.txn, j2.txn);
    let before = std::fs::read(&journal).unwrap();

    // Every operation carrying the original txn (or missing txn for finish) is inert.
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some(&j1.txn),
            install::installed_candidate_version_matches,
        ),
        Startup::Nothing
    );
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(Journal::read(&journal).unwrap().app_pid, 0);

    assert_eq!(
        install::finish(&journal, Some(&j1.txn), Launch::Exec, &short_timing()),
        Ok(State::Swapped)
    );
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 200);

    assert_eq!(
        install::finish(&journal, None, Launch::Exec, &short_timing()),
        Ok(State::Swapped)
    );
    assert_eq!(std::fs::read(&journal).unwrap(), before);

    assert!(!install::commit_with(
        &journal,
        &j1.txn,
        install::installed_candidate_version_matches,
    ));
    assert_eq!(std::fs::read(&journal).unwrap(), before);

    install::beat(&journal, &j1.txn);
    assert_eq!(std::fs::read(&journal).unwrap(), before);

    install::report_failure(&journal, &j1.txn, "stale failure");
    assert_eq!(std::fs::read(&journal).unwrap(), before);

    assert_eq!(
        install::rollback_v2(
            &journal,
            &j1.txn,
            "stale finisher".into(),
            Launch::Exec,
            &short_timing(),
        ),
        Ok(State::Swapped)
    );
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 200);
}

#[test]
fn finish_returns_immediately_when_finisher_lock_is_held() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();
    let mut held = install::finisher_lock(&journal).unwrap();
    held.bind(&j.txn).unwrap();
    let before = std::fs::read(&journal).unwrap();

    assert_eq!(
        install::finish(&journal, Some(&j.txn), Launch::Exec, &short_timing()),
        Ok(State::Swapped)
    );
    assert_eq!(std::fs::read(&journal).unwrap(), before);

    // Persistent unbound finisher.lock with an explicit v2 txn must error, not return Swapped.
    held.clear().unwrap();
    let err = install::finish(&journal, Some(&j.txn), Launch::Exec, &short_timing()).unwrap_err();
    assert!(err.contains("already running"), "{err}");
    assert_eq!(std::fs::read(&journal).unwrap(), before);
}

#[test]
fn rollback_decision_blocks_later_commit_and_beat() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();
    install::beat(&journal, &j.txn);
    let mut decided = Journal::read(&journal).unwrap();
    assert_eq!(decided.beat, 1);
    decided.rollback = true;
    decided.write(&journal).unwrap();

    assert!(!install::commit_with(
        &journal,
        &j.txn,
        install::installed_candidate_version_matches,
    ));
    install::beat(&journal, &j.txn);
    let after = Journal::read(&journal).unwrap();
    assert_eq!(after.state, State::Swapped);
    assert_eq!(after.beat, 1);
}

#[test]
fn failed_reason_blocks_later_commit_and_beat() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();
    install::beat(&journal, &j.txn);
    install::report_failure(&journal, &j.txn, "its self-test failed");

    assert!(!install::commit_with(
        &journal,
        &j.txn,
        install::installed_candidate_version_matches,
    ));
    install::beat(&journal, &j.txn);
    let after = Journal::read(&journal).unwrap();
    assert_eq!(after.state, State::Swapped);
    assert_eq!(after.beat, 1);
    assert_eq!(after.failed, "its self-test failed");
}

#[test]
fn same_build_start_prefers_new_candidate() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let mut j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.1", 200),
        &journal,
        &checks,
    )
    .unwrap();
    // Swapper already exited, and from_build == to_build: begin must prefer the new candidate
    // rather than deleting the journal as a stuck pre-swap leftover.
    j.pid = 999_999;
    j.pid_start = 1;
    j.write(&journal).unwrap();

    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some(&j.txn),
            install::installed_candidate_version_matches,
        ),
        Startup::Pending {
            from: "0.1.1".into(),
            to: "0.1.1".into(),
            txn: j.txn.clone(),
            registered: true,
        }
    );
    assert!(journal.exists());
    assert!(j.dir.exists());

    // Protocol-0 confirm with from_build == to_build also prefers the new candidate.
    j.protocol = 0;
    j.txn.clear();
    j.write(&journal).unwrap();
    assert_eq!(
        install::confirm(&journal, &s.installed, &want),
        Startup::Updated {
            from: "0.1.1".into(),
            to: "0.1.1".into(),
        }
    );
    assert_eq!(Journal::read(&journal).unwrap().state, State::Confirmed);
}

const STAND_IN: &str = "VMMATE_UPDATE_TEST_STAND_IN";

/// Only a wait, and only in a child of [`a_waiting_rollback_ends_the_idle_controller`].
#[test]
fn stand_in() {
    if std::env::var_os(STAND_IN).is_some() {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// The resident controller stays 300 s after the last call: a rollback asks it to end instead of
/// waiting for that. A copy of this program stands in for it ([`stand_in`]), and killing our own
/// child for its stop.
#[test]
fn a_waiting_rollback_ends_the_idle_controller() {
    let t = Tmp::new("idlectl");
    // not named `.app`: macOS lets nobody change an app that has run
    let app = t.0.join("installed");
    let macos = app.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    for name in [install::CONTROLLER_EXE, install::MAIN_EXE] {
        std::fs::copy(std::env::current_exe().unwrap(), macos.join(name)).unwrap();
    }
    let start = |name: &str| {
        let child = Command::new(macos.join(name))
            .args(["--exact", "tests::stand_in"])
            .env(STAND_IN, "1")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        while install::bundle_processes(&app)
            .iter()
            .all(|(p, _)| *p != child.id() as i32)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        child
    };
    let end = |c: &mut std::process::Child| c.kill().and_then(|()| c.wait()).is_ok();
    let every = Duration::from_secs(1);
    let no_child = || std::io::Error::other("no child");
    let busy = |asks: &mut install::ControllerAsk, n: &mut u32| {
        let ask = || {
            *n += 1;
            Err(no_child())
        };
        asks.busy(&app, (0, 0), every, ask).unwrap().is_some()
    };

    // asked at once, and after that only every `every`
    let mut ctl = start(install::CONTROLLER_EXE);
    let (mut asks, mut n) = (install::ControllerAsk::default(), 0);
    assert!(busy(&mut asks, &mut n) && busy(&mut asks, &mut n));
    assert_eq!(n, 1);
    std::thread::sleep(every);
    assert!(busy(&mut asks, &mut n));
    assert_eq!(n, 2);
    // a request that hangs is not waited for, and is ended when the next one is due
    let (mut asks, t0) = (install::ControllerAsk::default(), Instant::now());
    let hang = || Command::new("/bin/sleep").arg("60").spawn();
    let r = asks.busy(&app, (0, 0), Duration::from_secs(50), hang);
    assert!(r.unwrap().is_some());
    std::thread::sleep(every);
    assert!(busy(&mut asks, &mut n));
    assert!(t0.elapsed() < Duration::from_secs(30));
    assert_eq!(n, 3);
    // a refusal (a Windows program is open) is not waited for
    let t0 = Instant::now();
    install::end_idle_controller_with(&app, Duration::from_secs(30), || false);
    assert!(t0.elapsed() < Duration::from_secs(10));
    assert!(ctl.try_wait().unwrap().is_none());

    // while the app itself runs nothing is asked: it would start the controller again
    let mut main = start(install::MAIN_EXE);
    assert!(busy(&mut Default::default(), &mut n));
    assert_eq!(n, 3);
    install::end_idle_controller_with(&app, every, || panic!("asked"));
    assert!(end(&mut main));

    install::end_idle_controller_with(&app, Duration::from_secs(30), || end(&mut ctl));
    assert!(!busy(&mut Default::default(), &mut n));
    assert_eq!(n, 3);
}

#[test]
fn rollback_bundle_check_prevents_double_swap() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();
    assert_eq!(
        install::check_rollback_bundles(&j),
        Ok(install::RollbackSwap::NeedSwap)
    );

    // Simulate a crash after swap succeeded but before RolledBack was persisted.
    install::swap(&j.backup(), &j.app).unwrap();
    assert_eq!(
        install::check_rollback_bundles(&j),
        Ok(install::RollbackSwap::AlreadySwapped)
    );

    // Mismatched journal builds are refused.
    let mut bad = j.clone();
    bad.to_build = 999;
    assert!(install::check_rollback_bundles(&bad).is_err());
}

#[test]
fn install_check_failure_with_failed_reversal_keeps_backup_and_nonconfirmable_journal() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let staged = stage_it(&s, &want).unwrap();
    let backup_dir = staged.dir.clone();
    let backup_app = staged.app.clone();
    let fail = |_: &Path| -> Result<(), String> { Err("injected-check".into()) };
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: Some(&fail),
    };
    let mut swap_calls = 0usize;
    let mut swap_fn = |a: &Path, b: &Path| {
        swap_calls += 1;
        if swap_calls == 1 {
            install::swap(a, b)
        } else {
            Err("injected-reverse-swap-error".into())
        }
    };
    let mut write_fn = |j: &Journal, p: &Path| j.write(p);
    let mut procs_fn = |_: &Path| Ok(Vec::new());
    let mut ops = install::InstallOps {
        swap: &mut swap_fn,
        write_journal: &mut write_fn,
        procs: &mut procs_fn,
    };
    let err = install::install_with(
        staged,
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
        &mut ops,
    )
    .unwrap_err();
    assert!(
        err.contains("injected-check") && err.contains("injected-reverse-swap-error"),
        "{err}"
    );
    assert!(backup_dir.exists() && backup_app.exists());
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 200);
    assert_eq!(AppVersion::of_bundle(&backup_app).unwrap().build, 100);

    let on_disk = Journal::read(&journal).expect("recoverable journal retained");
    assert_eq!(on_disk.state, State::Swapped);
    assert!(on_disk.rollback);
    assert!(
        on_disk.failed.contains("injected-check"),
        "{}",
        on_disk.failed
    );
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some(&on_disk.txn),
            install::installed_candidate_version_matches,
        ),
        Startup::Recover {
            txn: on_disk.txn.clone()
        }
    );
    assert!(!install::commit_with(
        &journal,
        &on_disk.txn,
        install::installed_candidate_version_matches,
    ));
    install::beat(&journal, &on_disk.txn);
    assert_eq!(Journal::read(&journal).unwrap().beat, 0);
    assert_eq!(
        install::confirm(&journal, &s.installed, &want),
        Startup::Nothing
    );
}

#[test]
fn install_journal_write_failure_keeps_initial_guard_or_preserves_original_error() {
    // 1. Checks succeed, but clearing the initial guard and every post-swap write fail AND reverse
    //    swap fails: initial durable guard remains on disk, unconfirmable and recoverable.
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let staged = stage_it(&s, &want).unwrap();
    let backup_app = staged.app.clone();
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let mut swap_calls = 0usize;
    let mut swap_fn = |a: &Path, b: &Path| {
        swap_calls += 1;
        if swap_calls == 1 {
            install::swap(a, b)
        } else {
            Err("reverse-failed".into())
        }
    };
    let mut write_calls = 0usize;
    let mut write_fn = |j: &Journal, p: &Path| {
        write_calls += 1;
        if write_calls == 1 {
            j.write(p)
        } else {
            Err("disk-full".into())
        }
    };
    let mut procs_fn = |_: &Path| Ok(Vec::new());
    let mut ops = install::InstallOps {
        swap: &mut swap_fn,
        write_journal: &mut write_fn,
        procs: &mut procs_fn,
    };
    let err = install::install_with(
        staged,
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
        &mut ops,
    )
    .unwrap_err();
    assert!(
        err.contains("disk-full") && err.contains("reverse-failed"),
        "{err}"
    );
    assert!(backup_app.exists());
    let on_disk = Journal::read(&journal).expect("initial guarded journal preserved");
    assert_eq!(on_disk.state, State::Swapped);
    assert_eq!(on_disk.failed, install::CHECKS_INCOMPLETE);
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some(&on_disk.txn),
            install::installed_candidate_version_matches,
        ),
        Startup::Recover {
            txn: on_disk.txn.clone()
        }
    );
    assert!(!install::commit_with(
        &journal,
        &on_disk.txn,
        install::installed_candidate_version_matches,
    ));
    install::beat(&journal, &on_disk.txn);
    assert_eq!(Journal::read(&journal).unwrap().beat, 0);
    assert_eq!(
        install::confirm(&journal, &s.installed, &want),
        Startup::Nothing
    );

    // 2. Check fails + post-swap journal write fails + reverse swap SUCCEEDS: original error
    //    and write error are preserved and old app is put back.
    let s2 = setup(200);
    let journal2 = s2.t.0.join("home/update/journal.json");
    let staged2 = stage_it(&s2, &want).unwrap();
    let fail = |_: &Path| -> Result<(), String> { Err("bad-controller".into()) };
    let checks2 = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: Some(&fail),
    };
    let mut write_calls2 = 0usize;
    let mut write_fn2 = |j: &Journal, p: &Path| {
        write_calls2 += 1;
        if write_calls2 == 1 {
            j.write(p)
        } else {
            Err("write-denied".into())
        }
    };
    let mut swap_fn2 = install::swap;
    let mut procs_fn2 = |_: &Path| Ok(Vec::new());
    let mut ops2 = install::InstallOps {
        swap: &mut swap_fn2,
        write_journal: &mut write_fn2,
        procs: &mut procs_fn2,
    };
    let err2 = install::install_with(
        staged2,
        &s2.installed,
        &v("0.1.0", 100),
        &journal2,
        &checks2,
        &mut ops2,
    )
    .unwrap_err();
    assert!(
        err2.contains("bad-controller")
            && err2.contains("put back")
            && err2.contains("write-denied"),
        "{err2}"
    );
    assert_eq!(AppVersion::of_bundle(&s2.installed).unwrap().build, 100);
    assert!(staging_dirs(s2.installed.parent().unwrap()).is_empty());
}

fn set_dir_old(p: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(p.as_os_str().as_bytes()).unwrap();
    let old = (install::now_s().saturating_sub(7200)) as libc::time_t;
    let tv = [
        libc::timeval {
            tv_sec: old,
            tv_usec: 0,
        },
        libc::timeval {
            tv_sec: old,
            tv_usec: 0,
        },
    ];
    // SAFETY: c is NUL-terminated and tv has 2 valid timevals.
    assert_eq!(unsafe { libc::utimes(c.as_ptr(), tv.as_ptr()) }, 0);
}

#[test]
fn cleanup_stale_retains_aged_backup_under_missing_malformed_symlink_and_wrong_home() {
    let s = setup(200);
    let apps = s.installed.parent().unwrap().to_path_buf();
    let aged_backup = apps.join(".vmmate-update-aged-backup");
    std::fs::create_dir_all(aged_backup.join("vmmate.app")).unwrap();
    std::fs::write(aged_backup.join("vmmate.app/marker"), "backup").unwrap();
    let aged_empty = apps.join(".vmmate-update-aged-empty");
    std::fs::create_dir_all(&aged_empty).unwrap();
    set_dir_old(&aged_backup);
    set_dir_old(&aged_empty);

    // 1. Malformed journal: fail closed (neither removed).
    let bad_journal = s.t.0.join("home-bad/update/journal.json");
    std::fs::create_dir_all(bad_journal.parent().unwrap()).unwrap();
    std::fs::write(&bad_journal, b"{broken").unwrap();
    assert!(matches!(
        Journal::read_file(&bad_journal),
        install::JournalFile::Unreadable(_)
    ));
    install::cleanup_stale(&s.installed, &bad_journal);
    assert!(aged_backup.exists() && aged_empty.exists());

    // 2. Symlinked journal: rejected without following, fail closed.
    let sym_journal = s.t.0.join("home-sym/update/journal.json");
    std::fs::create_dir_all(sym_journal.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&bad_journal, &sym_journal).unwrap();
    assert!(matches!(
        Journal::read_file(&sym_journal),
        install::JournalFile::Unreadable(_)
    ));
    install::cleanup_stale(&s.installed, &sym_journal);
    assert!(aged_backup.exists() && aged_empty.exists());

    // 3. Oversized journal (> MAX_JOURNAL_BYTES): bounded read fails closed.
    let big_journal = s.t.0.join("home-big/update/journal.json");
    std::fs::create_dir_all(big_journal.parent().unwrap()).unwrap();
    std::fs::write(
        &big_journal,
        vec![b' '; install::MAX_JOURNAL_BYTES as usize + 64],
    )
    .unwrap();
    assert!(matches!(
        Journal::read_file(&big_journal),
        install::JournalFile::Unreadable(_)
    ));
    install::cleanup_stale(&s.installed, &big_journal);
    assert!(aged_backup.exists() && aged_empty.exists());

    // 4. Missing / wrong-home journal: nonempty aged backup is STILL retained; only empty dir goes.
    let wrong_home_journal = s.t.0.join("other-home/update/journal.json");
    install::cleanup_stale(&s.installed, &wrong_home_journal);
    assert!(aged_backup.join("vmmate.app/marker").exists());
    assert!(!aged_empty.exists());
}

#[test]
fn finisher_status_distinguishes_idle_matching_other_and_lock_error() {
    let t = Tmp::new("finstatus");
    let journal = t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();

    assert_eq!(
        install::finisher_status_for_txn(&journal, "txn-a"),
        Ok(install::FinisherStatus::Idle)
    );

    let mut held = install::finisher_lock_checked(&journal).unwrap();
    // Unbound held lock is ActiveOther.
    assert_eq!(
        install::finisher_status_for_txn(&journal, "txn-a"),
        Ok(install::FinisherStatus::ActiveOther)
    );
    held.bind("txn-a").unwrap();
    assert_eq!(
        install::finisher_status_for_txn(&journal, "txn-a"),
        Ok(install::FinisherStatus::ActiveMatching)
    );
    assert_eq!(
        install::finisher_status_for_txn(&journal, "txn-b"),
        Ok(install::FinisherStatus::ActiveOther)
    );
    assert_eq!(
        install::finisher_status_for_txn(&journal, ""),
        Ok(install::FinisherStatus::ActiveOther)
    );
    drop(held);
    assert_eq!(
        install::finisher_status_for_txn(&journal, "txn-a"),
        Ok(install::FinisherStatus::Idle)
    );

    // Symlinked finisher.lock returns Err (distinct from Held / ActiveMatching).
    let lock_path = journal.parent().unwrap().join("finisher.lock");
    let _ = std::fs::remove_file(&lock_path);
    std::os::unix::fs::symlink("/dev/null", &lock_path).unwrap();
    assert!(install::finisher_status_for_txn(&journal, "txn-a").is_err());
    assert!(matches!(
        install::finisher_lock_checked(&journal),
        Err(install::FinisherLockError::Io(_))
    ));
}

#[test]
fn install_aborts_before_swap_on_proc_enum_error_or_active_bundle_process() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };

    // Seed a terminal journal to prove it is not damaged on pre-swap abort.
    let other_staging = s.installed.parent().unwrap().join(".vmmate-update-prev-1");
    std::fs::create_dir_all(&other_staging).unwrap();
    let prev = Journal {
        state: State::Confirmed,
        app: s.installed.clone(),
        dir: other_staging.clone(),
        from_version: "0.0.9".into(),
        from_build: 90,
        to_version: "0.1.0".into(),
        to_build: 100,
        pid: 999_999,
        pid_start: 1,
        reason: String::new(),
        at: install::now_s(),
        protocol: install::PROTOCOL,
        txn: "prevtxn".into(),
        rollback: false,
        app_pid: 0,
        app_start: 0,
        beat: 0,
        failed: String::new(),
    };
    prev.write(&journal).unwrap();
    let prev_bytes = std::fs::read(&journal).unwrap();

    // 1. Enumeration error aborts safely, removes only own staged dir, leaves journal intact.
    let staged = stage_it(&s, &want).unwrap();
    let staged_dir = staged.dir.clone();
    let mut swap_fn = install::swap;
    let mut write_fn = |j: &Journal, p: &Path| j.write(p);
    let mut procs_err = |_: &Path| Err("proc_listallpids output truncated".into());
    let mut ops = install::InstallOps {
        swap: &mut swap_fn,
        write_journal: &mut write_fn,
        procs: &mut procs_err,
    };
    let e = install::install_with(
        staged,
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
        &mut ops,
    )
    .unwrap_err();
    assert!(e.contains("truncated"), "{e}");
    assert!(!staged_dir.exists());
    assert!(other_staging.exists());
    assert_eq!(std::fs::read(&journal).unwrap(), prev_bytes);
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 100);

    // 2. Active bundle process also aborts safely before swap.
    let staged2 = stage_it(&s, &want).unwrap();
    let staged_dir2 = staged2.dir.clone();
    let mut procs_busy = |app: &Path| Ok(vec![(1234, app.join("Contents/MacOS/vmmate"))]);
    let mut ops2 = install::InstallOps {
        swap: &mut swap_fn,
        write_journal: &mut write_fn,
        procs: &mut procs_busy,
    };
    let e2 = install::install_with(
        staged2,
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
        &mut ops2,
    )
    .unwrap_err();
    assert!(e2.contains("1 other process"), "{e2}");
    assert!(!staged_dir2.exists());
    assert_eq!(std::fs::read(&journal).unwrap(), prev_bytes);
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 100);
}

#[test]
fn known_live_owner_missing_path_counts_as_alive_and_busy() {
    let app = Path::new("/Applications/vmmate.app");
    // Known live owner with matching (pid, start) but failed path lookup stays conservatively alive.
    assert!(install::owner_alive_with(
        42,
        999,
        app,
        |p| (p == 42).then_some(999),
        |_| None,
        |_, _| false,
    ));
    // Known live owner whose path resolves outside the bundle is NOT in the bundle.
    assert!(!install::owner_alive_with(
        42,
        999,
        app,
        |p| (p == 42).then_some(999),
        |_| Some(PathBuf::from("/usr/bin/sleep")),
        |exe, root| exe.starts_with(root),
    ));
    // Dead or reused pid (start mismatch) is NOT alive even if path lookup returns None.
    assert!(!install::owner_alive_with(
        42,
        999,
        app,
        |_| Some(1000),
        |_| None,
        |_, _| true,
    ));
    // bundle_or_owner_busy_with postpones on missing path for known live owner, and on enum error.
    let busy = install::bundle_or_owner_busy_with(
        app,
        (42, 999),
        1,
        |_| Ok(Vec::new()),
        |pid, start, a| {
            install::owner_alive_with(
                pid,
                start,
                a,
                |p| (p == 42).then_some(999),
                |_| None,
                |_, _| false,
            )
        },
    )
    .unwrap();
    assert!(busy.is_some());
    assert!(
        install::bundle_or_owner_busy_with(
            app,
            (42, 999),
            1,
            |_| Err("proc_listallpids failed".into()),
            |_, _, _| false,
        )
        .is_err()
    );
    assert_eq!(
        install::bundle_or_owner_busy_with(app, (42, 999), 1, |_| Ok(Vec::new()), |_, _, _| false,),
        Ok(None)
    );
}

#[test]
fn commit_and_rollback_decision_barrier_ordering() {
    use std::sync::Barrier;

    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let base = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();
    let _fin = install::finisher_lock(&journal).unwrap();

    // 1. Live two-thread barrier race across 20 rounds: exactly one decision wins every time.
    for _ in 0..20 {
        base.write(&journal).unwrap();
        let bar = Arc::new(Barrier::new(2));
        let j1 = journal.clone();
        let t1 = base.txn.clone();
        let b1 = Arc::clone(&bar);
        let h_commit = std::thread::spawn(move || {
            b1.wait();
            install::commit_with(&j1, &t1, install::installed_candidate_version_matches)
        });
        let j2 = journal.clone();
        let t2 = base.txn.clone();
        let b2 = Arc::clone(&bar);
        let h_rb = std::thread::spawn(move || {
            b2.wait();
            install::decide_rollback_v2(&j2, &t2, "timeout")
        });
        let committed = h_commit.join().unwrap();
        let decided = h_rb.join().unwrap().unwrap();
        let final_j = Journal::read(&journal).unwrap();
        if committed {
            assert_eq!(decided, install::RollbackDecision::Confirmed);
            assert_eq!(final_j.state, State::Confirmed);
            assert!(!final_j.rollback);
            assert!(final_j.failed.is_empty());
        } else {
            assert!(matches!(decided, install::RollbackDecision::Decided { .. }));
            assert_eq!(final_j.state, State::Swapped);
            assert!(final_j.rollback);
            assert_eq!(final_j.failed, "timeout");
        }
    }

    // 2. Deterministic forced order A: rollback holds journal.lock first, commit blocks then loses.
    base.write(&journal).unwrap();
    let bar = Arc::new(Barrier::new(2));
    let j1 = journal.clone();
    let t1 = base.txn.clone();
    let b1 = Arc::clone(&bar);
    let lock = install::lock_journal(&journal).unwrap();
    let h_commit = std::thread::spawn(move || {
        b1.wait();
        install::commit_with(&j1, &t1, install::installed_candidate_version_matches)
    });
    bar.wait();
    let mut rb = base.clone();
    rb.rollback = true;
    rb.failed = "hang".into();
    rb.write(&journal).unwrap();
    drop(lock);
    assert!(!h_commit.join().unwrap());
    let after_a = Journal::read(&journal).unwrap();
    assert_eq!(after_a.state, State::Swapped);
    assert!(after_a.rollback);

    // 3. Deterministic forced order B: confirm holds journal.lock first, rollback blocks then yields.
    base.write(&journal).unwrap();
    let bar = Arc::new(Barrier::new(2));
    let j2 = journal.clone();
    let t2 = base.txn.clone();
    let b2 = Arc::clone(&bar);
    let lock = install::lock_journal(&journal).unwrap();
    let h_rb = std::thread::spawn(move || {
        b2.wait();
        install::decide_rollback_v2(&j2, &t2, "stale")
    });
    bar.wait();
    let mut ok = base.clone();
    ok.state = State::Confirmed;
    ok.write(&journal).unwrap();
    drop(lock);
    assert_eq!(
        h_rb.join().unwrap(),
        Ok(install::RollbackDecision::Confirmed)
    );
    assert_eq!(Journal::read(&journal).unwrap().state, State::Confirmed);
}

#[test]
fn rollback_watcher_predicate_rejects_unregistered_and_stale_watchers() {
    let app = PathBuf::from("/Applications/vmmate.app");
    let mut j = Journal {
        state: State::Swapped,
        app: app.clone(),
        dir: PathBuf::from("/Applications/.vmmate-update-1"),
        from_version: "0.1.0".into(),
        from_build: 100,
        to_version: "0.1.1".into(),
        to_build: 200,
        pid: 10,
        pid_start: 100,
        reason: String::new(),
        at: 0,
        protocol: install::PROTOCOL,
        txn: "txncurrent".into(),
        rollback: false,
        app_pid: 55,
        app_start: 555,
        beat: 0,
        failed: String::new(),
    };
    assert_eq!(
        install::watch_decision(Some(&j), &app, "txncurrent", 55, 555),
        install::WatchAction::Continue
    );
    j.rollback = true;
    assert_eq!(
        install::watch_decision(Some(&j), &app, "txncurrent", 55, 555),
        install::WatchAction::ExitRollback
    );
    // Stale txn, wrong pid, reused pid (wrong start), wrong app, missing journal, protocol < 2: Stop.
    assert_eq!(
        install::watch_decision(Some(&j), &app, "txnstale", 55, 555),
        install::WatchAction::Stop
    );
    assert_eq!(
        install::watch_decision(Some(&j), &app, "txncurrent", 56, 555),
        install::WatchAction::Stop
    );
    assert_eq!(
        install::watch_decision(Some(&j), &app, "txncurrent", 55, 556),
        install::WatchAction::Stop
    );
    assert_eq!(
        install::watch_decision(
            Some(&j),
            Path::new("/Other/vmmate.app"),
            "txncurrent",
            55,
            555
        ),
        install::WatchAction::Stop
    );
    assert_eq!(
        install::watch_decision(None, &app, "txncurrent", 55, 555),
        install::WatchAction::Stop
    );
    // Unregistered journal (app_pid == 0): never exits.
    let mut unreg = j.clone();
    unreg.app_pid = 0;
    unreg.app_start = 0;
    assert_eq!(
        install::watch_decision(Some(&unreg), &app, "txncurrent", 55, 555),
        install::WatchAction::Stop
    );
    assert_eq!(
        install::watch_decision(Some(&unreg), &app, "txncurrent", 0, 0),
        install::WatchAction::Stop
    );
    // Terminal states stop watching.
    j.state = State::Confirmed;
    assert_eq!(
        install::watch_decision(Some(&j), &app, "txncurrent", 55, 555),
        install::WatchAction::Stop
    );
    j.state = State::RolledBack;
    assert_eq!(
        install::watch_decision(Some(&j), &app, "txncurrent", 55, 555),
        install::WatchAction::Stop
    );
}

#[test]
fn finisher_lock_and_probe_refuse_hardlink_wrong_owner_and_unavailable_start() {
    let t = Tmp::new("finhardlink");
    let journal = t.0.join("home/update/journal.json");
    let lock_dir = journal.parent().unwrap();
    std::fs::create_dir_all(lock_dir).unwrap();
    let victim = t.0.join("victim.txt");
    let sentinel: &[u8] = b"keep-these-bytes-intact";
    std::fs::write(&victim, sentinel).unwrap();
    let lock_path = lock_dir.join("finisher.lock");
    std::fs::hard_link(&victim, &lock_path).unwrap();

    assert!(matches!(
        install::finisher_lock_checked(&journal),
        Err(install::FinisherLockError::Io(_))
    ));
    assert!(install::finisher_status_for_txn(&journal, "txn-a").is_err());
    assert!(install::finisher_running(&journal));
    assert!(install::finish(&journal, Some("txn-a"), Launch::Exec, &short_timing()).is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), sentinel);

    // Metadata validator enforces regular file, single link, and matching owner.
    assert!(install::validate_finisher_lock_meta(true, 1, 501, 501, &lock_path).is_ok());
    assert!(install::validate_finisher_lock_meta(false, 1, 501, 501, &lock_path).is_err());
    assert!(install::validate_finisher_lock_meta(true, 2, 501, 501, &lock_path).is_err());
    assert!(install::validate_finisher_lock_meta(true, 0, 501, 501, &lock_path).is_err());
    assert!(install::validate_finisher_lock_meta(true, 1, 0, 501, &lock_path).is_err());

    // Unavailable pid_start (None or 0), zero pid, or empty txn fail bind without mutating lock.
    std::fs::remove_file(&lock_path).unwrap();
    std::fs::write(&lock_path, sentinel).unwrap();
    let mut held = install::finisher_lock_checked(&journal).unwrap();
    assert!(
        held.bind_with_start("txn-a", std::process::id(), None)
            .is_err()
    );
    assert!(
        held.bind_with_start("txn-a", std::process::id(), Some(0))
            .is_err()
    );
    assert!(held.bind_with_start("txn-a", 0, Some(12345)).is_err());
    assert!(
        held.bind_with_start("", std::process::id(), Some(12345))
            .is_err()
    );
    drop(held);
    assert_eq!(std::fs::read(&lock_path).unwrap(), sentinel);
}

#[test]
fn idle_finisher_probes_do_not_truncate_only_bound_clears_on_drop() {
    let t = Tmp::new("finprobe");
    let journal = t.0.join("home/update/journal.json");
    let lock_dir = journal.parent().unwrap();
    std::fs::create_dir_all(lock_dir).unwrap();
    let lock_path = lock_dir.join("finisher.lock");
    let sentinel: &[u8] = b"preexisting-sentinel";
    std::fs::write(&lock_path, sentinel).unwrap();

    assert_eq!(
        install::finisher_status_for_txn(&journal, "txn-a"),
        Ok(install::FinisherStatus::Idle)
    );
    assert_eq!(std::fs::read(&lock_path).unwrap(), sentinel);

    assert!(!install::finisher_running(&journal));
    assert_eq!(std::fs::read(&lock_path).unwrap(), sentinel);

    {
        let _idle = install::finisher_lock_checked(&journal).unwrap();
    }
    assert_eq!(std::fs::read(&lock_path).unwrap(), sentinel);

    {
        let _idle = install::finisher_lock(&journal).unwrap();
    }
    assert_eq!(std::fs::read(&lock_path).unwrap(), sentinel);

    // Only a bound finisher clears metadata on drop.
    let mut bound = install::finisher_lock_checked(&journal).unwrap();
    bound.bind("txn-a").unwrap();
    assert_eq!(
        install::finisher_status_for_txn(&journal, "txn-a"),
        Ok(install::FinisherStatus::ActiveMatching)
    );
    assert!(!std::fs::read(&lock_path).unwrap().is_empty());
    drop(bound);
    assert!(std::fs::read(&lock_path).unwrap().is_empty());
    assert_eq!(
        install::finisher_status_for_txn(&journal, "txn-a"),
        Ok(install::FinisherStatus::Idle)
    );
}

#[test]
fn finish_handoff_orders_journal_lock_before_finisher_bind_and_install_overlap_fails_fast() {
    use std::sync::Barrier;

    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let lock_path = journal.parent().unwrap().join("finisher.lock");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();

    // 1. While recover_update_with holds journal.lock, a starting finish() waits on journal.lock
    //    without grabbing an unbound finisher.lock first (no spurious ActiveOther). Once
    //    journal.lock is released, finish_acquire binds finisher.lock BEFORE releasing
    //    journal.lock, so the next journal.lock holder immediately sees ActiveMatching.
    let bar = Arc::new(Barrier::new(2));
    let (bound_tx, bound_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let jlock = install::lock_journal(&journal).unwrap();
    let j1 = journal.clone();
    let txn1 = j.txn.clone();
    let b1 = Arc::clone(&bar);
    let h = std::thread::spawn(move || {
        b1.wait();
        match install::finish_acquire(&j1, Some(&txn1)) {
            Ok(install::FinishAcquire::Ready(got, fin)) => {
                let res = if got.txn == txn1 {
                    Ok(())
                } else {
                    Err("txn mismatch".into())
                };
                let _ = bound_tx.send(res);
                let _ = release_rx.recv();
                drop(fin);
            }
            Ok(_) => {
                let _ = bound_tx.send(Err("unexpected FinishAcquire state".into()));
            }
            Err(e) => {
                let _ = bound_tx.send(Err(e));
            }
        }
    });
    bar.wait();
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(
        install::finisher_status_for_txn(&journal, &j.txn),
        Ok(install::FinisherStatus::Idle)
    );
    drop(jlock);

    bound_rx.recv().unwrap().unwrap();
    {
        let _jlock2 = install::lock_journal(&journal).unwrap();
        assert_eq!(
            install::finisher_status_for_txn(&journal, &j.txn),
            Ok(install::FinisherStatus::ActiveMatching)
        );
    }
    let _ = release_tx.send(());
    h.join().unwrap();
    assert_eq!(
        install::finisher_status_for_txn(&journal, &j.txn),
        Ok(install::FinisherStatus::Idle)
    );
    assert!(std::fs::read(&lock_path).unwrap().is_empty());

    // 2. Public finish() also waits on journal.lock before touching finisher.lock.
    let bar2 = Arc::new(Barrier::new(2));
    let jlock = install::lock_journal(&journal).unwrap();
    let j2 = journal.clone();
    let txn2 = j.txn.clone();
    let b2 = Arc::clone(&bar2);
    let h2 = std::thread::spawn(move || {
        b2.wait();
        install::finish(&j2, Some(&txn2), Launch::Exec, &short_timing())
    });
    bar2.wait();
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(
        install::finisher_status_for_txn(&journal, &j.txn),
        Ok(install::FinisherStatus::Idle)
    );
    let mut rb = j.clone();
    rb.state = State::RolledBack;
    rb.write(&journal).unwrap();
    drop(jlock);
    assert_eq!(h2.join().unwrap(), Ok(State::RolledBack));

    // 3. Overlapping install refuses immediately without waiting for an active install's
    //    journal.lock, and discards its own staging directory.
    let jlock = install::lock_journal(&journal).unwrap();
    let fin = install::finisher_lock_checked(&journal).unwrap();
    let staged = stage_it(&s, &want).unwrap();
    let staged_dir = staged.dir.clone();
    let t0 = std::time::Instant::now();
    let err =
        install::install(staged, &s.installed, &v("0.1.0", 100), &journal, &checks).unwrap_err();
    assert!(err.contains("already in progress"), "{err}");
    assert!(t0.elapsed() < std::time::Duration::from_secs(2));
    assert!(!staged_dir.exists());
    drop(fin);
    drop(jlock);
}

#[test]
fn protocol_2_explicit_txn_finisher_is_inert_on_legacy_journal() {
    let t = Tmp::new("legacy-txn");
    let apps = t.0.join("Applications");
    let app = apps.join("vmmate.app");
    let staging = apps.join(".vmmate-update-legacy-1");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::create_dir_all(staging.join("vmmate.app")).unwrap();
    let journal = t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let lock_path = journal.parent().unwrap().join("finisher.lock");
    let sentinel: &[u8] = b"keep-sentinel";
    std::fs::write(&lock_path, sentinel).unwrap();

    let mut legacy = Journal {
        state: State::Swapped,
        app: app.clone(),
        dir: staging.clone(),
        from_version: "0.1.0".into(),
        from_build: 100,
        to_version: "0.1.1".into(),
        to_build: 200,
        pid: 999_999,
        pid_start: 1,
        reason: String::new(),
        at: 1_700_000_000,
        protocol: 0,
        txn: String::new(),
        rollback: false,
        app_pid: 0,
        app_start: 0,
        beat: 0,
        failed: String::new(),
    };
    legacy.write(&journal).unwrap();
    let before = std::fs::read(&journal).unwrap();

    // Explicit expected_txn (non-empty or empty) on a protocol < 2 journal must be inert before
    // legacy dispatch, leaving journal, staging, and finisher.lock untouched.
    assert_eq!(
        install::finish(
            &journal,
            Some("stale-p2-txn"),
            Launch::Exec,
            &short_timing()
        ),
        Ok(State::Swapped)
    );
    assert_eq!(
        install::finish(&journal, Some(""), Launch::Exec, &short_timing()),
        Ok(State::Swapped)
    );
    assert!(matches!(
        install::finish_acquire(&journal, Some("stale-p2-txn")),
        Ok(install::FinishAcquire::Done(State::Swapped))
    ));
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(std::fs::read(&lock_path).unwrap(), sentinel);
    assert!(staging.exists());

    // Legitimate legacy None txn still acquires and clears finisher metadata.
    match install::finish_acquire(&journal, None).unwrap() {
        install::FinishAcquire::Ready(got, fin) => {
            assert_eq!(got.protocol, 0);
            assert_eq!(got.dir, staging);
            assert!(std::fs::read(&lock_path).unwrap().is_empty());
            drop(fin);
        }
        _ => panic!("expected FinishAcquire::Ready for legacy None txn"),
    }

    // Even when legacy journal is Confirmed, explicit expected_txn stays inert (Done(Swapped)),
    // while None observes Confirmed.
    legacy.state = State::Confirmed;
    legacy.write(&journal).unwrap();
    assert!(matches!(
        install::finish_acquire(&journal, Some("stale-p2-txn")),
        Ok(install::FinishAcquire::Done(State::Swapped))
    ));
    assert!(matches!(
        install::finish_acquire(&journal, None),
        Ok(install::FinishAcquire::Done(State::Confirmed))
    ));
}

#[test]
fn legacy_rollback_is_serialized_and_inert_after_confirmation_or_replacement() {
    use std::sync::Barrier;

    let t = Tmp::new("legacy-rb");
    let apps = t.0.join("Applications");
    let app = apps.join("vmmate.app");
    let staging = apps.join(".vmmate-update-legacy-1");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::create_dir_all(staging.join("vmmate.app")).unwrap();
    let journal = t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();

    let legacy = Journal {
        state: State::Swapped,
        app: app.clone(),
        dir: staging.clone(),
        from_version: "0.1.0".into(),
        from_build: 100,
        to_version: "0.1.1".into(),
        to_build: 200,
        pid: 999_999,
        pid_start: 1,
        reason: String::new(),
        at: 1_700_000_000,
        protocol: 0,
        txn: String::new(),
        rollback: false,
        app_pid: 0,
        app_start: 0,
        beat: 0,
        failed: String::new(),
    };

    // 1. Serialized under journal.lock: concurrent legacy confirmation wins over stale rollback
    //    without checking bundles, scanning processes, swapping, or signalling a launch.
    legacy.write(&journal).unwrap();
    let bar = Arc::new(Barrier::new(2));
    let lock = install::lock_journal(&journal).unwrap();
    let j_path = journal.clone();
    let orig = legacy.clone();
    let b = Arc::clone(&bar);
    let h = std::thread::spawn(move || {
        b.wait();
        install::rollback_legacy_with(
            &j_path,
            &orig,
            "stale timeout".into(),
            |_| panic!("must not check bundles after confirmation"),
            |_| panic!("must not scan processes after confirmation"),
            |_, _| panic!("must not swap after confirmation"),
        )
    });
    bar.wait();
    let mut confirmed = legacy.clone();
    confirmed.state = State::Confirmed;
    confirmed.at = legacy.at + 5;
    confirmed.write(&journal).unwrap();
    drop(lock);
    assert_eq!(
        h.join().unwrap(),
        Ok(install::LegacyRollbackOutcome::Confirmed)
    );
    assert!(!journal.exists());
    assert!(!staging.exists());

    // 2. Stale legacy rollback after journal replacement by a protocol-2 txn is inert.
    std::fs::create_dir_all(staging.join("vmmate.app")).unwrap();
    let p2_staging = apps.join(".vmmate-update-p2-2");
    std::fs::create_dir_all(p2_staging.join("vmmate.app")).unwrap();
    let p2 = Journal {
        dir: p2_staging.clone(),
        protocol: install::PROTOCOL,
        txn: "0123456789abcdef0123456789abcdef".into(),
        at: legacy.at + 20,
        ..legacy.clone()
    };
    p2.write(&journal).unwrap();
    let p2_bytes = std::fs::read(&journal).unwrap();
    assert_eq!(
        install::rollback_legacy_with(
            &journal,
            &legacy,
            "stale timeout".into(),
            |_| panic!("must not check bundles on replaced journal"),
            |_| panic!("must not scan processes on replaced journal"),
            |_, _| panic!("must not swap on replaced journal"),
        ),
        Ok(install::LegacyRollbackOutcome::Ignore)
    );
    assert_eq!(std::fs::read(&journal).unwrap(), p2_bytes);
    assert!(staging.exists());

    // 3. Stale legacy rollback after journal replacement by another legacy journal is inert.
    let newer_legacy = Journal {
        dir: p2_staging,
        at: legacy.at + 30,
        ..legacy.clone()
    };
    newer_legacy.write(&journal).unwrap();
    let newer_bytes = std::fs::read(&journal).unwrap();
    assert_eq!(
        install::rollback_legacy_with(
            &journal,
            &legacy,
            "stale timeout".into(),
            |_| panic!("must not check bundles on newer legacy journal"),
            |_| panic!("must not scan processes on newer legacy journal"),
            |_, _| panic!("must not swap on newer legacy journal"),
        ),
        Ok(install::LegacyRollbackOutcome::Ignore)
    );
    assert_eq!(std::fs::read(&journal).unwrap(), newer_bytes);

    // 4. Fail closed on unreadable journal, bundle mismatch, process scan error, or busy procs.
    std::fs::write(&journal, b"{broken").unwrap();
    let err = install::rollback_legacy_with(
        &journal,
        &legacy,
        "did not start".into(),
        |_| panic!("must not check bundles on unreadable journal"),
        |_| panic!("must not scan processes on unreadable journal"),
        |_, _| panic!("must not swap on unreadable journal"),
    )
    .unwrap_err();
    assert!(err.contains("unreadable journal"), "{err}");

    legacy.write(&journal).unwrap();
    let err = install::rollback_legacy_with(
        &journal,
        &legacy,
        "did not start".into(),
        |_| Err("bundle mismatch".into()),
        |_| panic!("must not scan processes after bundle refusal"),
        |_, _| panic!("must not swap after bundle refusal"),
    )
    .unwrap_err();
    assert!(err.contains("rollback refused"), "{err}");
    assert_eq!(Journal::read(&journal).unwrap().state, State::Swapped);

    let err = install::rollback_legacy_with(
        &journal,
        &legacy,
        "did not start".into(),
        |_| Ok(install::RollbackSwap::NeedSwap),
        |_| Err("proc_listallpids truncated".into()),
        |_, _| panic!("must not swap on proc scan error"),
    )
    .unwrap_err();
    assert!(err.contains("rollback postponed"), "{err}");
    assert_eq!(Journal::read(&journal).unwrap().state, State::Swapped);

    let err = install::rollback_legacy_with(
        &journal,
        &legacy,
        "did not start".into(),
        |_| Ok(install::RollbackSwap::NeedSwap),
        |a| Ok(vec![(42, a.join("Contents/MacOS/vmmate"))]),
        |_, _| panic!("must not swap while bundle process runs"),
    )
    .unwrap_err();
    assert!(err.contains("rollback postponed"), "{err}");
    assert_eq!(Journal::read(&journal).unwrap().state, State::Swapped);

    // 5. Actual rollback succeeds: NeedSwap swaps once and records RolledBack; AlreadySwapped
    //    records RolledBack without swapping; repeating on RolledBack does not relaunch.
    let mut swapped = false;
    assert_eq!(
        install::rollback_legacy_with(
            &journal,
            &legacy,
            "did not start".into(),
            |_| Ok(install::RollbackSwap::NeedSwap),
            |_| Ok(Vec::new()),
            |from, to| {
                assert_eq!(from, legacy.backup().as_path());
                assert_eq!(to, legacy.app.as_path());
                swapped = true;
                Ok(())
            },
        ),
        Ok(install::LegacyRollbackOutcome::RolledBack(app.clone()))
    );
    assert!(swapped);
    let after = Journal::read(&journal).unwrap();
    assert_eq!(after.state, State::RolledBack);
    assert_eq!(after.reason, "did not start");

    assert_eq!(
        install::rollback_legacy_with(
            &journal,
            &legacy,
            "repeat".into(),
            |_| panic!("must not check bundles once RolledBack"),
            |_| panic!("must not scan processes once RolledBack"),
            |_, _| panic!("must not swap once RolledBack"),
        ),
        Ok(install::LegacyRollbackOutcome::AlreadyRolledBack)
    );

    legacy.write(&journal).unwrap();
    assert_eq!(
        install::rollback_legacy_with(
            &journal,
            &legacy,
            "already swapped".into(),
            |_| Ok(install::RollbackSwap::AlreadySwapped),
            |_| Ok(Vec::new()),
            |_, _| panic!("must not double-swap"),
        ),
        Ok(install::LegacyRollbackOutcome::RolledBack(app))
    );
    let after2 = Journal::read(&journal).unwrap();
    assert_eq!(after2.state, State::RolledBack);
    assert_eq!(after2.reason, "already swapped");
}

#[test]
fn stale_prelock_own_from_preserves_swapped_backup_and_cleans_true_stuck_orientation() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let old = v("0.1.0", 100);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let mut j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &old,
        &journal,
        &checks,
    )
    .unwrap();
    // Simulate swapper swapped (installed=to 200, backup=from 100) and crashed before clearing
    // the pre-swap guard; an older process observed stale pre-lock own=from (100) before waiting
    // on journal.lock.
    j.pid = 999_999;
    j.pid_start = 1;
    j.failed = install::CHECKS_INCOMPLETE.into();
    j.write(&journal).unwrap();
    let before = std::fs::read(&journal).unwrap();

    assert_eq!(
        install::begin(&journal, &s.installed, &old, None),
        Startup::Nothing
    );
    assert_eq!(
        install::confirm(&journal, &s.installed, &old),
        Startup::Nothing
    );
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert!(j.backup().exists());
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 200);
    assert_eq!(AppVersion::of_bundle(&j.backup()).unwrap().build, 100);

    // Uncertainty control (unreadable/corrupt backup Info.plist): preserve both journal & backup.
    let plist = j.backup().join("Contents/Info.plist");
    let saved_plist = std::fs::read(&plist).unwrap();
    std::fs::write(&plist, b"not a plist").unwrap();
    assert_eq!(
        install::begin(&journal, &s.installed, &old, None),
        Startup::Nothing
    );
    assert!(journal.exists() && j.backup().exists());
    std::fs::write(&plist, &saved_plist).unwrap();

    // True stuck orientation control: installed=from (100), backup=to (200), dead swapper.
    install::swap(&j.backup(), &j.app).unwrap();
    assert_eq!(
        install::check_rollback_bundles(&j),
        Ok(install::RollbackSwap::AlreadySwapped)
    );
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &old,
            None,
            install::installed_candidate_version_matches,
        ),
        Startup::Nothing
    );
    assert!(!journal.exists() && !j.dir.exists());
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 100);
}

#[test]
fn install_with_respects_exclusive_home_lease_and_nested_shared_leases_without_initial_update_dir()
{
    let s = setup(200);
    let home = s.t.0.join("home");
    let journal = home.join("update/journal.json");
    let want = v("0.1.1", 200);
    let old = v("0.1.0", 100);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    assert!(!home.exists());

    // 1. Remove Data holds exclusive home lease before `home/` or `update/` exist: direct
    //    install refuses before creating `update/` or swapping and discards its staging dir.
    let excl = install::acquire_home_lease(&home, true).unwrap();
    let staged = stage_it(&s, &want).unwrap();
    let staged_dir = staged.dir.clone();
    let err = install::install(staged, &s.installed, &old, &journal, &checks).unwrap_err();
    assert!(err.contains("removing its data"), "{err}");
    assert!(!staged_dir.exists());
    assert!(!home.join("update").exists());
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 100);
    drop(excl);

    // 2. Outer shared lease (CliBackend::update_install) + nested shared lease in install_with
    //    succeeds, while blocking an exclusive Remove Data lease throughout.
    let outer_shared = install::acquire_home_lease(&home, false).unwrap();
    assert_eq!(
        install::acquire_home_lease(&home, true).err(),
        Some(install::HomeLeaseError::Busy)
    );
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &old,
        &journal,
        &checks,
    )
    .unwrap();
    assert_eq!(j.state, State::Swapped);
    assert_eq!(
        install::acquire_home_lease(&home, true).err(),
        Some(install::HomeLeaseError::Busy)
    );
    drop(outer_shared);
    let _excl_after = install::acquire_home_lease(&home, true).unwrap();

    // 3. Hardlinked sidecar lock is rejected without mutating victim file.
    drop(_excl_after);
    let lock_path = install::home_lock_path(&home).unwrap();
    std::fs::remove_file(&lock_path).unwrap();
    let victim = s.t.0.join("victim-home-lock.txt");
    std::fs::write(&victim, b"untouched").unwrap();
    std::fs::hard_link(&victim, &lock_path).unwrap();
    assert!(matches!(
        install::acquire_home_lease(&home, false),
        Err(install::HomeLeaseError::Io(_))
    ));
    assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
}

#[test]
fn finish_acquire_suppresses_matching_retries_transient_and_reports_mismatched_contention() {
    use std::sync::Barrier;

    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();

    // 1. Verifiably matching active holder immediately suppresses duplicate.
    let mut matching = install::finisher_lock_checked(&journal).unwrap();
    matching.bind(&j.txn).unwrap();
    let t0 = std::time::Instant::now();
    assert!(matches!(
        install::finish_acquire_with(
            &journal,
            Some(&j.txn),
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(100),
            Journal::read_file,
        ),
        Ok(install::FinishAcquire::Done(State::Swapped))
    ));
    assert!(t0.elapsed() < std::time::Duration::from_millis(100));
    drop(matching);

    // 2. Persistent mismatched active holder reports Err instead of silently returning Swapped.
    let mut other = install::finisher_lock_checked(&journal).unwrap();
    other.bind("txn-different").unwrap();
    let err = match install::finish_acquire_with(
        &journal,
        Some(&j.txn),
        std::time::Duration::from_millis(60),
        std::time::Duration::from_millis(60),
        Journal::read_file,
    ) {
        Err(e) => e,
        Ok(_) => panic!("mismatched active holder must return Err"),
    };
    assert!(err.contains("already running"), "{err}");
    drop(other);

    // 3. Transient contention on finisher.lock recovers within bounded retry (releasing
    //    journal.lock between attempts) and acquires Ready.
    let mut transient = install::finisher_lock_checked(&journal).unwrap();
    transient.bind("txn-brief").unwrap();
    let bar = Arc::new(Barrier::new(2));
    let b1 = Arc::clone(&bar);
    let h = std::thread::spawn(move || {
        b1.wait();
        std::thread::sleep(std::time::Duration::from_millis(40));
        drop(transient);
    });
    bar.wait();
    match install::finish_acquire_with(
        &journal,
        Some(&j.txn),
        std::time::Duration::from_millis(500),
        std::time::Duration::from_millis(100),
        Journal::read_file,
    ) {
        Ok(install::FinishAcquire::Ready(got, fin)) => {
            assert_eq!(got.txn, j.txn);
            drop(fin);
        }
        Ok(_) => panic!("expected FinishAcquire::Ready after transient contention cleared"),
        Err(e) => panic!("unexpected error after transient contention: {e}"),
    }
    h.join().unwrap();

    // 4. Ordering regression: while journal.lock is held, an overlapping install never takes
    //    finisher.lock outside journal.lock.
    let jlock = install::lock_journal(&journal).unwrap();
    let staged = stage_it(&s, &want).unwrap();
    let bar2 = Arc::new(Barrier::new(2));
    let b2 = Arc::clone(&bar2);
    let j_for_install = journal.clone();
    let app_for_install = s.installed.clone();
    let h_inst = std::thread::spawn(move || {
        let policy = adhoc_policy();
        let checks = install::Checks {
            policy: &policy,
            run_controller: false,
            extra: None,
        };
        b2.wait();
        install::install(
            staged,
            &app_for_install,
            &v("0.1.0", 100),
            &j_for_install,
            &checks,
        )
    });
    bar2.wait();
    std::thread::sleep(std::time::Duration::from_millis(60));
    assert_eq!(
        install::finisher_status_for_txn(&journal, &j.txn),
        Ok(install::FinisherStatus::Idle)
    );
    let err = h_inst.join().unwrap().unwrap_err();
    assert!(err.contains("already in progress"), "{err}");
    drop(jlock);

    // 5. CleanConfirmed binds the matching txn on finisher.lock while held so duplicates see
    //    ActiveMatching and drop clears finisher.lock cleanly.
    let mut conf = j.clone();
    conf.state = State::Confirmed;
    conf.write(&journal).unwrap();
    match install::finish_acquire_with(
        &journal,
        Some(&j.txn),
        std::time::Duration::from_millis(100),
        std::time::Duration::from_millis(100),
        Journal::read_file,
    ) {
        Ok(install::FinishAcquire::CleanConfirmed(got_txn, fin)) => {
            assert_eq!(got_txn, j.txn);
            assert_eq!(
                install::finisher_status_for_txn(&journal, &j.txn),
                Ok(install::FinisherStatus::ActiveMatching)
            );
            drop(fin);
        }
        Ok(_) => panic!("expected FinishAcquire::CleanConfirmed"),
        Err(e) => panic!("unexpected error for CleanConfirmed: {e}"),
    }
    assert_eq!(
        install::finisher_status_for_txn(&journal, &j.txn),
        Ok(install::FinisherStatus::Idle)
    );
}

#[test]
fn begin_rejects_explicit_txn_on_legacy_journal_and_confirm_requires_write_success() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let mut legacy = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();
    legacy.protocol = 0;
    legacy.txn.clear();
    legacy.write(&journal).unwrap();
    let before = std::fs::read(&journal).unwrap();

    // 1. Explicit txn (non-empty, empty, or non-UTF-8 via parse_txn_env) must be rejected before
    //    legacy dispatch.
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some("stale-p2-txn"),
            install::installed_candidate_version_matches,
        ),
        Startup::Nothing
    );
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            Some(""),
            install::installed_candidate_version_matches,
        ),
        Startup::Nothing
    );
    use std::os::unix::ffi::OsStringExt;
    assert_eq!(install::parse_txn_env(None), None);
    assert_eq!(
        install::parse_txn_env(Some(std::ffi::OsString::from("txn-1"))),
        Some("txn-1".into())
    );
    let non_utf8 = install::parse_txn_env(Some(std::ffi::OsString::from_vec(vec![0xff, 0xfe])));
    assert_eq!(non_utf8.as_deref(), Some(""));
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            non_utf8.as_deref(),
            install::installed_candidate_version_matches,
        ),
        Startup::Nothing
    );
    assert_eq!(std::fs::read(&journal).unwrap(), before);

    // 2. Injected failed write in confirm_locked_with must NOT report Updated.
    let mut candidate = legacy.clone();
    let (st, dir) = install::confirm_locked_with(
        &mut candidate,
        &journal,
        &want,
        install::installed_candidate_version_matches,
        |_, _| Err("injected disk full".into()),
    );
    assert_eq!(st, Startup::Nothing);
    assert_eq!(dir, None);
    assert_eq!(candidate.state, State::Swapped);
    assert_eq!(std::fs::read(&journal).unwrap(), before);

    // 3. Genuine None on legacy journal confirms and persists Confirmed.
    assert_eq!(
        install::begin_with(
            &journal,
            &s.installed,
            &want,
            None,
            install::installed_candidate_version_matches,
        ),
        Startup::Updated {
            from: "0.1.0".into(),
            to: "0.1.1".into(),
        }
    );
    assert_eq!(Journal::read(&journal).unwrap().state, State::Confirmed);
}

#[test]
fn transient_journal_read_errors_retry_and_persistent_errors_surface() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();

    // 1. Rollback watcher stays alive on Unreadable, then exits on Valid(rollback=true), and
    //    stops only on genuine Missing.
    let mut rb_j = j.clone();
    rb_j.app_pid = 77;
    rb_j.app_start = 777;
    rb_j.rollback = true;
    assert_eq!(
        install::watch_file_decision(
            &install::JournalFile::Unreadable("transient EIO".into()),
            &s.installed,
            &j.txn,
            77,
            777,
        ),
        install::WatchAction::Continue
    );
    assert_eq!(
        install::watch_file_decision(
            &install::JournalFile::Valid(Box::new(rb_j.clone())),
            &s.installed,
            &j.txn,
            77,
            777,
        ),
        install::WatchAction::ExitRollback
    );
    assert_eq!(
        install::watch_file_decision(
            &install::JournalFile::Missing,
            &s.installed,
            &j.txn,
            77,
            777,
        ),
        install::WatchAction::Stop
    );

    // 2. Finisher monitor retries transient Unreadable then observes rollback; persistent
    //    Unreadable surfaces Err (never MissingOrSuperseded / Swapped).
    let mut calls = 0usize;
    let out = install::monitor_v2_with(
        &journal,
        &j.txn,
        0,
        &short_timing(),
        std::time::Duration::from_millis(200),
        std::time::Duration::from_millis(10),
        |_| {
            calls += 1;
            if calls <= 2 {
                install::JournalFile::Unreadable("transient read error".into())
            } else {
                install::JournalFile::Valid(Box::new(rb_j.clone()))
            }
        },
        |_, _, _| true,
        |_| Ok(Vec::new()),
    )
    .unwrap();
    assert_eq!(
        out,
        install::MonitorOutcome::Rollback("the update was undone".into())
    );
    assert!(calls >= 3);

    let err = install::monitor_v2_with(
        &journal,
        &j.txn,
        0,
        &short_timing(),
        std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(10),
        |_| install::JournalFile::Unreadable("persistent EIO".into()),
        |_, _, _| true,
        |_| Ok(Vec::new()),
    )
    .unwrap_err();
    assert!(err.contains("persistent EIO"), "{err}");

    // 3. decide_rollback_v2_with retries transient Unreadable, surfaces persistent Unreadable.
    let mut d_calls = 0usize;
    let dec = install::decide_rollback_v2_with(
        &journal,
        &j.txn,
        "hang",
        std::time::Duration::from_millis(200),
        std::time::Duration::from_millis(10),
        |p| {
            d_calls += 1;
            if d_calls <= 2 {
                install::JournalFile::Unreadable("transient".into())
            } else {
                Journal::read_file(p)
            }
        },
    )
    .unwrap();
    assert!(matches!(dec, install::RollbackDecision::Decided { .. }));

    let d_err = install::decide_rollback_v2_with(
        &journal,
        &j.txn,
        "hang",
        std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(10),
        |_| install::JournalFile::Unreadable("persistent decision EIO".into()),
    )
    .unwrap_err();
    assert!(d_err.contains("persistent decision EIO"), "{d_err}");

    // 4. finish_acquire_with surfaces persistent Unreadable as Err.
    let a_err = match install::finish_acquire_with(
        &journal,
        Some(&j.txn),
        std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(50),
        |_| install::JournalFile::Unreadable("persistent acquire EIO".into()),
    ) {
        Err(e) => e,
        Ok(_) => panic!("persistent Unreadable must fail finish_acquire"),
    };
    assert!(a_err.contains("persistent acquire EIO"), "{a_err}");
}

#[test]
fn rollback_v2_retries_final_under_lock_busy_within_same_settle_deadline() {
    let s = setup(200);
    let journal = s.t.0.join("home/update/journal.json");
    let want = v("0.1.1", 200);
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &v("0.1.0", 100),
        &journal,
        &checks,
    )
    .unwrap();

    // 1. Unlocked check sees clear (call 1), final under-lock check sees transient reopen (call 2),
    //    then releases journal.lock and retries within the SAME settle deadline until clear
    //    (calls 3 & 4), revalidating and swapping once.
    let mut busy_calls = 0usize;
    let mut swaps = 0usize;
    let mut launches = 0usize;
    let t = Timing {
        settle: std::time::Duration::from_millis(400),
        ..short_timing()
    };
    let st = install::rollback_v2_with(
        &journal,
        &j.txn,
        "hang".into(),
        Launch::Exec,
        &t,
        std::time::Duration::from_millis(100),
        std::time::Duration::from_millis(15),
        Journal::read_file,
        install::check_rollback_bundles,
        |_, _| {
            busy_calls += 1;
            if busy_calls == 2 {
                assert!(
                    install::lock_journal_for(&journal, std::time::Duration::from_millis(10))
                        .is_err(),
                    "final check must run under journal.lock"
                );
                Ok(Some("1 processes still run from the new version".into()))
            } else {
                if busy_calls == 3 {
                    assert!(
                        install::lock_journal_for(&journal, std::time::Duration::from_millis(10))
                            .is_ok(),
                        "journal.lock must be released between retry iterations"
                    );
                }
                Ok(None)
            }
        },
        |from, to| {
            swaps += 1;
            install::swap(from, to)
        },
        |_, _, _, _| {
            launches += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(st, State::RolledBack);
    assert_eq!(busy_calls, 4);
    assert_eq!(swaps, 1);
    assert_eq!(launches, 1);
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 100);
    assert_eq!(Journal::read(&journal).unwrap().state, State::RolledBack);

    // 2. Persistent final under-lock busy past the same settle deadline postpones without
    //    swapping: alternate unlocked clear -> locked busy so the locked scan is exercised on
    //    every iteration, verify lock acquire/release, and bound retries against deadline resets.
    install::swap(&j.backup(), &j.app).unwrap();
    j.write(&journal).unwrap();
    let mut swaps2 = 0usize;
    let mut calls2 = 0usize;
    let mut unlocked_clear_hits = 0usize;
    let mut locked_busy_hits = 0usize;
    let t_short = Timing {
        settle: std::time::Duration::from_millis(120),
        ..short_timing()
    };
    let err = install::rollback_v2_with(
        &journal,
        &j.txn,
        "hang".into(),
        Launch::Exec,
        &t_short,
        std::time::Duration::from_millis(100),
        std::time::Duration::from_millis(15),
        Journal::read_file,
        |_| Ok(install::RollbackSwap::NeedSwap),
        |_, _| {
            calls2 += 1;
            if calls2 % 2 == 1 {
                assert!(
                    install::lock_journal_for(&journal, std::time::Duration::ZERO).is_ok(),
                    "unlocked scan must run with journal.lock released"
                );
                unlocked_clear_hits += 1;
                Ok(None)
            } else {
                assert!(
                    install::lock_journal_for(&journal, std::time::Duration::ZERO).is_err(),
                    "final scan must run under journal.lock"
                );
                locked_busy_hits += 1;
                assert!(
                    locked_busy_hits <= 40,
                    "final under-lock busy exceeded settle deadline bound (possible deadline reset)"
                );
                Ok(Some("1 processes still run".into()))
            }
        },
        |_, _| {
            swaps2 += 1;
            Ok(())
        },
        |_, _, _, _| Ok(()),
    )
    .unwrap_err();
    assert!(err.contains("rollback postponed"), "{err}");
    assert_eq!(swaps2, 0);
    assert!(
        locked_busy_hits >= 2,
        "expected multiple under-lock retries within settle deadline, got {locked_busy_hits}"
    );
    assert_eq!(unlocked_clear_hits, locked_busy_hits);
    let after2 = Journal::read(&journal).unwrap();
    assert_eq!(after2.state, State::Swapped);
    assert!(after2.rollback);
}

#[test]
fn public_install_check_and_download_respect_exclusive_home_lease_and_private_dir_mode() {
    use std::os::unix::fs::PermissionsExt;

    let s = setup(200);
    let key = TestSigner::generate().unwrap();
    let c = cfg(&s.t, "http://127.0.0.1:9", &key);
    let home = s.t.0.join("home");
    let old = v("0.1.0", 100);
    let want = v("0.1.1", 200);
    let rel = Release {
        version: want.clone(),
        url: "http://127.0.0.1:9/u/vmmate-new.zip".into(),
        size: 1024,
        sha256: [0u8; 32],
        installed_size: 1 << 20,
        bundle_id: TEST_ID.into(),
        team_id: "FK4W6G9MQH".into(),
        min_macos: (15, 0),
        notes: "test".into(),
    };
    assert!(!home.exists());

    // 1. Under exclusive home lease, public install / check / download refuse BEFORE creating
    //    `<home>/update`, and install discards its staged directory.
    let excl = install::acquire_home_lease(&home, true).unwrap();
    let staged = stage_it(&s, &want).unwrap();
    let staged_dir = staged.dir.clone();
    let err = crate::install(&c, staged, &s.installed, &old, None).unwrap_err();
    assert!(err.contains("removing its data"), "{err}");
    assert!(!staged_dir.exists());
    assert!(!c.state_dir.exists());
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 100);

    let err = crate::check(&c, &old, install::now_s()).unwrap_err();
    assert!(err.contains("removing its data"), "{err}");
    assert!(!c.state_dir.exists());

    let err = crate::download(&c, &rel, &|_, _| {}, &|| false).unwrap_err();
    assert!(err.contains("removing its data"), "{err}");
    assert!(!c.state_dir.exists());
    drop(excl);

    // 2. If `private_dir` fails inside `install_with` (state_dir is a file, not a dir), staged
    //    is discarded cleanly.
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(&c.state_dir, b"not-a-dir").unwrap();
    let staged2 = stage_it(&s, &want).unwrap();
    let staged2_dir = staged2.dir.clone();
    assert!(crate::install(&c, staged2, &s.installed, &old, None).is_err());
    assert!(!staged2_dir.exists());
    assert_eq!(AppVersion::of_bundle(&s.installed).unwrap().build, 100);
    std::fs::remove_file(&c.state_dir).unwrap();

    // 3. When created inside `install_with` after the shared lease, state_dir gets mode 0700.
    let checks = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let j = install::install(
        stage_it(&s, &want).unwrap(),
        &s.installed,
        &old,
        &c.journal_path(),
        &checks,
    )
    .unwrap();
    assert_eq!(j.state, State::Swapped);
    assert_eq!(
        std::fs::metadata(&c.state_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

#[test]
fn known_live_owner_unresolved_canonicalization_counts_as_unknown_busy() {
    let t = Tmp::new("canon-owner");
    let app = t.0.join("vmmate.app");
    let inside_exe = app.join("Contents/MacOS/vmmate-statusbar");
    std::fs::create_dir_all(inside_exe.parent().unwrap()).unwrap();
    std::fs::write(&inside_exe, b"bin").unwrap();
    let outside_exe = t.0.join("other-tool");
    std::fs::write(&outside_exe, b"bin").unwrap();
    let missing_exe = t.0.join("gone/exe");
    let missing_app = t.0.join("gone.app");

    assert!(install::path_in_or_unknown_bundle(&inside_exe, &app));
    assert!(!install::path_in_or_unknown_bundle(&outside_exe, &app));
    // Unresolved exe or app canonicalization fails closed as unknown/busy (never outside).
    assert!(install::path_in_or_unknown_bundle(&missing_exe, &app));
    assert!(install::path_in_or_unknown_bundle(
        &outside_exe,
        &missing_app
    ));

    assert!(install::owner_alive_with(
        42,
        999,
        &app,
        |p| (p == 42).then_some(999),
        |_| Some(missing_exe.clone()),
        install::path_in_or_unknown_bundle,
    ));
    assert!(install::owner_alive_with(
        42,
        999,
        &missing_app,
        |p| (p == 42).then_some(999),
        |_| Some(outside_exe.clone()),
        install::path_in_or_unknown_bundle,
    ));
    assert!(!install::owner_alive_with(
        42,
        999,
        &app,
        |p| (p == 42).then_some(999),
        |_| Some(outside_exe.clone()),
        install::path_in_or_unknown_bundle,
    ));
}

/// A bundle whose regular main executable is an unmodified copy of the running test binary
/// (same kernel cdhash as `current_exe()`), for exercising the real running-image identity check.
fn matching_bundle(dir: &Path, short: &str, build: u64, exe_name: &str) -> PathBuf {
    let app = dir.join("vmmate.app");
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    std::fs::create_dir_all(app.join("Contents/Resources")).unwrap();
    let macos = app.join("Contents/MacOS");
    std::fs::copy(std::env::current_exe().unwrap(), macos.join(exe_name)).unwrap();
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>{exe_name}</string>
<key>CFBundleIdentifier</key><string>{TEST_ID}</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>{short}</string>
<key>CFBundleVersion</key><string>{build}</string>
</dict></plist>
"#
        ),
    )
    .unwrap();
    app
}

fn swapped_journal(
    app: &Path,
    dir: &Path,
    from: (&str, u64),
    to: (&str, u64),
    txn: &str,
) -> Journal {
    Journal {
        state: State::Swapped,
        app: app.to_path_buf(),
        dir: dir.to_path_buf(),
        from_version: from.0.into(),
        from_build: from.1,
        to_version: to.0.into(),
        to_build: to.1,
        pid: 999_999,
        pid_start: 1,
        reason: String::new(),
        at: install::now_s(),
        protocol: install::PROTOCOL,
        txn: txn.into(),
        rollback: false,
        app_pid: 0,
        app_start: 0,
        beat: 0,
        failed: String::new(),
    }
}

#[test]
fn running_image_binding_blocks_stale_old_process_and_revalidates_at_commit() {
    let t = Tmp::new("img-bind");
    let apps = t.0.join("Applications");
    let staging = apps.join(".vmmate-update-img-1");
    std::fs::create_dir_all(&apps).unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    let journal = t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();

    // 1. Stale own=to vs old executing after exchange: installed holds the NEW re-signed bundle
    //    (distinct signed cdhash != running image), backup holds the OLD running image.
    let installed = bundle(&apps, "0.1.1", 200);
    let _backup = matching_bundle(&staging, "0.1.0", 100, install::MAIN_EXE);
    let j = swapped_journal(
        &installed,
        &staging,
        ("0.1.0", 100),
        ("0.1.1", 200),
        "0123456789abcdef0123456789abcdef",
    );
    j.write(&journal).unwrap();
    let want = v("0.1.1", 200);

    // Production begin (both manual restart None and Some(txn)) and commit must reject the old
    // executing image even when supplied stale own=to read from the new plist.
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Nothing
    );
    assert_eq!(
        install::begin(&journal, &installed, &want, Some(&j.txn)),
        Startup::Nothing
    );
    let after = Journal::read(&journal).unwrap();
    assert_eq!(after.state, State::Swapped);
    assert_eq!(after.app_pid, 0);
    assert!(!install::commit(&journal, &j.txn));
    assert_eq!(Journal::read(&journal).unwrap().state, State::Swapped);
    assert!(j.backup().exists());

    // Legacy (protocol 0) production begin also rejects the mismatched executing image.
    let mut legacy = j.clone();
    legacy.protocol = 0;
    legacy.txn.clear();
    legacy.write(&journal).unwrap();
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Nothing
    );
    assert_eq!(Journal::read(&journal).unwrap().state, State::Swapped);

    // 2. Genuine matching installed image: manual restart (None), finisher launch (Some(txn)),
    //    recovery (Recover), commit, branded vmmate-statusbar layout, and legacy confirm all work.
    std::fs::remove_dir_all(&installed).unwrap();
    std::fs::remove_dir_all(&staging).unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    let installed = matching_bundle(&apps, "0.1.1", 200, install::MAIN_EXE);
    let _backup = bundle(&staging, "0.1.0", 100);
    j.write(&journal).unwrap();

    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Pending {
            from: "0.1.0".into(),
            to: "0.1.1".into(),
            txn: j.txn.clone(),
            registered: false,
        }
    );
    assert_eq!(
        install::begin(&journal, &installed, &want, Some(&j.txn)),
        Startup::Pending {
            from: "0.1.0".into(),
            to: "0.1.1".into(),
            txn: j.txn.clone(),
            registered: true,
        }
    );
    assert_eq!(Journal::read(&journal).unwrap().app_pid, std::process::id());

    let mut rb = j.clone();
    rb.rollback = true;
    rb.write(&journal).unwrap();
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Recover { txn: j.txn.clone() }
    );

    j.write(&journal).unwrap();
    assert!(install::commit(&journal, &j.txn));
    assert!(!journal.exists() && !staging.exists());

    // Branded layout (CFBundleExecutable = vmmate-statusbar regular file, vmmate-statusbar link).
    std::fs::remove_dir_all(&installed).unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    let installed = matching_bundle(&apps, "0.1.1", 200, "vmmate-statusbar");
    let _backup = bundle(&staging, "0.1.0", 100);
    j.write(&journal).unwrap();
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Pending {
            from: "0.1.0".into(),
            to: "0.1.1".into(),
            txn: j.txn.clone(),
            registered: false,
        }
    );
    assert!(install::commit(&journal, &j.txn));
    assert!(!journal.exists() && !staging.exists());

    // Legacy (protocol 0) confirms when executing image matches installed candidate.
    std::fs::create_dir_all(&staging).unwrap();
    let _backup = bundle(&staging, "0.1.0", 100);
    legacy.write(&journal).unwrap();
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Updated {
            from: "0.1.0".into(),
            to: "0.1.1".into(),
        }
    );
    assert_eq!(Journal::read(&journal).unwrap().state, State::Confirmed);

    // 3. Uncertain image rejection (fail closed): symlinked main exe, missing exe, non-Mach-O,
    //    symlinked Info.plist, and installed short version mismatch.
    std::fs::remove_dir_all(&installed).unwrap();
    let installed = matching_bundle(&apps, "0.1.1", 200, install::MAIN_EXE);
    let exe = installed.join("Contents/MacOS").join(install::MAIN_EXE);
    let outside_exe = t.0.join("outside-matching-exe");
    std::fs::copy(std::env::current_exe().unwrap(), &outside_exe).unwrap();

    // (a) Symlinked main executable pointing to matching image is rejected.
    std::fs::remove_file(&exe).unwrap();
    std::os::unix::fs::symlink(&outside_exe, &exe).unwrap();
    j.write(&journal).unwrap();
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Nothing
    );
    assert!(!install::commit(&journal, &j.txn));

    // (b) Missing main executable is rejected.
    std::fs::remove_file(&exe).unwrap();
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Nothing
    );
    assert!(!install::commit(&journal, &j.txn));

    // (c) Unsigned / non-Mach-O main executable is rejected.
    std::fs::write(&exe, b"not signed").unwrap();
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Nothing
    );
    assert!(!install::commit(&journal, &j.txn));

    // (d) Symlinked Info.plist is rejected even with matching regular executable.
    std::fs::copy(&outside_exe, &exe).unwrap();
    let plist = installed.join("Contents/Info.plist");
    let outside_plist = t.0.join("outside-Info.plist");
    std::fs::copy(&plist, &outside_plist).unwrap();
    std::fs::remove_file(&plist).unwrap();
    std::os::unix::fs::symlink(&outside_plist, &plist).unwrap();
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Nothing
    );
    assert!(!install::commit(&journal, &j.txn));
    std::fs::remove_file(&plist).unwrap();
    std::fs::copy(&outside_plist, &plist).unwrap();

    // (e) Installed version text mismatch (same build, matching cdhash) is rejected.
    let mut bad_ver = j.clone();
    bad_ver.to_version = "0.1.2".into();
    bad_ver.write(&journal).unwrap();
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Nothing
    );
    assert!(!install::commit(&journal, &bad_ver.txn));

    // 4. Commit revalidation: begin grants Pending on matching image, then installed executable
    //    changes to a distinct signed cdhash before commit -> commit returns false.
    let other_dir = t.0.join("other-signed");
    std::fs::create_dir_all(&other_dir).unwrap();
    let other_signed = bundle(&other_dir, "0.1.1", 200);
    j.write(&journal).unwrap();
    assert_eq!(
        install::begin(&journal, &installed, &want, None),
        Startup::Pending {
            from: "0.1.0".into(),
            to: "0.1.1".into(),
            txn: j.txn.clone(),
            registered: false,
        }
    );
    std::fs::copy(
        other_signed.join("Contents/MacOS").join(install::MAIN_EXE),
        &exe,
    )
    .unwrap();
    assert!(!install::commit(&journal, &j.txn));
    assert_eq!(Journal::read(&journal).unwrap().state, State::Swapped);
    assert!(staging.exists());
}

#[test]
fn home_removal_serializes_with_beat_finisher_commit_failure_and_keeps_deleted_dir_absent() {
    use std::sync::Barrier;

    let t = Tmp::new("home-rem-race");
    let apps = t.0.join("Applications");
    let staging = apps.join(".vmmate-update-rem-1");
    std::fs::create_dir_all(&apps).unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    let installed = bundle(&apps, "0.1.1", 200);
    let _backup = bundle(&staging, "0.1.0", 100);
    let home = t.0.join("home");
    let update_dir = home.join("update");
    let journal = update_dir.join("journal.json");
    std::fs::create_dir_all(&update_dir).unwrap();
    let j = swapped_journal(
        &installed,
        &staging,
        ("0.1.0", 100),
        ("0.1.1", 200),
        "fedcba9876543210fedcba9876543210",
    );
    j.write(&journal).unwrap();
    let before = std::fs::read(&journal).unwrap();

    // 1. Ordering A: Removal holds exclusive home lease first; beat, report_failure, commit, and
    //    delayed finisher all refuse without mutating journal or creating locks, while the
    //    read-only watcher does not strand on contention.
    let excl = install::acquire_home_lease(&home, true).unwrap();
    assert_eq!(
        install::watch_file_decision(&Journal::read_file(&journal), &installed, &j.txn, 0, 0),
        install::WatchAction::Stop
    );
    let bar = Arc::new(Barrier::new(5));
    let (j1, t1, b1) = (journal.clone(), j.txn.clone(), Arc::clone(&bar));
    let h_beat = std::thread::spawn(move || {
        b1.wait();
        install::beat(&j1, &t1);
    });
    let (j2, t2, b2) = (journal.clone(), j.txn.clone(), Arc::clone(&bar));
    let h_fail = std::thread::spawn(move || {
        b2.wait();
        install::report_failure(&j2, &t2, "late failure");
    });
    let (j3, t3, b3) = (journal.clone(), j.txn.clone(), Arc::clone(&bar));
    let h_commit = std::thread::spawn(move || {
        b3.wait();
        install::commit_with(&j3, &t3, |_| Ok(()))
    });
    let (j4, t4, b4) = (journal.clone(), j.txn.clone(), Arc::clone(&bar));
    let h_fin = std::thread::spawn(move || {
        b4.wait();
        install::finish(&j4, Some(&t4), Launch::Exec, &short_timing())
    });
    bar.wait();
    h_beat.join().unwrap();
    h_fail.join().unwrap();
    assert!(!h_commit.join().unwrap());
    let fin_err = h_fin.join().unwrap().unwrap_err();
    assert!(fin_err.contains("removing its data"), "{fin_err}");
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert!(!update_dir.join("journal.lock").exists());
    assert!(!update_dir.join("finisher.lock").exists());

    // Delete home under the exclusive lease, then release it. Subsequent delayed non-install
    // journal/finisher calls must leave `<home>` and `<home>/update` completely absent.
    std::fs::remove_dir_all(&home).unwrap();
    drop(excl);
    assert!(!home.exists());

    install::beat(&journal, &j.txn);
    install::report_failure(&journal, &j.txn, "post-removal failure");
    assert!(!install::commit_with(&journal, &j.txn, |_| Ok(())));
    assert_eq!(
        install::begin_with(&journal, &installed, &v("0.1.1", 200), None, |_| Ok(())),
        Startup::Nothing
    );
    assert!(install::finish(&journal, Some(&j.txn), Launch::Exec, &short_timing()).is_err());
    assert!(install::lock_journal(&journal).is_err());
    assert!(install::finisher_lock_checked(&journal).is_err());
    assert!(!home.exists());
    assert!(!update_dir.exists());

    // 2. Ordering B: JournalLock and FinisherLock each retain the shared home lease so removal
    //    is blocked while either is held (including after finish_acquire drops JournalLock).
    std::fs::create_dir_all(&update_dir).unwrap();
    j.write(&journal).unwrap();

    let jlock = install::lock_journal(&journal).unwrap();
    let bar_b1 = Arc::new(Barrier::new(2));
    let (home_b1, b_b1) = (home.clone(), Arc::clone(&bar_b1));
    let h_rem1 = std::thread::spawn(move || {
        b_b1.wait();
        install::acquire_home_lease(&home_b1, true).err()
    });
    bar_b1.wait();
    assert_eq!(h_rem1.join().unwrap(), Some(install::HomeLeaseError::Busy));
    drop(jlock);
    drop(install::acquire_home_lease(&home, true).unwrap());

    let fin = match install::finish_acquire(&journal, Some(&j.txn)).unwrap() {
        install::FinishAcquire::Ready(_, fin) => fin,
        _ => panic!("expected FinishAcquire::Ready"),
    };
    let bar_b2 = Arc::new(Barrier::new(2));
    let (home_b2, b_b2) = (home.clone(), Arc::clone(&bar_b2));
    let h_rem2 = std::thread::spawn(move || {
        b_b2.wait();
        install::acquire_home_lease(&home_b2, true).err()
    });
    bar_b2.wait();
    assert_eq!(h_rem2.join().unwrap(), Some(install::HomeLeaseError::Busy));
    drop(fin);
    drop(install::acquire_home_lease(&home, true).unwrap());
}

#[test]
fn install_with_unlink_failure_preserves_pair_and_allows_already_swapped_cleanup() {
    let want = v("0.1.1", 200);
    let old = v("0.1.0", 100);

    // 1. Forward swap fails + unlink fails (PermissionDenied): both errors surfaced, journal and
    //    staging preserved as a matched pair, and later start after swapper exits cleans both.
    let s1 = setup(200);
    let journal1 = s1.t.0.join("home/update/journal.json");
    let staged1 = stage_it(&s1, &want).unwrap();
    let staged1_dir = staged1.dir.clone();
    let checks1 = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: None,
    };
    let mut swap_fail = |_: &Path, _: &Path| Err("injected-forward-swap".into());
    let mut write_ok = |j: &Journal, p: &Path| j.write(p);
    let mut procs_ok = |_: &Path| Ok(Vec::new());
    let mut ops1 = install::InstallOps {
        swap: &mut swap_fail,
        write_journal: &mut write_ok,
        procs: &mut procs_ok,
    };
    let mut unlink_fail = |_: &Path| -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "injected-unlink-denied",
        ))
    };
    let err1 = install::install_with_unlink(
        staged1,
        &s1.installed,
        &old,
        &journal1,
        &checks1,
        &mut ops1,
        &mut unlink_fail,
    )
    .unwrap_err();
    assert!(
        err1.contains("injected-forward-swap") && err1.contains("injected-unlink-denied"),
        "{err1}"
    );
    assert!(journal1.exists() && staged1_dir.exists());
    assert_eq!(AppVersion::of_bundle(&s1.installed).unwrap().build, 100);
    assert_eq!(
        AppVersion::of_bundle(&staged1_dir.join(install::BUNDLE_DIR))
            .unwrap()
            .build,
        200
    );
    let mut stuck1 = Journal::read(&journal1).unwrap();
    assert_eq!(stuck1.state, State::Swapped);
    assert_eq!(stuck1.failed, install::CHECKS_INCOMPLETE);
    stuck1.pid = 999_999;
    stuck1.pid_start = 1;
    stuck1.write(&journal1).unwrap();
    assert_eq!(
        install::begin_with(
            &journal1,
            &s1.installed,
            &old,
            None,
            install::installed_candidate_version_matches,
        ),
        Startup::Nothing
    );
    assert!(!journal1.exists() && !staged1_dir.exists());

    // 1b. Forward swap fails + unlink returns NotFound: staging is discarded, original error only.
    let staged1b = stage_it(&s1, &want).unwrap();
    let staged1b_dir = staged1b.dir.clone();
    let mut unlink_not_found = |p: &Path| -> std::io::Result<()> {
        let _ = std::fs::remove_file(p);
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "already-gone",
        ))
    };
    let err1b = install::install_with_unlink(
        staged1b,
        &s1.installed,
        &old,
        &journal1,
        &checks1,
        &mut ops1,
        &mut unlink_not_found,
    )
    .unwrap_err();
    assert_eq!(err1b, "injected-forward-swap");
    assert!(!staged1b_dir.exists());

    // 2. Checks fail + post-swap journal write fails + reverse swap succeeds + unlink fails:
    //    check, write, and unlink errors all surfaced, pair preserved, and later start cleans up.
    let s2 = setup(200);
    let journal2 = s2.t.0.join("home/update/journal.json");
    let staged2 = stage_it(&s2, &want).unwrap();
    let staged2_dir = staged2.dir.clone();
    let fail_check = |_: &Path| -> Result<(), String> { Err("injected-check".into()) };
    let checks2 = install::Checks {
        policy: &adhoc_policy(),
        run_controller: false,
        extra: Some(&fail_check),
    };
    let mut write_calls2 = 0usize;
    let mut write_fail2 = |j: &Journal, p: &Path| {
        write_calls2 += 1;
        if write_calls2 == 1 {
            j.write(p)
        } else {
            Err("injected-write-err".into())
        }
    };
    let mut swap_real = install::swap;
    let mut ops2 = install::InstallOps {
        swap: &mut swap_real,
        write_journal: &mut write_fail2,
        procs: &mut procs_ok,
    };
    let err2 = install::install_with_unlink(
        staged2,
        &s2.installed,
        &old,
        &journal2,
        &checks2,
        &mut ops2,
        &mut unlink_fail,
    )
    .unwrap_err();
    assert!(
        err2.contains("injected-check")
            && err2.contains("put back")
            && err2.contains("injected-write-err")
            && err2.contains("injected-unlink-denied"),
        "{err2}"
    );
    assert!(journal2.exists() && staged2_dir.exists());
    assert_eq!(AppVersion::of_bundle(&s2.installed).unwrap().build, 100);
    assert_eq!(
        AppVersion::of_bundle(&staged2_dir.join(install::BUNDLE_DIR))
            .unwrap()
            .build,
        200
    );
    let mut stuck2 = Journal::read(&journal2).unwrap();
    stuck2.pid = 999_999;
    stuck2.pid_start = 1;
    stuck2.write(&journal2).unwrap();
    assert_eq!(
        install::begin_with(
            &journal2,
            &s2.installed,
            &old,
            None,
            install::installed_candidate_version_matches,
        ),
        Startup::Nothing
    );
    assert!(!journal2.exists() && !staged2_dir.exists());

    // 2b. Checks fail + journal write succeeds + reverse swap succeeds + unlink fails:
    //     check + unlink error surfaced, pair preserved, cleaned up after swapper gone.
    let staged2b = stage_it(&s2, &want).unwrap();
    let staged2b_dir = staged2b.dir.clone();
    let mut ops2b = install::InstallOps {
        swap: &mut swap_real,
        write_journal: &mut write_ok,
        procs: &mut procs_ok,
    };
    let err2b = install::install_with_unlink(
        staged2b,
        &s2.installed,
        &old,
        &journal2,
        &checks2,
        &mut ops2b,
        &mut unlink_fail,
    )
    .unwrap_err();
    assert!(
        err2b.contains("injected-check")
            && err2b.contains("put back")
            && err2b.contains("injected-unlink-denied"),
        "{err2b}"
    );
    assert!(journal2.exists() && staged2b_dir.exists());
    let mut stuck2b = Journal::read(&journal2).unwrap();
    assert!(stuck2b.rollback);
    stuck2b.pid = 999_999;
    stuck2b.pid_start = 1;
    stuck2b.write(&journal2).unwrap();
    assert_eq!(
        install::begin_with(
            &journal2,
            &s2.installed,
            &old,
            None,
            install::installed_candidate_version_matches,
        ),
        Startup::Nothing
    );
    assert!(!journal2.exists() && !staged2b_dir.exists());

    // 2c. Checks fail + reverse swap succeeds + unlink returns NotFound: staging discarded cleanly.
    let staged2c = stage_it(&s2, &want).unwrap();
    let staged2c_dir = staged2c.dir.clone();
    let err2c = install::install_with_unlink(
        staged2c,
        &s2.installed,
        &old,
        &journal2,
        &checks2,
        &mut ops2b,
        &mut unlink_not_found,
    )
    .unwrap_err();
    assert!(
        err2c.contains("injected-check")
            && err2c.contains("put back")
            && !err2c.contains("could not remove update journal"),
        "{err2c}"
    );
    assert!(!staged2c_dir.exists());
}

fn rolled_back_journal(
    app: &Path,
    dir: &Path,
    from: (&str, u64),
    to: (&str, u64),
    protocol: u32,
    txn: &str,
) -> Journal {
    let reason = "the new version did not start";
    Journal {
        state: State::RolledBack,
        reason: reason.into(),
        protocol,
        rollback: protocol >= 2,
        failed: if protocol >= 2 {
            reason.into()
        } else {
            String::new()
        },
        ..swapped_journal(app, dir, from, to, txn)
    }
}

#[test]
fn rolled_back_journal_rejects_wrong_image_and_delivers_single_notice_to_restored_image() {
    let t = Tmp::new("rb-img-bind");
    let apps = t.0.join("Applications");
    std::fs::create_dir_all(&apps).unwrap();
    let journal = t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();

    let from_v = v("0.1.0", 100);
    let to_v = v("0.1.1", 200);

    for (label, protocol, txn, exe_name) in [
        (
            "p2",
            install::PROTOCOL,
            "0123456789abcdef0123456789abcdef",
            install::MAIN_EXE,
        ),
        ("legacy", 0, "", "vmmate-statusbar"),
    ] {
        let staging = apps.join(format!(".vmmate-update-rb-{label}"));
        let _ = std::fs::remove_dir_all(apps.join("vmmate.app"));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging).unwrap();

        // Finisher restored `from` (distinct re-signed binary != running test binary) and wrote
        // `RolledBack`; the running test binary represents the paused failed candidate UI (`to`).
        let installed = bundle(&apps, "0.1.0", 100);
        let _backup = matching_bundle(&staging, "0.1.1", 200, install::MAIN_EXE);
        let j = rolled_back_journal(
            &installed,
            &staging,
            ("0.1.0", 100),
            ("0.1.1", 200),
            protocol,
            txn,
        );
        j.write(&journal).unwrap();
        let saved = std::fs::read(&journal).unwrap();

        // 1. Paused failed candidate UI resumes reading stale own=from after swap: positively
        //    wrong running image gets Superseded and preserves journal + staging.
        assert_eq!(
            install::begin(&journal, &installed, &from_v, None),
            Startup::Superseded,
            "{label}: paused own=from"
        );
        assert_eq!(std::fs::read(&journal).unwrap(), saved, "{label}");
        assert!(staging.exists() && j.backup().exists(), "{label}");

        // 2. Failed candidate UI that read own=to before swap also gets Superseded and preserves
        //    journal + staging (for protocol 2 both direct None and matching Some(txn)).
        assert_eq!(
            install::begin(&journal, &installed, &to_v, None),
            Startup::Superseded,
            "{label}: pre-swap own=to"
        );
        if protocol >= 2 {
            assert_eq!(
                install::begin(&journal, &installed, &to_v, Some(txn)),
                Startup::Superseded,
                "{label}: matching txn own=to"
            );
        }
        assert_eq!(std::fs::read(&journal).unwrap(), saved, "{label}");
        assert!(staging.exists() && j.backup().exists(), "{label}");

        // 3. Existing explicit txn rules are preserved: legacy rejects any Some(_), protocol 2
        //    rejects mismatched/empty explicit txn without consuming or returning Superseded.
        assert_eq!(
            install::begin(&journal, &installed, &from_v, Some("other-txn")),
            Startup::Nothing,
            "{label}: mismatched txn"
        );
        assert_eq!(
            install::begin(&journal, &installed, &from_v, Some("")),
            Startup::Nothing,
            "{label}: empty txn"
        );
        assert_eq!(std::fs::read(&journal).unwrap(), saved, "{label}");
        assert!(staging.exists(), "{label}");

        // 4. Genuine restored app (matching kernel cdhash at regular installed main exe, covering
        //    both legacy vmmate-statusbar and branded vmmate-statusbar layouts) consumes
        //    RolledBack once, unlinks journal, cleans staging, and then becomes inert.
        std::fs::remove_dir_all(&installed).unwrap();
        let installed = matching_bundle(&apps, "0.1.0", 100, exe_name);
        assert_eq!(
            install::begin(&journal, &installed, &from_v, None),
            Startup::RolledBack {
                version: "0.1.0".into(),
                reason: "the new version did not start".into(),
            },
            "{label}: genuine restored caller"
        );
        assert!(!journal.exists(), "{label}");
        assert!(!staging.exists(), "{label}");

        assert_eq!(
            install::begin(&journal, &installed, &from_v, None),
            Startup::Nothing,
            "{label}: second start inert"
        );
    }
}

#[test]
fn rolled_back_journal_preserves_state_on_unlink_failure_version_mismatch_and_uncertainty() {
    let t = Tmp::new("rb-uncertain");
    let apps = t.0.join("Applications");
    std::fs::create_dir_all(&apps).unwrap();
    let journal = t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let outside_exe = t.0.join("outside-matching-exe");
    std::fs::copy(std::env::current_exe().unwrap(), &outside_exe).unwrap();

    let from_v = v("0.1.0", 100);

    for (label, protocol, txn) in [
        ("p2", install::PROTOCOL, "fedcba9876543210fedcba9876543210"),
        ("legacy", 0, ""),
    ] {
        let staging = apps.join(format!(".vmmate-update-rb-unc-{label}"));
        let _ = std::fs::remove_dir_all(apps.join("vmmate.app"));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging).unwrap();
        let installed = matching_bundle(&apps, "0.1.0", 100, install::MAIN_EXE);
        let _backup = bundle(&staging, "0.1.1", 200);
        let j = rolled_back_journal(
            &installed,
            &staging,
            ("0.1.0", 100),
            ("0.1.1", 200),
            protocol,
            txn,
        );
        j.write(&journal).unwrap();
        let saved = std::fs::read(&journal).unwrap();

        // 1. Journal unlink failure on genuine restored image: no notice, no staging cleanup,
        //    journal and staging both preserved.
        assert_eq!(
            install::begin_with_unlink(&journal, &installed, &from_v, None, |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected-unlink-denied",
                ))
            }),
            Startup::Nothing,
            "{label}: unlink denied"
        );
        assert_eq!(std::fs::read(&journal).unwrap(), saved, "{label}");
        assert!(staging.exists() && j.backup().exists(), "{label}");

        // 2. Stale / unrelated terminal RolledBack journal: installed app has a different
        //    version or build (whether matching or distinct image) -> Nothing, never Superseded,
        //    and journal + staging preserved.
        for (tag, short, build, distinct) in [
            ("newer-matching", "0.2.0", 300, false),
            ("newer-distinct", "0.2.0", 300, true),
            ("same-build-diff-ver-matching", "0.1.9", 100, false),
            ("same-build-diff-ver-distinct", "0.1.9", 100, true),
        ] {
            std::fs::remove_dir_all(&installed).unwrap();
            let installed_other = if distinct {
                bundle(&apps, short, build)
            } else {
                matching_bundle(&apps, short, build, install::MAIN_EXE)
            };
            assert_eq!(
                install::begin(&journal, &installed_other, &v(short, build), None),
                Startup::Nothing,
                "{label}: {tag}"
            );
            assert_eq!(std::fs::read(&journal).unwrap(), saved, "{label}: {tag}");
            assert!(staging.exists(), "{label}: {tag}");
        }
        // Fixture confirm() also refuses to consume RolledBack when installed version != from.
        assert_eq!(
            install::confirm(&journal, &apps.join("vmmate.app"), &from_v),
            Startup::Nothing,
            "{label}: confirm version mismatch"
        );
        assert_eq!(std::fs::read(&journal).unwrap(), saved, "{label}");
        assert!(staging.exists(), "{label}");

        // 3. Unavailable / ambiguous image reads on matching installed version/build: fail closed
        //    with Nothing (no consumption AND no Superseded lockout), preserving journal + staging.
        std::fs::remove_dir_all(apps.join("vmmate.app")).unwrap();
        let installed = matching_bundle(&apps, "0.1.0", 100, install::MAIN_EXE);
        let exe = installed.join("Contents/MacOS").join(install::MAIN_EXE);

        // (a) Symlinked main executable pointing to matching binary.
        std::fs::remove_file(&exe).unwrap();
        std::os::unix::fs::symlink(&outside_exe, &exe).unwrap();
        assert_eq!(
            install::begin(&journal, &installed, &from_v, None),
            Startup::Nothing,
            "{label}: symlinked exe"
        );
        assert!(journal.exists() && staging.exists(), "{label}");

        // (b) Missing main executable.
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(
            install::begin(&journal, &installed, &from_v, None),
            Startup::Nothing,
            "{label}: missing exe"
        );
        assert!(journal.exists() && staging.exists(), "{label}");

        // (c) Unsigned / non-Mach-O main executable.
        std::fs::write(&exe, b"not signed").unwrap();
        assert_eq!(
            install::begin(&journal, &installed, &from_v, None),
            Startup::Nothing,
            "{label}: unsigned exe"
        );
        assert!(journal.exists() && staging.exists(), "{label}");

        // (d) Symlinked Info.plist with matching regular executable.
        std::fs::copy(&outside_exe, &exe).unwrap();
        let plist = installed.join("Contents/Info.plist");
        let outside_plist = t.0.join(format!("outside-Info-{label}.plist"));
        std::fs::copy(&plist, &outside_plist).unwrap();
        std::fs::remove_file(&plist).unwrap();
        std::os::unix::fs::symlink(&outside_plist, &plist).unwrap();
        assert_eq!(
            install::begin(&journal, &installed, &from_v, None),
            Startup::Nothing,
            "{label}: symlinked plist"
        );
        assert!(journal.exists() && staging.exists(), "{label}");

        // (e) Unexpected CFBundleExecutable in Info.plist.
        std::fs::remove_file(&plist).unwrap();
        let bad_plist = std::fs::read_to_string(&outside_plist)
            .unwrap()
            .replace(install::MAIN_EXE, "other-exe");
        std::fs::write(&plist, bad_plist).unwrap();
        assert_eq!(
            install::begin(&journal, &installed, &from_v, None),
            Startup::Nothing,
            "{label}: unexpected CFBundleExecutable"
        );
        assert_eq!(std::fs::read(&journal).unwrap(), saved, "{label}");
        assert!(staging.exists(), "{label}");
    }
}

#[test]
fn already_swapped_and_between_reads_enforce_running_image_invariant() {
    let t = Tmp::new("alr-swap-br");
    let apps = t.0.join("Applications");
    std::fs::create_dir_all(&apps).unwrap();
    let journal = t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let from_v = v("0.1.0", 100);
    let me = std::env::current_exe().unwrap();
    let begin = |a: &Path, txn: Option<&str>| install::begin(&journal, a, &from_v, txn);
    let img = install::running_image_matches_installed_bundle;

    for (label, protocol, txn, exe_name) in [
        (
            "p2",
            install::PROTOCOL,
            "0123456789abcdef0123456789abcdef",
            install::MAIN_EXE,
        ),
        ("legacy", 0, "", "vmmate-statusbar"),
    ] {
        let staging = apps.join(format!(".vmmate-update-as-{label}"));
        let _ = std::fs::remove_dir_all(apps.join("vmmate.app"));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging).unwrap();

        // 1. Interrupted reversal (Swapped + AlreadySwapped, own=from, both locks free): wrong
        //    image returns Superseded preserving pair (direct and matching txn).
        let installed = bundle(&apps, "0.1.0", 100);
        let _backup = matching_bundle(&staging, "0.1.1", 200, install::MAIN_EXE);
        let mut j = swapped_journal(&installed, &staging, ("0.1.0", 100), ("0.1.1", 200), txn);
        j.protocol = protocol;
        j.rollback = protocol >= 2;
        if protocol >= 2 {
            j.failed = "did not start".into();
        }
        j.write(&journal).unwrap();
        let saved = std::fs::read(&journal).unwrap();
        assert_eq!(begin(&installed, None), Startup::Superseded);
        if protocol >= 2 {
            assert_eq!(begin(&installed, Some(txn)), Startup::Superseded);
        }
        assert_eq!(std::fs::read(&journal).unwrap(), saved);
        assert!(staging.exists() && j.backup().exists());

        // 2. Uncertain image returns Nothing preserving pair; verified restored image preserves
        //    on unlink error and alone cleans the proven pair.
        std::fs::remove_dir_all(&installed).unwrap();
        let installed = matching_bundle(&apps, "0.1.0", 100, exe_name);
        let exe = installed.join("Contents/MacOS").join(exe_name);
        std::fs::write(&exe, b"not signed").unwrap();
        assert!(img(&installed).is_err());
        assert_eq!(begin(&installed, None), Startup::Nothing);
        assert!(journal.exists() && staging.exists());

        std::fs::copy(&me, &exe).unwrap();
        assert_eq!(img(&installed), Ok(true));
        let deny = |_: &Path| -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "x",
            ))
        };
        assert_eq!(
            install::begin_with_unlink(&journal, &installed, &from_v, None, deny),
            Startup::Nothing
        );
        assert!(journal.exists() && staging.exists());
        assert_eq!(begin(&installed, None), Startup::Nothing);
        assert!(!journal.exists() && !staging.exists());

        // 3. Restored caller unlinks RolledBack between j0 and locked reread: begin returns
        //    Nothing after 2 reads while shared read-only helper still returns Ok(false);
        //    symlinked Info.plist returns Err (never Ok(false)).
        std::fs::remove_dir_all(&installed).unwrap();
        let installed = bundle(&apps, "0.1.0", 100);
        rolled_back_journal(
            &installed,
            &staging,
            ("0.1.0", 100),
            ("0.1.1", 200),
            protocol,
            txn,
        )
        .write(&journal)
        .unwrap();
        let mut reads = 0usize;
        let st = install::begin_with_reads(&journal, &installed, &from_v, None, |p| {
            reads += 1;
            let got = Journal::read(p);
            if reads == 1 {
                std::fs::remove_file(p).unwrap();
            }
            got
        });
        assert_eq!((reads, st), (2, Startup::Nothing));
        assert_eq!(img(&installed), Ok(false));

        let plist = installed.join("Contents/Info.plist");
        let outside = t.0.join(format!("outside-br-{label}.plist"));
        std::fs::copy(&plist, &outside).unwrap();
        std::fs::remove_file(&plist).unwrap();
        std::os::unix::fs::symlink(&outside, &plist).unwrap();
        assert!(img(&installed).is_err());
    }
}

#[test]
fn monitor_v2_and_rollback_act_on_engine_check_failure_reason() {
    let t = Tmp::new("engine-check-rb");
    let apps = t.0.join("Applications");
    let installed = apps.join("vmmate.app");
    let staging = apps.join(".vmmate-update-engine-check");
    let backup = staging.join("vmmate.app");
    let journal = t.0.join("home/update/journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();

    let write_plist = |bundle_dir: &Path, short: &str, build: u64| {
        std::fs::create_dir_all(bundle_dir.join("Contents")).unwrap();
        std::fs::write(
            bundle_dir.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>vmmate-statusbar</string>
<key>CFBundleIdentifier</key><string>{TEST_ID}</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>{short}</string>
<key>CFBundleVersion</key><string>{build}</string>
</dict></plist>
"#
            ),
        )
        .unwrap();
    };
    write_plist(&installed, "0.1.1", 200);
    write_plist(&backup, "0.1.0", 100);

    let txn = "txn-engine-check-1".to_string();
    Journal {
        state: State::Swapped,
        app: installed.clone(),
        dir: staging.clone(),
        from_version: "0.1.0".into(),
        from_build: 100,
        to_version: "0.1.1".into(),
        to_build: 200,
        pid: 999_999,
        pid_start: 1,
        reason: String::new(),
        at: install::now_s(),
        protocol: install::PROTOCOL,
        txn: txn.clone(),
        rollback: false,
        app_pid: 0,
        app_start: 0,
        beat: 0,
        failed: String::new(),
    }
    .write(&journal)
    .unwrap();

    install::report_failure(&journal, &txn, "its engine check failed");
    assert_eq!(
        Journal::read(&journal).unwrap().failed,
        "its engine check failed"
    );
    assert!(!install::commit_with(&journal, &txn, |_| Ok(())));

    let out = install::monitor_v2_with(
        &journal,
        &txn,
        0,
        &short_timing(),
        std::time::Duration::from_millis(200),
        std::time::Duration::from_millis(10),
        Journal::read_file,
        |_, _, _| true,
        |_| Ok(Vec::new()),
    )
    .unwrap();
    let reason = match out {
        install::MonitorOutcome::Rollback(r) => r,
        other => panic!("expected Rollback, got {other:?}"),
    };
    assert_eq!(reason, "its engine check failed");

    let mut swaps = 0usize;
    let mut launches = 0usize;
    let st = install::rollback_v2_with(
        &journal,
        &txn,
        reason,
        Launch::Exec,
        &short_timing(),
        std::time::Duration::from_millis(100),
        std::time::Duration::from_millis(15),
        Journal::read_file,
        install::check_rollback_bundles,
        |_, _| Ok(None),
        |from, to| {
            swaps += 1;
            install::swap(from, to)
        },
        |_, _, _, _| {
            launches += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(st, State::RolledBack);
    assert_eq!(swaps, 1);
    assert_eq!(launches, 1);
    assert_eq!(AppVersion::of_bundle(&installed).unwrap().build, 100);
    let final_j = Journal::read(&journal).unwrap();
    assert_eq!(final_j.state, State::RolledBack);
    assert_eq!(final_j.reason, "its engine check failed");
}
