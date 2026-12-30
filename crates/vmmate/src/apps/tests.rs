use super::*;
use std::sync::Mutex;

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmm-apps-{tag}-{}", crate::env::new_id()));
    std::fs::create_dir_all(d.join("drive_c")).unwrap();
    std::fs::canonicalize(d).unwrap()
}

/// A Shell Link with a LinkInfo local path (ANSI or Unicode) and/or a relative path.
fn lnk(local: Option<&str>, unicode_info: bool, relative: Option<&str>) -> Vec<u8> {
    let mut b = vec![0u8; 0x4c];
    b[0..4].copy_from_slice(&0x4cu32.to_le_bytes());
    b[4..20].copy_from_slice(&LNK_CLSID);
    let mut flags = 0x80u32; // unicode strings
    if local.is_some() {
        flags |= 0x2;
    }
    if relative.is_some() {
        flags |= 0x8;
    }
    // an IDList to skip
    flags |= 0x1;
    b[0x14..0x18].copy_from_slice(&flags.to_le_bytes());
    b.extend_from_slice(&4u16.to_le_bytes());
    b.extend_from_slice(&[1, 2, 3, 4]);
    if let Some(p) = local {
        let header: u32 = if unicode_info { 0x24 } else { 0x1c };
        let mut li = vec![0u8; header as usize];
        li[4..8].copy_from_slice(&header.to_le_bytes());
        li[8..12].copy_from_slice(&1u32.to_le_bytes());
        let base_off = li.len() as u32;
        if unicode_info {
            li.extend(p.encode_utf16().flat_map(u16::to_le_bytes));
            li.extend_from_slice(&[0, 0]);
            let suffix_off = li.len() as u32;
            li.extend_from_slice(&[0, 0]);
            li[28..32].copy_from_slice(&base_off.to_le_bytes());
            li[32..36].copy_from_slice(&suffix_off.to_le_bytes());
            // the ANSI ones point at an empty string
            li[16..20].copy_from_slice(&suffix_off.to_le_bytes());
            li[24..28].copy_from_slice(&suffix_off.to_le_bytes());
        } else {
            li.extend_from_slice(p.as_bytes());
            li.push(0);
            let suffix_off = li.len() as u32;
            li.push(0);
            li[16..20].copy_from_slice(&base_off.to_le_bytes());
            li[24..28].copy_from_slice(&suffix_off.to_le_bytes());
        }
        let n = li.len() as u32;
        li[0..4].copy_from_slice(&n.to_le_bytes());
        b.extend_from_slice(&li);
    }
    if let Some(r) = relative {
        b.extend_from_slice(&(r.encode_utf16().count() as u16).to_le_bytes());
        b.extend(r.encode_utf16().flat_map(u16::to_le_bytes));
    }
    b
}

#[test]
fn classify_installers_programs_and_others() {
    assert_eq!(classify("x.msi", b"whatever"), Ok(Kind::Msi));
    assert_eq!(classify("pkg", &[0xd0, 0xcf, 0x11, 0xe0, 0]), Ok(Kind::Msi));
    assert_eq!(
        classify("npp.exe", b"MZ....Nullsoft.NSIS.exehead"),
        Ok(Kind::Installer)
    );
    assert_eq!(
        classify("a.exe", b"MZ..Inno Setup Setup Data"),
        Ok(Kind::Installer)
    );
    assert_eq!(classify("Firefox Setup 1.exe", b"MZ"), Ok(Kind::Installer));
    assert_eq!(classify("putty.exe", b"MZ\x90\0plain"), Ok(Kind::Program));
    // 7-Zip's own installer says so only in its manifest
    let seven = b"MZ..<assemblyIdentity version=\"1.0.0.0\" name=\"7-Zip.7-Zip.7zipInstall\" type=\"win32\"/><description>7-Zip Installer</description>";
    assert_eq!(classify("7z2604-x64.exe", seven), Ok(Kind::Installer));
    let tool = b"MZ..<assemblyIdentity name=\"Acme.Tool\"/><description>Acme Tool</description><requestedExecutionLevel level=\"requireAdministrator\"/>";
    assert_eq!(classify("tool.exe", tool), Ok(Kind::MaybeInstaller));
    let zip = classify("vlc.zip", b"PK\x03\x04").unwrap_err();
    assert!(
        zip.contains("Double-click it in the Finder first") && zip.contains("in the new folder"),
        "{zip}"
    );
    let other = classify("notes.txt", b"hello").unwrap_err();
    assert!(other.contains(".exe or .msi"), "{other}");
}

#[test]
fn shortcuts_parse_local_paths_and_relative_ones() {
    let a = parse_lnk(&lnk(
        Some("C:\\Program Files\\7-Zip\\7zFM.exe"),
        false,
        None,
    ))
    .unwrap();
    assert_eq!(
        a.target.as_deref(),
        Some("C:\\Program Files\\7-Zip\\7zFM.exe")
    );
    let u = parse_lnk(&lnk(
        Some("C:\\Program Files\\Ünï\\app.exe"),
        true,
        Some("..\\x.exe"),
    ))
    .unwrap();
    assert_eq!(u.target.as_deref(), Some("C:\\Program Files\\Ünï\\app.exe"));
    assert_eq!(u.relative.as_deref(), Some("..\\x.exe"));
    let r = parse_lnk(&lnk(None, false, Some("..\\..\\Program Files\\A\\a.exe"))).unwrap();
    assert_eq!(r.target, None);
    assert_eq!(
        resolve_relative(
            "C:\\ProgramData\\Start Menu",
            r.relative.as_deref().unwrap()
        )
        .as_deref(),
        Some("C:\\Program Files\\A\\a.exe")
    );
    assert_eq!(resolve_relative("C:\\x", "..\\..\\..\\y"), None);
    // not a link, truncated links
    assert!(parse_lnk(b"hello").is_none());
    let full = lnk(Some("C:\\a.exe"), true, Some("rel"));
    for n in [0x4c, 0x50, full.len() - 1] {
        let _ = parse_lnk(&full[..n]); // never panics
    }
}

const HIVE: &str = r#"WINE REGISTRY Version 2
[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\7-Zip] 1700000000
#time=1da
"DisplayIcon"="C:\\Program Files\\7-Zip\\7zFM.exe"
"DisplayName"="7-Zip 24.08 (x64)"
"InstallLocation"="C:\\Program Files\\7-Zip\\"

[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\7-Zip\\Sub] 1700000000
"DisplayName"="not an entry"

[Software\\Wow6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Pidgin] 1700000000
"DisplayIcon"=str(2):"C:\\Program Files (x86)\\Pidgin\\pidgin.exe,0"
"DisplayName"="Pidgin \"2.14\""

[Software\\Classes\\.txt] 1700000000
@="txtfile"
"#;

#[test]
fn uninstall_entries_from_a_wine_hive() {
    let e = uninstall_entries(HIVE);
    assert_eq!(e.len(), 2, "{e:?}");
    assert_eq!(e[0].name.as_deref(), Some("7-Zip 24.08 (x64)"));
    assert_eq!(
        e[0].icon.as_deref(),
        Some("C:\\Program Files\\7-Zip\\7zFM.exe")
    );
    assert_eq!(e[0].location.as_deref(), Some("C:\\Program Files\\7-Zip\\"));
    assert_eq!(
        e[0].key,
        "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\7-Zip"
    );
    assert_eq!(e[1].name.as_deref(), Some("Pidgin \"2.14\""));
    assert_eq!(
        e[1].icon.as_deref(),
        Some("C:\\Program Files (x86)\\Pidgin\\pidgin.exe,0")
    );
}

fn put(dir: &Path, dos: &str, bytes: &[u8]) {
    let p = crate::engine::dos_to_host(dir, dos).unwrap();
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

#[test]
fn programs_from_new_shortcuts_and_uninstall_entries() {
    let d = tmp("find");
    put(&d, "C:\\Program Files\\7-Zip\\7zFM.exe", b"MZ");
    put(&d, "C:\\Program Files\\7-Zip\\Uninstall.exe", b"MZ");
    put(&d, "C:\\Program Files\\7-Zip\\7z.exe", b"MZ-bigger-file");
    let sm = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\7-Zip";
    put(
        &d,
        &format!("{sm}\\7-Zip File Manager.lnk"),
        &lnk(Some("C:\\Program Files\\7-Zip\\7zFM.exe"), false, None),
    );
    put(
        &d,
        &format!("{sm}\\Uninstall 7-Zip.lnk"),
        &lnk(Some("C:\\Program Files\\7-Zip\\Uninstall.exe"), false, None),
    );
    put(
        &d,
        &format!("{sm}\\7-Zip Help.lnk"),
        &lnk(Some("C:\\Program Files\\7-Zip\\7-zip.chm"), false, None),
    );
    put(
        &d,
        &format!("{sm}\\Gone.lnk"),
        &lnk(Some("C:\\Program Files\\Gone\\gone.exe"), false, None),
    );
    put(
        &d,
        "C:\\users\\me\\Desktop\\7-Zip.lnk",
        &lnk(Some("C:\\Program Files\\7-Zip\\7zFM.exe"), true, None),
    );
    let all = shortcuts(&d);
    assert_eq!(all.len(), 5, "{all:?}");
    let found = from_shortcuts(&d, &all);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].exe, "C:\\Program Files\\7-Zip\\7zFM.exe");
    // uninstall entries: DisplayIcon, else the folder's main exe
    let mut e = uninstall_entries(HIVE);
    let u = from_uninstall(&d, &e);
    assert_eq!(u.len(), 1, "{u:?}");
    assert_eq!(u[0].name, "7-Zip 24.08 (x64)");
    assert_eq!(u[0].exe, "C:\\Program Files\\7-Zip\\7zFM.exe");
    e[0].icon = None;
    e[0].name = Some("Seven".into());
    let u = from_uninstall(&d, &e[..1]);
    // no exe named like the app: the largest that is not an uninstaller
    assert_eq!(u[0].exe, "C:\\Program Files\\7-Zip\\7z.exe");
    let _ = std::fs::remove_dir_all(&d);
}

/// The names of the programs the Start menu shortcuts `names` open, each its own program.
fn order_of(tag: &str, names: &[&str]) -> Vec<String> {
    let d = tmp(tag);
    for (i, n) in names.iter().enumerate() {
        let exe = format!("C:\\Program Files\\App\\app{i}.exe");
        put(&d, &exe, b"MZ");
        put(
            &d,
            &format!("C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\{n}.lnk"),
            &lnk(Some(&exe), false, None),
        );
    }
    let found = from_shortcuts(&d, &shortcuts(&d));
    let _ = std::fs::remove_dir_all(&d);
    found.into_iter().map(|f| f.name).collect()
}

#[test]
fn firefox_comes_before_its_private_browsing() {
    assert_eq!(
        order_of("order-firefox", &["Firefox Private Browsing", "Firefox"]),
        ["Firefox", "Firefox Private Browsing"]
    );
}

#[test]
fn libreoffice_comes_before_libreoffice_base() {
    assert_eq!(
        order_of("order-libreoffice", &["LibreOffice Base", "LibreOffice"]),
        ["LibreOffice", "LibreOffice Base"]
    );
}

