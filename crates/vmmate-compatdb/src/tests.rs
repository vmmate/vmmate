use super::*;

/// A tiny PE32+ (one `.data` section at RVA 0x1000, raw at 0x200): `dlls` imported through a
/// descriptor table at the section start, `extra` appended after the names (marker strings).
fn pe(machine: u16, subsystem: u16, dll: bool, dlls: &[&str], extra: &[u8]) -> Vec<u8> {
    // section body: descriptors @0 (20 bytes each + terminator), thunks @0x400, names @0x800
    let mut body = vec![0u8; 0x800];
    let mut names = Vec::new();
    for (i, d) in dlls.iter().enumerate() {
        let name_rva = 0x1800 + names.len() as u32;
        names.extend_from_slice(d.as_bytes());
        names.push(0);
        let thunk_rva = 0x1400 + (i as u32) * 16;
        let o = i * 20;
        body[o..o + 4].copy_from_slice(&thunk_rva.to_le_bytes());
        body[o + 12..o + 16].copy_from_slice(&name_rva.to_le_bytes());
        body[o + 16..o + 20].copy_from_slice(&thunk_rva.to_le_bytes());
        // one ordinal import, then the 0 terminator
        let t = 0x400 + i * 16;
        body[t..t + 8].copy_from_slice(&((1u64 << 63) | 1).to_le_bytes());
    }
    body.extend_from_slice(&names);
    body.extend_from_slice(extra);
    let lfanew = 0x40usize;
    let opt_size = 112 + 16 * 8;
    let st = lfanew + 24 + opt_size;
    let raw = 0x200usize;
    let mut v = vec![0u8; raw + body.len().div_ceil(0x200) * 0x200];
    v[0] = b'M';
    v[1] = b'Z';
    v[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
    v[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
    let fh = lfanew + 4;
    let w16 = |v: &mut Vec<u8>, o: usize, x: u16| v[o..o + 2].copy_from_slice(&x.to_le_bytes());
    let w32 = |v: &mut Vec<u8>, o: usize, x: u32| v[o..o + 4].copy_from_slice(&x.to_le_bytes());
    w16(&mut v, fh, machine);
    w16(&mut v, fh + 2, 1);
    w16(&mut v, fh + 16, opt_size as u16);
    w16(&mut v, fh + 18, 0x22 | if dll { 0x2000 } else { 0 });
    let o = fh + 20;
    w16(&mut v, o, 0x20b);
    v[o + 24..o + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
    w32(&mut v, o + 32, 0x1000);
    w32(&mut v, o + 36, 0x200);
    let size = 0x1000 + (body.len() as u32).div_ceil(0x1000) * 0x1000;
    w32(&mut v, o + 56, size);
    w32(&mut v, o + 60, 0x200);
    w16(&mut v, o + 68, subsystem);
    w32(&mut v, o + 108, 16);
    if !dlls.is_empty() {
        w32(&mut v, o + 112 + 8, 0x1000);
        w32(&mut v, o + 112 + 8 + 4, (dlls.len() as u32 + 1) * 20);
    }
    v[st..st + 5].copy_from_slice(b".data");
    w32(&mut v, st + 8, body.len() as u32);
    w32(&mut v, st + 12, 0x1000);
    w32(&mut v, st + 16, body.len().div_ceil(0x200) as u32 * 0x200);
    w32(&mut v, st + 20, raw as u32);
    v[raw..raw + body.len()].copy_from_slice(&body);
    v
}

const X64: u16 = 0x8664;
const GUI: u16 = 2;

fn db() -> Db {
    let j = serde_json::json!({
        "format": 1,
        "installer_kinds": {"nsis": {"tested": 15, "installed": 12}},
        "overrides": [{"exe": "odd.exe", "note": "vmmate gives it Wine's D3D12"}],
        "anti_cheat_titles": [
            {"name": "Valorant", "anti_cheat": ["Vanguard"], "status": "denied"},
            {"name": "HELLDIVERS™ 2", "anti_cheat": ["Easy Anti-Cheat"], "status": "linux_only", "steam": "553850"}
        ],
        "entries": [
            {"id": "notepadpp", "name": "Notepad++ 8.9.8.1", "kind": "app", "verdict": "works",
             "tested": "2026-10-28", "engine": "wine-arm64x-wow-ref1",
             "exe": ["notepad++.exe"], "files": ["npp.8.9.8.1.portable.x64.zip"],
             "sha256": ["beddf5548e75c97930d1575ba1c7d113e6e2b33d0a200310e734ca08e225f414"]},
            {"id": "7zip", "name": "7-Zip 26.04", "kind": "app", "verdict": "works",
             "exe": ["7zfm.exe"], "files": ["7z2604-x64.exe"]},
            {"id": "7zip-920", "name": "7-Zip 9.20", "kind": "app", "verdict": "works",
             "exe": ["7zfm.exe"], "files": ["7z920.msi"]},
            {"id": "audacity", "name": "Audacity 4.0.1", "kind": "app", "verdict": "works_with_notes",
             "notes": ["it does not quit cleanly when closed"], "reasons": ["gaps"]},
            {"id": "audacity-302", "name": "Audacity 3.0.2", "kind": "app", "verdict": "doesnt_work_yet",
             "notes": ["no main window appears"], "reasons": ["fails"]},
            {"id": "chrome", "name": "Google Chrome 156.0.8078.48", "kind": "app", "verdict": "doesnt_work_yet",
             "notes": ["its installer fails"], "reasons": ["installer_fails"]},
            {"id": "edge", "name": "Microsoft Edge 156.0.4314.50", "kind": "app", "verdict": "works_with_notes"},
            {"id": "godot-platformer", "name": "Godot 4.7.2 Platformer 3D (Forward+, D3D12)", "kind": "game",
             "verdict": "works", "api": "D3D12", "exe": ["godot.exe"]}
        ]
    });
    Db::parse(j.to_string().as_bytes()).unwrap()
}

fn title(db: &Db, t: &str) -> Answer {
    verdict(
        db,
        &Query {
            title: Some(t),
            ..Query::default()
        },
    )
}

fn file(db: &Db, name: &str, bytes: &[u8]) -> Answer {
    check_reader(db, name, bytes.len() as u64, bytes)
        .unwrap()
        .answer
}

#[test]
fn bundled_db_parses_and_holds_our_results() {
    let db = Db::bundled();
    // all 78 tested apps ship (docs/compat/publish-apps.json) and the games
    assert!(db.entries.len() >= 90, "{}", db.entries.len());
    assert!(db.entries.iter().filter(|e| e.kind == "app").count() >= 78);
    assert!(db.entries.iter().any(|e| e.kind == "game"));
    assert!(db.entries.iter().all(|e| !e.name.is_empty()));
    // the parse is not the empty fallback
    assert!(Db::parse(Db::bundled_bytes()).is_ok());
    let a = title(db, "SuperTuxKart");
    assert_eq!(a.source, Source::Tested);
    assert_eq!(a.matched.unwrap().id, "stk");
    let a = title(db, "Notepad++");
    assert_eq!(a.source, Source::Tested);
    assert_eq!(a.matched.unwrap().id, "notepadpp");
}

#[test]
fn malformed_databases_are_refused() {
    assert!(Db::parse(b"").is_err());
    assert!(Db::parse(b"{\"format\": 3, \"entries\": []}").is_err());
    assert!(
        Db::parse(
            br#"{"format":1,"entries":[{"id":"","name":"x","kind":"app","verdict":"works"}]}"#
        )
        .is_err()
    );
    assert!(
        Db::parse(
            br#"{"format":1,"entries":[{"id":"a","name":"x","kind":"app","verdict":"great"}]}"#
        )
        .is_err()
    );
    assert!(Db::parse(br#"{"format":1,"entries":[{"id":"a","name":"x","kind":"app","verdict":"works","sha256":["zz"]}]}"#).is_err());
    assert!(Db::parse(&vec![b' '; db::MAX_DB_BYTES + 1]).is_err());
}

#[test]
fn titles_match_without_versions_or_noise() {
    let db = db();
    for t in ["notepad++", "Notepad++ 8.9 x64 setup", "NOTEPAD++ portable"] {
        let a = title(&db, t);
        assert_eq!(a.verdict, Verdict::Works, "{t}");
        assert_eq!(a.matched.as_ref().unwrap().how, "title");
        assert_eq!(a.tested.as_deref(), Some("2026-10-28"));
        assert_eq!(a.engine.as_deref(), Some("wine-arm64x-wow-ref1"));
    }
    // Windows' Notepad is not Notepad++
    assert_eq!(title(&db, "Notepad").verdict, Verdict::Unknown);
    assert_eq!(title(&db, "google chrome").verdict, Verdict::DoesntWorkYet);
    assert_eq!(
        title(&db, "Microsoft Edge").verdict,
        Verdict::WorksWithNotes
    );
    let none = title(&db, "Photoshop 2026");
    assert_eq!(none.verdict, Verdict::Unknown);
    assert_eq!(none.source, Source::None);
    assert!(none.reasons.contains(&"not_tested".to_string()));
    assert_eq!(title(&db, "").verdict, Verdict::Unknown);
}

#[test]
fn versions_with_the_same_result_answer_and_different_results_do_not_guess() {
    let db = db();
    // both 7-Zip versions work: answer, and name the other version
    let a = title(&db, "7-Zip");
    assert_eq!(a.verdict, Verdict::Works);
    assert_eq!(a.source, Source::Tested);
    assert!(a.candidates.iter().any(|c| c.id.starts_with("7zip")));
    // Audacity 4 works with notes, 3.0.2 fails: no guess
    let a = title(&db, "audacity");
    assert_eq!(a.verdict, Verdict::Unknown);
    assert!(a.reasons.contains(&"several_versions".to_string()));
    assert_eq!(a.candidates.len(), 2);
    // a version in the title picks one
    let a = title(&db, "Audacity 3.0.2");
    assert_eq!(a.verdict, Verdict::DoesntWorkYet);
    assert_eq!(a.matched.unwrap().id, "audacity-302");
    // a version no entry has stays ambiguous
    assert_eq!(title(&db, "Audacity 2.4").verdict, Verdict::Unknown);
    // "3.0.2" is not inside "13.0.2"
    assert!(!predict::has_version_for_test("Foo 13.0.2", "3.0.2"));
    assert!(predict::has_version_for_test("Foo 3.0.2.1", "3.0.2"));
}

#[test]
fn exact_installer_and_file_names_match_first() {
    let db = db();
    let a = verdict(
        &db,
        &Query {
            sha256: Some("BEDDF5548E75C97930D1575BA1C7D113E6E2B33D0A200310E734CA08E225F414"),
            file_name: Some("renamed.bin"),
            ..Query::default()
        },
    );
    assert_eq!(a.matched.unwrap().how, "sha256");
    let a = verdict(
        &db,
        &Query {
            file_name: Some("/Users/x/Downloads/npp.8.9.8.1.portable.x64.zip"),
            ..Query::default()
        },
    );
    assert_eq!(a.matched.unwrap().how, "file_name");
    // a generic name never matches by name alone, even when an entry lists it
    let mut g = db.clone();
    g.entries[1].files.push("setup.exe".into());
    let a = verdict(
        &g,
        &Query {
            file_name: Some("Setup.exe"),
            ..Query::default()
        },
    );
    assert_eq!(a.matched, None);
    // 7zFM.exe is in two entries: falls through to title matching of the stem, then ties
    // (both work; matched by name only, so below Works)
    let a = verdict(
        &db,
        &Query {
            file_name: Some("7zFM.exe"),
            ..Query::default()
        },
    );
    assert_eq!(a.verdict, Verdict::WorksWithNotes);
}

#[test]
fn inspects_machine_imports_and_subsystem() {
    let b = pe(
        X64,
        GUI,
        false,
        &[
            "KERNEL32.dll",
            "d3d12.dll",
            "steam_api64.dll",
            "mscoree.dll",
        ],
        b"",
    );
    let f = inspect(&b);
    assert_eq!(f.format, "pe");
    assert_eq!(f.machine.as_deref(), Some("x64"));
    assert_eq!(f.subsystem, Some("gui"));
    assert!(!f.dll);
    assert_eq!(f.graphics, vec!["d3d12"]);
    assert_eq!(f.launchers, vec!["steam"]);
    assert!(f.dotnet);
    assert_eq!(f.parse_error, None);

    let a = file(&db(), "game.exe", &b);
    assert_eq!(a.verdict, Verdict::Unknown, "a prediction is never Works");
    assert_eq!(a.source, Source::Predicted);
    for r in ["d3d12", "launcher", "dotnet", "not_tested"] {
        assert!(a.reasons.iter().any(|x| x == r), "{r}: {:?}", a.reasons);
    }
}

#[test]
fn anti_cheat_drivers_and_foreign_cpus_do_not_work() {
    let db = db();
    let b = pe(
        X64,
        GUI,
        false,
        &["kernel32.dll"],
        b"..start_protected_game EasyAntiCheat_EOS..",
    );
    let a = file(&db, "game.exe", &b);
    assert_eq!(a.verdict, Verdict::DoesntWorkYet);
    assert!(a.notes.iter().any(|n| n.contains("EasyAntiCheat")));
    let b = pe(X64, GUI, false, &[], b"\\drivers\\vgk.sys");
    let a = file(&db, "valorant.exe", &b);
    assert_eq!(a.verdict, Verdict::DoesntWorkYet);
    assert!(a.notes.iter().any(|n| n.contains("kernel driver")));
    let a = file(&db, "x.sys", &pe(X64, 1, true, &[], b""));
    assert!(a.reasons.contains(&"driver".to_string()));
    assert!(!a.reasons.contains(&"library".to_string()));
    assert_eq!(a.verdict, Verdict::DoesntWorkYet);
    let a = file(&db, "old.exe", &pe(0x1c4, GUI, false, &[], b""));
    assert_eq!(a.verdict, Verdict::DoesntWorkYet);
    assert_eq!(a.file.unwrap().machine.as_deref(), Some("arm32"));
    let a = file(&db, "lib.dll", &pe(X64, GUI, true, &[], b""));
    assert_eq!(a.verdict, Verdict::Unknown);
    assert!(a.reasons.contains(&"library".to_string()));
}

#[test]
fn a_tested_result_keeps_its_verdict_and_gains_file_notes() {
    let db = db();
    // a fresh build of Notepad++ (no hash match) named as the tested program, no version
    // resource: the name alone does not earn "Works"
    let b = pe(X64, GUI, false, &["d3d12.dll"], b"");
    let a = file(&db, "notepad++.exe", &b);
    assert_eq!(a.verdict, Verdict::WorksWithNotes);
    assert_eq!(a.source, Source::Tested);
    assert!(a.reasons.contains(&"d3d12".to_string()));
    assert!(a.reasons.contains(&"name_only".to_string()));
    assert!(!a.reasons.contains(&"not_tested".to_string()));
    // with its version resource naming the tested version: Works
    let f = facts_pe("x64", "Notepad++", "8.9.8.1");
    let a = by_file(&db, "notepad++.exe", &f);
    assert_eq!(a.verdict, Verdict::Works, "{:?}", a.notes);
}

fn facts_pe(machine: &str, product: &str, version: &str) -> Facts {
    Facts {
        format: "pe",
        machine: Some(machine.into()),
        subsystem: Some("gui"),
        product_name: Some(product.into()),
        product_version: Some(version.into()),
        ..Facts::default()
    }
}

fn by_file(db: &Db, name: &str, f: &Facts) -> Answer {
    verdict(
        db,
        &Query {
            file_name: Some(name),
            facts: Some(f),
            ..Query::default()
        },
    )
}

fn py_db() -> Db {
    let j = serde_json::json!({
        "format": 1,
        "entries": [
            {"id": "python", "name": "Python 3.13.17", "kind": "app", "verdict": "works", "arch": "x64",
             "exe": ["python.exe"], "files": ["python-3.13.17-amd64.exe"]},
            {"id": "firefox", "name": "Firefox 157.0.1", "kind": "app", "verdict": "works", "arch": "x64",
             "exe": ["firefox.exe"]},
            {"id": "edge", "name": "Microsoft Edge 156.0.4314.50", "kind": "app", "verdict": "works", "arch": "x64",
             "exe": ["msedge.exe"]},
            {"id": "vscode", "name": "Visual Studio Code 1.143.1", "kind": "app", "verdict": "works", "arch": "x64",
             "exe": ["code.exe"]},
            {"id": "paintdotnet", "name": "Paint.NET 5.1.12 (portable)", "kind": "app", "verdict": "works", "arch": "x64",
             "exe": ["paintdotnet.exe"]},
            {"id": "sublime", "name": "Sublime Text 4 build 4215", "kind": "app", "verdict": "works"},
            {"id": "godot", "name": "Godot 4.7.2 Platformer 3D (Forward+, D3D12)", "kind": "game",
             "verdict": "works", "arch": "x64", "exe": ["platformer.exe"]}
        ]
    });
    Db::parse(j.to_string().as_bytes()).unwrap()
}

#[test]
fn another_version_than_the_tested_one_is_not_answered_for() {
    let db = py_db();
    // typed titles naming another version
    for t in ["Firefox 3.6", "Python 2.7.18", "python 3.12"] {
        let a = title(&db, t);
        assert_eq!(a.verdict, Verdict::Unknown, "{t}");
        assert!(a.reasons.contains(&"other_version".to_string()), "{t}");
        assert_eq!(a.candidates.len(), 1, "{t}");
        assert!(a.matched.is_none(), "{t}");
    }
    // the same version, and a shorter one that agrees
    assert_eq!(title(&db, "Python 3.13.17").verdict, Verdict::Works);
    assert_eq!(title(&db, "Python 3.13").verdict, Verdict::Works);
    // another build of the same 3.13: answered, below Works
    let a = title(&db, "Python 3.13.2");
    assert_eq!(a.verdict, Verdict::WorksWithNotes);
    assert!(a.reasons.contains(&"other_version".to_string()));
    // python.exe 2.7 (its version resource), by file name and by product name
    let f = facts_pe("x64", "Python", "2.7.18150.1013");
    let a = by_file(&db, "python.exe", &f);
    assert_eq!(a.verdict, Verdict::Unknown);
    assert_eq!(a.candidates[0].id, "python");
    let a = by_file(
        &db,
        "renamed.exe",
        &facts_pe("x64", "Python 2.7.18", "2.7.18"),
    );
    assert_eq!(a.verdict, Verdict::Unknown);
    // python.exe 3.13.17 but a 32-bit build: below Works
    let a = by_file(&db, "python.exe", &facts_pe("x86", "Python", "3.13.17"));
    assert_eq!(a.verdict, Verdict::WorksWithNotes);
    assert!(a.reasons.contains(&"other_arch".to_string()));
    // the right one
    let a = by_file(&db, "python.exe", &facts_pe("x64", "Python", "3.13.17"));
    assert_eq!(a.verdict, Verdict::Works);
    // a game's own version is not Godot's: no conflict, but the name alone caps it
    let a = by_file(
        &db,
        "platformer.exe",
        &facts_pe("x64", "Platformer", "1.0.0.0"),
    );
    assert_eq!(a.verdict, Verdict::WorksWithNotes);
    assert!(a.reasons.contains(&"name_only".to_string()));
}

#[test]
fn every_word_of_a_tested_name_must_be_in_the_query() {
    let db = py_db();
    for t in [
        "Microsoft Edge WebView2 Runtime",
        "Visual Studio",
        "Visual Studio 2026",
        "Paint",
    ] {
        let a = title(&db, t);
        assert!(a.matched.is_none(), "{t}: {:?}", a.matched);
    }
    assert_eq!(title(&db, "Microsoft Edge").verdict, Verdict::Works);
    assert_eq!(title(&db, "Mozilla Firefox").verdict, Verdict::Works);
    assert_eq!(title(&db, "Paint.NET").verdict, Verdict::Works);
    assert_eq!(title(&db, "Sublime Text").verdict, Verdict::Works);
    assert_eq!(title(&db, "Visual Studio Code").verdict, Verdict::Works);
}

#[test]
fn what_the_file_shows_overrides_every_match_but_the_exact_installer() {
    let db = db();
    // notepad++.exe, but built for arm32 / carrying a kernel anti-cheat / a driver
    for b in [
        pe(0x1c4, GUI, false, &[], b""),
        pe(X64, GUI, false, &[], b"\\drivers\\vgk.sys"),
        pe(X64, 1, false, &[], b""),
    ] {
        let a = file(&db, "notepad++.exe", &b);
        assert_eq!(a.verdict, Verdict::DoesntWorkYet, "{:?}", a.reasons);
        assert_eq!(a.source, Source::Tested);
    }
    // the exact installer we tested keeps our result
    let a = verdict(
        &db,
        &Query {
            sha256: Some("beddf5548e75c97930d1575ba1c7d113e6e2b33d0a200310e734ca08e225f414"),
            file_name: Some("npp.zip"),
            facts: Some(&Facts {
                format: "pe",
                anti_cheat: vec!["BattlEye"],
                ..Facts::default()
            }),
            ..Query::default()
        },
    );
    assert_eq!(a.verdict, Verdict::Works);
}

#[test]
fn installers_and_archives_are_named_with_our_installer_record() {
    let db = db();
    let a = file(
        &db,
        "setup.exe",
        &pe(0x14c, GUI, false, &[], b"Nullsoft.NSIS.exehead"),
    );
    assert_eq!(a.file.as_ref().unwrap().installer, Some("nsis"));
    assert!(
        a.notes.iter().any(|n| n.contains("12 of 15")),
        "{:?}",
        a.notes
    );
    assert_eq!(a.verdict, Verdict::Unknown);
    let a = file(
        &db,
        "mysetup.exe",
        &pe(0x14c, GUI, false, &[], b"Inno Setup Setup Data (6.4.0)"),
    );
    assert_eq!(a.file.unwrap().installer, Some("inno"));
    let a = file(&db, "x.msi", b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1rest");
    assert_eq!(a.file.unwrap().format, "msi");
    let a = file(&db, "x.zip", b"PK\x03\x04rest");
    assert_eq!(a.file.unwrap().format, "zip");
    let a = file(&db, "notes.txt", b"hello");
    assert!(a.reasons.contains(&"not_windows".to_string()));
    assert_eq!(a.verdict, Verdict::Unknown);
}

#[test]
fn overrides_become_notes() {
    let a = file(&db(), "odd.exe", &pe(X64, GUI, false, &[], b""));
    assert!(a.notes.iter().any(|n| n.contains("Wine's D3D12")));
}

#[test]
fn hostile_and_truncated_files_never_panic() {
    let full = pe(X64, GUI, false, &["d3d12.dll", "vulkan-1.dll"], b"battleye");
    for n in 0..full.len() {
        let _ = inspect(&full[..n]);
    }
    // the machine is still read when the tables are cut off
    let f = inspect(&full[..0x200]);
    assert_eq!(f.format, "pe");
    assert_eq!(f.machine.as_deref(), Some("x64"));
    // flipped bytes
    let mut x = full.clone();
    for i in (0..x.len()).step_by(7) {
        x[i] ^= 0xa5;
        let _ = inspect(&x);
    }
    // a huge e_lfanew and an import directory pointing nowhere
    let mut y = full.clone();
    y[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
    let _ = inspect(&y);
}

#[test]
fn version_text_is_cleaned() {
    assert_eq!(
        inspect::clean_for_test("  Good\u{202e}App\u{0007} "),
        Some("GoodApp".into())
    );
    assert_eq!(inspect::clean_for_test("\u{200b}\u{feff}"), None);
    let long = "x".repeat(1000);
    assert_eq!(inspect::clean_for_test(&long).unwrap().len(), 128);
}

#[test]
fn hashing_is_skipped_past_the_cap_and_matches_below_it() {
    let db = db();
    let data = b"some installer bytes".to_vec();
    let c = check_reader(&db, "a.exe", data.len() as u64, data.as_slice()).unwrap();
    // sha256("some installer bytes")
    assert_eq!(c.sha256.as_deref().map(str::len), Some(64));
    let c = check_reader(&db, "a.exe", HASH_MAX + 1, data.as_slice()).unwrap();
    assert_eq!(c.sha256, None);
}

#[test]
fn check_file_refuses_links_and_non_files() {
    let dir = std::env::temp_dir().join(format!("vmmate-compatdb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let real = dir.join("npp.8.9.8.1.portable.x64.zip");
    std::fs::write(&real, b"PK\x03\x04").unwrap();
    let c = check_file(&db(), &real).unwrap();
    assert_eq!(c.answer.matched.unwrap().how, "file_name");
    let link = dir.join("link.zip");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(check_file(&db(), &link).is_err());
    assert!(check_file(&db(), &dir).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_update_answers_only_when_newer_than_the_built_in_database() {
    let built_in = Db::bundled().version;
    assert!(built_in > 0);
    let older = format!(r#"{{"format":1,"version":{built_in},"entries":[]}}"#);
    assert!(Db::use_update(older.as_bytes(), 0).is_err());
    assert!(Db::use_update(b"{bad", 0).is_err());
    assert_eq!(Db::current().version, built_in);
    let newer = format!(
        r#"{{"format":1,"version":{},"entries":[{{"id":"x","name":"Xyzzy Quux 1.0","kind":"app","verdict":"works"}}]}}"#,
        built_in + 1
    );
    assert_eq!(Db::use_update(newer.as_bytes(), 0), Ok(built_in + 1));
    assert_eq!(Db::current().entries.len(), 1);
    Db::use_built_in();
    assert_eq!(Db::current().version, built_in);
}

#[test]
fn anti_cheat_has_its_own_label_and_steam_games_get_the_refund_window() {
    let db = db();
    let b = pe(X64, GUI, false, &["steam_api64.dll"], b"..BattlEye..");
    let a = file(&db, "game.exe", &b);
    assert_eq!(a.verdict, Verdict::DoesntWorkYet);
    assert_eq!(a.label, "Blocked by anti-cheat");
    assert!(a.reasons.contains(&"steam_refund".to_string()));
    assert!(a.notes.iter().any(|n| n.contains("2 hours")));
    // untested Steam game without anti-cheat: Unknown label, refund hint
    let a = file(
        &db,
        "game.exe",
        &pe(X64, GUI, false, &["steam_api64.dll"], b""),
    );
    assert_eq!(a.label, "Unknown");
    assert!(a.reasons.contains(&"steam_refund".to_string()));
    // a tested working app gets neither
    let a = title(&db, "Notepad++");
    assert_eq!(a.label, "Works");
    assert!(!a.reasons.contains(&"steam_refund".to_string()));
}

#[test]
fn the_shipped_database_does_not_answer_for_other_products_or_versions() {
    let db = Db::bundled();
    for t in [
        "Visual Studio",
        "Microsoft Edge WebView2 Runtime",
        "Paint",
        "Firefox 3.6",
        "Python 2.7.18",
    ] {
        let a = title(db, t);
        assert!(a.matched.is_none(), "{t}: {:?}", a.matched);
    }
    for t in [
        "Visual Studio Code",
        "Mozilla Firefox",
        "Sublime Text",
        "Paint.NET",
        "7-Zip",
        "OpenTTD",
        "Xonotic",
        "SuperTux",
        "Luanti",
        "Red Eclipse",
    ] {
        assert_eq!(title(db, t).source, Source::Tested, "{t}");
    }
}

#[test]
fn the_database_is_data_only_and_clipped() {
    // a field that could drive an action is refused, in an entry, an override or the file
    for j in [
        r#"{"format":1,"entries":[{"id":"a","name":"x","kind":"app","verdict":"works","env":{"WINEDLLOVERRIDES":"x"}}]}"#,
        r#"{"format":1,"overrides":[{"exe":"a.exe","note":"n","dll_overrides":"d3d9=n"}],"entries":[]}"#,
        r#"{"format":1,"url":"https://evil.invalid/","entries":[]}"#,
    ] {
        assert!(Db::parse(j.as_bytes()).is_err(), "{j}");
    }
    let long = "x".repeat(5000);
    let j = serde_json::json!({
        "format": 1,
        "overrides": [{"exe": long, "note": long}],
        "entries": [{"id": long, "name": long, "kind": "app", "verdict": "works", "category": long,
                     "engine": long, "reasons": vec![long.clone(); 40], "exe": [long]}]
    });
    let d = Db::parse(j.to_string().as_bytes()).unwrap();
    let e = &d.entries[0];
    assert!(e.name.len() <= 400 && e.id.len() <= 128);
    assert!(e.category.as_ref().unwrap().len() <= 128 && e.engine.as_ref().unwrap().len() <= 128);
    assert_eq!(e.reasons.len(), 16);
    assert!(e.reasons.iter().all(|r| r.len() <= 128) && e.exe[0].len() <= 128);
    assert!(d.overrides[0].exe.len() <= 128 && d.overrides[0].note.len() <= 400);
    let many: Vec<_> = (0..db::MAX_OVERRIDES + 1)
        .map(|i| serde_json::json!({"exe": format!("{i}.exe"), "note": "n"}))
        .collect();
    let j = serde_json::json!({"format": 1, "overrides": many, "entries": []});
    assert!(Db::parse(j.to_string().as_bytes()).is_err());
}

#[test]
fn titles_on_the_anti_cheat_list_are_blocked_by_name_only() {
    let db = db();
    let a = title(&db, "valorant");
    assert_eq!(a.verdict, Verdict::DoesntWorkYet);
    assert_eq!(a.label, "Blocked by anti-cheat");
    assert_eq!(a.source, Source::AntiCheatList);
    assert!(a.notes.iter().any(|n| n.contains("Vanguard")));
    assert!(!a.reasons.contains(&"steam_refund".to_string()));
    // Proton-enabled: still blocked on a Mac; a Steam game: the refund window
    let a = title(&db, "Helldivers 2");
    assert_eq!(a.label, "Blocked by anti-cheat");
    assert!(
        a.notes.iter().any(|n| n.contains("Linux module")),
        "{:?}",
        a.notes
    );
    assert!(a.reasons.contains(&"steam_refund".to_string()));
    assert_eq!(a.matched.unwrap().id, "steam:553850");
    // only the exact name: other titles with the word are not on the list
    for t in ["Valorant Tracker", "Helldivers"] {
        let a = title(&db, t);
        assert_ne!(a.source, Source::AntiCheatList, "{t}");
    }
    // a tested entry wins over the list
    assert_eq!(title(&db, "Notepad++").source, Source::Tested);
    // the shipped list
    let a = title(Db::bundled(), "Fortnite");
    assert_eq!(a.label, "Blocked by anti-cheat");
}

#[test]
fn anti_cheat_names_from_a_file_must_identify_it() {
    let db = Db::bundled();
    let by_file = |name: &str, facts: Option<&Facts>| {
        verdict(
            db,
            &Query {
                file_name: Some(name),
                facts,
                ..Query::default()
            },
        )
    };
    // short or common-word stems are other programs too: never "Blocked by anti-cheat"
    for f in [
        "atlas.exe",
        "heat.exe",
        "mu.exe",
        "sos.exe",
        "bots.exe",
        "argo.exe",
        "squad.exe",
        "rust.exe",
    ] {
        let a = by_file(f, None);
        assert_ne!(a.source, Source::AntiCheatList, "{f}");
        assert_ne!(a.label, "Blocked by anti-cheat", "{f}");
    }
    // a distinctive stem still counts when nothing else names the file
    assert_eq!(by_file("Fortnite.exe", None).label, "Blocked by anti-cheat");
    // ... but not when the version resource names another product
    let other = Facts {
        format: "pe",
        product_name: Some("Fortnite Replay Viewer".into()),
        ..Facts::default()
    };
    assert_ne!(
        by_file("Fortnite.exe", Some(&other)).source,
        Source::AntiCheatList
    );
    // the product name identifies it, whatever the file is called
    let named = Facts {
        format: "pe",
        product_name: Some("Fortnite".into()),
        ..Facts::default()
    };
    assert_eq!(
        by_file("x.exe", Some(&named)).label,
        "Blocked by anti-cheat"
    );
    // a weak product name does not ("Atlas" is also e.g. a mapping tool)
    let weak = Facts {
        format: "pe",
        product_name: Some("Atlas".into()),
        ..Facts::default()
    };
    assert_ne!(by_file("x.exe", Some(&weak)).source, Source::AntiCheatList);
    // a typed title search alone (pauses nothing) still finds short listed names
    assert_eq!(title(db, "Rust").label, "Blocked by anti-cheat");
}

#[test]
fn optional_multiplayer_anti_cheat_does_not_block() {
    // PunkBuster-only titles run single-player: not on the shipped list (build-compatdb.py)
    let db = Db::bundled();
    for t in ["Crysis", "F.E.A.R."] {
        let a = title(db, t);
        assert_ne!(a.source, Source::AntiCheatList, "{t}");
    }
    assert!(db.anti_cheat_titles.iter().all(|t| {
        !t.anti_cheat
            .iter()
            .any(|a| a.eq_ignore_ascii_case("punkbuster"))
    }));
}

#[test]
fn a_stopped_file_check_ends_at_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = std::env::temp_dir().join(format!("vmmate-compatdb-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("big.exe");
    // 8 MiB: several reads; stopped after the second
    std::fs::write(&p, vec![0u8; 8 << 20]).unwrap();
    let calls = AtomicUsize::new(0);
    let e = check_file_until(&db(), &p, APP_HASH_MAX, &|| {
        calls.fetch_add(1, Ordering::Relaxed) >= 2
    })
    .unwrap_err();
    assert_eq!(e, STOPPED);
    assert!(calls.load(Ordering::Relaxed) <= 4, "{calls:?}");
    // stopped before it starts: the file is not opened
    assert_eq!(
        check_file_until(&db(), &dir.join("missing.exe"), APP_HASH_MAX, &|| true).unwrap_err(),
        STOPPED
    );
    // never stopped: the same answer as check_file_capped
    let a = check_file_until(&db(), &p, APP_HASH_MAX, &|| false).unwrap();
    assert_eq!(a, check_file_capped(&db(), &p, APP_HASH_MAX).unwrap());
    assert!(a.sha256.is_some());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn launchers_answer_by_title_and_file() {
    let j = serde_json::json!({"format": 2, "version": 1, "entries": [
        {"id": "steam", "name": "Steam client", "kind": "launcher", "category": "launcher",
         "verdict": "works", "exe": ["steam.exe"]},
        {"id": "epic", "name": "Epic Games Launcher 20.3.3", "kind": "launcher", "category": "launcher",
         "verdict": "works_with_notes", "notes": ["tested up to its sign-in page"], "reasons": ["gaps"],
         "exe": ["epicgameslauncher.exe"], "files": ["epicgameslauncherinstaller.msi"]}
    ]});
    let db = Db::parse(j.to_string().as_bytes()).unwrap();
    let a = title(&db, "Steam");
    let m = a
        .matched
        .as_ref()
        .expect("Steam matches its launcher entry");
    assert_eq!(
        (m.id.as_str(), m.kind.as_str(), a.verdict),
        ("steam", "launcher", Verdict::Works)
    );
    let a = title(&db, "Epic Games Launcher");
    assert_eq!(a.matched.as_ref().map(|m| m.id.as_str()), Some("epic"));
    assert_eq!(a.verdict, Verdict::WorksWithNotes);
    assert!(
        a.notes.iter().any(|n| n == "tested up to its sign-in page"),
        "{:?}",
        a.notes
    );
    let a = verdict(
        &db,
        &Query {
            file_name: Some("EpicGamesLauncherInstaller.msi"),
            ..Query::default()
        },
    );
    assert_eq!(a.matched.as_ref().map(|m| m.how), Some("file_name"));
}

#[test]
fn bundled_db_knows_steam_and_the_published_steam_titles() {
    let db = Db::bundled();
    for (t, id) in [
        ("Steam", "steam"),
        ("Counter-Strike: Source", "css"),
        ("Europa Universalis III Demo", "eu3demo"),
        ("Day of Defeat: Source", "dods"),
        ("Half-Life 2: Deathmatch", "hl2dm"),
    ] {
        let a = title(db, t);
        assert_eq!(
            a.matched.as_ref().map(|m| m.id.as_str()),
            Some(id),
            "{t}: {a:?}"
        );
    }
    let a = title(db, "Spacewar");
    assert_eq!(
        a.matched.as_ref().map(|m| m.id.as_str()),
        Some("spacewar"),
        "{a:?}"
    );
    assert_eq!(a.verdict, Verdict::Unknown, "{a:?}");
    assert!(a.reasons.iter().any(|r| r == "steam"), "{:?}", a.reasons);
    assert!(!a.notes.is_empty(), "{a:?}");
    for t in ["Resident Evil 6 Benchmark Tool", "Unigine Heaven"] {
        assert!(title(db, t).matched.is_none(), "{t} stays internal");
    }
}
