//! Applier tests (docs/designs/no-bottles.md §5): pure functions only.

use super::*;
use serde_json::json;
use vmmate_compatdb::Db;

/// What a finished DirectX search finds.
fn directx_need(dir: &Path, exe: &str) -> Option<&'static str> {
    directx_search(dir, exe).unwrap()
}

fn db(profiles: Value) -> Db {
    let f = json!({"format": 2, "version": 1, "entries": [], "profiles": profiles});
    Db::parse(serde_json::to_vec(&f).unwrap().as_slice()).unwrap()
}

fn facts(exe: &str) -> ExeFacts {
    ExeFacts {
        exe: exe.into(),
        ..ExeFacts::default()
    }
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmm-prof-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn empty_db_changes_no_call() {
    let db = db(json!([]));
    for a in [
        json!({"env": "e", "exe": "C:\\g\\game.exe"}),
        json!({"env": "e", "exe": "C:\\g\\game.exe", "d3d11": "vmmate", "args": ["-x", "--", "y"]}),
        json!({"env": "e", "exe": "C:\\Program Files (x86)\\Steam\\steam.exe"}),
    ] {
        let exe = a["exe"].as_str().unwrap();
        let r = resolve(&db, exe, None, 0, &LocalRecord::default());
        let p = apply(&r, &a, &[]);
        assert_eq!(p.call, a);
        assert!(p.dlls.is_empty() && !p.launcher && p.runtimes.is_empty());
    }
}

#[test]
fn a_profile_fills_only_what_the_call_leaves_out() {
    let db = db(json!([{"id": "title:g", "match": {"exe": ["mygame.exe"]},
        "graphics": {"d3d11": "vmmate", "d3d12": "none", "d3d9": "wine", "d3d_ec": false},
        "switches": ["locale:ja-JP", "hud", "cpu_count:4"], "args": {"append": ["-dx11", "-x"]}}]));
    let r = resolve(&db, "C:\\g\\MyGame.EXE", None, 0, &LocalRecord::default());
    let a = json!({"env": "e", "exe": "C:\\g\\MyGame.EXE", "d3d12": "vmmate", "args": ["-X", "--", "pos"]});
    let p = apply(&r, &a, &[]);
    assert_eq!(p.call["d3d11"], "vmmate");
    assert_eq!(p.call["d3d12"], "vmmate", "the call's own value wins");
    assert_eq!(p.call["d3d9"], "wine");
    assert_eq!(p.call["d3d_ec"], false);
    assert_eq!(p.call["locale"], "ja-JP");
    assert_eq!(p.call["hud"], true);
    assert_eq!(
        p.call["args"],
        json!(["-X", "-dx11", "--", "pos"]),
        "before --, not twice"
    );
    let f = &p.profile["fields"];
    assert_eq!(f["d3d12"]["from"], "call");
    assert_eq!(f["d3d11"]["from"], "title:g");
    assert_eq!(f["args"]["value"], json!(["-dx11"]));
    assert_eq!(p.profile["title"], "title:g");
    assert_eq!(p.profile["not_applied"][0]["switch"], "cpu_count:4");
    // only the closed set of call keys is ever added
    let added: Vec<&String> = p
        .call
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| a.get(k.as_str()).is_none())
        .collect();
    for k in added {
        assert!(FILLED_KEYS.contains(&k.as_str()), "{k}");
    }
}

#[test]
fn d3d12_vmmate_needs_an_explicit_d3d11_vmmate() {
    let db = db(
        json!([{"id": "title:g", "match": {"exe": ["g.exe"]}, "graphics": {"d3d12": "vmmate"}}]),
    );
    let r = resolve(&db, "g.exe", None, 0, &LocalRecord::default());
    let p = apply(&r, &json!({"exe": "g.exe"}), &[]);
    assert!(p.call.get("d3d12").is_none());
    let p = apply(&r, &json!({"exe": "g.exe", "d3d11": "wine"}), &[]);
    assert!(p.call.get("d3d12").is_none());
    let p = apply(&r, &json!({"exe": "g.exe", "d3d11": "vmmate"}), &[]);
    assert_eq!(p.call["d3d12"], "vmmate");
}

#[test]
fn local_override_beats_the_db_and_mod_loaders() {
    let db = db(
        json!([{"id": "title:g", "match": {"exe": ["g.exe"]}, "graphics": {"d3d11": "vmmate"},
        "mod_loaders": true, "dll": [{"name": "xinput1_3", "mode": "builtin"}]}]),
    );
    let mut rec = LocalRecord::default();
    rec.exes.insert(
        "g.exe".into(),
        ExeRecord {
            settings: parse_overrides(Some(&json!({"d3d11": "wine"}))).unwrap(),
            ..ExeRecord::default()
        },
    );
    let r = resolve(&db, "C:\\x\\G.exe", None, 0, &rec);
    let p = apply(&r, &json!({}), &["dinput8".into(), "xinput1_3".into()]);
    assert_eq!(p.call["d3d11"], "wine");
    assert_eq!(p.profile["fields"]["d3d11"]["from"], "override");
    // the profile's own choice for xinput1_3 stays; the proxy dinput8 is native first
    assert_eq!(
        p.dlls,
        vec![
            ("xinput1_3".to_string(), "b"),
            ("dinput8".to_string(), "n,b")
        ]
    );
    // mod_loaders off: no proxy
    rec.exes.get_mut("g.exe").unwrap().settings.mod_loaders = Some(false);
    let r = resolve(&db, "g.exe", None, 0, &rec);
    let p = apply(&r, &json!({}), &["dinput8".into()]);
    assert_eq!(p.dlls, vec![("xinput1_3".to_string(), "b")]);
}

#[test]
fn launcher_profiles_mark_the_launch() {
    let db = db(json!([{"id": "title:battlenet", "launcher": true,
        "match": {"exe": ["battle.net.exe"]}, "graphics": {"d3d11": "vmmate"}}]));
    let r = resolve(
        &db,
        "C:\\B\\Battle.net.exe",
        None,
        0,
        &LocalRecord::default(),
    );
    assert!(apply(&r, &json!({}), &[]).launcher);
}