#[test]
fn names_and_hand_overs() {
    assert_eq!(
        program_name("putty.exe", Some("PuTTY suite")),
        "PuTTY suite"
    );
    assert_eq!(program_name("putty.exe", None), "putty");
    assert_eq!(
        program_name(
            "tool.EXE",
            Some("A very long product name that nobody wants to read")
        ),
        "tool"
    );
    assert!(exited_ok("app exited early with code 0"));
    assert!(!exited_ok("app exited early with code 29"));
    assert!(!exited_ok("app exited early with code 0x5"));
}

/// The tools an install calls, scripted: `launch` plays the installer.
struct Fake {
    dir: PathBuf,
    calls: Mutex<Vec<String>>,
    /// Arguments passed to each tool call, in order.
    call_args: Mutex<Vec<(String, Value)>>,
    /// What the "installer" does when launched: write these (dos path, bytes).
    installs: Vec<(String, Vec<u8>)>,
    /// `launch` fails "app exited early with code N".
    launch_error: Option<i32>,
    /// `install_silent`: "ran" (installs, like launch), "not_sure", "unknown" (an older
    /// controller), "failed"; None: never expected.
    silent: Option<&'static str>,
}

impl Tools for Fake {
    fn call(&self, tool: &str, args: Value) -> crate::error::Result<Value> {
        self.calls.lock().unwrap().push(tool.to_string());
        self.call_args
            .lock()
            .unwrap()
            .push((tool.to_string(), args.clone()));
        Ok(match tool {
            "env_create" => json!({"env": "e1", "dir": self.dir}),
            "install" => {
                let src = PathBuf::from(args["path"].as_str().unwrap());
                let name = src.file_name().unwrap().to_string_lossy().into_owned();
                let dos = format!("C:\\vmmate\\install\\{name}");
                if src.is_dir() {
                    for e in std::fs::read_dir(&src).unwrap() {
                        let e = e.unwrap();
                        if e.file_type().unwrap().is_file() {
                            let child = format!("{dos}\\{}", e.file_name().to_string_lossy());
                            put(&self.dir, &child, &std::fs::read(e.path()).unwrap());
                        }
                    }
                } else {
                    put(&self.dir, &dos, &std::fs::read(&src).unwrap());
                }
                json!({"env": "e1", "dos_path": dos})
            }
            "launch" => {
                if let Some(code) = self.launch_error {
                    return Err(crate::error::Error::AppExitedEarly {
                        code: Some(code.into()),
                        report: json!({}),
                    });
                }
                for (dos, b) in &self.installs {
                    put(&self.dir, dos, b);
                }
                json!({"windows": []})
            }
            "install_silent" => match self.silent {
                Some("ran") => {
                    for (dos, b) in &self.installs {
                        put(&self.dir, dos, b);
                    }
                    json!({"ran": true, "installer": {"kind": "nsis", "sure": true},
                        "steps": [{"program": args["exe"], "args": ["/S"], "exit_code": 0}]})
                }
                Some("not_sure") => json!({"ran": false, "why": "a 7z self-extractor: not silent",
                    "installer": {"kind": "7z-sfx", "sure": false}}),
                Some("unknown") => {
                    return Err(crate::error::Error::InvalidArgument(
                        "unknown tool \"install_silent\"; tools: launch".into(),
                    ));
                }
                Some("refused") => {
                    return Err(crate::error::Error::PolicyViolation(
                        "install step refused: program \"cmd.exe\"".into(),
                    ));
                }
                Some("failed") => {
                    return Err(crate::error::Error::AppExitedEarly {
                        code: Some(2),
                        report: json!({}),
                    });
                }
                _ => panic!("install_silent called with silent off"),
            },
            "status" => json!({"status": [{"state": "exited"}]}),
            "windows" => json!({"windows": []}),
            _ => json!({}),
        })
    }
}

fn fake(tag: &str, installs: Vec<(String, Vec<u8>)>) -> (Fake, PathBuf) {
    let home = tmp(&format!("{tag}-home"));
    std::fs::create_dir_all(home.join("bases/b")).unwrap();
    (
        Fake {
            dir: tmp(tag),
            calls: Mutex::new(vec![]),
            call_args: Mutex::new(vec![]),
            installs,
            launch_error: None,
            silent: None,
        },
        home,
    )
}

fn opts(home: &Path, file: &Path) -> Options {
    Options {
        file: file.to_path_buf(),
        base: "b".into(),
        home: home.to_path_buf(),
        silent: false,
        folder: false,
    }
}

#[test]
fn a_plain_program_is_the_app() {
    let (f, home) = fake("prog", vec![]);
    let exe = home.join("putty.exe");
    std::fs::write(&exe, b"MZ plain").unwrap();
    let steps = Mutex::new(vec![]);
    let v = install(&f, &opts(&home, &exe), &Cancel::new(), &|v| {
        steps
            .lock()
            .unwrap()
            .push(v["step"].as_str().unwrap_or("").to_string())
    })
    .unwrap();
    assert_eq!(v["kind"], "program");
    assert_eq!(v["apps"][0]["name"], "putty");
    assert_eq!(v["apps"][0]["exe"], "C:\\vmmate\\install\\putty.exe");
    assert_eq!(v["apps"][0]["icon"], Value::Null);
    assert_eq!(*steps.lock().unwrap(), ["environment", "copying"]);
    let calls = f.calls.lock().unwrap().clone();
    assert!(!calls.contains(&"launch".to_string()), "{calls:?}");
    assert!(!calls.contains(&"env_destroy".to_string()), "{calls:?}");
}

