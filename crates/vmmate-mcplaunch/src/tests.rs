use std::io::Cursor;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::*;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmmate-mcplaunch-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

const PLIST: &str = "<?xml version=\"1.0\"?>\n<plist version=\"1.0\"><dict>\n<key>CFBundleName</key><string>vmmate</string>\n<key>CFBundleIdentifier</key>\n  <string>com.oleg.vmmate</string>\n<key>CFBundleVersion</key><string>209912312359</string>\n</dict></plist>\n";

/// A fake app bundle: Info.plist with `plist`, Contents/MacOS/vmmate a script with `script`.
fn fake_app(dir: &Path, plist: &str, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let app = dir.join("vmmate.app");
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    std::fs::write(app.join("Contents/Info.plist"), plist).unwrap();
    let cli = app.join("Contents/MacOS/vmmate");
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    app
}

fn yes(_: &Path) -> bool {
    true
}

#[test]
fn catalog_constants_hold_together() {
    assert_eq!(
        catalog::APPS.first().copied(),
        Some("/Applications/vmmate.app")
    );
    assert!(catalog::REQUIREMENT.starts_with(&format!(
        "identifier \"{}\" and anchor apple generic",
        catalog::BUNDLE_ID
    )));
    assert_eq!(catalog::CLI_ARGS, &["mcp"]);
    assert!(catalog::ENV_KEEP.iter().all(|k| k.starts_with("VMMATE_")));
}

#[test]
fn candidates_order() {
    let home = Path::new("/Users/p");
    assert_eq!(
        candidates(None, Some(home)),
        vec![
            PathBuf::from("/Applications/vmmate.app"),
            PathBuf::from("/Users/p/Applications/vmmate.app")
        ]
    );
    assert_eq!(
        candidates(None, None),
        vec![PathBuf::from("/Applications/vmmate.app")]
    );
    assert_eq!(
        candidates(None, Some(Path::new("rel"))),
        vec![PathBuf::from("/Applications/vmmate.app")]
    );
    assert_eq!(
        candidates(Some("".into()), Some(home)).len(),
        2,
        "an empty override is no override"
    );
    assert_eq!(
        candidates(Some("/x/y.app".into()), Some(home)),
        vec![PathBuf::from("/x/y.app")],
        "an override is the only candidate"
    );
}

#[test]
fn plist_ids() {
    assert_eq!(plist_bundle_id(PLIST).as_deref(), Some("com.oleg.vmmate"));
    assert_eq!(
        plist_bundle_id("<key>CFBundleIdentifier</key><string> a.b </string>").as_deref(),
        Some("a.b")
    );
    assert_eq!(
        plist_bundle_id("<key>CFBundleIdentifier</key><integer>1</integer>"),
        None
    );
    assert_eq!(
        plist_bundle_id("<key>CFBundleIdentifier</key><string>a&amp;b</string>"),
        None
    );
    assert_eq!(
        plist_bundle_id("<key>CFBundleIdentifier</key><string>a.b"),
        None
    );
    assert_eq!(
        plist_bundle_id("<key>CFBundleIdentifier</key><string></string>"),
        None
    );
    assert_eq!(
        plist_bundle_id("<key>CFBundleName</key><string>com.oleg.vmmate</string>"),
        None
    );
    assert_eq!(
        plist_bundle_id("bplist00<key>CFBundleIdentifier</key><string>com.oleg.vmmate</string>"),
        None
    );
    assert_eq!(plist_bundle_id(""), None);
}