#[test]
fn dll_override_values() {
    let d = |v: &[(&str, &'static str)]| -> Vec<(String, &'static str)> {
        v.iter().map(|(n, m)| (n.to_string(), *m)).collect()
    };
    // after the Direct3D entries, each name out of earlier entries
    assert_eq!(
        overrides_value(
            Some("mscoree=;d3d11,dxgi=n,b;explorer.exe=b"),
            Some("mscoree="),
            &d(&[("dxgi", "n,b"), ("dinput8", "n,b"), ("xinput1_3", "")]),
            false
        )
        .as_deref(),
        Some("mscoree=;d3d11=n,b;explorer.exe=b;dxgi=n,b;dinput8=n,b;xinput1_3=")
    );
    // a launcher keeps the engine's entries and explorer only
    assert_eq!(
        overrides_value(
            Some("mscoree=;explorer.exe=b;d3d11,dxgi=n,b"),
            Some("mscoree="),
            &d(&[("dinput8", "n,b")]),
            true
        )
        .as_deref(),
        Some("mscoree=;explorer.exe=b")
    );
    assert_eq!(
        overrides_value(Some("d3d11,dxgi=n,b"), None, &[], true),
        None
    );
    assert_eq!(overrides_value(None, None, &[], false), None);
}

#[test]
fn overrides_are_checked() {
    assert_eq!(parse_overrides(None).unwrap(), Settings::default());
    assert_eq!(
        parse_overrides(Some(&Value::Null)).unwrap(),
        Settings::default()
    );
    assert!(parse_overrides(Some(&json!({"d3d11": "wine", "switches": ["hud"]}))).is_ok());
    for bad in [
        json!({"env": {"LD_PRELOAD": "x"}}),
        json!({"d3d11": "metal"}),
        json!({"dll": [{"name": "ntdll", "mode": "native"}]}),
        json!({"runtimes": ["evil-runtime"]}),
        json!({"switches": ["network:on"]}),
        json!({"args": ["a\nb"]}),
        json!({"network": true}),
        json!("d3d11=wine"),
    ] {
        assert!(parse_overrides(Some(&bad)).is_err(), "{bad}");
    }
    assert!(parse_overrides(Some(&json!({"runtimes": ["vcredist-x64"]}))).is_ok());
}

#[test]
fn local_record_round_trip_private_and_no_links() {
    use std::os::unix::fs::PermissionsExt;
    let home = tmp("rec");
    let mut r = LocalRecord::default();
    r.exes.insert(
        "g.exe".into(),
        ExeRecord {
            settings: parse_overrides(Some(&json!({"d3d12": "none"}))).unwrap(),
            runtimes_installed: vec!["vcredist-x64".into()],
            ..ExeRecord::default()
        },
    );
    save_record(&home, "0123456789abcdef", &r).unwrap();
    assert_eq!(load_record(&home, "0123456789abcdef"), r);
    let p = record_path(&home, "0123456789abcdef").unwrap();
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(record_path(&home, "../x").is_err());
    // a link in its place is not read
    std::fs::remove_file(&p).unwrap();
    std::os::unix::fs::symlink(home.join("elsewhere.json"), &p).unwrap();
    std::fs::write(home.join("elsewhere.json"), serde_json::to_vec(&r).unwrap()).unwrap();
    assert_eq!(
        load_record(&home, "0123456789abcdef"),
        LocalRecord::default()
    );
    // records written before a field existed parse (serde default), unknown fields do not
    std::fs::remove_file(&p).unwrap();
    std::fs::write(&p, br#"{"exes": {"a.exe": {}}}"#).unwrap();
    assert_eq!(load_record(&home, "0123456789abcdef").exes.len(), 1);
    std::fs::write(&p, br#"{"exes": {}, "env": {}}"#).unwrap();
    assert_eq!(
        load_record(&home, "0123456789abcdef"),
        LocalRecord::default()
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A record with an entry this build cannot read (a newer build's field, a bad value) keeps it
/// through a write; a record that does not read as a whole is not written over.
#[test]
fn local_record_writes_keep_what_they_cannot_read() {
    let home = tmp("rec-keep");
    let env = "0123456789abcdef";
    let p = record_path(&home, env).unwrap();
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(
        &p,
        br#"{"exes": {"new.exe": {"settings": {"d3d11": "wine", "teleport": 1}},
             "big.exe": {"settings": {"upscale_scale": 120}},
             "ok.exe": {"settings": {"d3d12": "none"}}}}"#,
    )
    .unwrap();
    assert_eq!(
        load_record(&home, env).exes.keys().collect::<Vec<_>>(),
        ["ok.exe"]
    );
    update_record(&home, env, |r, _| {
        r.exes.entry("g.exe".into()).or_default().runtimes_installed = vec!["vcredist-x64".into()];
    })
    .unwrap();
    let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    assert_eq!(v["exes"]["new.exe"]["settings"]["teleport"], 1);
    assert_eq!(v["exes"]["big.exe"]["settings"]["upscale_scale"], 120);
    assert_eq!(v["exes"]["ok.exe"]["settings"]["d3d12"], "none");
    assert_eq!(v["exes"]["g.exe"]["runtimes_installed"][0], "vcredist-x64");
    // a write that drops a program's unreadable entry (profile_set's clear) does not bring it back
    update_record(&home, env, |_, kept| {
        kept.remove("big.exe");
    })
    .unwrap();
    let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    assert!(v["exes"].get("big.exe").is_none());
    // setting a program replaces its unreadable entry
    update_record(&home, env, |r, _| {
        r.exes.entry("new.exe".into()).or_default().settings =
            parse_overrides(Some(&json!({"d3d9": "wine"}))).unwrap();
    })
    .unwrap();
    assert_eq!(
        load_record(&home, env).exes["new.exe"].settings.d3d9,
        Some(Renderer::Wine)
    );
    // a record that does not read as a whole is refused, and stays as it was
    for bad in [&br#"{"exes": {}, "env": {}}"#[..], b"not json", b"[]"] {
        std::fs::write(&p, bad).unwrap();
        assert!(update_record(&home, env, |_, _| ()).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), bad);
    }
    // writers from many threads: none is lost
    std::fs::remove_file(&p).unwrap();
    std::thread::scope(|s| {
        for i in 0..8 {
            let home = &home;
            s.spawn(move || {
                update_record(home, env, |r, _| {
                    r.exes
                        .entry(format!("t{i}.exe"))
                        .or_default()
                        .runtimes_installed = vec!["vcredist-x64".into()];
                })
                .unwrap();
            });
        }
    });
    assert_eq!(load_record(&home, env).exes.len(), 8);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn engine_build_number() {
    let root = tmp("build");
    assert_eq!(engine_build(&root), 0);
    std::fs::create_dir_all(root.join("Contents/Resources")).unwrap();
    std::fs::write(root.join("Contents/Resources/BUILD"), b"42\n").unwrap();
    assert_eq!(engine_build(&root), 42);
    std::fs::write(root.join("Contents/Resources/BUILD"), b"x").unwrap();
    assert_eq!(engine_build(&root), 0);
    std::fs::remove_file(root.join("Contents/Resources/BUILD")).unwrap();
    std::fs::write(root.join("b"), b"7").unwrap();
    std::os::unix::fs::symlink(root.join("b"), root.join("Contents/Resources/BUILD")).unwrap();
    assert_eq!(engine_build(&root), 0, "not through a link");
    // the repository's number parses
    let repo: u64 = include_str!("../../../../engine/BUILD")
        .trim()
        .parse()
        .unwrap();
    assert!(repo >= 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn facts_feed_the_resolution() {
    let db = db(
        json!([{"id": "title:u", "match": {"exe": ["u.exe"], "steam_appid": [10]},
        "graphics": {"ddraw": "wine"}}]),
    );
    let mut f = facts("u.exe");
    f.steam_appid = Some(10);
    let r = resolve(&db, "C:\\u\\u.exe", Some(&f), 0, &LocalRecord::default());
    assert_eq!(r.title.as_deref(), Some("title:u"));
    let r = resolve(&db, "C:\\u\\u.exe", None, 0, &LocalRecord::default());
    assert!(
        r.title.is_none(),
        "without facts only the file name is known"
    );
}

#[test]
fn an_explicit_d3d_path_keeps_its_dlls() {
    let db = db(
        json!([{"id": "title:g", "match": {"exe": ["g.exe"]}, "mod_loaders": true,
        "dll": [{"name": "dxgi", "mode": "builtin"}, {"name": "xinput1_3", "mode": "builtin"}]}]),
    );
    let r = resolve(&db, "g.exe", None, 0, &LocalRecord::default());
    // no d3d11 in the call: the profile's dxgi and a proxy d3d9 apply
    let p = apply(&r, &json!({}), &["d3d9".into()]);
    assert_eq!(
        p.dlls,
        vec![
            ("dxgi".to_string(), "b"),
            ("xinput1_3".to_string(), "b"),
            ("d3d9".to_string(), "n,b")
        ]
    );
    // the call names d3d11 and d3d9: their DLLs stay those paths', reported as not applied
    let p = apply(
        &r,
        &json!({"d3d11": "vmmate", "d3d9": "wine"}),
        &["d3d9".into()],
    );
    assert_eq!(p.dlls, vec![("xinput1_3".to_string(), "b")]);
    assert_eq!(p.profile["not_applied"].as_array().map(Vec::len), Some(2));
}

#[test]
fn each_switch_restores_todays_behaviour() {
    // VMMATE_PROFILES: only "0" is off
    assert!(switch_on(None) && switch_on(Some("1")) && !switch_on(Some("0")));
    // profile:false, or the switch off: no profile for the call
    assert!(call_wants_profile(&json!({"exe": "g.exe"}), true));
    assert!(!call_wants_profile(
        &json!({"exe": "g.exe", "profile": false}),
        true
    ));
    assert!(!call_wants_profile(&json!({"exe": "g.exe"}), false));
    // runtimes: never with false, always with true, else only the profile's
    let named = ["vcredist-x64".to_string()];
    assert!(!wants_runtimes(Some(false), &named));
    assert!(wants_runtimes(Some(true), &[]));
    assert!(
        !wants_runtimes(None, &[]),
        "no install without a profile that names one"
    );
    assert!(wants_runtimes(None, &named));
}

#[test]
fn a_steam_started_game_never_pairs_vmmate_dxgi_with_wines_d3d12() {
    use crate::runtime::{D3d11, D3d12, RunOptions, d3d_dll_orders, launcher_child_opts};
    let env = tmp("d3d12child");
    let opts = RunOptions {
        d3d11: D3d11::Vmmate,
        d3d12: D3d12::Vmmate,
        ..RunOptions::default()
    };
    let (child, direct) = launcher_child_opts(opts.clone(), false);
    assert!(direct, "vmmate d3d12 needs a direct launch");
    assert_eq!((child.d3d11, child.d3d12), (D3d11::Wine, D3d12::None));
    assert!(
        !d3d_dll_orders(&env, &child)
            .iter()
            .any(|(d, m)| (d == "dxgi" || d == "d3d11") && m.starts_with('n')),
        "no native dxgi/d3d11 without vmmate's d3d12"
    );
    // without vmmate's d3d12 nothing changes
    let (same, direct) = launcher_child_opts(
        RunOptions {
            d3d12: D3d12::None,
            ..opts
        },
        false,
    );
    assert!(!direct && same.d3d11 == D3d11::Vmmate);
    let _ = std::fs::remove_dir_all(&env);
}

/// SR-RT2: with VMMATE_STEAM_CHILD_D3D12 (and an environment that keeps our d3d12.dll) a game
/// whose Direct3D 12 is vmmate's keeps it: its AppDefaults carry native d3d12 exactly when they
/// carry native DXGI. A Wine profile, `d3d12: none`, or an environment without our Direct3D
/// never gets a d3d12 load order, and without the switch nothing changes.
#[test]
fn steam_child_d3d12_pairs_native_dxgi_with_native_d3d12() {
    use crate::runtime::{D3d11, D3d12, RunOptions, d3d_dll_orders, launcher_child_opts};
    let env = tmp("d3d12child2");
    let s32 = env.join("drive_c/windows/system32");
    std::fs::create_dir_all(&s32).unwrap();
    std::fs::write(s32.join("vmmate_d3d.dll"), b"VMM").unwrap();
    let mode = |orders: &[(String, String)], dll: &str| {
        orders
            .iter()
            .find(|(d, _)| d == dll)
            .map(|(_, m)| m.clone())
    };
    let is_native = |m: Option<String>| m.is_some_and(|m| m.starts_with('n'));
    let vmmate = RunOptions {
        d3d11: D3d11::Vmmate,
        d3d12: D3d12::Vmmate,
        ..RunOptions::default()
    };

    // switch on: vmmate's d3d11, dxgi and d3d12, no direct launch needed
    let (child, direct) = launcher_child_opts(vmmate.clone(), true);
    assert!(!direct);
    assert_eq!((child.d3d11, child.d3d12), (D3d11::Vmmate, D3d12::Vmmate));
    let o = d3d_dll_orders(&env, &child);
    for dll in ["d3d11", "dxgi", "d3d12"] {
        assert!(is_native(mode(&o, dll)), "{dll}: {o:?}");
    }
    // switch off: today's downgrade, no d3d12 order
    let (child, direct) = launcher_child_opts(vmmate.clone(), false);
    assert!(direct);
    let o = d3d_dll_orders(&env, &child);
    assert_eq!(mode(&o, "d3d12"), None);
    assert!(!is_native(mode(&o, "dxgi")));

    // a title whose profile says Wine: Wine's d3d11/dxgi and no d3d12 order either way
    for on in [false, true] {
        let wine = RunOptions {
            d3d11: D3d11::Wine,
            d3d12: D3d12::None,
            ..RunOptions::default()
        };
        let (child, direct) = launcher_child_opts(wine, on);
        assert!(!direct);
        let o = d3d_dll_orders(&env, &child);
        assert_eq!(mode(&o, "d3d12"), None, "{on}");
        assert!(!is_native(mode(&o, "dxgi")), "{on}");
    }
    // d3d12 none next to vmmate's d3d11 (a supported direct pairing): no d3d12 order
    let none = RunOptions {
        d3d12: D3d12::None,
        ..vmmate.clone()
    };
    let o = d3d_dll_orders(&env, &launcher_child_opts(none, true).0);
    assert!(is_native(mode(&o, "dxgi")));
    assert_eq!(mode(&o, "d3d12"), None);

    // an environment without our Direct3D: neither native dxgi nor d3d12
    let bare = tmp("d3d12child2-bare");
    let o = d3d_dll_orders(&bare, &launcher_child_opts(vmmate, true).0);
    assert_eq!(mode(&o, "d3d12"), None);
    assert!(!is_native(mode(&o, "dxgi")));
    let _ = std::fs::remove_dir_all(&env);
    let _ = std::fs::remove_dir_all(&bare);
}

/// runtimes-auto: the runtime plan with installer-intel needs and the extra runtimes.
#[test]
fn runtime_plan_with_needs_and_extra_runtimes() {
    let check = json!({"machine": "i386", "gaps": [
        {"kind": "missing_dll", "subject": "d3dx9_43.dll"},
        {"kind": "missing_dll", "subject": "OpenAL32.dll"},
        {"kind": "missing_dll", "subject": "vcruntime140.dll"},
    ]});
    let ids = |u: &[Value]| {
        u.iter()
            .map(|x| x["runtime"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    // off: VC++ and DirectX are installable by default; OpenAL stays behind VMMATE_RUNTIMES_EXTRA
    let (want, un) = runtime_plan_with(&[], &check, &[], false);
    assert_eq!(want, ["directx-jun2010", "vcredist-x86"]);
    assert!(un.is_empty(), "{un:?}");
    // needs are ignored when nothing is passed (installer intel off: intel_needs is empty)
    let (want2, un2) = runtime_plan_with(&[], &check, &[], false);
    assert_eq!((want2, un2), (want, un));
    // extra on: the missing DLLs' runtimes are planned
    let (want, un) = runtime_plan_with(&[], &check, &[], true);
    assert_eq!(want, ["directx-jun2010", "openal", "vcredist-x86"]);
    assert!(un.is_empty(), "{un:?}");
    // intel needs: only XNA (invisible to the import check) is acted on; .NET reported
    let needs: Vec<String> = [
        "directx-jun2010",
        "physx-legacy",
        "xna40",
        "dotnetfx",
        "vcredist-x86",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let (want, un) = runtime_plan_with(&[], &json!(null), &needs, true);
    assert_eq!(want, ["xna40"]);
    assert_eq!(ids(&un), ["dotnetfx"]);
    assert_eq!(un[0]["why"], crate::fetch::DOTNET_ROUTE);
    let (want, un) = runtime_plan_with(&[], &json!(null), &needs, false);
    assert!(want.is_empty());
    assert_eq!(ids(&un), ["xna40", "dotnetfx"]);
    // a profile naming an extra runtime: installable only with the switch
    let (want, un) = runtime_plan_with(&["openal".to_string()], &json!(null), &[], false);
    assert!(want.is_empty() && ids(&un) == ["openal"]);
    let (want, _) = runtime_plan_with(&["openal".to_string()], &json!(null), &[], true);
    assert_eq!(want, ["openal"]);
    // an x86-64 program: the entries whose proofs hold the 64-bit DLLs
    let x64 = json!({"machine": "x86_64", "gaps": [
        {"kind": "missing_dll", "subject": "d3dx9_43.dll"},
        {"kind": "missing_delay_dll", "subject": "PhysXLoader.dll"},
    ]});
    let (want, _) = runtime_plan_with(&[], &x64, &[], true);
    assert_eq!(want, ["directx-jun2010-x64", "physx-legacy-x64"]);
}

/// The licence a silent runtime install accepted, as the app's record keeps it (decision
/// 2026-11-05); an install result without one (VC++) or with a field missing records nothing.
#[test]
fn runtime_licences_come_from_install_results_and_old_records_still_read() {
    let v = json!({"notice": "VMMate installed DirectX 9 runtime (Microsoft license)",
        "licence": {"runtime": "directx-jun2010", "app": "DirectX", "version": "9.29.1974 (June 2010)",
            "installer_sha256": "053f", "licence": "Microsoft Software License Terms",
            "licence_url": "https://www.microsoft.com/en-us/download/details.aspx?id=8109",
            "licence_text_sha256": "55ea"}});
    let l = RuntimeLicence::from_install(&v, 7).unwrap();
    assert_eq!(
        (
            l.runtime.as_str(),
            l.version.as_str(),
            l.installer_sha256.as_str(),
            l.at_ms
        ),
        ("directx-jun2010", "9.29.1974 (June 2010)", "053f", 7)
    );
    assert_eq!(
        l.licence_url,
        "https://www.microsoft.com/en-us/download/details.aspx?id=8109"
    );
    assert!(RuntimeLicence::from_install(&json!({"exit_code": 0}), 7).is_none());
    let mut partial = v.clone();
    partial["licence"]
        .as_object_mut()
        .unwrap()
        .remove("installer_sha256");
    assert!(RuntimeLicence::from_install(&partial, 7).is_none());
    // a record written before the field reads, and an empty list is not written
    let old: ExeRecord =
        serde_json::from_value(json!({"runtimes_installed": ["vcredist-x64"]})).unwrap();
    assert!(old.runtime_licences.is_empty());
    assert!(
        serde_json::to_value(&old)
            .unwrap()
            .get("runtime_licences")
            .is_none()
    );
    let rec = ExeRecord {
        runtime_licences: vec![l.clone()],
        ..ExeRecord::default()
    };
    let back: ExeRecord = serde_json::from_value(serde_json::to_value(&rec).unwrap()).unwrap();
    assert_eq!(back.runtime_licences, vec![l]);
}

/// A silent licence acceptance is recorded under its installer before it runs,
/// and its app-log line names the runtime and the licence's link; a record that cannot be
/// written is an error (the caller then runs no installer).
#[test]
fn an_accepted_runtime_licence_is_recorded_and_logged_with_its_link() {
    let home = tmp("licence");
    let l = RuntimeLicence {
        runtime: "directx-jun2010".into(),
        version: "9.29.1974".into(),
        installer_sha256: "053f".into(),
        licence: "Microsoft Software License Terms".into(),
        licence_url: "https://www.microsoft.com/en-us/download/details.aspx?id=8109".into(),
        licence_text_sha256: "55ea".into(),
        at_ms: 7,
    };
    accept_runtime_licence(&home, "env1", "directx_Jun2010_redist.exe", &l).unwrap();
    let rec = load_record(&home, "env1");
    assert_eq!(
        rec.exes["directx_jun2010_redist.exe"].runtime_licences,
        vec![l.clone()]
    );
    let line = licence_log_line("env1", &l);
    assert!(
        line.contains("directx-jun2010")
            && line.contains(&l.licence_url)
            && line.contains("agreed")
            && line.contains("VMMate app")
            && !line.contains("accepting"),
        "{line}"
    );
    let non_consent = RuntimeLicence {
        runtime: "openal".into(),
        ..l.clone()
    };
    let other_line = licence_log_line("env1", &non_consent);
    assert!(
        other_line.contains("accepting") && other_line.contains("for the person"),
        "{other_line}"
    );
    // the newest 32 are kept
    for _ in 0..40 {
        accept_runtime_licence(&home, "env1", "directx_Jun2010_redist.exe", &l).unwrap();
    }
    let rec = load_record(&home, "env1");
    assert_eq!(
        rec.exes["directx_jun2010_redist.exe"]
            .runtime_licences
            .len(),
        32
    );
    // no record, no acceptance
    assert!(accept_runtime_licence(&home, "../x", "a.exe", &l).is_err());
    let _ = std::fs::remove_dir_all(&home);
}

/// A DLL planted beside a staged installer (`C:\vmmate\staged`, in any case
/// and in any folder below it) is never one of its proxies, so no profile makes it load native
/// first; the same DLLs beside a program elsewhere still are.
#[test]
fn a_planted_dll_is_never_a_proxy_for_a_staged_installer() {
    fn pe(machine: u16) -> Vec<u8> {
        let mut v = vec![0u8; 0x200];
        v[..2].copy_from_slice(b"MZ");
        v[0x3c] = 0x80;
        v[0x80..0x84].copy_from_slice(b"PE\0\0");
        v[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        v
    }
    let env = tmp("staged-proxies");
    let slot = crate::fetch::stage_slot();
    let folders = [
        format!("{}/{slot}", crate::policy::STAGED_DIR),
        crate::policy::STAGED_DIR.to_string(),
        "drive_c/vmmate/staged/vmmate".to_string(),
        "drive_c/Games".to_string(),
    ];
    for f in &folders {
        let d = env.join(f);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("setup.exe"), pe(0x14c)).unwrap();
        std::fs::write(d.join("version.dll"), pe(0x14c)).unwrap();
        std::fs::write(d.join("WINMM.dll"), pe(0x14c)).unwrap();
    }
    let staged = [
        format!("C:\\vmmate\\staged\\{slot}\\setup.exe"),
        "C:\\vmmate\\staged\\setup.exe".to_string(),
        "c:\\VMMATE\\Staged\\setup.exe".to_string(),
        "C:\\vmmate\\\\staged\\.\\vmmate\\setup.exe".to_string(),
    ];
    // mod loaders on for the program (a local override: a database profile cannot match a
    // generic name such as setup.exe): the case where a proxy would load native first
    let mut rec = LocalRecord::default();
    rec.exes
        .entry("setup.exe".into())
        .or_default()
        .settings
        .mod_loaders = Some(true);
    let r = resolve(&db(json!([])), "setup.exe", None, 0, &rec);
    assert!(r.mod_loaders.value);
    for exe in &staged {
        assert!(crate::fetch::is_staged(&env, exe), "{exe}");
        let f = facts_in(&env, exe).unwrap_or_else(|| panic!("{exe}: no facts"));
        assert!(f.proxies.is_empty(), "{exe}: {:?}", f.proxies);
        let a = apply(&r, &json!({}), &f.proxies);
        assert!(
            !a.dlls.iter().any(|(n, _)| n == "version" || n == "winmm"),
            "{exe}: {:?}",
            a.dlls
        );
    }
    // elsewhere the same files are proxies (the facts see them; this is what staging hides)
    let games = facts_in(&env, "C:\\Games\\setup.exe").unwrap();
    assert!(!crate::fetch::is_staged(&env, "C:\\Games\\setup.exe"));
    assert_eq!(games.proxies, ["version", "winmm"]);
    let a = apply(&r, &json!({}), &games.proxies);
    assert!(a.dlls.iter().any(|(n, _)| n == "version"), "{:?}", a.dlls);
    for exe in [
        "C:\\vmmate\\setup.exe",
        "C:\\vmmate\\staged",
        "C:\\vmmate\\stagedx\\setup.exe",
        "C:\\Games\\staged\\setup.exe",
        "Z:\\vmmate\\staged\\setup.exe",
    ] {
        assert!(!crate::fetch::is_staged(&env, exe), "{exe}");
    }
    let _ = std::fs::remove_dir_all(&env);
}

/// `graphics.d3d_a8: "r8"` reaches the run options (runtime.rs `apply_d3d_a8` turns it into
/// VMMATE_D3D_A8_R8=1) with its provenance, and adds no call key.
#[test]
fn a_d3d_a8_profile_reaches_the_run_options_not_the_call() {
    let db = db(json!([{"id": "title:ffx", "match": {"exe": ["ffx.exe"]},
        "graphics": {"d3d_a8": "r8"}}]));
    let r = resolve(&db, "C:\\g\\ffx.exe", None, 0, &LocalRecord::default());
    let a = json!({"env": "e", "exe": "C:\\g\\ffx.exe"});
    let p = apply(&r, &a, &[]);
    assert_eq!(p.call, a, "no call key");
    assert_eq!(p.d3d_a8, Some(D3dA8::R8));
    assert_eq!(
        p.profile["fields"]["d3d_a8"],
        json!({"value": "r8", "from": "title:ffx"})
    );
    let mut opts = crate::runtime::RunOptions::default();
    set_options(Some(&p), &mut opts);
    assert_eq!(opts.d3d_a8, Some(D3dA8::R8));
    let r = resolve(&db, "C:\\g\\other.exe", None, 0, &LocalRecord::default());
    assert_eq!(apply(&r, &a, &[]).d3d_a8, None);
}

/// graphics.perfmode reaches the run options (runtime.rs apply_perfmode turns it into
/// VMMATE_PERFMODE) with its provenance, and adds no call key.
#[test]
fn a_perfmode_profile_reaches_the_run_options_not_the_call() {
    let db = db(json!([{"id": "title:pm", "match": {"exe": ["pm.exe"]},
        "graphics": {"perfmode": "interp", "upscale_scale": 59}}]));
    let r = resolve(&db, "C:\\g\\pm.exe", None, 0, &LocalRecord::default());
    let a = json!({"env": "e", "exe": "C:\\g\\pm.exe"});
    let p = apply(&r, &a, &[]);
    assert_eq!(p.call, a, "no call key");
    assert_eq!(p.perfmode, Some(PerfMode::Interp));
    assert_eq!(
        p.profile["fields"]["perfmode"],
        json!({"value": "interp", "from": "title:pm"})
    );
    let mut opts = crate::runtime::RunOptions::default();
    set_options(Some(&p), &mut opts);
    assert_eq!(opts.perfmode, Some(PerfMode::Interp));
    assert_eq!(opts.upscale_scale, Some(59));
    let r = resolve(&db, "C:\\g\\other.exe", None, 0, &LocalRecord::default());
    assert_eq!(apply(&r, &a, &[]).perfmode, None);
}

/// SR-RT: a launcher's library programs without a profile or a local choice get the direct
/// launch's Direct3D load orders as AppDefaults only with VMMATE_STEAM_CHILD_D3D; a profile or a
/// local choice still wins; Steam's, vmmate's and launcher programs are never given any.
#[test]
fn steam_children_without_a_profile_get_the_direct_launch_d3d_only_with_the_switch() {
    let lib = tmp("childd3d");
    let common = lib.join("steamapps/common");
    for f in [
        "Half-Life 2/hl2.exe",
        "Half-Life 2/bin/vcredist_x64.exe",
        "Half-Life 2/unins000.exe",
        "Half-Life 2/setup.exe",
        "Odd/launcher.exe",
        "Profiled/profiled.exe",
        "Other/profiled.exe",
        "Mine/mine.exe",
        "Store/otherlauncher.exe",
        "Odd/steamwebhelper.exe",
        "Odd/gameoverlayui.exe",
        "Odd/steam.exe",
        "Odd/steamsysinfo.exe",
        "Odd/notepad.exe",
    ] {
        let p = common.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"").unwrap();
    }
    let db = db(json!([
        {"id": "title:steam-client", "launcher": true, "match": {"exe": ["steam.exe"]}},
        {"id": "title:other", "launcher": true, "match": {"exe": ["otherlauncher.exe"]}},
        {"id": "title:p", "match": {"exe": ["profiled.exe"]}, "graphics": {"d3d9": "wine"}},
    ]));
    let mut rec = LocalRecord::default();
    rec.exes.insert(
        "mine.exe".into(),
        ExeRecord {
            settings: parse_overrides(Some(&json!({"d3d9": "wine"}))).unwrap(),
            ..ExeRecord::default()
        },
    );
    let chosen = vec![("d3d9".to_string(), "b".to_string())];
    let direct = vec![
        ("d3d8".to_string(), "n,b".to_string()),
        ("d3d9".to_string(), "n,b".to_string()),
    ];
    let mut dlls_for = |_: &str, r: &Resolved, _: Option<&ExeFacts>| {
        if r.sets_anything() {
            chosen.clone()
        } else {
            direct.clone()
        }
    };
    // stands in for the prefix's system32 listing
    let system: std::collections::HashSet<String> = ["notepad.exe".to_string()].into();
    let ok = |n: &str| default_child_ok(n, Some(&system));
    let roots = [common.clone()];

    let off = child_choices(&roots, &db, 0, &rec, None, &ok, &mut dlls_for);
    let on = child_choices(&roots, &db, 0, &rec, Some(CHILD_CAPS), &ok, &mut dlls_for);

    // switch off: only the profiled and locally chosen programs, as before
    assert_eq!(
        off.choices.keys().collect::<Vec<_>>(),
        ["mine.exe", "profiled.exe"]
    );
    assert_eq!((off.games, off.defaults), (3, 0));
    // switch on: hl2.exe gets the direct launch's choices
    assert_eq!(on.choices.get("hl2.exe"), Some(&direct));
    assert_eq!((on.games, on.defaults), (3, 1));
    // a profile and a local choice still win (both copies of profiled.exe resolve the same)
    assert_eq!(on.choices.get("profiled.exe"), Some(&chosen));
    assert_eq!(on.choices.get("mine.exe"), Some(&chosen));
    assert!(on.conflicts.is_empty());
    // never: Steam's client and helpers, launchers, system programs, runtime installers
    for n in [
        "steam.exe",
        "steamwebhelper.exe",
        "gameoverlayui.exe",
        "steamsysinfo.exe",
        "otherlauncher.exe",
        "notepad.exe",
        "vcredist_x64.exe",
        "unins000.exe",
        "setup.exe",
        "launcher.exe",
    ] {
        assert!(!on.choices.contains_key(n), "{n}");
    }
    assert_eq!(on.choices.len(), 3);
    let _ = std::fs::remove_dir_all(&lib);
}

/// SR-RT2: a launcher keeps our d3d12.dll only when some game got a
/// native d3d12 load order (steam.exe only: the_d3d12_hold_is_for_steam_launches_without_their_own_d3d12).
#[test]
fn steam_child_d3d12_counts_native_games() {
    let mut c = crate::appdefaults::Choices::new();
    c.insert("a.exe".into(), vec![("d3d9".into(), "n,b".into())]);
    assert_eq!(native_d3d12_games(&c), 0);
    c.insert(
        "b.exe".into(),
        vec![
            ("dxgi".into(), "n,b".into()),
            ("d3d12".into(), "n,b".into()),
        ],
    );
    c.insert("c.exe".into(), vec![("d3d12".into(), "b".into())]);
    c.insert("d.exe".into(), vec![("d3d12".into(), "native".into())]);
    assert_eq!(native_d3d12_games(&c), 2);
}

/// Only a steam.exe launcher launch with d3d12 none, under the switch, takes
/// the d3d12 hold.
#[test]
fn the_d3d12_hold_is_for_steam_launches_without_their_own_d3d12() {
    use crate::runtime::D3d12;
    let steam = "C:\\Program Files (x86)\\Steam\\Steam.exe";
    assert!(children_d3d12_hold_wanted(true, true, steam, D3d12::None));
    assert!(
        !children_d3d12_hold_wanted(false, true, steam, D3d12::None),
        "switch off"
    );
    assert!(
        !children_d3d12_hold_wanted(true, false, steam, D3d12::None),
        "not a launcher"
    );
    assert!(!children_d3d12_hold_wanted(true, true, steam, D3d12::Wine));
    assert!(!children_d3d12_hold_wanted(
        true,
        true,
        steam,
        D3d12::Vmmate
    ));
    let gog = "C:\\GOG Galaxy\\GalaxyClient.exe";
    assert!(!children_d3d12_hold_wanted(true, true, gog, D3d12::None));
}

/// SR-RT review: the defaults' caps, the failed system listing and a name that is
/// profiled in one folder and plain in another.
#[test]
fn steam_child_defaults_keep_their_caps_and_never_beat_a_profile() {
    let lib = tmp("childcaps");
    let common = lib.join("steamapps/common");
    let put = |f: &str, body: &[u8]| {
        let p = common.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
    };
    let roots = [common.clone()];
    let rec = LocalRecord::default();
    let all: std::collections::HashSet<String> = std::collections::HashSet::new();
    let ok = |n: &str| default_child_ok(n, Some(&all));
    let chosen = vec![("d3d9".to_string(), "b".to_string())];
    let direct = vec![("d3d9".to_string(), "n,b".to_string())];
    let mut dlls_for = |_: &str, r: &Resolved, f: Option<&ExeFacts>| {
        assert!(
            r.sets_anything() || f.is_none(),
            "defaults get no facts (no proxies)"
        );
        if r.sets_anything() {
            chosen.clone()
        } else {
            direct.clone()
        }
    };
    let caps = |programs, bytes, keys| ChildCaps {
        programs,
        bytes,
        keys,
    };

    // round-robin over game folders: a tool-heavy folder that sorts first does not starve others
    for i in 0..10 {
        put(&format!("Aaa Tools/tool{i}.exe"), b"");
    }
    put("Zed Game/zed.exe", b"");
    let db0 = db(json!([]));
    let s = child_choices(
        &roots,
        &db0,
        0,
        &rec,
        Some(caps(2, 0, 2048)),
        &ok,
        &mut dlls_for,
    );
    assert_eq!(s.defaults, 2);
    assert!(s.choices.contains_key("zed.exe") && s.choices.contains_key("tool0.exe"));

    // the system listing failed: no defaults at all (a profile still applies)
    put("Prof/prof.exe", b"");
    let dbp = db(
        json!([{"id": "title:p", "match": {"exe": ["prof.exe"]}, "graphics": {"d3d9": "wine"}}]),
    );
    let none = |n: &str| default_child_ok(n, None);
    let s = child_choices(
        &roots,
        &dbp,
        0,
        &rec,
        Some(CHILD_CAPS),
        &none,
        &mut dlls_for,
    );
    assert_eq!((s.games, s.defaults), (1, 0));
    assert_eq!(s.choices.keys().collect::<Vec<_>>(), ["prof.exe"]);

    // the key cap: the profiled name stays, the defaults fill only what is left
    let s = child_choices(
        &roots,
        &dbp,
        0,
        &rec,
        Some(caps(512, 0, 3)),
        &ok,
        &mut dlls_for,
    );
    assert_eq!(s.choices.len(), 3);
    assert_eq!(s.choices.get("prof.exe"), Some(&chosen));
    assert_eq!(s.defaults, 2);

    // a name plain in one folder and matched by its store id in another: the profile wins,
    // whichever folder comes first
    put("A Plain/dup.exe", b"");
    put("B Store/dup.exe", b"");
    put("B Store/steam_appid.txt", b"4242\n");
    let dbs = db(
        json!([{"id": "title:s", "match": {"steam_appid": [4242]}, "graphics": {"d3d9": "wine"}}]),
    );
    assert!(!dbs.title_needs_file());
    let s = child_choices(&roots, &dbs, 0, &rec, Some(CHILD_CAPS), &ok, &mut dlls_for);
    assert_eq!(s.choices.get("dup.exe"), Some(&chosen));
    assert!(s.conflicts.is_empty());

    // a DB that matches on the file: reads stay within the byte budget, the rest get nothing
    let dbf = db(
        json!([{"id": "title:f", "match": {"product": "No Such Product"}, "graphics": {"d3d9": "wine"}}]),
    );
    assert!(dbf.title_needs_file());
    let _ = std::fs::remove_dir_all(&common);
    put("One/one.exe", &[0u8; 100]);
    put("Two/two.exe", &[0u8; 100]);
    let s = child_choices(
        &roots,
        &dbf,
        0,
        &rec,
        Some(caps(512, 150, 2048)),
        &ok,
        &mut dlls_for,
    );
    assert_eq!(s.defaults, 1);
    let s = child_choices(
        &roots,
        &dbf,
        0,
        &rec,
        Some(caps(512, 200, 2048)),
        &ok,
        &mut dlls_for,
    );
    assert_eq!(s.defaults, 2);
    let _ = std::fs::remove_dir_all(&lib);
}

/// A tiny PE32 (i386) importing `dlls` (one ordinal each).
fn pe32_importing(dlls: &[&str]) -> Vec<u8> {
    let mut body = vec![0u8; 0x800];
    let mut names = Vec::new();
    for (i, d) in dlls.iter().enumerate() {
        let name_rva = 0x1800 + names.len() as u32;
        names.extend_from_slice(d.as_bytes());
        names.push(0);
        let thunk_rva = 0x1400 + (i as u32) * 8;
        let o = i * 20;
        body[o..o + 4].copy_from_slice(&thunk_rva.to_le_bytes());
        body[o + 12..o + 16].copy_from_slice(&name_rva.to_le_bytes());
        body[o + 16..o + 20].copy_from_slice(&thunk_rva.to_le_bytes());
        let t = 0x400 + i * 8;
        body[t..t + 4].copy_from_slice(&((1u32 << 31) | 1).to_le_bytes());
    }
    body.extend_from_slice(&names);
    let lfanew = 0x40usize;
    let opt_size = 96 + 16 * 8;
    let st = lfanew + 24 + opt_size;
    let raw = 0x200usize;
    let mut v = vec![0u8; raw + body.len().div_ceil(0x200) * 0x200];
    v[..2].copy_from_slice(b"MZ");
    v[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
    v[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
    let fh = lfanew + 4;
    let w16 = |v: &mut Vec<u8>, o: usize, x: u16| v[o..o + 2].copy_from_slice(&x.to_le_bytes());
    let w32 = |v: &mut Vec<u8>, o: usize, x: u32| v[o..o + 4].copy_from_slice(&x.to_le_bytes());
    w16(&mut v, fh, 0x014c);
    w16(&mut v, fh + 2, 1);
    w16(&mut v, fh + 16, opt_size as u16);
    w16(&mut v, fh + 18, 0x102);
    let o = fh + 20;
    w16(&mut v, o, 0x10b);
    w32(&mut v, o + 28, 0x0040_0000);
    w32(&mut v, o + 32, 0x1000);
    w32(&mut v, o + 36, 0x200);
    w32(
        &mut v,
        o + 56,
        0x1000 + (body.len() as u32).div_ceil(0x1000) * 0x1000,
    );
    w32(&mut v, o + 60, 0x200);
    w16(&mut v, o + 68, 2);
    w32(&mut v, o + 92, 16);
    if !dlls.is_empty() {
        w32(&mut v, o + 104, 0x1000);
        w32(&mut v, o + 108, (dlls.len() as u32 + 1) * 20);
    }
    v[st..st + 5].copy_from_slice(b".data");
    w32(&mut v, st + 8, body.len() as u32);
    w32(&mut v, st + 12, 0x1000);
    w32(&mut v, st + 16, body.len().div_ceil(0x200) as u32 * 0x200);
    w32(&mut v, st + 20, raw as u32);
    v[raw..raw + body.len()].copy_from_slice(&body);
    v
}

/// A tiny PE32+ importing `dlls` (one ordinal each), as vmmate-compatdb's tests build them.
fn pe_importing(dlls: &[&str]) -> Vec<u8> {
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
        let t = 0x400 + i * 16;
        body[t..t + 8].copy_from_slice(&((1u64 << 63) | 1).to_le_bytes());
    }
    body.extend_from_slice(&names);
    let lfanew = 0x40usize;
    let opt_size = 112 + 16 * 8;
    let st = lfanew + 24 + opt_size;
    let raw = 0x200usize;
    let mut v = vec![0u8; raw + body.len().div_ceil(0x200) * 0x200];
    v[..2].copy_from_slice(b"MZ");
    v[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
    v[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
    let fh = lfanew + 4;
    let w16 = |v: &mut Vec<u8>, o: usize, x: u16| v[o..o + 2].copy_from_slice(&x.to_le_bytes());
    let w32 = |v: &mut Vec<u8>, o: usize, x: u32| v[o..o + 4].copy_from_slice(&x.to_le_bytes());
    w16(&mut v, fh, 0x8664);
    w16(&mut v, fh + 2, 1);
    w16(&mut v, fh + 16, opt_size as u16);
    w16(&mut v, fh + 18, 0x22);
    let o = fh + 20;
    w16(&mut v, o, 0x20b);
    v[o + 24..o + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
    w32(&mut v, o + 32, 0x1000);
    w32(&mut v, o + 36, 0x200);
    w32(
        &mut v,
        o + 56,
        0x1000 + (body.len() as u32).div_ceil(0x1000) * 0x1000,
    );
    w32(&mut v, o + 60, 0x200);
    w16(&mut v, o + 68, 2);
    w32(&mut v, o + 108, 16);
    if !dlls.is_empty() {
        w32(&mut v, o + 120, 0x1000);
        w32(&mut v, o + 124, (dlls.len() as u32 + 1) * 20);
    }
    v[st..st + 5].copy_from_slice(b".data");
    w32(&mut v, st + 8, body.len() as u32);
    w32(&mut v, st + 12, 0x1000);
    w32(&mut v, st + 16, body.len().div_ceil(0x200) as u32 * 0x200);
    w32(&mut v, st + 20, raw as u32);
    v[raw..raw + body.len()].copy_from_slice(&body);
    v
}

/// 880 row 205 T1, L3: Direct3D through a DLL counts only when the program imports that DLL, the
/// DLL is a regular file beside it, and the program imports no UI toolkit (Qt's RHI, ANGLE);
/// a program importing Direct3D itself always counts.
#[test]
fn direct3d_counts_through_an_imported_dll_beside_the_program_only() {
    let env = tmp("uses-d3d");
    let dir = env.join("drive_c/games/game");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = "C:\\games\\game\\game.exe";
    let write = |n: &str, dlls: &[&str]| std::fs::write(dir.join(n), pe_importing(dlls)).unwrap();
    write("game.exe", &["KERNEL32.dll", "render.dll"]);
    write("render.dll", &["kernel32.dll", "d3d11.dll", "dxgi.dll"]);
    assert!(
        uses_d3d(&env, exe),
        "the renderer DLL it imports draws with D3D11"
    );
    // a DLL beside it that it does not import is never read
    write("game.exe", &["KERNEL32.dll"]);
    assert!(!uses_d3d(&env, exe));
    // a UI toolkit's Direct3D (a Qt 6 app) is no game, even with a D3D renderer DLL beside it
    write("game.exe", &["KERNEL32.dll", "Qt6Gui.dll", "render.dll"]);
    write("Qt6Gui.dll", &["d3d11.dll", "dxgi.dll"]);
    assert!(!uses_d3d(&env, exe));
    // the imported DLL as a link, or as a folder, is not read
    write("game.exe", &["KERNEL32.dll", "render.dll"]);
    std::fs::rename(dir.join("render.dll"), env.join("real.dll")).unwrap();
    std::os::unix::fs::symlink(env.join("real.dll"), dir.join("render.dll")).unwrap();
    assert!(!uses_d3d(&env, exe), "a link");
    std::fs::remove_file(dir.join("render.dll")).unwrap();
    std::fs::create_dir(dir.join("render.dll")).unwrap();
    assert!(!uses_d3d(&env, exe), "a folder");
    // the program's own Direct3D import
    write("game.exe", &["KERNEL32.dll", "d3d9.dll"]);
    assert!(uses_d3d(&env, exe));
    assert!(!uses_d3d(&env, "C:\\games\\game\\missing.exe"));
    // Unigine (Heaven): the engine DLL imports no Direct3D (it loads it at run time); its engine
    // family counts
    write("game.exe", &["KERNEL32.dll", "Unigine_x86.dll"]);
    write("Unigine_x86.dll", &["kernel32.dll"]);
    assert!(uses_d3d(&env, exe), "the Unigine engine family");
    let _ = std::fs::remove_dir_all(&env);
}

/// PM4: a DLSS runtime in an Unreal game's tree (the plugin layout 8 deep, any case) is the
/// signal; a folder that holds no DLLs (Content) is not entered, a link is not followed (a file
/// or a folder), and Streamline's interposer alone (a Reflex-only game) is no signal.
#[test]
fn dlss_signal_reads_an_unreal_games_own_tree() {
    let env = tmp("dlss-ue");
    let root = env.join("drive_c/Games/Foo");
    let bin = root.join("FooGame/Binaries/Win64");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join("Engine/Binaries/ThirdParty")).unwrap();
    std::fs::write(
        bin.join("FooGame-Win64-Shipping.exe"),
        pe_importing(&["KERNEL32.dll", "d3d12.dll"]),
    )
    .unwrap();
    let exe = "C:\\Games\\Foo\\FooGame\\Binaries\\Win64\\FooGame-Win64-Shipping.exe";
    assert_eq!(game_evidence(&env, exe), GameEvidence::Game);
    assert_eq!(dlss_signal(&env, exe), DlssSignal::None);
    let plugin = root.join("Engine/Plugins/Runtime/Nvidia/DLSS/Binaries/ThirdParty/Win64");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("NVNGX_DLSS.DLL"), b"MZ").unwrap();
    assert_eq!(
        dlss_signal(&env, exe),
        DlssSignal::File("NVNGX_DLSS.DLL".into()),
        "8 deep, from the root above <Game>, any case"
    );
    let content = root.join("FooGame/Content/Movies");
    std::fs::create_dir_all(&content).unwrap();
    std::fs::rename(
        plugin.join("NVNGX_DLSS.DLL"),
        content.join("nvngx_dlss.dll"),
    )
    .unwrap();
    assert_eq!(
        dlss_signal(&env, exe),
        DlssSignal::None,
        "Content is not entered"
    );
    std::fs::write(bin.join("sl.interposer.dll"), b"MZ").unwrap();
    assert_eq!(dlss_signal(&env, exe), DlssSignal::None, "Reflex only");
    std::fs::write(bin.join("sl.dlss_g.dll"), b"MZ").unwrap();
    assert_eq!(
        dlss_signal(&env, exe),
        DlssSignal::File("sl.dlss_g.dll".into())
    );
    std::fs::remove_file(bin.join("sl.dlss_g.dll")).unwrap();
    // a link to a DLSS runtime, or to a folder holding one, is not followed
    std::os::unix::fs::symlink(content.join("nvngx_dlss.dll"), bin.join("nvngx_dlssg.dll"))
        .unwrap();
    std::os::unix::fs::symlink(&content, root.join("Engine/Plugins/linked")).unwrap();
    assert_eq!(dlss_signal(&env, exe), DlssSignal::None, "links");
    let _ = std::fs::remove_dir_all(&env);
}

/// PM4: the root climbs out of bin-like folders only and never reaches drive_c; the program's
/// own _nvngx.dll import (or one of a DLL beside it that it imports) is a signal, nvapi64 alone
/// is not.
#[test]
fn dlss_signal_climbs_out_of_bin_folders_only_and_reads_imports() {
    let env = tmp("dlss-climb");
    let c = env.join("drive_c");
    let write = |rel: &str, dlls: &[&str]| {
        let p = c.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, pe_importing(dlls)).unwrap();
    };
    let put = |rel: &str| {
        let p = c.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"MZ").unwrap();
    };
    write("Games/Bar/bin/bar.exe", &["KERNEL32.dll", "d3d11.dll"]);
    put("Games/nvngx_dlss.dll");
    assert_eq!(
        dlss_signal(&env, "C:\\Games\\Bar\\bin\\bar.exe"),
        DlssSignal::None,
        "Games is above the game's root"
    );
    put("Games/Bar/plugins/x64/nvngx_dlssd.dll");
    assert_eq!(
        dlss_signal(&env, "C:\\Games\\Bar\\bin\\bar.exe"),
        DlssSignal::File("nvngx_dlssd.dll".into()),
        "out of bin to Bar"
    );
    // a bin folder right in drive_c: no climb to drive_c, so nothing beside it is read
    write("bin/top.exe", &["KERNEL32.dll", "d3d11.dll"]);
    put("other/nvngx_dlss.dll");
    assert_eq!(dlss_signal(&env, "C:\\bin\\top.exe"), DlssSignal::None);
    write("top2.exe", &["KERNEL32.dll", "d3d11.dll"]);
    assert_eq!(
        dlss_signal(&env, "C:\\top2.exe"),
        DlssSignal::None,
        "drive_c itself"
    );
    // imports
    write(
        "Games/Baz/baz.exe",
        &["KERNEL32.dll", "nvapi64.dll", "d3d12.dll"],
    );
    assert_eq!(
        dlss_signal(&env, "C:\\Games\\Baz\\baz.exe"),
        DlssSignal::None
    );
    write("Games/Baz/baz2.exe", &["KERNEL32.dll", "_nvngx.dll"]);
    assert_eq!(
        dlss_signal(&env, "C:\\Games\\Baz\\baz2.exe"),
        DlssSignal::Import("baz2.exe".into())
    );
    write("Games/Baz/baz3.exe", &["KERNEL32.dll", "render.dll"]);
    write("Games/Baz/render.dll", &["d3d12.dll", "_NVNGX.dll"]);
    assert_eq!(
        dlss_signal(&env, "C:\\Games\\Baz\\baz3.exe"),
        DlssSignal::Import("render.dll".into())
    );
    assert_eq!(
        dlss_signal(&env, "C:\\Games\\Baz\\missing.exe"),
        DlssSignal::None
    );
    let _ = std::fs::remove_dir_all(&env);
}

/// PM4: the extra Unreal level needs both the engine family and a real `Engine/` folder above
/// `<Game>`: an Unreal program without it, a non-Unreal one with it, or `Engine` as a link keep the
/// root at `<Game>`.
#[test]
fn dlss_signal_climbs_one_unreal_level_only_with_an_engine_folder() {
    let env = tmp("dlss-ue-root");
    let c = env.join("drive_c");
    let put = |rel: &str, bytes: &[u8]| {
        let p = c.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    };
    let game = pe_importing(&["KERNEL32.dll", "d3d12.dll"]);
    put("Lib/A/AGame/Binaries/Win64/AGame-Win64-Shipping.exe", &game);
    put("Lib/A/nvngx_dlss.dll", b"MZ");
    let a = "C:\\Lib\\A\\AGame\\Binaries\\Win64\\AGame-Win64-Shipping.exe";
    assert_eq!(
        dlss_signal(&env, a),
        DlssSignal::None,
        "no Engine/ beside AGame"
    );
    put("Lib/B/BGame/Binaries/Win64/bgame.exe", &game);
    std::fs::create_dir_all(c.join("Lib/B/Engine")).unwrap();
    put("Lib/B/nvngx_dlss.dll", b"MZ");
    let b = "C:\\Lib\\B\\BGame\\Binaries\\Win64\\bgame.exe";
    assert_ne!(
        facts_in(&env, b).and_then(|f| f.engine_family),
        Some("unreal"),
        "the fixture's program is no Unreal one"
    );
    assert_eq!(dlss_signal(&env, b), DlssSignal::None, "not Unreal");
    put("Lib/C/CGame/Binaries/Win64/CGame-Win64-Shipping.exe", &game);
    std::fs::create_dir_all(c.join("Elsewhere/Engine")).unwrap();
    std::os::unix::fs::symlink(c.join("Elsewhere/Engine"), c.join("Lib/C/Engine")).unwrap();
    put("Lib/C/nvngx_dlss.dll", b"MZ");
    let cg = "C:\\Lib\\C\\CGame\\Binaries\\Win64\\CGame-Win64-Shipping.exe";
    assert_eq!(dlss_signal(&env, cg), DlssSignal::None, "Engine as a link");
    let _ = std::fs::remove_dir_all(&env);
}

/// PM4: the walk is breadth-first and bounded: a folder's names before anything below it, at
/// most GAME_WALK_DEPTH deep, and a spent budget is no signal.
#[test]
fn dlss_walk_is_breadth_first_and_bounded() {
    let env = tmp("dlss-walk");
    let root = env.join("drive_c/Game");
    let deep = root.join("a/b/c/d/e/f/g/h");
    std::fs::create_dir_all(deep.join("i")).unwrap();
    std::fs::write(deep.join("i/nvngx_dlss.dll"), b"MZ").unwrap();
    let walk = |budget: usize| {
        let top = crate::guestfs::open_dir(&env, &root).unwrap();
        dlss_walk(&top, &root, budget)
    };
    assert_eq!(walk(GAME_WALK_ENTRIES), DlssSignal::None, "9 deep");
    std::fs::rename(deep.join("i/nvngx_dlss.dll"), deep.join("nvngx_dlss.dll")).unwrap();
    assert_eq!(
        walk(GAME_WALK_ENTRIES),
        DlssSignal::File("nvngx_dlss.dll".into())
    );
    // a shallow one is found before the deep tree is read
    for i in 0..4 {
        std::fs::write(root.join(format!("f{i}.pak")), b"x").unwrap();
    }
    std::fs::write(root.join("a/sl.dlss.dll"), b"MZ").unwrap();
    // root's 5 names, opening a, a's 2 names: 8 steps
    assert_eq!(walk(8), DlssSignal::File("sl.dlss.dll".into()));
    std::fs::remove_file(root.join("a/sl.dlss.dll")).unwrap();
    assert_eq!(
        walk(8),
        DlssSignal::Budget,
        "opening a/b spends the last step"
    );
    assert_eq!(walk(5), DlssSignal::Budget, "the root's names alone");
    for i in 0..40 {
        std::fs::create_dir_all(root.join(format!("w{i}/x"))).unwrap();
    }
    assert_eq!(
        walk(GAME_WALK_ENTRIES),
        DlssSignal::File("nvngx_dlss.dll".into())
    );
    let _ = std::fs::remove_dir_all(&env);
}

#[test]
fn pending_runtime_consent_reports_not_offered_for_webview2() {
    use vmmate_store::consent::{Answer, Component};
    let home = tmp("consent-offered");
    let exe = "C:\\Games\\Orbiter\\go.cmd";
    let other_exe = "C:\\Games\\Other\\game.exe";
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "webview2"),
        Some("not-offered")
    );
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "vcredist-x64"),
        Some("needed")
    );
    assert_eq!(pending_runtime_consent(&home, "e1", exe, "dotnet48"), None);

    vmmate_store::consent::record(&home, Component::VisualCpp, Answer::NotNow, 1).unwrap();
    vmmate_store::consent::record(&home, Component::WebView2, Answer::Agreed, 2).unwrap();
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "vcredist-x64"),
        Some("not-now")
    );
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "webview2"),
        Some("not-offered"),
        "not-offered even when an answer exists in the file"
    );

    vmmate_store::consent::record(&home, Component::VisualCpp, Answer::Agreed, 3).unwrap();
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "vcredist-x64"),
        Some("agreed")
    );

    // DirectX: missing -> needed; per-game Not Now -> not-now for that game only; agreed later
    // beats an earlier Not Now.
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "directx-jun2010"),
        Some("needed")
    );
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "directx-jun2010-x64"),
        Some("needed")
    );
    vmmate_store::dxgames::record_not_now(&home, &[("e1", exe)]).unwrap();
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "directx-jun2010"),
        Some("not-now")
    );
    assert_eq!(
        pending_runtime_consent(&home, "e1", other_exe, "directx-jun2010"),
        Some("needed"),
        "Not Now for one game does not affect another"
    );

    // Damaged component-games.json reads as needed, never agreed.
    std::fs::write(home.join(vmmate_store::dxgames::FILE), b"{damaged").unwrap();
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "directx-jun2010"),
        Some("needed")
    );

    // Restore per-game Not Now, then agree to the component: agreed later beats Not Now.
    std::fs::remove_file(home.join(vmmate_store::dxgames::FILE)).unwrap();
    vmmate_store::dxgames::record_not_now(&home, &[("e1", exe)]).unwrap();
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "directx-jun2010"),
        Some("not-now")
    );
    vmmate_store::consent::record(&home, Component::DirectX, Answer::Agreed, 4).unwrap();
    assert_eq!(
        pending_runtime_consent(&home, "e1", exe, "directx-jun2010"),
        Some("agreed")
    );
    assert_eq!(
        pending_runtime_consent(&home, "e1", other_exe, "directx-jun2010-x64"),
        Some("agreed")
    );

    // Damaged component-consent.json is never agreed.
    std::fs::write(home.join(vmmate_store::consent::FILE), b"{bad").unwrap();
    assert_eq!(
        pending_runtime_consent(&home, "e1", other_exe, "directx-jun2010"),
        Some("needed")
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn directx_need_detects_orbiter_style_tree_and_respects_all_guards() {
    let fx_d3d9 = b"technique SketchpadTech { pass P0 { VertexShader = compile vs_3_0 VS(); } }";
    let put = |c: &Path, rel: &str, bytes: &[u8]| {
        let p = c.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    };

    // 1. Orbiter-like synthetic tree: non-PE go.cmd, i386 plugin importing d3dx9_43, .fx effect.
    let env = tmp("dx-orbiter");
    let c = env.join("drive_c");
    put(&c, "Games/Orbiter/go.cmd", b"@echo off\r\norbiter.exe\r\n");
    put(
        &c,
        "Games/Orbiter/Modules/Plugin/D3D9Client.dll",
        &pe32_importing(&["KERNEL32.dll", "d3dx9_43.dll"]),
    );
    put(&c, "Games/Orbiter/Modules/D3D9Client/Sketchpad.fx", fx_d3d9);
    let exe = "C:\\Games\\Orbiter\\go.cmd";
    assert_eq!(directx_need(&env, exe), Some("directx-jun2010"));

    // 2. Own real i386 d3dx9_43.dll beside the importer: does not count.
    put(
        &c,
        "Games/Orbiter/Modules/Plugin/D3DX9_43.DLL",
        &pe32_importing(&["KERNEL32.dll"]),
    );
    assert_eq!(directx_need(&env, exe), None);

    // A Wine placeholder copy beside the importer still counts.
    let marker = b"Wine placeholder DLL";
    let mut ph = vec![0u8; 0x200];
    ph[..2].copy_from_slice(b"MZ");
    ph[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    ph[0x40..0x40 + marker.len()].copy_from_slice(marker);
    ph[0x80..0x84].copy_from_slice(b"PE\0\0");
    ph[0x84..0x86].copy_from_slice(&0x014cu16.to_le_bytes());
    put(&c, "Games/Orbiter/Modules/Plugin/D3DX9_43.DLL", &ph);
    assert_eq!(directx_need(&env, exe), Some("directx-jun2010"));
    std::fs::remove_file(c.join("Games/Orbiter/Modules/Plugin/D3DX9_43.DLL")).unwrap();

    // Own real d3dx9_43.dll in the exe's folder also suppresses it.
    put(
        &c,
        "Games/Orbiter/d3dx9_43.dll",
        &pe32_importing(&["KERNEL32.dll"]),
    );
    assert_eq!(directx_need(&env, exe), None);
    std::fs::remove_file(c.join("Games/Orbiter/d3dx9_43.dll")).unwrap();

    // 3. Adding an x64 importer too prefers directx-jun2010-x64.
    put(
        &c,
        "Games/Orbiter/Modules/Plugin/D3D9Client64.dll",
        &pe_importing(&["KERNEL32.dll", "D3DX9_42.DLL"]),
    );
    assert_eq!(directx_need(&env, exe), Some("directx-jun2010-x64"));
    std::fs::remove_file(c.join("Games/Orbiter/Modules/Plugin/D3D9Client.dll")).unwrap();
    assert_eq!(directx_need(&env, exe), Some("directx-jun2010-x64"));

    // 4. Only .fx (no d3dx9 importer): None.
    std::fs::remove_file(c.join("Games/Orbiter/Modules/Plugin/D3D9Client64.dll")).unwrap();
    assert_eq!(directx_need(&env, exe), None);

    // 5. Only DLL (no .fx): None.
    put(
        &c,
        "Games/Orbiter/Modules/Plugin/D3D9Client.dll",
        &pe32_importing(&["d3dx9_43.dll"]),
    );
    std::fs::remove_file(c.join("Games/Orbiter/Modules/D3D9Client/Sketchpad.fx")).unwrap();
    assert_eq!(directx_need(&env, exe), None);

    // 6. `technique` only in comments, or `technique11` only: None.
    put(
        &c,
        "Games/Orbiter/Modules/D3D9Client/Sketchpad.fx",
        b"// technique Foo\n/* technique Bar */ float x = compile;",
    );
    assert_eq!(directx_need(&env, exe), None);
    put(
        &c,
        "Games/Orbiter/Modules/D3D9Client/Sketchpad.fx",
        b"technique11 T { pass P0 { SetVertexShader(compile vs_5_0 VS()); } }",
    );
    assert_eq!(directx_need(&env, exe), None);
    put(
        &c,
        "Games/Orbiter/Modules/D3D9Client/Sketchpad.fx",
        b"technique10 T { pass P0 { SetVertexShader(compile vs_4_0 VS()); } }",
    );
    assert_eq!(directx_need(&env, exe), None);

    // UTF-16LE with BOM is accepted.
    let mut utf16 = vec![0xffu8, 0xfe];
    for ch in "TECHNIQUE T { VertexShader = COMPILE vs_3_0 VS(); }".encode_utf16() {
        utf16.extend_from_slice(&ch.to_le_bytes());
    }
    put(&c, "Games/Orbiter/Modules/D3D9Client/Sketchpad.fxh", &utf16);
    assert_eq!(directx_need(&env, exe), Some("directx-jun2010"));

    // 7. Symlinked folder is not followed.
    let env_sym = tmp("dx-symlink");
    let cs = env_sym.join("drive_c");
    put(&cs, "Games/Sym/go.cmd", b"run");
    let outside = env_sym.join("outside_shaders");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("a.fx"), fx_d3d9).unwrap();
    std::os::unix::fs::symlink(&outside, cs.join("Games/Sym/Shaders")).unwrap();
    put(
        &cs,
        "Games/Sym/client.dll",
        &pe32_importing(&["d3dx9_43.dll"]),
    );
    assert_eq!(directx_need(&env_sym, "C:\\Games\\Sym\\go.cmd"), None);

    // 8. Forbidden roots: drive_c, C:\windows (and anything below it), C:\Program Files,
    // C:\Program Files (x86), and direct child of C:\users\<name>.
    let env_bad = tmp("dx-roots");
    let cb = env_bad.join("drive_c");
    for (dir_rel, exe_dos) in [
        ("", "C:\\go.cmd"),
        ("windows", "C:\\windows\\go.cmd"),
        ("windows/system32", "C:\\windows\\system32\\cmd.exe"),
        ("Program Files", "C:\\Program Files\\go.cmd"),
        ("Program Files (x86)", "C:\\Program Files (x86)\\go.cmd"),
        ("users/vmmate/Desktop", "C:\\users\\vmmate\\Desktop\\go.cmd"),
    ] {
        let base = if dir_rel.is_empty() {
            cb.clone()
        } else {
            cb.join(dir_rel)
        };
        std::fs::create_dir_all(&base).unwrap();
        let exe_name = exe_dos.rsplit('\\').next().unwrap();
        std::fs::write(base.join(exe_name), b"run").unwrap();
        std::fs::write(base.join("s.fx"), fx_d3d9).unwrap();
        std::fs::write(base.join("c.dll"), pe32_importing(&["d3dx9_43.dll"])).unwrap();
        assert_eq!(directx_need(&env_bad, exe_dos), None, "{exe_dos}");
    }
    // A game folder INSIDE Desktop is allowed.
    put(&cb, "users/vmmate/Desktop/Orbiter/go.cmd", b"run");
    put(&cb, "users/vmmate/Desktop/Orbiter/s.fx", fx_d3d9);
    put(
        &cb,
        "users/vmmate/Desktop/Orbiter/c.dll",
        &pe32_importing(&["d3dx9_43.dll"]),
    );
    assert_eq!(
        directx_need(&env_bad, "C:\\users\\vmmate\\Desktop\\Orbiter\\go.cmd"),
        Some("directx-jun2010")
    );

    // 9. Over-budget: decides from what was seen.
    let env_b = tmp("dx-budget");
    let cb2 = env_b.join("drive_c");
    put(&cb2, "Games/Bud/go.cmd", b"run");
    put(&cb2, "Games/Bud/a.fx", fx_d3d9);
    let dll32 = pe32_importing(&["d3dx9_43.dll"]);
    put(&cb2, "Games/Bud/a.dll", &dll32);
    // Tiny PE budget that cannot even read a.dll -> None.
    assert_eq!(
        directx_need_in(
            &env_b,
            "C:\\Games\\Bud\\go.cmd",
            GAME_WALK_ENTRIES,
            DIRECTX_FX_TOTAL_MAX,
            16,
            directx_time_max(),
        ),
        Ok(None)
    );
    // Budget just enough for a.dll (decides from what was seen even if a deeper x64 DLL doesn't fit).
    put(
        &cb2,
        "Games/Bud/sub/b64.dll",
        &pe_importing(&["d3dx9_43.dll"]),
    );
    assert_eq!(
        directx_need_in(
            &env_b,
            "C:\\Games\\Bud\\go.cmd",
            GAME_WALK_ENTRIES,
            DIRECTX_FX_TOTAL_MAX,
            dll32.len() as u64,
            directx_time_max(),
        ),
        Ok(Some("directx-jun2010"))
    );
    // Out of time: no result, so nothing is asked, except what was found before.
    let bud = "C:\\Games\\Bud\\go.cmd";
    let late = || {
        directx_need_in(
            &env_b,
            bud,
            GAME_WALK_ENTRIES,
            DIRECTX_FX_TOTAL_MAX,
            DIRECTX_PE_TOTAL_MAX,
            std::time::Duration::ZERO,
        )
    };
    assert_eq!(late(), Err(DirectxTimeout));
    assert_eq!(directx_remembered(&env_b, bud, late()), Err(DirectxTimeout));
    assert_eq!(directx_need(&env_b, bud), Some("directx-jun2010-x64"));
    assert_eq!(
        directx_remembered(&env_b, bud, late()),
        Ok(Some("directx-jun2010-x64"))
    );
    // A finished search that finds nothing forgets it.
    assert_eq!(directx_remembered(&env_b, bud, Ok(None)), Ok(None));
    assert_eq!(directx_remembered(&env_b, bud, late()), Err(DirectxTimeout));

    // 10. A PE listing the same d3dx9_NN.dll many times is deduped and handled cleanly.
    let env_dup = tmp("dx-dup-imports");
    let cd = env_dup.join("drive_c");
    put(&cd, "Games/Dup/go.cmd", b"run");
    put(&cd, "Games/Dup/a.fx", fx_d3d9);
    let many_dx = vec!["d3dx9_43.dll"; 48];
    put(&cd, "Games/Dup/client.dll", &pe32_importing(&many_dx));
    assert_eq!(
        directx_need(&env_dup, "C:\\Games\\Dup\\go.cmd"),
        Some("directx-jun2010")
    );
    // With a local real copy beside it, every duplicate hits the deduped/cached check -> None.
    put(
        &cd,
        "Games/Dup/d3dx9_43.dll",
        &pe32_importing(&["KERNEL32.dll"]),
    );
    assert_eq!(directx_need(&env_dup, "C:\\Games\\Dup\\go.cmd"), None);

    let _ = std::fs::remove_dir_all(&env);
    let _ = std::fs::remove_dir_all(&env_sym);
    let _ = std::fs::remove_dir_all(&env_bad);
    let _ = std::fs::remove_dir_all(&env_b);
    let _ = std::fs::remove_dir_all(&env_dup);
}

#[test]
fn full_runtime_plan_upgrades_directx_to_x64_and_skips_steam_applaunch() {
    let (rt, id, dir, root) = crate::runtime::tests::test_runtime("dx-plan");
    let c = dir.join("drive_c");
    let put = |rel: &str, bytes: &[u8]| {
        let p = c.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    };
    let fx = b"technique T { pass P0 { VertexShader = compile vs_3_0 VS(); } }";

    // x64 DirectX need upgrades an already-planned i386 id to x64 (one install, one question).
    put("Games/Orbiter/go.cmd", b"run");
    put("Games/Orbiter/s.fx", fx);
    put(
        "Games/Orbiter/plugin64.dll",
        &pe_importing(&["d3dx9_43.dll"]),
    );
    let exe = "C:\\Games\\Orbiter\\go.cmd";
    // Out of time: the answer says so, never that the game needs nothing. The next one asks.
    let limit = TEST_DIRECTX_TIME.replace(std::time::Duration::ZERO);
    let exp = explain(&rt, &id, exe).unwrap();
    assert_eq!(exp["runtimes_incomplete"], true, "{exp}");
    assert!(exp.get("runtimes_pending").is_none(), "{exp}");
    TEST_DIRECTX_TIME.set(limit);
    let exp = explain(&rt, &id, exe).unwrap();
    assert!(exp.get("runtimes_incomplete").is_none(), "{exp}");
    assert_eq!(exp["runtimes_pending"][0]["consent"], "needed", "{exp}");
    let (want, _, _) =
        full_runtime_plan(&rt, &id, &dir, exe, &["directx-jun2010".to_string()], false);
    assert_eq!(want, vec!["directx-jun2010-x64"]);

    // Planned x64 suppresses the scan and stays single.
    let (want_x64, _, _) = full_runtime_plan(
        &rt,
        &id,
        &dir,
        exe,
        &["directx-jun2010-x64".to_string()],
        false,
    );
    assert_eq!(want_x64, vec!["directx-jun2010-x64"]);

    // Planned i386 with only an i386 plugin stays i386 without duplicating.
    std::fs::remove_file(c.join("Games/Orbiter/plugin64.dll")).unwrap();
    put(
        "Games/Orbiter/plugin32.dll",
        &pe32_importing(&["d3dx9_43.dll"]),
    );
    let (want_32, _, _) =
        full_runtime_plan(&rt, &id, &dir, exe, &["directx-jun2010".to_string()], false);
    assert_eq!(want_32, vec!["directx-jun2010"]);

    // A Steam applaunch game is skipped by directx_need in both explain and prepare_runtimes,
    // while Visual C++ stays planned.
    put("Steam/steam.exe", b"MZ");
    put(
        "Steam/steamapps/appmanifest_480.acf",
        b"\"AppState\"\n{\n\t\"appid\"\t\t\"480\"\n\t\"installdir\"\t\t\"Space\"\n}\n",
    );
    put("Steam/steamapps/common/Space/go.cmd", b"run");
    put("Steam/steamapps/common/Space/s.fx", fx);
    put(
        "Steam/steamapps/common/Space/client.dll",
        &pe32_importing(&["d3dx9_43.dll"]),
    );
    let steam_exe = "C:\\Steam\\steamapps\\common\\Space\\go.cmd";
    assert_eq!(
        crate::appdefaults::applaunch(&dir, steam_exe),
        Some(("C:\\Steam\\steam.exe".into(), 480))
    );
    assert_eq!(directx_need(&dir, steam_exe), Some("directx-jun2010"));

    let exp = explain(&rt, &id, steam_exe).unwrap();
    assert!(
        exp.get("runtimes_pending").is_none(),
        "Steam applaunch must not list directx_need: {exp}"
    );
    let prep = prepare_runtimes(&rt, &id, steam_exe, &[], false, false, &|_| {
        unreachable!("prepare_runtimes must not install directx_need for Steam applaunch")
    });
    assert!(prep.is_none(), "{prep:?}");

    let (want_vc, _, _) = full_runtime_plan(
        &rt,
        &id,
        &dir,
        steam_exe,
        &["vcredist-x64".to_string()],
        true,
    );
    assert_eq!(want_vc, vec!["vcredist-x64"]);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_export_our_xinput_lacks_does_not_ask_for_directx() {
    let gap = |dll: &str| json!({"machine": "i386", "gaps": [{"kind": "missing_import", "subject": dll}]});
    for dll in ["xinput1_3.dll!#100", "XAudio2_7.dll!x", "x3daudio1_7.dll!x"] {
        assert!(
            runtime_plan_with(&[], &gap(dll), &[], false).0.is_empty(),
            "{dll}"
        );
    }
    for dll in ["d3dx9_43.dll!x", "D3DCompiler_43.dll!x"] {
        assert_eq!(
            runtime_plan_with(&[], &gap(dll), &[], false).0,
            ["directx-jun2010"],
            "{dll}"
        );
    }
}

#[test]
fn vk_layer_off_switch_applies_and_sets_run_option() {
    let db =
        db(json!([{"id": "title:g", "match": {"exe": ["g.exe"]}, "switches": ["vk_layer:off"]}]));
    let r = resolve(&db, "g.exe", None, 0, &LocalRecord::default());
    let p = apply(&r, &json!({"exe": "g.exe"}), &[]);
    assert!(p.vk_layer_off);
    assert_eq!(
        p.profile["fields"]["vk_layer"],
        json!({"value": "off", "from": "title:g"})
    );
    let mut opts = crate::runtime::RunOptions::default();
    set_options(Some(&p), &mut opts);
    assert!(opts.vk_layer_off);
}

#[test]
fn dwm_off_switch_applies_and_sets_run_option() {
    let db = db(json!([{"id": "title:g", "match": {"exe": ["g.exe"]}, "switches": ["dwm:off"]}]));
    let r = resolve(&db, "g.exe", None, 0, &LocalRecord::default());
    let p = apply(&r, &json!({"exe": "g.exe"}), &[]);
    assert!(p.dwm_off);
    assert_eq!(
        p.profile["fields"]["dwm"],
        json!({"value": "off", "from": "title:g"})
    );
    let mut opts = crate::runtime::RunOptions::default();
    set_options(Some(&p), &mut opts);
    assert!(opts.dwm_off);
}

#[test]
fn placement_work_switch_applies_and_sets_run_option() {
    let db =
        db(json!([{"id": "title:g", "match": {"exe": ["g.exe"]}, "switches": ["placement:work"]}]));
    let r = resolve(&db, "g.exe", None, 0, &LocalRecord::default());
    let p = apply(&r, &json!({"exe": "g.exe"}), &[]);
    assert!(p.placement_work);
    assert_eq!(
        p.profile["fields"]["placement"],
        json!({"value": "work", "from": "title:g"})
    );
    let mut opts = crate::runtime::RunOptions::default();
    set_options(Some(&p), &mut opts);
    assert!(opts.placement_work);
}

/// Minimal PE32+ image with a .NET Framework 4.8 CLR metadata header (`dotnetfx` need).
fn pe_dotnetfx() -> Vec<u8> {
    let mut v = pe_importing(&[]);
    let o = 0x40 + 4 + 20;
    // COM_DESCRIPTOR data directory (index 14): RVA 0x1000, size 72.
    v[o + 224..o + 228].copy_from_slice(&0x1000u32.to_le_bytes());
    v[o + 228..o + 232].copy_from_slice(&72u32.to_le_bytes());
    // COR20 header at file offset 0x200 (RVA 0x1000) -> metadata at RVA 0x1080 (offset 0x280).
    let raw = 0x200usize;
    v[raw..raw + 4].copy_from_slice(&72u32.to_le_bytes());
    v[raw + 4..raw + 6].copy_from_slice(&2u16.to_le_bytes());
    v[raw + 6..raw + 8].copy_from_slice(&5u16.to_le_bytes());
    v[raw + 8..raw + 12].copy_from_slice(&0x1080u32.to_le_bytes());
    v[raw + 12..raw + 16].copy_from_slice(&64u32.to_le_bytes());
    // BSJB metadata root at offset 0x280.
    let md = raw + 0x80;
    v[md..md + 4].copy_from_slice(b"BSJB");
    v[md + 4..md + 12].copy_from_slice(&[1, 0, 1, 0, 0, 0, 0, 0]);
    v[md + 12..md + 16].copy_from_slice(&12u32.to_le_bytes());
    v[md + 16..md + 28].copy_from_slice(b"v4.0.30319\0\0");
    let tfm = b".NETFramework,Version=v4.8\0";
    v[md + 28..md + 28 + tfm.len()].copy_from_slice(tfm);
    v
}

/// Minimal PE header with the given machine (for Mono DLL proof files).
fn pe_stub(machine: u16) -> Vec<u8> {
    let mut v = vec![0u8; 0x80];
    v[..2].copy_from_slice(b"MZ");
    v[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    v.extend_from_slice(b"PE\0\0");
    v.extend_from_slice(&machine.to_le_bytes());
    v.extend_from_slice(&[0u8; 64]);
    v
}

#[test]
fn dotnetfx_program_plans_wine_mono_once_when_packed_and_missing() {
    let needs = vec!["dotnetfx".to_string(), "dotnetfx".to_string()];
    let (want, un) = runtime_plan_with_mono(&[], &json!(null), &needs, false, true);
    assert_eq!(want, ["wine-mono"]);
    assert!(un.is_empty(), "{un:?}");

    let (rt, id, dir, root) = crate::runtime::tests::test_runtime("mono-plan");
    let app = dir.join("drive_c/App/KeePass.exe");
    std::fs::create_dir_all(app.parent().unwrap()).unwrap();
    std::fs::write(&app, pe_dotnetfx()).unwrap();
    let exe = "C:\\App\\KeePass.exe";

    // Packed installer present, Mono not installed -> plans wine-mono once.
    let (want, un, _) = full_runtime_plan_in(&rt, &id, &dir, exe, &[], true, true);
    assert_eq!(want, ["wine-mono"]);
    assert!(un.is_empty(), "{un:?}");

    // No packed installer -> nothing read, plan stays empty.
    let (want, un, _) = full_runtime_plan_in(&rt, &id, &dir, exe, &[], true, false);
    assert!(want.is_empty(), "{want:?}");
    assert!(un.is_empty(), "{un:?}");

    // The install failed three times here -> not tried again, reported as missing.
    let key = crate::monort::env_key(&id);
    for _ in 0..crate::baserefresh::MAX_TRIES {
        crate::baserefresh::note_failure(rt.home(), &key, crate::monort::SHA256, "x");
    }
    let (want, un, _) = full_runtime_plan_in(&rt, &id, &dir, exe, &[], true, true);
    assert!(want.is_empty(), "{want:?}");
    assert_eq!(un.len(), 1, "{un:?}");
    assert_eq!(un[0]["runtime"], "wine-mono");
    crate::baserefresh::clear_failures(rt.home(), &key);

    // Microsoft's own .NET Framework is there -> Mono never goes on top.
    let clr = dir.join("drive_c/windows/Microsoft.NET/Framework/v4.0.30319/clr.dll");
    std::fs::create_dir_all(clr.parent().unwrap()).unwrap();
    std::fs::write(&clr, b"MZ").unwrap();
    let (want, un, _) = full_runtime_plan_in(&rt, &id, &dir, exe, &[], true, true);
    assert!(want.is_empty() && un.is_empty(), "{want:?} {un:?}");
    std::fs::remove_file(&clr).unwrap();
    let (want, _, _) = full_runtime_plan_in(&rt, &id, &dir, exe, &[], true, true);
    assert_eq!(want, ["wine-mono"]);

    // Mono already installed -> nothing read, plan stays empty.
    let last = dir.join("drive_c/windows/Microsoft.NET/Framework64/v4.0.30319/diasymreader.dll");
    std::fs::create_dir_all(last.parent().unwrap()).unwrap();
    std::fs::write(&last, b"MZ").unwrap();
    let bin = dir.join("drive_c/windows/mono/mono-2.0/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let mono_dll = |machine: u16| {
        let mut v = pe_stub(machine);
        let mark = b"Wine builtin DLL";
        v[0x40..0x40 + mark.len()].copy_from_slice(mark);
        v
    };
    std::fs::write(
        bin.join("libmono-2.0-x86.dll"),
        mono_dll(crate::fetch::IMAGE_FILE_MACHINE_I386),
    )
    .unwrap();
    std::fs::write(
        bin.join("libmono-2.0-x86_64.dll"),
        mono_dll(crate::fetch::IMAGE_FILE_MACHINE_AMD64),
    )
    .unwrap();
    let (want, un, _) = full_runtime_plan_in(&rt, &id, &dir, exe, &[], true, true);
    assert!(want.is_empty(), "{want:?}");
    assert!(un.is_empty(), "{un:?}");

    let _ = std::fs::remove_dir_all(&root);
}