#[test]
fn an_installer_runs_and_its_shortcut_is_found() {
    let sm = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Notepad++.lnk";
    let (f, home) = fake(
        "inst",
        vec![
            (
                "C:\\Program Files\\Notepad++\\notepad++.exe".into(),
                b"MZ".to_vec(),
            ),
            (
                sm.into(),
                lnk(
                    Some("C:\\Program Files\\Notepad++\\notepad++.exe"),
                    false,
                    None,
                ),
            ),
        ],
    );
    let exe = home.join("npp.8.7.Installer.x64.exe");
    std::fs::write(&exe, b"MZ Nullsoft.NSIS").unwrap();
    let v = install(&f, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap();
    assert_eq!(v["kind"], "installer");
    assert_eq!(v["env"], "e1");
    assert_eq!(v["apps"][0]["name"], "Notepad++");
    assert_eq!(
        v["apps"][0]["exe"],
        "C:\\Program Files\\Notepad++\\notepad++.exe"
    );
    let calls = f.calls.lock().unwrap().clone();
    let i = calls.iter().position(|c| c == "launch").unwrap();
    assert!(calls[i..].contains(&"stop".to_string()), "{calls:?}");
    assert!(!calls.contains(&"env_destroy".to_string()), "{calls:?}");
}

#[test]
fn an_admin_program_that_installs_nothing_is_the_app() {
    let (f, home) = fake("admin", vec![]);
    let exe = home.join("tool.exe");
    std::fs::write(&exe, b"MZ level=\"requireAdministrator\"").unwrap();
    let v = install(&f, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap();
    assert_eq!(v["kind"], "program");
    assert_eq!(v["apps"][0]["exe"], "C:\\vmmate\\install\\tool.exe");
    assert!(f.calls.lock().unwrap().contains(&"launch".to_string()));
}

#[test]
fn nothing_installed_and_failures_leave_nothing() {
    let (f, home) = fake("none", vec![]);
    let exe = home.join("setup.exe");
    std::fs::write(&exe, b"MZ").unwrap();
    let e = install(&f, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap_err();
    assert_eq!(e.kind, "nothing_installed");
    assert_eq!(f.calls.lock().unwrap().last().unwrap(), "env_destroy");

    let (mut f, home) = fake("early", vec![]);
    f.launch_error = Some(29);
    let exe = home.join("setup.exe");
    std::fs::write(&exe, b"MZ").unwrap();
    let e = install(&f, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap_err();
    assert_eq!(e.kind, "installer_failed");
    assert_eq!(f.calls.lock().unwrap().last().unwrap(), "env_destroy");

    // not a Windows program: refused before any environment exists
    let (f, home) = fake("txt", vec![]);
    let txt = home.join("notes.txt");
    std::fs::write(&txt, b"hi").unwrap();
    let e = install(&f, &opts(&home, &txt), &Cancel::new(), &|_| {}).unwrap_err();
    assert_eq!(e.kind, "not_supported");
    assert!(f.calls.lock().unwrap().is_empty());

    // cancelled before it starts
    let (f, home) = fake("cancel", vec![]);
    let exe = home.join("putty.exe");
    std::fs::write(&exe, b"MZ").unwrap();
    let c = Cancel::new();
    c.cancel();
    let e = install(&f, &opts(&home, &exe), &c, &|_| {}).unwrap_err();
    assert_eq!(e.kind, "cancelled");
}

/// A PE32+ with the given sections (name, RVA, raw bytes), file alignment 0x200, the resource
/// directory at `rsrc` (RVA, size).
fn pe_with(sections: &[(&[u8], u32, Vec<u8>)], rsrc: (u32, u32)) -> Vec<u8> {
    let lfanew = 0x40usize;
    let opt_size = 112 + 16 * 8;
    let st = lfanew + 24 + opt_size;
    let mut v = vec![0u8; 0x400];
    v[0..2].copy_from_slice(b"MZ");
    v[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
    v[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
    let fh = lfanew + 4;
    v[fh..fh + 2].copy_from_slice(&0x8664u16.to_le_bytes());
    v[fh + 2..fh + 4].copy_from_slice(&(sections.len() as u16).to_le_bytes());
    v[fh + 16..fh + 18].copy_from_slice(&(opt_size as u16).to_le_bytes());
    v[fh + 18..fh + 20].copy_from_slice(&0x22u16.to_le_bytes());
    let o = fh + 20;
    let w32 =
        |v: &mut Vec<u8>, off: usize, x: u32| v[off..off + 4].copy_from_slice(&x.to_le_bytes());
    v[o..o + 2].copy_from_slice(&0x20bu16.to_le_bytes());
    v[o + 24..o + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
    w32(&mut v, o + 32, 0x1000);
    w32(&mut v, o + 36, 0x200);
    let end = sections
        .iter()
        .map(|s| s.1 + (s.2.len() as u32).div_ceil(0x1000).max(1) * 0x1000)
        .max()
        .unwrap_or(0x1000);
    w32(&mut v, o + 56, end);
    w32(&mut v, o + 60, 0x400);
    w32(&mut v, o + 108, 16);
    w32(&mut v, o + 112 + 2 * 8, rsrc.0);
    w32(&mut v, o + 112 + 2 * 8 + 4, rsrc.1);
    for (i, (name, rva, raw)) in sections.iter().enumerate() {
        let e = st + 40 * i;
        let ptr = v.len();
        v[e..e + name.len()].copy_from_slice(name);
        w32(&mut v, e + 8, raw.len() as u32);
        w32(&mut v, e + 12, *rva);
        w32(&mut v, e + 16, raw.len().div_ceil(0x200) as u32 * 0x200);
        w32(&mut v, e + 20, ptr as u32);
        v.extend_from_slice(raw);
        v.resize(v.len().div_ceil(0x200) * 0x200, 0);
    }
    v
}

/// A resource section at `base`: RT_GROUP_ICON 1 -> RT_ICON 1 (`icon`), RT_VERSION with
/// ProductName = `product`.
fn rsrc(base: u32, icon: &[u8], product: &str) -> Vec<u8> {
    let u16s = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let mut ver = vec![0u8; 0x40];
    ver.extend_from_slice(&0u16.to_le_bytes());
    ver.extend_from_slice(&((product.encode_utf16().count() + 1) as u16).to_le_bytes());
    ver.extend_from_slice(&1u16.to_le_bytes());
    ver.extend_from_slice(&u16s("ProductName"));
    ver.extend_from_slice(&[0, 0]);
    while !ver.len().is_multiple_of(4) {
        ver.push(0);
    }
    ver.extend_from_slice(&u16s(product));
    ver.extend_from_slice(&[0, 0, 0, 0]);
    let mut b = vec![0u8; 0x200];
    let dir = |b: &mut Vec<u8>, off: usize, ents: &[(u32, u32)]| {
        b[off + 14..off + 16].copy_from_slice(&(ents.len() as u16).to_le_bytes());
        for (i, (id, t)) in ents.iter().enumerate() {
            let e = off + 16 + 8 * i;
            b[e..e + 4].copy_from_slice(&id.to_le_bytes());
            b[e + 4..e + 8].copy_from_slice(&t.to_le_bytes());
        }
    };
    const D: u32 = 0x8000_0000;
    dir(&mut b, 0, &[(3, D | 0x30), (14, D | 0x90), (16, D | 0xc0)]);
    dir(&mut b, 0x30, &[(1, D | 0x60)]);
    dir(&mut b, 0x90, &[(1, D | 0xa8)]);
    dir(&mut b, 0xc0, &[(1, D | 0xd8)]);
    dir(&mut b, 0x60, &[(1033, 0x100)]);
    dir(&mut b, 0xa8, &[(1033, 0x120)]);
    dir(&mut b, 0xd8, &[(1033, 0x130)]);
    let mut grp = vec![0, 0, 1, 0, 1, 0];
    grp.extend_from_slice(&[2, 2, 0, 0, 1, 0, 32, 0]);
    grp.extend_from_slice(&(icon.len() as u32).to_le_bytes());
    grp.extend_from_slice(&1u16.to_le_bytes());
    let mut data_off = 0x200usize;
    for (entry, bytes) in [(0x100usize, icon.to_vec()), (0x120, grp), (0x130, ver)] {
        let rva = base + data_off as u32;
        b[entry..entry + 4].copy_from_slice(&rva.to_le_bytes());
        b[entry + 4..entry + 8].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        b.resize(data_off, 0);
        b.extend_from_slice(&bytes);
        data_off = b.len().next_multiple_of(8);
    }
    b
}

/// A 2x2 32-bit icon DIB (opaque red).
fn dib() -> Vec<u8> {
    let mut d = vec![0u8; 40];
    d[0..4].copy_from_slice(&40u32.to_le_bytes());
    d[4..8].copy_from_slice(&2u32.to_le_bytes());
    d[8..12].copy_from_slice(&4u32.to_le_bytes());
    d[12..14].copy_from_slice(&1u16.to_le_bytes());
    d[14..16].copy_from_slice(&32u16.to_le_bytes());
    for _ in 0..4 {
        d.extend_from_slice(&[0, 0, 255, 255]);
    }
    d.extend_from_slice(&[0; 8]);
    d
}

#[test]
fn a_program_is_read_once_and_only_its_headers_and_resources() {
    let d = tmp("pe");
    let code = vec![0x90u8; 3 << 20]; // 3 MiB of code before the resources
    let res = rsrc(0x400000, &dib(), "PuTTY suite");
    let len = res.len() as u32;
    let img = pe_with(
        &[(b".text", 0x1000, code), (b".rsrc", 0x400000, res)],
        (0x400000, len),
    );
    put(&d, "C:\\Program Files\\PuTTY\\putty.exe", &img);
    let p = crate::engine::dos_to_host(&d, "C:\\Program Files\\PuTTY\\putty.exe").unwrap();
    let compact = read_pe_resources(&d, &p).unwrap();
    assert!(compact.len() < 64 << 10, "{} bytes read", compact.len());
    let info = pe_info(&d, "C:\\Program Files\\PuTTY\\putty.exe");
    assert_eq!(info.product.as_deref(), Some("PuTTY suite"));
    let ico = info.ico.unwrap();
    // re-encoded as vmmate's own 256 px PNG
    let out = d.join("icons/e1-0.png");
    assert!(write_icon_png(&ico, &out));
    let png = std::fs::read(&out).unwrap();
    let back = icon::decode_png(&png).unwrap();
    assert_eq!((back.w, back.h), (icon::OUT, icon::OUT));
    assert_eq!(&back.px[..4], &[255, 0, 0, 255]);
    // and the launcher's .icns beside it: the Dock icon, every size, whole
    let icns_out = d.join("icons/e1-0.icns");
    write_launcher_icns(&d, &ico, &icns_out);
    let icns = std::fs::read(&icns_out).unwrap();
    assert_eq!(&icns[..4], b"icns");
    assert_eq!(
        u32::from_be_bytes(icns[4..8].try_into().unwrap()) as usize,
        icns.len()
    );
    assert!(icns.windows(4).any(|w| w == b"ic10"), "no 1024 px entry");
    // a failed copy leaves no old file behind (an empty icon renders none)
    write_launcher_icns(&d, &[], &icns_out);
    assert!(!icns_out.exists());
    // an install's launcher icons are capped (count and time), the PNGs are not; the step says so
    let home = d.join("h");
    let found: Vec<Found> = (0..LAUNCHER_ICNS_MAX + 3)
        .map(|i| Found {
            name: format!("P{i}"),
            exe: "C:\\Program Files\\PuTTY\\putty.exe".into(),
        })
        .collect();
    let steps = Mutex::new(Vec::new());
    let say = |v: Value| steps.lock().unwrap().push(v);
    let apps = app_entries(&home, "e9", &d, &found, &mut Default::default(), &say);
    assert!(apps.iter().all(|a| a["icon"].is_string()));
    let icons = home.join("apps/icons");
    let count = |ext: &str| {
        std::fs::read_dir(&icons)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == ext))
            .count()
    };
    assert_eq!(count("png"), found.len());
    assert!(
        (1..=LAUNCHER_ICNS_MAX).contains(&count("icns")),
        "{}",
        count("icns")
    );
    assert_eq!(
        steps
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s["step"] == "icons")
            .count(),
        1
    );
    // and they all go with the environment, never another's or a link's target
    std::fs::write(icons.join("e90-0.png"), b"x").unwrap();
    std::fs::write(icons.join("e9-x.png"), b"x").unwrap();
    std::fs::write(d.join("outside.png"), b"x").unwrap();
    std::os::unix::fs::symlink(d.join("outside.png"), icons.join("e9-99.png")).unwrap();
    remove_icons(&home, "e9");
    let left: std::collections::BTreeSet<String> = std::fs::read_dir(&icons)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        left,
        ["e9-99.png", "e9-x.png", "e90-0.png"]
            .map(String::from)
            .into()
    );
    assert!(d.join("outside.png").exists());
    remove_icons(&home, "../h");
    // a link, a second hard link, or a FIFO in its place: not read
    let q = crate::engine::dos_to_host(&d, "C:\\Program Files\\PuTTY\\link.exe").unwrap();
    std::os::unix::fs::symlink(&p, &q).unwrap();
    assert_eq!(
        pe_info(&d, "C:\\Program Files\\PuTTY\\link.exe"),
        PeInfo::default()
    );
    let h = crate::engine::dos_to_host(&d, "C:\\Program Files\\PuTTY\\hard.exe").unwrap();
    std::fs::hard_link(&p, &h).unwrap();
    assert_eq!(
        pe_info(&d, "C:\\Program Files\\PuTTY\\hard.exe"),
        PeInfo::default()
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// A resource section larger than PE_RSRC (ScummVM's 82 MB of game data) still gives the icon
/// and version: its tables are read, then only the leaves they list, wherever they are.
#[test]
fn a_huge_resource_section_is_read_in_part() {
    let d = tmp("pe-huge");
    let base = 0x400000u32;
    let mut res = rsrc(base, &dib(), "ScummVM");
    res.resize(40 << 20, 0);
    // the leaves moved 30 MiB into the section (past the tables read first)
    for (k, entry) in [0x100usize, 0x120, 0x130].into_iter().enumerate() {
        let rva = u32::from_le_bytes(res[entry..entry + 4].try_into().unwrap());
        let n = u32::from_le_bytes(res[entry + 4..entry + 8].try_into().unwrap()) as usize;
        let old = (rva - base) as usize;
        let new = (30 << 20) + k * 0x1000;
        let data = res[old..old + n].to_vec();
        res[old..old + n].fill(0);
        res[new..new + n].copy_from_slice(&data);
        res[entry..entry + 4].copy_from_slice(&(base + new as u32).to_le_bytes());
    }
    let len = res.len() as u32;
    let img = pe_with(&[(b".rsrc", base, res)], (base, len));
    put(&d, "C:\\Games\\scummvm.exe", &img);
    let p = crate::engine::dos_to_host(&d, "C:\\Games\\scummvm.exe").unwrap();
    let compact = read_pe_resources(&d, &p).unwrap();
    assert!(compact.len() < 2 << 20, "{} bytes read", compact.len());
    let info = pe_info(&d, "C:\\Games\\scummvm.exe");
    assert_eq!(info.product.as_deref(), Some("ScummVM"));
    let imgs = icon::decode_ico_all_within(&info.ico.unwrap(), &mut icon::Budget::default());
    assert_eq!((imgs.len(), &imgs[0].px[..4]), (1, &[255, 0, 0, 255][..]));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_shortcut_walk_follows_no_link_and_is_capped() {
    let d = tmp("walk");
    let outside = tmp("walk-outside");
    put(
        &outside,
        "C:\\x\\Evil.lnk",
        &lnk(Some("C:\\a.exe"), false, None),
    );
    let sm = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs";
    put(
        &d,
        &format!("{sm}\\Real.lnk"),
        &lnk(Some("C:\\a.exe"), false, None),
    );
    let sm_host = crate::engine::dos_to_host(&d, sm).unwrap();
    // a folder link and a file link to outside the environment
    std::os::unix::fs::symlink(outside.join("drive_c/x"), sm_host.join("Linked")).unwrap();
    std::os::unix::fs::symlink(outside.join("drive_c/x/Evil.lnk"), sm_host.join("Evil.lnk"))
        .unwrap();
    // users\<name> itself a link: not walked
    std::fs::create_dir_all(d.join("drive_c/users")).unwrap();
    std::os::unix::fs::symlink(outside.join("drive_c"), d.join("drive_c/users/me")).unwrap();
    let all = shortcuts(&d);
    assert_eq!(all.len(), 1, "{all:?}");
    assert!(all.iter().next().unwrap().ends_with("\\Real.lnk"));
    // many folders: the walk stops at its cap
    for i in 0..(MAX_FOLDERS + 50) {
        put(
            &d,
            &format!("{sm}\\f{i}\\a.lnk"),
            &lnk(Some("C:\\a.exe"), false, None),
        );
    }
    let all = shortcuts(&d);
    assert!(all.len() < MAX_FOLDERS, "{}", all.len());
    // the main exe of a folder is not a link either
    put(&d, "C:\\Prog\\small.exe", b"MZ");
    let big = crate::engine::dos_to_host(&d, "C:\\Prog\\big.exe").unwrap();
    std::fs::write(outside.join("big"), vec![0u8; 4096]).unwrap();
    std::os::unix::fs::symlink(outside.join("big"), &big).unwrap();
    assert_eq!(
        main_exe(&d, "C:\\Prog\\", "Prog").as_deref(),
        Some("C:\\Prog\\small.exe")
    );
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn launchers_read_only_a_private_settings_file_and_the_app_list() {
    use std::os::unix::fs::PermissionsExt;
    let home = tmp("launchenv");
    std::fs::create_dir_all(home.join("apps")).unwrap();
    let p = home.join("apps").join(LAUNCH_ENV_FILE);
    std::fs::write(
        &p,
        r#"{"vars":{"HOME":"/Users/o","LANG":"de_CH.UTF-8","TZ":"Europe/Zurich","LC_TIME":"de_CH.UTF-8","DYLD_INSERT_LIBRARIES":"/x.dylib","VMMATE_HOME":"/h"}}"#,
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_launch_env(&home).is_err());
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut v = read_launch_env(&home).unwrap();
    v.sort();
    let keys: Vec<&str> = v.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["HOME", "LANG", "LC_TIME", "TZ", "VMMATE_HOME"]);
    // the app list, read leniently
    std::fs::write(
        home.join("apps/apps.json"),
        r#"{"apps":[{"id":"bad"},{"id":"e1-0","name":"A","env":"e1","exe":"C:\\a.exe"}]}"#,
    )
    .unwrap();
    assert_eq!(
        find_app(&home, "e1-0"),
        Some(("e1".to_string(), "C:\\a.exe".to_string()))
    );
    assert_eq!(find_app(&home, "bad"), None);
    assert_eq!(
        host_window_pid(
            &json!({"host_windows": [{"pid": 7, "onscreen": false}, {"pid": 9, "onscreen": true}]})
        ),
        Some(9)
    );
    assert_eq!(
        host_window_pid(&json!({"host_windows": [{"pid": 7}]})),
        Some(7)
    );
    assert_eq!(host_window_pid(&json!({"host_windows": []})), None);
    // `apps open --home DIR` finds the app in that folder's list (not the default one): the
    // controller is opened only for an app that list has
    let opened = std::cell::Cell::new(false);
    let try_open = |id: &str| {
        opened.set(false);
        let args = vec![
            "--home".to_string(),
            home.display().to_string(),
            id.to_string(),
        ];
        let code = open_cli(&args, || {
            opened.set(true);
            Err(crate::error::Error::InvalidArgument(
                "test: no controller".into(),
            ))
        });
        (code, opened.get())
    };
    assert_eq!(try_open("e1-0"), (1, true));
    assert_eq!(try_open("e9-0"), (1, false));
    let _ = std::fs::remove_dir_all(&home);
}

/// CN1: every launch an app's own launcher makes is a person's launch for the crash notice
/// (`crash_notice`, judged like the menu bar's Open) and never asks for winedbg's dialog.
#[test]
fn an_apps_launcher_asks_for_the_crash_notice_and_no_dialog() {
    let store = Some(("C:\\Steam\\steam.exe".to_string(), 70));
    let pending = json!({"runtimes_pending": ["vcrun"]});
    for call in [
        launch_call("e1", "C:\\a.exe", None, None, None),
        launch_call("e1", "C:\\a.exe", None, None, Some(&pending)),
        launch_call("e1", "C:\\a.exe", None, store.clone(), None),
        launch_call("e1", "C:\\a.exe", store, None, None),
    ] {
        assert_eq!(call["crash_notice"], json!(true), "{call}");
        assert!(call.get("crash_dialog").is_none(), "{call}");
        assert_eq!(call["env"], "e1");
    }
    assert_eq!(
        launch_call("e1", "C:\\a.exe", None, None, Some(&pending))["runtimes"],
        json!(true)
    );
}

/// A resident controller that refuses some launch arguments as unknown, as an older one does.
struct OldController {
    knows_not: &'static str,
    other: Option<Failure>,
    calls: Mutex<Vec<Value>>,
}

impl AppTools for OldController {
    fn call(&self, tool: &str, args: Value) -> Res<Value> {
        assert_eq!(tool, "launch");
        self.calls.lock().unwrap().push(args.clone());
        if let Some(f) = &self.other {
            return Err(f.clone());
        }
        if args.get(self.knows_not).is_some() {
            return Err(Failure::new(
                "invalid_argument",
                format!(
                    "unknown argument `{}` for launch; it takes: env, exe, args, ready_ms, display, crash_dialog",
                    self.knows_not
                ),
            ));
        }
        Ok(json!({"windows": []}))
    }
}

/// CN1: after an update that left an older resident controller running, a launch from an
/// app's icon still opens the app: once more without `crash_notice` (not armed), one line in
/// the controller's log. Any other refusal is the launch's, as before.
#[test]
fn an_older_controller_still_opens_the_app_without_the_notice() {
    use std::os::unix::fs::PermissionsExt;
    let home = tmp("oldctl");
    let run = home.join("run");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(run.join("controller.log"), "").unwrap();
    let call = launch_call("e1", "C:\\a.exe", None, None, None);
    let old = OldController {
        knows_not: "crash_notice",
        other: None,
        calls: Mutex::new(Vec::new()),
    };
    assert!(launch(&old, &home, call.clone()).is_ok());
    let calls = old.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0]["crash_notice"], json!(true));
    assert!(calls[1].get("crash_notice").is_none(), "{calls:?}");
    assert_eq!(calls[1]["exe"], "C:\\a.exe");
    let log = std::fs::read_to_string(run.join("controller.log")).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("crash_notice"), "{log}");
    // a refusal of another argument, or any other failure: reported, not retried
    for (knows_not, other) in [
        ("runtimes", None),
        ("display", None),
        ("x", Some(Failure::new("busy", "environment e1 is busy"))),
    ] {
        let c = OldController {
            knows_not,
            other,
            calls: Mutex::new(Vec::new()),
        };
        let mut call = call.clone();
        call["runtimes"] = json!(true);
        assert!(launch(&c, &home, call).is_err(), "{knows_not}");
        assert_eq!(c.calls.lock().unwrap().len(), 1, "{knows_not}");
    }
    assert_eq!(
        std::fs::read_to_string(run.join("controller.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn an_install_writes_its_record_and_png_icon_names() {
    let (f, home) = fake("record", vec![]);
    let exe = home.join("putty.exe");
    std::fs::write(&exe, b"MZ plain").unwrap();
    let v = install(&f, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap();
    let rec: Value =
        serde_json::from_str(&std::fs::read_to_string(record_path(&home, "e1")).unwrap()).unwrap();
    assert_eq!(rec["env"], "e1");
    assert_eq!(rec["apps"], v["apps"]);
}

/// A Shell Link to `local` with command-line arguments.
fn lnk_with_args(local: &str, args: &str) -> Vec<u8> {
    let mut b = lnk(Some(local), true, None);
    let flags = u32::from_le_bytes(b[0x14..0x18].try_into().unwrap()) | 0x20;
    b[0x14..0x18].copy_from_slice(&flags.to_le_bytes());
    b.extend_from_slice(&(args.encode_utf16().count() as u16).to_le_bytes());
    b.extend(args.encode_utf16().flat_map(u16::to_le_bytes));
    b
}

#[test]
fn squirrel_launchers_resolve_to_the_newest_app() {
    let d = tmp("squirrel");
    let root = "C:\\users\\me\\AppData\\Local\\slack";
    put(&d, &format!("{root}\\Update.exe"), b"MZ");
    put(&d, &format!("{root}\\app-4.9.10\\slack.exe"), b"MZ-old");
    put(
        &d,
        &format!("{root}\\app-4.41.105\\slack.exe"),
        b"MZ-new-and-big",
    );
    put(&d, &format!("{root}\\app-4.41.105\\Squirrel.exe"), b"MZ");
    // not a version / a file named like a folder: ignored
    put(&d, &format!("{root}\\app-latest\\slack.exe"), b"MZ");
    put(&d, &format!("{root}\\app-9.9.9"), b"a file");
    let sm = "C:\\users\\me\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs";
    let upd = format!("{root}\\Update.exe");
    put(
        &d,
        &format!("{sm}\\Slack.lnk"),
        &lnk_with_args(&upd, "--processStart \"slack.exe\""),
    );
    let all = shortcuts(&d);
    let found = from_shortcuts(&d, &all);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].exe, format!("{root}\\app-4.41.105\\slack.exe"));
    assert_eq!(
        parse_lnk(&lnk_with_args(&upd, "a b"))
            .unwrap()
            .arguments
            .as_deref(),
        Some("a b")
    );
    // the argument forms Squirrel reads; a path or a missing program is refused
    let s = |args: Option<&str>| squirrel_app(&d, &upd, args, "Slack");
    let want = Some(format!("{root}\\app-4.41.105\\slack.exe"));
    assert_eq!(s(Some("--processStart=slack.exe")), want);
    assert_eq!(
        s(Some(
            "--processStartAndWait slack.exe --process-start-args \"-x\""
        )),
        want
    );
    assert_eq!(s(Some("--processStart ..\\..\\x.exe")), None);
    assert_eq!(s(Some("--processStart gone.exe")), None);
    assert_eq!(s(Some("--processStart")), None);
    // an uninstall entry (no arguments): the newest folder's main exe
    assert_eq!(s(None), want);
    // anything that is not Update.exe is left alone
    assert_eq!(
        squirrel_app(&d, &format!("{root}\\app-4.9.10\\slack.exe"), None, "Slack"),
        None
    );
    assert_eq!(
        process_start("--processStart \"My App.exe\"").as_deref(),
        Some("My App.exe")
    );
    assert_eq!(squirrel_version("4.41.105-beta1"), Some(vec![4, 41, 105]));
    assert_eq!(squirrel_version("x"), None);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_own_icon_counts_only_when_it_decodes_and_mui_folders_are_language_tags() {
    let d = tmp("own");
    // a group whose image does not decode: its MUI is tried
    let broken = {
        let mut b = dib();
        b[14..16].copy_from_slice(&7u16.to_le_bytes()); // 7 bpp: no such DIB
        b
    };
    put(
        &d,
        "C:\\Q\\q.exe",
        &pe_res(Some(rsrc(0x4000, &broken, "q"))),
    );
    assert!(
        pe_info(&d, "C:\\Q\\q.exe").ico.is_some(),
        "the group is there"
    );
    assert_eq!(own_ico(&d, "C:\\Q\\q.exe"), None);
    put(
        &d,
        "C:\\Q\\en-US\\q.exe.mui",
        &pe_res(Some(rsrc(0x4000, &dib(), "q"))),
    );
    assert!(program_ico(&d, "C:\\Q\\q.exe").is_some());
    for ok in ["en-US", "de-DE", "zh-Hans", "sr-Latn-RS", "pt-BR"] {
        assert!(is_lang_tag(ok), "{ok}");
    }
    for no in [
        "bin",
        "x64",
        "en",
        "lib-",
        "-US",
        "english-US",
        "en-US-x-y",
        "e1-US",
        "en_US",
    ] {
        assert!(!is_lang_tag(no), "{no}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

/// A Unicode Shell Link to `target` whose IconLocation is `loc` at `index`.
fn lnk_icon(target: &str, loc: &str, index: i32) -> Vec<u8> {
    let mut b = lnk(Some(target), true, None);
    let flags = u32::from_le_bytes(b[0x14..0x18].try_into().unwrap()) | 0x40;
    b[0x14..0x18].copy_from_slice(&flags.to_le_bytes());
    b[0x38..0x3c].copy_from_slice(&index.to_le_bytes());
    b.extend_from_slice(&(loc.encode_utf16().count() as u16).to_le_bytes());
    b.extend(loc.encode_utf16().flat_map(u16::to_le_bytes));
    b
}

#[test]
fn shortcuts_carry_their_icon_location() {
    let s = parse_lnk(&lnk_icon(
        "C:\\a\\a.exe",
        "%SystemRoot%\\system32\\shell32.dll",
        -3,
    ))
    .unwrap();
    assert_eq!(s.target.as_deref(), Some("C:\\a\\a.exe"));
    assert_eq!(
        s.icon_location.as_deref(),
        Some("%SystemRoot%\\system32\\shell32.dll")
    );
    assert_eq!(s.icon_index, -3);
    assert_eq!(
        parse_lnk(&lnk(Some("C:\\a.exe"), false, None))
            .unwrap()
            .icon_location,
        None
    );
    assert_eq!(
        expand_shell_vars("\"%ProgramFiles(x86)%\\G\\g.ico\"").as_deref(),
        Some("C:\\Program Files (x86)\\G\\g.ico")
    );
    assert_eq!(
        expand_shell_vars("%windir%\\x.dll").as_deref(),
        Some("C:\\windows\\x.dll")
    );
    assert_eq!(
        expand_shell_vars("%APPDATA%\\x.ico"),
        None,
        "an unknown variable"
    );
    assert_eq!(expand_shell_vars("D:\\x.ico"), None, "not on C:");
    assert_eq!(
        expand_shell_vars("é:\\x.ico"),
        None,
        "a multi-byte first character"
    );
    assert_eq!(expand_shell_vars("%SystemRoot%%x%"), None);
}

/// A PE with resources `res` (from [`rsrc`]) or, None, without any.
fn pe_res(res: Option<Vec<u8>>) -> Vec<u8> {
    let code = vec![0x90u8; 0x200];
    match res {
        Some(r) => {
            let len = r.len() as u32;
            pe_with(
                &[(b".text", 0x1000, code), (b".rsrc", 0x4000, r)],
                (0x4000, len),
            )
        }
        None => pe_with(&[(b".text", 0x1000, code)], (0, 0)),
    }
}

#[test]
fn a_programs_icon_comes_from_its_mui_or_a_shortcut_when_it_has_none() {
    let d = tmp("progico");
    let icon = || Some(rsrc(0x4000, &dib(), "x"));
    // its own
    put(&d, "C:\\P\\own.exe", &pe_res(icon()));
    assert!(program_ico(&d, "C:\\P\\own.exe").is_some());
    // none anywhere: the presenter draws its initial
    put(&d, "C:\\P\\bare.exe", &pe_res(None));
    assert_eq!(program_ico(&d, "C:\\P\\bare.exe"), None);
    // its MUI satellite (another language than en-US)
    put(&d, "C:\\P\\mui.exe", &pe_res(None));
    put(&d, "C:\\P\\de-DE\\mui.exe.mui", &pe_res(icon()));
    assert!(program_ico(&d, "C:\\P\\mui.exe").is_some());
    // a Start menu shortcut's IconLocation: a PE and index, then an .ico file
    put(&d, "C:\\P\\lnk.exe", &pe_res(None));
    put(&d, "C:\\P\\res.dll", &pe_res(icon()));
    let menu = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs";
    put(
        &d,
        &format!("{menu}\\L.lnk"),
        &lnk_icon("C:\\P\\lnk.exe", "C:\\P\\res.dll", 0),
    );
    assert!(program_ico(&d, "C:\\P\\lnk.exe").is_some());
    put(&d, "C:\\P\\ico.exe", &pe_res(None));
    let ico = {
        let img = dib();
        let mut f = vec![0, 0, 1, 0, 1, 0, 2, 2, 0, 0, 1, 0, 32, 0];
        f.extend_from_slice(&(img.len() as u32).to_le_bytes());
        f.extend_from_slice(&22u32.to_le_bytes());
        f.extend_from_slice(&img);
        f
    };
    put(&d, "C:\\P\\app.ico", &ico);
    put(
        &d,
        &format!("{menu}\\I.lnk"),
        &lnk_icon("C:\\P\\ico.exe", "C:\\P\\app.ico", 0),
    );
    assert_eq!(program_ico(&d, "C:\\P\\ico.exe").as_deref(), Some(&ico[..]));
    // a shortcut to another program, an index past the groups, a linked .ico: nothing
    put(&d, "C:\\P\\other.exe", &pe_res(None));
    put(
        &d,
        &format!("{menu}\\O.lnk"),
        &lnk_icon("C:\\P\\x.exe", "C:\\P\\app.ico", 0),
    );
    put(
        &d,
        &format!("{menu}\\O2.lnk"),
        &lnk_icon("C:\\P\\other.exe", "C:\\P\\res.dll", 5),
    );
    assert_eq!(program_ico(&d, "C:\\P\\other.exe"), None);
    put(&d, "C:\\P\\linked.exe", &pe_res(None));
    let target = crate::engine::dos_to_host(&d, "C:\\P\\app.ico").unwrap();
    let link = crate::engine::dos_to_host(&d, "C:\\P\\link.ico").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    put(
        &d,
        &format!("{menu}\\K.lnk"),
        &lnk_icon("C:\\P\\linked.exe", "C:\\P\\link.ico", 0),
    );
    assert_eq!(program_ico(&d, "C:\\P\\linked.exe"), None);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_shortcuts_target_is_looked_at_through_no_link() {
    let d = tmp("is-file-link");
    let out = d.join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("a.exe"), b"MZ").unwrap();
    std::fs::create_dir_all(d.join("drive_c/real")).unwrap();
    std::fs::write(d.join("drive_c/real/a.exe"), b"MZ").unwrap();
    std::os::unix::fs::symlink(&out, d.join("drive_c/linked")).unwrap();
    assert!(is_file(&d, "C:\\real\\a.exe"));
    assert!(!is_file(&d, "C:\\linked\\a.exe"));
    let _ = std::fs::remove_dir_all(&d);
}

/// runtimes-auto: an installer whose silent mode installer intel is sure of installs with no
/// window; the apps are found the same way, after the environment is stopped.
fn npp_installs() -> Vec<(String, Vec<u8>)> {
    let sm = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Notepad++.lnk";
    vec![
        (
            "C:\\Program Files\\Notepad++\\notepad++.exe".into(),
            b"MZ".to_vec(),
        ),
        (
            sm.into(),
            lnk(
                Some("C:\\Program Files\\Notepad++\\notepad++.exe"),
                false,
                None,
            ),
        ),
    ]
}

fn silent_install(tag: &str, reply: &'static str) -> (Fake, Result<Value, Failure>, Vec<String>) {
    let (mut f, home) = fake(tag, npp_installs());
    f.silent = Some(reply);
    let exe = home.join("npp.8.7.Installer.x64.exe");
    std::fs::write(&exe, b"MZ Nullsoft.NSIS").unwrap();
    let o = Options {
        silent: true,
        ..opts(&home, &exe)
    };
    let steps = Mutex::new(vec![]);
    let r = install(&f, &o, &Cancel::new(), &|v| {
        steps
            .lock()
            .unwrap()
            .push(v["step"].as_str().unwrap_or("").to_string())
    });
    (f, r, steps.into_inner().unwrap())
}

#[test]
fn a_sure_installer_installs_silently() {
    let (f, r, steps) = silent_install("silent-ran", "ran");
    let v = r.unwrap();
    assert_eq!(v["kind"], "installer");
    assert_eq!(v["apps"][0]["name"], "Notepad++");
    assert_eq!(v["installer"]["kind"], "nsis");
    assert_eq!(v["installer"]["steps"][0]["exit_code"], 0);
    assert!(!steps.contains(&"installer_open".to_string()), "{steps:?}");
    assert!(
        steps.contains(&"installing_silently".to_string()),
        "{steps:?}"
    );
    let calls = f.calls.lock().unwrap().clone();
    assert!(!calls.contains(&"launch".to_string()), "{calls:?}");
    let i = calls.iter().position(|c| c == "install_silent").unwrap();
    assert!(calls[i..].contains(&"stop".to_string()), "{calls:?}");
    assert!(!calls.contains(&"env_destroy".to_string()), "{calls:?}");
}

#[test]
fn an_unsure_installer_or_an_older_controller_opens_its_windows() {
    // refused: an error before any step ran changes nothing, so the windows open
    for reply in ["not_sure", "unknown", "refused"] {
        let (f, r, steps) = silent_install(&format!("silent-{reply}"), reply);
        let v = r.unwrap();
        assert_eq!(v["apps"][0]["name"], "Notepad++", "{reply}");
        assert!(v.get("installer").is_none(), "{reply}: {v}");
        // reported as not silent, with why (and intel's kind when it knows it)
        assert!(
            v["not_silent"]["why"]
                .as_str()
                .is_some_and(|w| !w.is_empty()),
            "{reply}: {v}"
        );
        assert_eq!(
            v["not_silent"]["installer"]["kind"].as_str(),
            (reply == "not_sure").then_some("7z-sfx"),
            "{reply}: {v}"
        );
        assert!(
            steps.contains(&"installer_open".to_string()),
            "{reply}: {steps:?}"
        );
        let calls = f.calls.lock().unwrap().clone();
        let s = calls.iter().position(|c| c == "install_silent").unwrap();
        let l = calls.iter().position(|c| c == "launch").unwrap();
        assert!(s < l, "{reply}: {calls:?}");
    }
}

#[test]
fn a_failed_silent_install_fails_and_leaves_nothing() {
    let (f, r, _) = silent_install("silent-failed", "failed");
    let e = r.unwrap_err();
    assert_eq!(e.kind, "installer_failed");
    let calls = f.calls.lock().unwrap().clone();
    assert!(!calls.contains(&"launch".to_string()), "{calls:?}");
    assert!(calls.contains(&"env_destroy".to_string()), "{calls:?}");
}

#[test]
fn with_installer_intel_off_install_silent_is_never_asked() {
    let (f, home) = fake("silent-off", npp_installs());
    let exe = home.join("npp.8.7.Installer.x64.exe");
    std::fs::write(&exe, b"MZ Nullsoft.NSIS").unwrap();
    let v = install(&f, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap();
    assert!(
        v.get("installer").is_none() && v.get("not_silent").is_none(),
        "{v}"
    );
    assert!(
        !f.calls
            .lock()
            .unwrap()
            .contains(&"install_silent".to_string())
    );
}

#[test]
fn open_cli_records_pending_asks_and_skips_unoffered_components() {
    struct ExplainLaunch {
        explain: Value,
        launch_ok: bool,
    }
    impl AppTools for ExplainLaunch {
        fn call(&self, tool: &str, _args: Value) -> Res<Value> {
            match tool {
                "profile_explain" => Ok(self.explain.clone()),
                "launch" if self.launch_ok => Ok(json!({"state": "running"})),
                "launch" => Err(Failure::new("app_exited_early", "exited")),
                other => Err(Failure::new(
                    "invalid_argument",
                    format!("unexpected {other}"),
                )),
            }
        }
    }

    // 1. Offered VisualCpp needed + unoffered WebView2 + dlss_offer: records VisualCpp and dlss,
    // posts both notifications, never records or posts for WebView2.
    let home = tmp("open-asks");
    let tools = ExplainLaunch {
        explain: json!({
            "runtimes_pending": [
                {"runtime": "vcredist-x64", "consent": "needed"},
                {"runtime": "webview2", "consent": "not-offered"},
            ],
            "dlss_offer": true,
        }),
        launch_ok: true,
    };
    let posted: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    let code = open_explained_and_launch(
        &tools,
        &home,
        "e1-0",
        ("e1", "C:\\Games\\Game\\game.exe"),
        None,
        None,
        &|name, id| {
            posted.lock().unwrap().push((name.into(), id.into()));
            true
        },
    );
    assert_eq!(code, 0);
    assert_eq!(
        *posted.lock().unwrap(),
        vec![
            (COMPONENT_CONSENT.to_string(), "e1-0".to_string()),
            (DLSS_OFFER.to_string(), "e1-0".to_string()),
        ]
    );
    let pending = vmmate_store::asks::take(&home);
    assert_eq!(
        pending.components,
        vec![vmmate_store::consent::Component::VisualCpp]
    );
    assert_eq!(pending.dlss, vec!["e1-0"]);

    // 2. WebView2 alone (even if an older controller labelled it "needed") neither posts nor records.
    let tools_wv = ExplainLaunch {
        explain: json!({
            "runtimes_pending": [
                {"runtime": "webview2", "consent": "needed"},
                {"runtime": "webview2", "consent": "not-offered"},
            ],
            "dlss_offer": false,
        }),
        launch_ok: true,
    };
    posted.lock().unwrap().clear();
    let code = open_explained_and_launch(
        &tools_wv,
        &home,
        "e2-0",
        ("e2", "C:\\App\\app.exe"),
        None,
        None,
        &|name, id| {
            posted.lock().unwrap().push((name.into(), id.into()));
            true
        },
    );
    assert_eq!(code, 0);
    assert!(posted.lock().unwrap().is_empty());
    assert!(vmmate_store::asks::take(&home).is_empty());

    // 3. DirectX needed records the app id in pending.directx (not pending.components) and posts.
    let tools_dx = ExplainLaunch {
        explain: json!({
            "runtimes_pending": [
                {"runtime": "directx-jun2010", "consent": "needed"},
            ],
            "dlss_offer": false,
        }),
        launch_ok: true,
    };
    posted.lock().unwrap().clear();
    let code = open_explained_and_launch(
        &tools_dx,
        &home,
        "e3-0",
        ("e3", "C:\\Games\\Orbiter\\go.cmd"),
        None,
        None,
        &|name, id| {
            posted.lock().unwrap().push((name.into(), id.into()));
            true
        },
    );
    assert_eq!(code, 0);
    assert_eq!(
        *posted.lock().unwrap(),
        vec![(COMPONENT_CONSENT.to_string(), "e3-0".to_string())]
    );
    let pending = vmmate_store::asks::take(&home);
    assert!(pending.components.is_empty());
    assert_eq!(pending.directx, vec!["e3-0"]);

    // 4. DirectX not-now records nothing and posts nothing.
    let tools_dx_nn = ExplainLaunch {
        explain: json!({
            "runtimes_pending": [
                {"runtime": "directx-jun2010", "consent": "not-now"},
            ],
            "dlss_offer": false,
        }),
        launch_ok: true,
    };
    posted.lock().unwrap().clear();
    let code = open_explained_and_launch(
        &tools_dx_nn,
        &home,
        "e3-0",
        ("e3", "C:\\Games\\Orbiter\\go.cmd"),
        None,
        None,
        &|name, id| {
            posted.lock().unwrap().push((name.into(), id.into()));
            true
        },
    );
    assert_eq!(code, 0);
    assert!(posted.lock().unwrap().is_empty());
    assert!(vmmate_store::asks::take(&home).is_empty());
    let _ = std::fs::remove_dir_all(&home);
}

/// A fake controller where after `launch` the environment stays running with a window open until
/// the test closes it, and whose `stop` writes a pending uninstall hive into `system.reg`.
struct Live {
    dir: PathBuf,
    calls: Mutex<Vec<String>>,
    /// Files written into `dir` when `launch` runs.
    installs: Mutex<Vec<(String, Vec<u8>)>>,
    /// Written to `dir/system.reg` when `stop` runs.
    pending_hive: Mutex<Option<String>>,
    /// Windows open as soon as `launch` returns.
    initial_windows: usize,
    launched: AtomicBool,
    running: AtomicBool,
    windows: std::sync::atomic::AtomicUsize,
    /// Number of `status` calls that fail before succeeding (`usize::MAX` fails every time).
    fail_status: std::sync::atomic::AtomicUsize,
    /// Number of `windows` calls that fail before succeeding (`usize::MAX` fails every time).
    fail_windows: std::sync::atomic::AtomicUsize,
    /// Whether `stop` returns an error.
    fail_stop: AtomicBool,
    /// Set if `stop` is called while a window is still open.
    stopped_with_window: AtomicBool,
    /// Number of `status` calls made so far.
    status_polls: std::sync::atomic::AtomicUsize,
    /// `status`'s `starter` part while something runs (null: none).
    starter: Mutex<Value>,
    /// What [`AppTools::outlives_us`] says.
    outlives: bool,
}

impl Live {
    fn new(tag: &str, installs: Vec<(String, Vec<u8>)>) -> (Self, PathBuf) {
        let home = tmp(&format!("{tag}-home"));
        std::fs::create_dir_all(home.join("bases/b")).unwrap();
        (
            Live {
                dir: tmp(tag),
                calls: Mutex::new(vec![]),
                installs: Mutex::new(installs),
                pending_hive: Mutex::new(None),
                initial_windows: 1,
                launched: AtomicBool::new(false),
                running: AtomicBool::new(false),
                windows: std::sync::atomic::AtomicUsize::new(0),
                fail_status: std::sync::atomic::AtomicUsize::new(0),
                fail_windows: std::sync::atomic::AtomicUsize::new(0),
                fail_stop: AtomicBool::new(false),
                stopped_with_window: AtomicBool::new(false),
                status_polls: std::sync::atomic::AtomicUsize::new(0),
                starter: Mutex::default(),
                outlives: true,
            },
            home,
        )
    }

    fn has_call(&self, name: &str) -> bool {
        self.calls.lock().unwrap().iter().any(|c| c == name)
    }

    fn close_app(&self) {
        self.windows.store(0, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
    }
}

impl AppTools for Live {
    fn outlives_us(&self) -> bool {
        self.outlives
    }

    fn call(&self, tool: &str, args: Value) -> Res<Value> {
        self.calls.lock().unwrap().push(tool.to_string());
        match tool {
            "env_create" => Ok(json!({"env": "e1", "dir": self.dir})),
            "install" => {
                let src = PathBuf::from(args["path"].as_str().unwrap());
                let name = src.file_name().unwrap().to_string_lossy().into_owned();
                let dos = format!("C:\\vmmate\\install\\{name}");
                put(&self.dir, &dos, &std::fs::read(&src).unwrap());
                Ok(json!({"env": "e1", "dos_path": dos}))
            }
            "launch" => {
                let files = self.installs.lock().unwrap().clone();
                for (dos, b) in &files {
                    put(&self.dir, dos, b);
                }
                self.running.store(true, Ordering::SeqCst);
                self.windows.store(self.initial_windows, Ordering::SeqCst);
                self.launched.store(true, Ordering::SeqCst);
                Ok(json!({"windows": vec![1; self.initial_windows]}))
            }
            "status" => {
                // a test that failed never closes the app: end by itself, not never
                if self.status_polls.fetch_add(1, Ordering::SeqCst) > 1000 {
                    self.close_app();
                }
                let left = self.fail_status.load(Ordering::SeqCst);
                if left > 0 {
                    if left != usize::MAX {
                        self.fail_status.fetch_sub(1, Ordering::SeqCst);
                    }
                    return Err(Failure::new("io", "controller busy"));
                }
                let state = if self.running.load(Ordering::SeqCst) {
                    "running"
                } else {
                    "exited"
                };
                let mut v = json!({"state": state});
                let starter = self.starter.lock().unwrap().clone();
                if state == "running" && !starter.is_null() {
                    v["starter"] = starter;
                }
                Ok(json!({"status": [v]}))
            }
            "windows" => {
                let left = self.fail_windows.load(Ordering::SeqCst);
                if left > 0 {
                    if left != usize::MAX {
                        self.fail_windows.fetch_sub(1, Ordering::SeqCst);
                    }
                    return Err(Failure::new("io", "controller busy"));
                }
                let n = self.windows.load(Ordering::SeqCst);
                let ws: Vec<Value> = (0..n).map(|i| json!({"hwnd": i + 1})).collect();
                Ok(json!({"windows": ws}))
            }
            "stop" => {
                if self.windows.load(Ordering::SeqCst) > 0 {
                    self.stopped_with_window.store(true, Ordering::SeqCst);
                }
                if self.fail_stop.load(Ordering::SeqCst) {
                    return Err(Failure::new("io", "stop failed"));
                }
                if let Some(hive) = self.pending_hive.lock().unwrap().take() {
                    std::fs::write(self.dir.join("system.reg"), hive).unwrap();
                }
                self.windows.store(0, Ordering::SeqCst);
                self.running.store(false, Ordering::SeqCst);
                Ok(json!({}))
            }
            "env_destroy" => Ok(json!({"destroyed": true})),
            _ => Ok(json!({})),
        }
    }
}

fn wait_until(pred: impl Fn() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn installer_exe(home: &Path, file_name: &str) -> PathBuf {
    let exe = home.join(file_name);
    std::fs::write(&exe, b"MZ Nullsoft.NSIS").unwrap();
    exe
}

fn assert_kept(home: &Path, v: &Value, name: &str, exe: &str) {
    assert_eq!(v["env"], "e1");
    assert_eq!(v["apps"][0]["name"], name);
    assert_eq!(v["apps"][0]["exe"], exe);
    let rec: Value =
        serde_json::from_str(&std::fs::read_to_string(record_path(home, "e1")).unwrap()).unwrap();
    assert_eq!(rec["env"], "e1");
    assert_eq!(rec["apps"][0]["name"], name);
    assert_eq!(rec["apps"][0]["exe"], exe);
}

#[test]
fn app_stays_open_past_person_limit_then_closes() {
    let (live, home) = Live::new("keep-open-limit", npp_installs());
    let exe = installer_exe(&home, "npp-setup.exe");
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_until(|| live.launched.load(Ordering::SeqCst), "launch");
            let opened = Instant::now();
            wait_until(
                || opened.elapsed() >= PERSON_LIMIT + Duration::from_millis(150),
                "open past person limit",
            );
            assert!(!live.has_call("stop"));
            live.close_app();
        });
        install(&live, &opts(&home, &exe), &Cancel::new(), &|_| {})
    });
    let v = r.unwrap();
    assert!(!live.has_call("env_destroy"));
    assert!(!live.stopped_with_window.load(Ordering::SeqCst));
    assert_kept(
        &home,
        &v,
        "Notepad++",
        "C:\\Program Files\\Notepad++\\notepad++.exe",
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

#[test]
fn cancel_with_app_open_after_new_shortcuts_keeps_it_running() {
    let (live, home) = Live::new("cancel-open-kept", npp_installs());
    let exe = installer_exe(&home, "npp-setup.exe");
    let cancel = Cancel::new();
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_until(
                || {
                    live.launched.load(Ordering::SeqCst)
                        && live.status_polls.load(Ordering::SeqCst) >= 1
                },
                "wait loop",
            );
            cancel.cancel();
        });
        install(&live, &opts(&home, &exe), &cancel, &|_| {})
    });
    let v = r.unwrap();
    assert!(!live.has_call("env_destroy"));
    assert!(!live.has_call("stop"));
    assert_kept(
        &home,
        &v,
        "Notepad++",
        "C:\\Program Files\\Notepad++\\notepad++.exe",
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

#[test]
fn cancel_before_anything_is_installed_destroys_env() {
    let (live, home) = Live::new("cancel-empty-open", vec![]);
    let exe = installer_exe(&home, "empty-setup.exe");
    let cancel = Cancel::new();
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_until(
                || {
                    live.launched.load(Ordering::SeqCst)
                        && live.status_polls.load(Ordering::SeqCst) >= 1
                },
                "wait loop",
            );
            cancel.cancel();
        });
        install(&live, &opts(&home, &exe), &cancel, &|_| {})
    });
    let e = r.unwrap_err();
    assert_eq!(e.kind, "cancelled");
    assert!(live.has_call("env_destroy"));
    assert!(!record_path(&home, "e1").exists());
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

#[test]
fn cancel_keeps_uninstall_entry_flushed_on_stop() {
    let (live, home) = Live::new(
        "cancel-pending-uninst",
        vec![("C:\\Program Files\\7-Zip\\7zFM.exe".into(), b"MZ".to_vec())],
    );
    *live.pending_hive.lock().unwrap() = Some(HIVE.to_string());
    let exe = installer_exe(&home, "7z-setup.exe");
    let cancel = Cancel::new();
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_until(
                || {
                    live.launched.load(Ordering::SeqCst)
                        && live.status_polls.load(Ordering::SeqCst) >= 1
                },
                "wait loop",
            );
            cancel.cancel();
        });
        install(&live, &opts(&home, &exe), &cancel, &|_| {})
    });
    let v = r.unwrap();
    assert!(!live.has_call("env_destroy"));
    assert!(live.has_call("stop"));
    assert_kept(
        &home,
        &v,
        "7-Zip 24.08 (x64)",
        "C:\\Program Files\\7-Zip\\7zFM.exe",
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

#[test]
fn nothing_installed_and_no_window_past_person_limit_fails_and_destroys() {
    let (mut live, home) = Live::new("no-window-limit", vec![]);
    live.initial_windows = 0;
    let exe = installer_exe(&home, "hung-setup.exe");
    let e = install(&live, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap_err();
    assert_eq!(e.kind, "installer_failed");
    assert!(live.has_call("env_destroy"));
    assert!(!record_path(&home, "e1").exists());
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

#[test]
fn transient_look_errors_retry_and_persistent_or_stop_errors_keep_installed_app() {
    // Transient status and windows failures while the app is open: retried and finishes Ok.
    let (live, home) = Live::new("transient-err", npp_installs());
    live.fail_status.store(1, Ordering::SeqCst);
    live.fail_windows.store(1, Ordering::SeqCst);
    let exe = installer_exe(&home, "npp-setup.exe");
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_until(
                || {
                    live.fail_status.load(Ordering::SeqCst) == 0
                        && live.fail_windows.load(Ordering::SeqCst) == 0
                        && live.status_polls.load(Ordering::SeqCst) >= 3
                },
                "retries to pass",
            );
            live.close_app();
        });
        install(&live, &opts(&home, &exe), &Cancel::new(), &|_| {})
    });
    let v = r.unwrap();
    assert!(!live.has_call("env_destroy"));
    assert_kept(
        &home,
        &v,
        "Notepad++",
        "C:\\Program Files\\Notepad++\\notepad++.exe",
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);

    // Status fails for good after new shortcuts: kept.
    let (live, home) = Live::new("status-fails-forever", npp_installs());
    live.fail_status.store(usize::MAX, Ordering::SeqCst);
    let exe = installer_exe(&home, "npp-setup.exe");
    let v = install(&live, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap();
    assert!(!live.has_call("env_destroy"));
    assert_kept(
        &home,
        &v,
        "Notepad++",
        "C:\\Program Files\\Notepad++\\notepad++.exe",
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);

    // Stop fails after new shortcuts: kept.
    let (live, home) = Live::new("stop-fails-kept", npp_installs());
    live.fail_stop.store(true, Ordering::SeqCst);
    let exe = installer_exe(&home, "npp-setup.exe");
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_until(|| live.launched.load(Ordering::SeqCst), "launch");
            live.close_app();
        });
        install(&live, &opts(&home, &exe), &Cancel::new(), &|_| {})
    });
    let v = r.unwrap();
    assert!(live.has_call("stop"));
    assert!(!live.has_call("env_destroy"));
    assert_kept(
        &home,
        &v,
        "Notepad++",
        "C:\\Program Files\\Notepad++\\notepad++.exe",
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

#[test]
fn cancel_during_finding_or_icons_keeps_the_app_once() {
    let sm = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Notepad++.lnk";
    for step in ["finding", "icons"] {
        let img = pe_res(Some(rsrc(0x4000, &dib(), "Notepad++")));
        let installs = vec![
            ("C:\\Program Files\\Notepad++\\notepad++.exe".into(), img),
            (
                sm.into(),
                lnk(
                    Some("C:\\Program Files\\Notepad++\\notepad++.exe"),
                    false,
                    None,
                ),
            ),
        ];
        let (live, home) = Live::new(&format!("cancel-{step}"), installs);
        let exe = installer_exe(&home, "npp-setup.exe");
        let cancel = Cancel::new();
        let hit = AtomicBool::new(false);
        let r = std::thread::scope(|sc| {
            sc.spawn(|| {
                wait_until(|| live.launched.load(Ordering::SeqCst), "launch");
                live.close_app();
            });
            install(&live, &opts(&home, &exe), &cancel, &|ev| {
                if ev["step"] == step && !hit.swap(true, Ordering::SeqCst) {
                    cancel.cancel();
                    std::thread::sleep(Duration::from_millis(30));
                }
            })
        });
        assert!(hit.load(Ordering::SeqCst), "never reached step {step}");
        let v = r.unwrap();
        assert!(!live.has_call("env_destroy"), "{step}");
        assert_kept(
            &home,
            &v,
            "Notepad++",
            "C:\\Program Files\\Notepad++\\notepad++.exe",
        );
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&live.dir);
    }
}