#[test]
fn check_app_accepts_a_good_bundle() {
    let d = tmp("good");
    let app = fake_app(&d, PLIST, "#!/bin/sh\n");
    let cli = check_app(&app, &yes).unwrap();
    assert_eq!(
        cli,
        std::fs::canonicalize(app.join("Contents/MacOS/vmmate")).unwrap()
    );
    assert_eq!(check_app(&app, &|_| false), Err(Refusal::BadSignature));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn check_app_refusals() {
    let d = tmp("refusals");
    assert_eq!(check_app(&d.join("none.app"), &yes), Err(Refusal::Missing));
    std::fs::write(d.join("file.app"), "x").unwrap();
    assert_eq!(
        check_app(&d.join("file.app"), &yes),
        Err(Refusal::NotBundle)
    );
    std::fs::create_dir_all(d.join("empty.app")).unwrap();
    assert_eq!(
        check_app(&d.join("empty.app"), &yes),
        Err(Refusal::NoBundleId)
    );

    let wrong = d.join("wrong");
    std::fs::create_dir_all(&wrong).unwrap();
    let app = fake_app(
        &wrong,
        &PLIST.replace("com.oleg.vmmate", "com.example.other"),
        "#!/bin/sh\n",
    );
    assert_eq!(
        check_app(&app, &yes),
        Err(Refusal::WrongBundleId("com.example.other".into()))
    );

    let noexec = d.join("noexec");
    std::fs::create_dir_all(&noexec).unwrap();
    let app = fake_app(&noexec, PLIST, "#!/bin/sh\n");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            app.join("Contents/MacOS/vmmate"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
    }
    assert_eq!(check_app(&app, &yes), Err(Refusal::BadCli));

    let nocli = d.join("nocli");
    std::fs::create_dir_all(&nocli).unwrap();
    let app = fake_app(&nocli, PLIST, "#!/bin/sh\n");
    std::fs::remove_file(app.join("Contents/MacOS/vmmate")).unwrap();
    assert_eq!(check_app(&app, &yes), Err(Refusal::BadCli));
    std::fs::create_dir(app.join("Contents/MacOS/vmmate")).unwrap();
    assert_eq!(
        check_app(&app, &yes),
        Err(Refusal::BadCli),
        "a directory is not the CLI"
    );

    let big = d.join("big");
    std::fs::create_dir_all(&big).unwrap();
    let app = fake_app(&big, &"x".repeat((PLIST_MAX + 1) as usize), "#!/bin/sh\n");
    assert_eq!(check_app(&app, &yes), Err(Refusal::NoBundleId));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn check_app_symlinks() {
    use std::os::unix::fs::symlink;
    let d = tmp("links");
    let outside = d.join("outside");
    std::fs::write(&outside, "#!/bin/sh\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let a = d.join("a");
    std::fs::create_dir_all(&a).unwrap();
    let app = fake_app(&a, PLIST, "#!/bin/sh\n");
    std::fs::remove_file(app.join("Contents/MacOS/vmmate")).unwrap();
    symlink(&outside, app.join("Contents/MacOS/vmmate")).unwrap();
    assert_eq!(
        check_app(&app, &yes),
        Err(Refusal::BadCli),
        "a CLI that resolves outside the bundle"
    );

    let b = d.join("b");
    std::fs::create_dir_all(&b).unwrap();
    let app = fake_app(&b, PLIST, "#!/bin/sh\n");
    std::fs::rename(
        app.join("Contents/MacOS/vmmate"),
        app.join("Contents/MacOS/vmmate-bin"),
    )
    .unwrap();
    symlink("vmmate-bin", app.join("Contents/MacOS/vmmate")).unwrap();
    assert_eq!(
        check_app(&app, &yes).unwrap(),
        std::fs::canonicalize(app.join("Contents/MacOS/vmmate-bin")).unwrap(),
        "a link inside the bundle"
    );

    let c = d.join("c");
    std::fs::create_dir_all(&c).unwrap();
    let app = fake_app(&c, PLIST, "#!/bin/sh\n");
    std::fs::write(d.join("other.plist"), PLIST).unwrap();
    std::fs::remove_file(app.join("Contents/Info.plist")).unwrap();
    symlink(d.join("other.plist"), app.join("Contents/Info.plist")).unwrap();
    assert_eq!(
        check_app(&app, &yes),
        Err(Refusal::NoBundleId),
        "a symlinked Info.plist"
    );

    let e = d.join("e");
    std::fs::create_dir_all(&e).unwrap();
    let real = fake_app(&e, PLIST, "#!/bin/sh\n");
    let linked = d.join("linked.app");
    symlink(&real, &linked).unwrap();
    assert!(
        check_app(&linked, &yes).is_ok(),
        "a symlinked bundle is judged by its target"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn find_cli_takes_the_first_usable() {
    let d = tmp("find");
    let good = d.join("good");
    std::fs::create_dir_all(&good).unwrap();
    let app = fake_app(&good, PLIST, "#!/bin/sh\n");
    assert!(find_cli(&[d.join("missing.app"), app], &yes).is_ok());
    let refused = find_cli(&[d.join("missing.app")], &yes).unwrap_err();
    assert_eq!(refused, vec![(d.join("missing.app"), Refusal::Missing)]);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn server_env_drops_product_variables() {
    let env: Vec<(OsString, OsString)> = [
        ("PATH", "/usr/bin"),
        ("VMMATE_STEAM_UNGUARDED", "1"),
        ("VMMATE_ENGINE", "x"),
        ("VMMATE_HOME", "/h"),
        ("VMMATEX", "kept: not the prefix"),
        ("FAKE_API_KEY", "planted"),
        ("CAPY_API_KEY", "planted"),
    ]
    .iter()
    .map(|(k, v)| (OsString::from(k), OsString::from(v)))
    .collect();
    let got: Vec<String> = server_env(env)
        .into_iter()
        .map(|(k, _)| k.into_string().unwrap())
        .collect();
    assert_eq!(got, vec!["PATH", "VMMATE_HOME", "VMMATEX"]);
}

fn serve(input: &str) -> Vec<Value> {
    let (message, data) =
        no_app_error(&[(PathBuf::from("/Applications/vmmate.app"), Refusal::Missing)]);
    let mut out = Vec::new();
    serve_errors(
        Cursor::new(input.as_bytes().to_vec()),
        &mut out,
        &message,
        &data,
    )
    .unwrap();
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn no_app_answers_requests_only() {
    let got = serve(concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "\n",
        "{\"jsonrpc\":\"2.0\",\"id\":\"b\",\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n",
        "not json\n",
        "[{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}]\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}",
    ));
    assert_eq!(got.len(), 5, "{got:?}");
    assert_eq!(got[0]["id"], 1);
    assert_eq!(got[0]["error"]["code"], NO_APP_CODE);
    let msg = got[0]["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains(catalog::DOWNLOAD_PAGE) && msg.contains("/Applications/vmmate.app: not found"),
        "{msg}"
    );
    assert_eq!(got[0]["error"]["data"]["download"], catalog::DOWNLOAD_PAGE);
    assert_eq!(got[0]["error"]["data"]["checked"][0]["reason"], "missing");
    assert_eq!(got[1]["id"], "b");
    assert_eq!(
        (got[2]["id"].clone(), got[2]["error"]["code"].clone()),
        (Value::Null, (-32700).into())
    );
    assert_eq!(
        (got[3]["id"].clone(), got[3]["error"]["code"].clone()),
        (Value::Null, (-32600).into())
    );
    assert_eq!(got[4]["id"], 3, "a last line without a newline");
}

#[test]
fn no_app_overlong_line() {
    let long = format!(
        "{{\"id\":1,\"method\":\"{}\"}}\n",
        "x".repeat(LINE_MAX as usize)
    );
    let got = serve(&format!("{long}{{\"id\":2,\"method\":\"ping\"}}\n"));
    assert_eq!(got.len(), 2);
    assert_eq!(got[0]["error"]["code"], -32700);
    assert_eq!(got[1]["id"], 2, "the next line is read normally");
}

#[test]
fn no_app_message_with_nothing_to_check() {
    let (message, data) = no_app_error(&[]);
    assert!(message.contains("no place to look"));
    assert_eq!(data["checked"], Value::Array(vec![]));
}
#[test]
fn plist_builds() {
    assert_eq!(plist_build(PLIST), Some(209912312359));
    assert_eq!(
        plist_build("<key>CFBundleVersion</key><string>0.1.0</string>"),
        None
    );
    assert_eq!(
        plist_build("<key>CFBundleVersion</key><string>-1</string>"),
        None
    );
    assert_eq!(
        plist_build("<key>CFBundleName</key><string>1</string>"),
        None
    );
}

#[test]
fn check_app_refuses_an_old_or_unversioned_build() {
    let d = tmp("old");
    let old = format!("{}", catalog::MIN_BUNDLE_VERSION - 1);
    let app = fake_app(&d, &PLIST.replace("209912312359", &old), "#!/bin/sh\n");
    assert_eq!(check_app(&app, &yes), Err(Refusal::TooOld));
    std::fs::write(
        app.join("Contents/Info.plist"),
        PLIST.replace("<key>CFBundleVersion</key>", "<key>X</key>"),
    )
    .unwrap();
    assert_eq!(check_app(&app, &yes), Err(Refusal::TooOld));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn check_app_refuses_a_cli_swapped_during_the_signature_check() {
    use std::os::unix::fs::PermissionsExt;
    let d = tmp("swap");
    let app = fake_app(&d, PLIST, "#!/bin/sh\n");
    let cli = app.join("Contents/MacOS/vmmate");
    let swap = |_: &Path| {
        let other = d.join("other");
        std::fs::write(&other, "#!/bin/sh\necho other\n").unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&other, &cli).unwrap();
        true
    };
    assert_eq!(check_app(&app, &swap), Err(Refusal::BadCli));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn server_env_drops_non_utf8_product_variables() {
    use std::os::unix::ffi::OsStringExt;
    let bad = OsString::from_vec(b"VMMATE_\xff".to_vec());
    let other = OsString::from_vec(b"X\xff".to_vec());
    let got = server_env(vec![(bad, "1".into()), (other.clone(), "1".into())]);
    assert_eq!(got, vec![(other, OsString::from("1"))]);
}

#[test]
fn no_app_bad_ids_get_invalid_request() {
    let got = serve(concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"x\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":{\"a\":1},\"method\":\"x\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":[1],\"method\":\"x\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{}}\n",
    ));
    assert_eq!(got.len(), 3, "{got:?}");
    for g in &got {
        assert_eq!(
            (g["id"].clone(), g["error"]["code"].clone()),
            (Value::Null, (-32600).into())
        );
    }
}
#[test]
fn check_app_refuses_a_plist_swapped_during_the_signature_check() {
    let d = tmp("plistswap");
    let app = fake_app(&d, PLIST, "#!/bin/sh\n");
    let plist = app.join("Contents/Info.plist");
    let to_other = |_: &Path| {
        std::fs::write(
            &plist,
            PLIST.replace("com.oleg.vmmate", "com.example.other"),
        )
        .unwrap();
        true
    };
    assert_eq!(
        check_app(&app, &to_other),
        Err(Refusal::WrongBundleId("com.example.other".into()))
    );
    std::fs::write(&plist, PLIST).unwrap();
    let old = format!("{}", catalog::MIN_BUNDLE_VERSION - 1);
    let to_old = |_: &Path| {
        std::fs::write(&plist, PLIST.replace("209912312359", &old)).unwrap();
        true
    };
    assert_eq!(check_app(&app, &to_old), Err(Refusal::TooOld));
    let _ = std::fs::remove_dir_all(&d);
}