#[test]
fn uninstall_entry_without_a_program_is_kept_with_its_display_name() {
    let hive = r#"WINE REGISTRY Version 2
[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\AcmeRuntime] 1700000000
"DisplayName"="Acme Runtime"
"#;
    let (live, home) = Live::new("uninst-no-exe", vec![]);
    *live.pending_hive.lock().unwrap() = Some(hive.to_string());
    let exe = installer_exe(&home, "acme-setup.exe");
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_until(|| live.launched.load(Ordering::SeqCst), "launch");
            live.close_app();
        });
        install(&live, &opts(&home, &exe), &Cancel::new(), &|_| {})
    });
    let v = r.unwrap();
    assert!(!live.has_call("env_destroy"));
    assert_kept(
        &home,
        &v,
        "Acme Runtime",
        "C:\\vmmate\\install\\acme-setup.exe",
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

#[test]
fn early_record_exists_while_the_app_is_still_open() {
    let (live, home) = Live::new("early-record", npp_installs());
    let exe = installer_exe(&home, "npp-setup.exe");
    let saw_record = AtomicBool::new(false);
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_until(|| live.launched.load(Ordering::SeqCst), "launch");
            wait_until(
                || record_path(&home, "e1").is_file(),
                "early record while app is open",
            );
            assert!(live.windows.load(Ordering::SeqCst) > 0);
            assert!(live.running.load(Ordering::SeqCst));
            let rec: Value =
                serde_json::from_str(&std::fs::read_to_string(record_path(&home, "e1")).unwrap())
                    .unwrap();
            assert_eq!(rec["env"], "e1");
            assert_eq!(rec["apps"][0]["name"], "Notepad++");
            assert_eq!(
                rec["apps"][0]["exe"],
                "C:\\Program Files\\Notepad++\\notepad++.exe"
            );
            saw_record.store(true, Ordering::SeqCst);
            live.close_app();
        });
        install(&live, &opts(&home, &exe), &Cancel::new(), &|_| {})
    });
    assert!(saw_record.load(Ordering::SeqCst));
    let v = r.unwrap();
    assert!(!live.has_call("env_destroy"));
    assert_kept(
        &home,
        &v,
        "Notepad++",
        "C:\\Program Files\\Notepad++\\notepad++.exe",
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

/// An install that `end` ends once the wait has looked at the open app.
fn end_while_open(live: &Live, home: &Path, exe: &Path, cancel: &Cancel, end: &dyn Fn()) -> Value {
    std::thread::scope(|sc| {
        let h = sc.spawn(|| install(live, &opts(home, exe), cancel, &|_| {}));
        wait_until(
            || live.status_polls.load(Ordering::SeqCst) >= 1,
            "wait loop",
        );
        end();
        h.join().unwrap()
    })
    .unwrap()
}

/// A program that wants administrator rights and installs nothing may be in use already: a
/// cancel, SIGTERM (what quitting VMMate sends) or an error keeps it.
#[test]
fn an_admin_program_in_use_is_kept() {
    let admin = |home: &Path| {
        let exe = home.join("tool.exe");
        std::fs::write(&exe, b"MZ level=\"requireAdministrator\"").unwrap();
        exe
    };
    let check = |live: &Live, home: &Path, v: &Value| {
        assert!(!live.has_call("env_destroy"));
        assert!(!live.has_call("stop"));
        assert_eq!(v["kind"], "program");
        assert_kept(home, v, "tool", "C:\\vmmate\\install\\tool.exe");
        let _ = std::fs::remove_dir_all(home);
        let _ = std::fs::remove_dir_all(&live.dir);
    };

    let (live, home) = Live::new("admin-cancel", vec![]);
    let exe = admin(&home);
    let c = Cancel::new();
    let v = end_while_open(&live, &home, &exe, &c, &|| c.cancel());
    check(&live, &home, &v);

    let (live, home) = Live::new("admin-errors", vec![]);
    live.fail_windows.store(usize::MAX, Ordering::SeqCst);
    let exe = admin(&home);
    let v = install(&live, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap();
    check(&live, &home, &v);

    let (live, home) = Live::new("admin-sigterm", vec![]);
    let exe = admin(&home);
    let c = Cancel::with_sigint();
    let v = end_while_open(&live, &home, &exe, &c, &|| {
        // SAFETY: `with_sigint` has installed a handler that only stores to an atomic.
        unsafe { libc::raise(libc::SIGTERM) };
    });
    for sig in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: back to the default, as before this test.
        unsafe { libc::signal(sig, libc::SIG_DFL) };
    }
    check(&live, &home, &v);
}

/// An app the wait has seen is kept although the last look finds nothing and `stop` fails.
#[test]
fn what_the_wait_has_seen_counts_when_the_environment_cannot_be_stopped() {
    let (live, home) = Live::new("seen-once", npp_installs());
    live.fail_stop.store(true, Ordering::SeqCst);
    let exe = installer_exe(&home, "npp-setup.exe");
    let c = Cancel::new();
    let v = end_while_open(&live, &home, &exe, &c, &|| {
        wait_until(|| record_path(&home, "e1").is_file(), "early record");
        for (dos, _) in npp_installs() {
            let _ = std::fs::remove_file(host(&live.dir, &dos).unwrap());
        }
        c.cancel();
    });
    assert!(!live.has_call("env_destroy"));
    assert_kept(
        &home,
        &v,
        "Notepad++",
        "C:\\Program Files\\Notepad++\\notepad++.exe",
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

#[test]
fn folder_install_passes_folder_and_joins_program_dos_path() {
    let (f, home) = fake("folder-prog", vec![]);
    let app_dir = std::fs::canonicalize(tmp("folder-prog-src"))
        .unwrap()
        .join("MyApp");
    std::fs::create_dir_all(&app_dir).unwrap();
    let exe = app_dir.join("game.exe");
    std::fs::write(&exe, b"MZ plain").unwrap();
    std::fs::write(app_dir.join("helper.dll"), b"MZ dll").unwrap();

    let o = Options {
        folder: true,
        ..opts(&home, &exe)
    };
    let v = install(&f, &o, &Cancel::new(), &|_| {}).unwrap();
    assert_eq!(v["kind"], "program");
    assert_eq!(v["apps"][0]["exe"], "C:\\vmmate\\install\\MyApp\\game.exe");

    let args = f.call_args.lock().unwrap();
    let inst_args = args
        .iter()
        .find(|(t, _)| t == "install")
        .map(|(_, a)| a)
        .unwrap();
    assert_eq!(
        inst_args["path"].as_str().unwrap(),
        app_dir.to_string_lossy()
    );
}

#[test]
fn folder_install_for_installer_launches_program_inside_installed_folder() {
    let sm = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Demo.lnk";
    let (f, home) = fake(
        "folder-inst",
        vec![
            ("C:\\Program Files\\Demo\\demo.exe".into(), b"MZ".to_vec()),
            (
                sm.into(),
                lnk(Some("C:\\Program Files\\Demo\\demo.exe"), false, None),
            ),
        ],
    );
    let pkg = std::fs::canonicalize(tmp("folder-inst-src"))
        .unwrap()
        .join("SetupPkg");
    std::fs::create_dir_all(&pkg).unwrap();
    let exe = pkg.join("setup.exe");
    std::fs::write(&exe, b"MZ Nullsoft.NSIS").unwrap();
    std::fs::write(pkg.join("data.bin"), b"payload").unwrap();

    let o = Options {
        folder: true,
        ..opts(&home, &exe)
    };
    let v = install(&f, &o, &Cancel::new(), &|_| {}).unwrap();
    assert_eq!(v["kind"], "installer");
    assert_eq!(v["apps"][0]["exe"], "C:\\Program Files\\Demo\\demo.exe");

    let args = f.call_args.lock().unwrap();
    let inst_args = args
        .iter()
        .find(|(t, _)| t == "install")
        .map(|(_, a)| a)
        .unwrap();
    assert_eq!(inst_args["path"].as_str().unwrap(), pkg.to_string_lossy());
    let launch_args = args
        .iter()
        .find(|(t, _)| t == "launch")
        .map(|(_, a)| a)
        .unwrap();
    assert_eq!(
        launch_args["exe"].as_str().unwrap(),
        "C:\\vmmate\\install\\SetupPkg\\setup.exe"
    );
}

#[test]
fn folder_install_refuses_wide_folder_before_env_create_and_allows_staged_copy() {
    let (f, home) = fake("folder-wide", vec![]);
    // Directly inside `home` (a vmmate data folder) is always too wide.
    let exe = home.join("app.exe");
    std::fs::write(&exe, b"MZ plain").unwrap();
    let o = Options {
        folder: true,
        ..opts(&home, &exe)
    };
    let err = install(&f, &o, &Cancel::new(), &|_| {}).unwrap_err();
    assert_eq!(err.kind, "not_supported");
    assert!(
        err.message
            .contains("VMMate doesn't copy this folder as a whole"),
        "{}",
        err.message
    );
    assert!(
        !f.calls.lock().unwrap().contains(&"env_create".to_string()),
        "wide folder must be refused before env_create"
    );

    // A staged folder directly under <home>/tmp/picked-*/ is exempt and accepted.
    let staged_dir = home.join("tmp/picked-42/MyApp");
    std::fs::create_dir_all(&staged_dir).unwrap();
    let staged_exe = staged_dir.join("app.exe");
    std::fs::write(&staged_exe, b"MZ plain").unwrap();
    let o2 = Options {
        folder: true,
        ..opts(&home, &staged_exe)
    };
    let v = install(&f, &o2, &Cancel::new(), &|_| {}).unwrap();
    assert_eq!(v["apps"][0]["exe"], "C:\\vmmate\\install\\MyApp\\app.exe");
}

#[test]
fn without_folder_flag_install_passes_file_path_only() {
    let (f, home) = fake("folder-off", vec![]);
    let app_dir = tmp("folder-off-src").join("MyApp");
    std::fs::create_dir_all(&app_dir).unwrap();
    let exe = app_dir.join("app.exe");
    std::fs::write(&exe, b"MZ plain").unwrap();
    let v = install(&f, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap();
    assert_eq!(v["apps"][0]["exe"], "C:\\vmmate\\install\\app.exe");
    let args = f.call_args.lock().unwrap();
    let inst_args = args
        .iter()
        .find(|(t, _)| t == "install")
        .map(|(_, a)| a)
        .unwrap();
    assert_eq!(inst_args["path"].as_str().unwrap(), exe.to_string_lossy());
}

const NPP: &str = "C:\\Program Files\\Notepad++\\notepad++.exe";

/// `status`'s `starter` part: the installer has ended and left these running.
fn left_running(running: &[&str], unclear: &[&str]) -> Value {
    let list = |v: &[&str]| -> Vec<Value> {
        v.iter()
            .map(|p| json!({"program": p, "mac_pid": 7}))
            .collect()
    };
    json!({"exited": true, "exit_code": 0, "running": list(running), "unclear": list(unclear)})
}

/// Install while the ended installer has left `starter` running with a window: whether the
/// install ended with the app still open, and what `stop` calls there were. An install that
/// waits is ended by closing the app.
fn install_with_left(
    tag: &str,
    file: &str,
    installs: Vec<(String, Vec<u8>)>,
    starter: Value,
    outlives: bool,
) -> (bool, Live, PathBuf, Value) {
    let (mut live, home) = Live::new(tag, installs);
    live.outlives = outlives;
    *live.starter.lock().unwrap() = starter;
    let exe = installer_exe(&home, file);
    let done = AtomicBool::new(false);
    let still_open = AtomicBool::new(false);
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_until(|| live.launched.load(Ordering::SeqCst), "launch");
            let t = Instant::now();
            while !done.load(Ordering::SeqCst) && t.elapsed() < SETTLE * 12 {
                std::thread::sleep(Duration::from_millis(5));
            }
            still_open.store(
                done.load(Ordering::SeqCst) && live.running.load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
            live.close_app();
        });
        let r = install(&live, &opts(&home, &exe), &Cancel::new(), &|_| {});
        done.store(true, Ordering::SeqCst);
        r
    });
    (still_open.load(Ordering::SeqCst), live, home, r.unwrap())
}

#[test]
fn an_app_the_installer_opened_ends_the_install_and_stays_open() {
    for (tag, starter) in [
        ("left-unclear", left_running(&[], &[NPP])),
        (
            "left-running",
            left_running(&["c:/program files/notepad++/NOTEPAD++.EXE"], &[]),
        ),
        // an updater of its own beside it may stay
        (
            "left-updater",
            left_running(&[NPP], &["C:\\Program Files\\Notepad++\\updater\\gup.exe"]),
        ),
    ] {
        let (open, live, home, v) =
            install_with_left(tag, "npp-setup.exe", npp_installs(), starter, true);
        assert!(open, "{tag}: the install waited for the app to close");
        assert!(!live.has_call("stop"), "{tag}");
        assert!(!live.has_call("env_destroy"), "{tag}");
        assert_kept(&home, &v, "Notepad++", NPP);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&live.dir);
    }
}

#[test]
fn an_msi_whose_app_is_open_ends_too() {
    let (live, home) = Live::new("left-msi", npp_installs());
    *live.starter.lock().unwrap() = left_running(&[], &[NPP]);
    let msi = home.join("npp.msi");
    std::fs::write(&msi, [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]).unwrap();
    let v = install(&live, &opts(&home, &msi), &Cancel::new(), &|_| {}).unwrap();
    assert_eq!(v["kind"], "msi");
    assert!(!live.has_call("stop"));
    assert!(live.running.load(Ordering::SeqCst));
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

#[test]
fn an_installer_still_at_work_is_waited_for() {
    for (tag, left) in [
        (
            "work-temp",
            vec![NPP, "C:\\users\\vmmate\\Temp\\is-X.tmp\\setup.tmp"],
        ),
        ("work-self", vec![NPP, "C:\\vmmate\\install\\npp-setup.exe"]),
        ("work-msi", vec![NPP, "C:\\windows\\system32\\msiexec.exe"]),
        (
            "work-slashes",
            vec![NPP, "C:/users/vmmate/Temp/is-X.tmp/setup.tmp"],
        ),
        ("work-unknown", vec![NPP, ""]),
        ("work-other", vec!["C:\\Program Files\\Maker\\updater.exe"]),
    ] {
        let (open, live, home, _) = install_with_left(
            tag,
            "npp-setup.exe",
            npp_installs(),
            left_running(&[], &left),
            true,
        );
        assert!(!open, "{tag}: ended while the installer was at work");
        assert!(live.has_call("stop"), "{tag}");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&live.dir);
    }
}

#[test]
fn an_entry_that_only_names_the_installer_is_no_open_app() {
    let me = "C:\\vmmate\\install\\setup.exe";
    let (live, home) = Live::new("left-entry", vec![]);
    let inst = Installer {
        home: home.clone(),
        dir: live.dir.clone(),
        kind: Kind::Installer,
        name: "setup.exe".into(),
        exe: me.into(),
        shortcuts: BTreeSet::new(),
        entries: BTreeSet::new(),
        started: AtomicBool::new(true),
        launched: AtomicBool::new(true),
        seen: Mutex::new(vec![Found {
            name: "Setup".into(),
            exe: me.into(),
        }]),
    };
    assert!(!inst.app_open(&left_running(&[me], &[])));
    assert!(!inst.app_open(&left_running(&["C:\\Other\\a.exe"], &[])));
    assert!(!inst.app_open(&Value::Null));
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}

#[test]
fn an_app_closed_at_once_or_one_that_would_end_with_us_ends_the_old_way() {
    // open for less than SETTLE
    let (live, home) = Live::new("left-short", npp_installs());
    *live.starter.lock().unwrap() = left_running(&[], &[NPP]);
    let exe = installer_exe(&home, "npp-setup.exe");
    std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_until(|| live.launched.load(Ordering::SeqCst), "launch");
            live.close_app();
        });
        install(&live, &opts(&home, &exe), &Cancel::new(), &|_| {}).unwrap();
    });
    assert!(live.has_call("stop"));
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);

    // run in this process: the app would close as soon as the install returned
    let (open, live, home, _) = install_with_left(
        "left-own",
        "npp-setup.exe",
        npp_installs(),
        left_running(&[], &[NPP]),
        false,
    );
    assert!(!open);
    assert!(live.has_call("stop"));
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&live.dir);
}
