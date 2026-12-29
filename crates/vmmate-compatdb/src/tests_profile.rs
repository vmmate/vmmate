//! Profiles, facts and the resolver (docs/designs/no-bottles.md §5).

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::Db;
use crate::facts::{ExeFacts, NoDir, engine_family};
use crate::profile::{
    D3d12Choice, DllMode, Range, Renderer, Switch, dll_allowed, dll_rule_allowed,
};
use crate::resolve::{Settings, resolve};

fn db_with(profiles: Value) -> Db {
    let f = json!({"format": 2, "version": 1, "entries": [], "profiles": profiles});
    Db::parse(serde_json::to_vec(&f).unwrap().as_slice()).unwrap()
}

fn facts(exe: &str) -> ExeFacts {
    ExeFacts {
        exe: exe.into(),
        ..ExeFacts::default()
    }
}

fn title(id: &str, m: Value, g: Value) -> Value {
    json!({"id": id, "match": m, "graphics": g, "why": "w", "evidence": "e"})
}

#[test]
fn shipped_db_is_format_2_and_keeps_every_profile() {
    let db = Db::bundled();
    assert!(db.version > 0);
    assert!(db.skipped_profiles.is_empty(), "{:?}", db.skipped_profiles);
    let raw: Value = serde_json::from_slice(Db::bundled_bytes()).unwrap();
    assert_eq!(raw["format"], 2);
}

#[test]
fn format_1_still_reads_and_unknown_formats_refuse() {
    let f = json!({"format": 1, "version": 1, "entries": []});
    assert!(Db::parse(serde_json::to_vec(&f).unwrap().as_slice()).is_ok());
    let f = json!({"format": 3, "version": 1, "entries": []});
    assert!(Db::parse(serde_json::to_vec(&f).unwrap().as_slice()).is_err());
    // unknown top-level fields still refuse the DB
    let f = json!({"format": 2, "version": 1, "entries": [], "env": {"X": "1"}});
    assert!(Db::parse(serde_json::to_vec(&f).unwrap().as_slice()).is_err());
}

#[test]
fn a_bad_profile_is_skipped_and_the_rest_loads() {
    let db = db_with(json!([
        title("title:good", json!({"exe": ["good.exe"]}), json!({"d3d12": "none"})),
        // a field from a newer build
        {"id": "title:newer", "match": {"exe": ["n.exe"]}, "graphics": {}, "teleport": true},
        // an enum value from a newer build
        title("title:enum", json!({"exe": ["e.exe"]}), json!({"d3d11": "metal5"})),
        // a DLL a profile may not touch
        {"id": "title:ntdll", "match": {"exe": ["x.exe"]}, "dll": [{"name": "ntdll", "mode": "native"}]},
        // a generic name alone
        title("title:generic", json!({"exe": ["launcher.exe"]}), json!({})),
        // dir_has escaping the folder
        title("title:dotdot", json!({"exe": ["d.exe"], "dir_has": ["../x"]}), json!({})),
        title("title:abs", json!({"exe": ["d.exe"], "dir_has": ["/etc"]}), json!({})),
        // args with a newline
        {"id": "title:args", "match": {"exe": ["a.exe"]}, "args": {"append": ["-a\n-b"]}},
        // too many args
        {"id": "title:many", "match": {"exe": ["a.exe"]}, "args": {"append": vec!["-x"; 17]}},
        // a duplicate id
        title("title:good", json!({"exe": ["other.exe"]}), json!({})),
        // a bad id
        title("bogus", json!({"exe": ["b.exe"]}), json!({})),
    ]));
    assert_eq!(db.profiles.len(), 1);
    let ids: Vec<&str> = db.skipped_profiles.iter().map(|s| s.id.as_str()).collect();
    for id in [
        "title:newer",
        "title:enum",
        "title:ntdll",
        "title:generic",
        "title:dotdot",
        "title:abs",
        "title:args",
        "title:many",
        "title:good",
        "bogus",
    ] {
        assert!(ids.contains(&id), "{id} not skipped: {ids:?}");
    }
}

#[test]
fn inherits_is_depth_one() {
    let db = db_with(json!([
        {"id": "engine:unreal", "match": {"engine_family": "unreal"}, "graphics": {"d3d12": "none"}},
        {"id": "title:a", "inherits": "engine:unreal", "match": {"exe": ["a.exe"]}},
        {"id": "title:b", "inherits": "title:a", "match": {"exe": ["b.exe"]}},
        {"id": "title:c", "inherits": "title:missing", "match": {"exe": ["c.exe"]}},
        {"id": "title:self", "inherits": "title:self", "match": {"exe": ["s.exe"]}},
    ]));
    let kept: Vec<&str> = db.profiles.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(kept, ["engine:unreal", "title:a"]);
    // the inherited value applies, from the parent
    let r = resolve(&db, &facts("a.exe"), &NoDir, 1, &[]);
    assert_eq!(r.title.as_deref(), Some("title:a"));
    assert_eq!(r.d3d12.unwrap().from, "engine:unreal");
}

#[test]
fn engine_profiles_match_only_their_family() {
    let db = db_with(json!([
        {"id": "engine:unity", "match": {"engine_family": "unity", "exe": ["x.exe"]}},
        {"id": "engine:godot", "match": {"engine_family": "unreal"}},
        {"id": "title:fam", "match": {"exe": ["a.exe"], "engine_family": "unity"}},
    ]));
    assert!(db.profiles.is_empty(), "{:?}", db.profiles);
}

#[test]
fn empty_db_sets_nothing() {
    let db = db_with(json!([]));
    for exe in ["game.exe", "steam.exe", "hogwartslegacy.exe"] {
        let mut f = facts(exe);
        f.engine_family = Some("unreal");
        let r = resolve(&db, &f, &NoDir, 0, &[]);
        assert!(!r.sets_anything(), "{r:?}");
        assert!(!r.mod_loaders.value, "mod loaders off without a profile");
    }
    // the bundled DB holds no title profile for an unknown program either
    let r = resolve(Db::bundled(), &facts("zz-unknown-9.exe"), &NoDir, 0, &[]);
    assert!(r.title.is_none());
}

#[test]
fn each_match_key_must_hold() {
    let db = db_with(json!([title(
        "title:h",
        json!({"exe": ["hl.exe"], "product": "Hogwarts  Legacy", "company": "Avalanche",
               "version": ">=1.0, <2.0", "steam_appid": [990080]}),
        json!({"d3d12": "none"})
    )]));
    let mut f = facts("hl.exe");
    f.product = Some("hogwarts legacy".into());
    f.company = Some("AVALANCHE".into());
    f.file_version = Some("1.0.3.7".into());
    f.steam_appid = Some(990080);
    let r = resolve(&db, &f, &NoDir, 0, &[]);
    assert_eq!(r.title.as_deref(), Some("title:h"));
    assert_eq!(r.matched_by, Some("store"));
    for broken in 0..5 {
        let mut g = f.clone();
        match broken {
            0 => g.exe = "other.exe".into(),
            1 => g.product = Some("Other".into()),
            2 => g.company = None,
            3 => g.file_version = Some("2.0".into()),
            _ => g.steam_appid = Some(1),
        }
        assert!(resolve(&db, &g, &NoDir, 0, &[]).title.is_none(), "{broken}");
    }
}

#[test]
fn dir_has_store_ids_and_sha256() {
    let h = "a".repeat(64);
    let db = db_with(json!([
        title(
            "title:d",
            json!({"exe": ["g.exe"], "dir_has": ["Phoenix/Content/Paks"]}),
            json!({"d3d11": "wine"})
        ),
        title(
            "title:gog",
            json!({"gog_id": [1207658924]}),
            json!({"d3d9": "wine"})
        ),
        title(
            "title:epic",
            json!({"epic": ["Fortnite"]}),
            json!({"d3d9": "vmmate"})
        ),
        title(
            "title:sha",
            json!({"sha256": [h]}),
            json!({"ddraw": "wine"})
        ),
    ]));
    let set: HashSet<String> = ["Phoenix/Content/Paks".to_string()].into();
    let r = resolve(&db, &facts("g.exe"), &set, 0, &[]);
    assert_eq!(
        (r.title.as_deref(), r.matched_by),
        (Some("title:d"), Some("dir_has"))
    );
    assert!(
        resolve(&db, &facts("g.exe"), &NoDir, 0, &[])
            .title
            .is_none()
    );
    let mut f = facts("x.exe");
    f.gog_id = Some(1207658924);
    assert_eq!(
        resolve(&db, &f, &NoDir, 0, &[]).title.as_deref(),
        Some("title:gog")
    );
    let mut f = facts("x.exe");
    f.epic = Some("Fortnite".into());
    assert_eq!(
        resolve(&db, &f, &NoDir, 0, &[]).title.as_deref(),
        Some("title:epic")
    );
    let mut f = facts("x.exe");
    f.sha256 = Some("a".repeat(64));
    let r = resolve(&db, &f, &NoDir, 0, &[]);
    assert_eq!(
        (r.title.as_deref(), r.matched_by),
        (Some("title:sha"), Some("sha256"))
    );
}

#[test]
fn scoring_prefers_stronger_keys_and_refuses_ties() {
    let db = db_with(json!([
        title("title:by-exe", json!({"exe": ["g2.exe"]}), json!({"d3d11": "wine"})),
        title("title:by-product", json!({"exe": ["g2.exe"], "product": "G Two"}), json!({"d3d11": "vmmate"})),
        title("title:tie-a", json!({"exe": ["t.exe"]}), json!({"d3d11": "wine"})),
        title("title:tie-b", json!({"exe": ["t.exe"]}), json!({"d3d11": "vmmate"})),
        {"id": "engine:unity", "match": {"engine_family": "unity"}, "graphics": {"d3d12": "none"}},
    ]));
    let mut f = facts("g2.exe");
    assert_eq!(
        resolve(&db, &f, &NoDir, 0, &[]).title.as_deref(),
        Some("title:by-exe")
    );
    f.product = Some("G Two".into());
    assert_eq!(
        resolve(&db, &f, &NoDir, 0, &[]).title.as_deref(),
        Some("title:by-product")
    );
    // a tie: neither title applies; the engine-family profile still does
    let mut t = facts("t.exe");
    t.engine_family = Some("unity");
    let r = resolve(&db, &t, &NoDir, 0, &[]);
    assert!(r.title.is_none() && r.d3d11.is_none());
    assert_eq!(r.ambiguous, ["title:tie-a", "title:tie-b"]);
    assert_eq!(r.d3d12.unwrap().from, "engine:unity");
}

#[test]
fn engines_ranges_against_builds() {
    let db = db_with(json!([
        {"id": "title:scoped", "engines": ">=31, <40", "match": {"exe": ["s.exe"]}, "graphics": {"d3d12": "none"}},
        {"id": "title:any", "match": {"exe": ["a.exe"]}, "graphics": {"d3d12": "wine"}},
        {"id": "title:dots", "engines": ">=3.1", "match": {"exe": ["d.exe"]}},
    ]));
    assert!(
        db.profile("title:dots").is_none(),
        "engine builds are integers"
    );
    for (build, applies) in [(0, false), (30, false), (31, true), (39, true), (40, false)] {
        let r = resolve(&db, &facts("s.exe"), &NoDir, build, &[]);
        assert_eq!(r.title.is_some(), applies, "build {build}");
        assert_eq!(r.out_of_scope.is_empty(), applies, "build {build}");
    }
    // unscoped profiles apply on engines without a BUILD file (0)
    assert!(
        resolve(&db, &facts("a.exe"), &NoDir, 0, &[])
            .title
            .is_some()
    );
    assert!(!Range::parse(">=1").unwrap().has_build(0));
}

#[test]
fn each_layer_wins_over_the_one_below() {
    let db = db_with(json!([
        {"id": "engine:unity", "match": {"engine_family": "unity"},
         "graphics": {"d3d11": "wine", "d3d12": "none", "d3d9": "wine", "d3d8": "wine", "ddraw": "wine"},
         "dll": [{"name": "dinput8", "mode": "builtin"}], "runtimes": ["vcredist-x64"],
         "switches": ["windows_version:win7", "teleport:on"]},
        {"id": "title:u", "match": {"exe": ["u.exe"]},
         "graphics": {"d3d12": "wine", "d3d9": "vmmate", "d3d8": "vmmate", "ddraw": "vmmate"},
         "dll": [{"name": "dinput8", "mode": "native,builtin"}], "switches": ["windows_version:win10"],
         "runtimes": ["dotnet48"]},
    ]));
    let mut f = facts("u.exe");
    f.engine_family = Some("unity");
    let local = Settings {
        d3d8: Some(Renderer::Wine),
        ddraw: Some(Renderer::Wine),
        d3d9: Some(Renderer::Wine),
        ..Settings::default()
    };
    let person = Settings {
        ddraw: Some(Renderer::Vmmate),
        d3d9: Some(Renderer::Vmmate),
        ..Settings::default()
    };
    let call = Settings {
        ddraw: Some(Renderer::Wine),
        mod_loaders: Some(false),
        ..Settings::default()
    };
    let r = resolve(
        &db,
        &f,
        &NoDir,
        0,
        &[("local", &local), ("override", &person), ("call", &call)],
    );
    let d3d11 = r.d3d11.unwrap();
    assert_eq!(
        (d3d11.value, d3d11.from.as_str()),
        (Renderer::Wine, "engine:unity")
    );
    let d3d12 = r.d3d12.unwrap();
    assert_eq!(
        (d3d12.value, d3d12.from.as_str()),
        (D3d12Choice::Wine, "title:u")
    );
    assert_eq!(r.d3d8.unwrap().from, "local");
    assert_eq!(r.d3d9.unwrap().from, "override");
    let ddraw = r.ddraw.unwrap();
    assert_eq!((ddraw.value, ddraw.from.as_str()), (Renderer::Wine, "call"));
    assert_eq!(
        (r.mod_loaders.value, r.mod_loaders.from.as_str()),
        (false, "call")
    );
    assert_eq!(r.dll.len(), 1);
    assert_eq!(r.dll[0].value.mode, DllMode::NativeBuiltin);
    let sw: Vec<Switch> = r.switches.iter().map(|s| s.value.clone()).collect();
    assert_eq!(sw, [Switch::parse("windows_version:win10").unwrap()]);
    let rt: Vec<&str> = r.runtimes.iter().map(|f| f.value.as_str()).collect();
    assert_eq!(rt, ["vcredist-x64", "dotnet48"]);
    assert_eq!(r.ignored, ["engine:unity: switch \"teleport:on\""]);
}

/// The shipped Blender profiles (VKF1): 5.2 gets all three Vulkan fakes, 5.3 geometryShader alone,
/// and any other Blender (3.x and 4.x run on OpenGL) neither.
#[test]
fn shipped_blender_profiles_split_by_version() {
    use crate::profile::VkFeatures;
    let db = Db::bundled();
    let run = |v: Option<&str>| {
        let f = ExeFacts {
            file_version: v.map(str::to_string),
            ..facts("blender.exe")
        };
        let r = resolve(db, &f, &NoDir, 0, &[]);
        let vk: Vec<Switch> = r.switches.iter().map(|s| s.value.clone()).collect();
        let args = r.args.map(|a| a.value).unwrap_or_default();
        (r.title, vk, args)
    };
    let (t, vk, args) = run(Some("5.2"));
    assert_eq!(t.as_deref(), Some("title:blender-5-2"));
    assert_eq!(vk, [Switch::VkFeatures(VkFeatures::Blender)]);
    assert_eq!(args, ["--gpu-backend", "vulkan"]);
    // a pre-release of a tested release (alpha, beta or release candidate) carries its release's version
    // (FileVersion "5.3" in the betas too), so it gets that release's profile: an alpha whose device check
    // asks for more shows Blender's own error box, as with no profile, and one that asks for less ignores
    // the faked geometryShader
    for v in ["5.3", "5.3.0", "5.3 Alpha", "5.3 Beta", "5.3.1"] {
        let (t, vk, _) = run(Some(v));
        assert_eq!(t.as_deref(), Some("title:blender-5-3"), "{v}");
        assert_eq!(vk, [Switch::VkFeatures(VkFeatures::Geometry)]);
    }
    assert_eq!(
        run(Some("5.2 Beta")).0.as_deref(),
        Some("title:blender-5-2")
    );
    // untested releases stay on today's path until a profile names them
    for v in [
        Some("5.4"),
        Some("5.4 Alpha"),
        Some("5.10"),
        Some("6.0"),
        Some("4.2"),
        Some("3.6.5"),
        None,
    ] {
        let (t, vk, args) = run(v);
        assert!(
            t.is_none() && vk.is_empty() && args.is_empty(),
            "{v:?}: {t:?}"
        );
    }
}

#[test]
fn switches_are_a_closed_set() {
    for s in [
        "windows_version:winxp",
        "windows_version:win7",
        "windows_version:win10",
        "locale:en-US",
        "cpu_count:1",
        "cpu_count:64",
        "large_address_aware",
        "hud",
        "fps_cap:60",
        "sync:default",
        "sync:server",
        "vk_features:blender",
        "vk_features:geometry",
        "gamemode",
    ] {
        let sw = Switch::parse(s).unwrap_or_else(|| panic!("{s}"));
        assert_eq!(sw.text(), s);
    }
    for s in [
        "windows_version:win11",
        "cpu_count:0",
        "cpu_count:65",
        "locale:",
        "locale:en_US;rm",
        "fps_cap:0",
        "env:LD_PRELOAD=x",
        "hud:1",
        "network:on",
        "vk_features:off",
        "vk_features:blender,geometry",
        "gamemode:on",
        "gamemode:1",
    ] {
        assert!(Switch::parse(s).is_none(), "{s}");
    }
}

#[test]
fn dll_allowlist() {
    for d in [
        "dinput8",
        "xinput1_3",
        "d3dx9_43",
        "msvcp140",
        "dxgi",
        "version",
        "winhttp",
    ] {
        assert!(dll_allowed(d), "{d}");
    }
    for d in [
        "ntdll",
        "kernel32",
        "kernelbase",
        "user32",
        "advapi32",
        "ws2_32",
        "d3dx9_",
        "xinput/../x",
        "",
        "Dinput8",
        "crypt32",
        "wininet",
    ] {
        assert!(!dll_allowed(d), "{d}");
    }
}

#[test]
fn uiribbon_may_only_be_turned_off() {
    assert!(!dll_allowed("uiribbon"));
    assert!(dll_rule_allowed("uiribbon", DllMode::Disabled));
    for m in [
        DllMode::NativeBuiltin,
        DllMode::BuiltinNative,
        DllMode::Native,
        DllMode::Builtin,
    ] {
        assert!(!dll_rule_allowed("uiribbon", m), "{m:?}");
    }
    assert!(!dll_rule_allowed("user32", DllMode::Disabled));
    assert!(dll_rule_allowed("dinput8", DllMode::Disabled));
    let db = db_with(json!([
        {"id": "title:off", "match": {"exe": ["off.exe"]}, "dll": [{"name": "UIRibbon.dll", "mode": "disabled"}]},
        {"id": "title:on", "match": {"exe": ["on.exe"]}, "dll": [{"name": "uiribbon", "mode": "native,builtin"}]},
    ]));
    let ids: Vec<&str> = db.skipped_profiles.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["title:on"]);
    let r = resolve(&db, &facts("off.exe"), &NoDir, 0, &[]);
    let dlls: Vec<(&str, DllMode)> = r
        .dll
        .iter()
        .map(|f| (f.value.name.as_str(), f.value.mode))
        .collect();
    assert_eq!(dlls, [("uiribbon", DllMode::Disabled)]);
    let native = Settings {
        dll: vec![crate::profile::DllRule {
            name: "uiribbon".into(),
            mode: DllMode::Native,
        }],
        ..Settings::default()
    };
    assert!(native.check().is_err());
}

#[test]
fn treesize_free_takes_its_menus_without_the_ribbon() {
    let jam = ExeFacts {
        company: Some("JAM Software".into()),
        ..facts("treesizefree.exe")
    };
    let r = resolve(Db::bundled(), &jam, &NoDir, 0, &[]);
    assert!(
        r.dll
            .iter()
            .any(|f| f.value.name == "uiribbon" && f.value.mode == DllMode::Disabled),
        "{:?}",
        r.dll
    );
    // another program with the same exe name keeps uiribbon
    let other = resolve(Db::bundled(), &facts("treesizefree.exe"), &NoDir, 0, &[]);
    assert!(
        !other.dll.iter().any(|f| f.value.name == "uiribbon"),
        "{:?}",
        other.dll
    );
}

#[test]
fn versions_and_ranges() {
    let r = Range::parse(">=1.0, <2.0").unwrap();
    assert!(r.contains(&[1, 0, 3]) && !r.contains(&[2]) && !r.contains(&[0, 9]));
    assert_eq!(
        crate::profile::parse_version("1, 2, 3, 4"),
        Some(vec![1, 2, 3, 4])
    );
    assert_eq!(
        crate::profile::parse_version("1.0.3 (build 7)"),
        Some(vec![1, 0, 3])
    );
    assert!(crate::profile::parse_version("beta").is_none());
    for bad in ["", ">=", "~1", ">=1;rm", "1.2.3.4.5"] {
        assert!(Range::parse(bad).is_none(), "{bad}");
    }
}

#[test]
fn engine_family_on_synthetic_folders() {
    let e = |names: &[(&str, bool)]| -> Vec<(String, bool)> {
        names.iter().map(|(n, d)| (n.to_string(), *d)).collect()
    };
    assert_eq!(
        engine_family("g.exe", &e(&[("unityplayer.dll", false)]), None),
        Some("unity")
    );
    assert_eq!(
        engine_family("g.exe", &e(&[("g_data", true)]), None),
        Some("unity")
    );
    assert_eq!(
        engine_family("hogwartslegacy-win64-shipping.exe", &[], None),
        Some("unreal")
    );
    assert_eq!(
        engine_family(
            "g.exe",
            &e(&[("data.win", false), ("options.ini", false)]),
            None
        ),
        Some("gamemaker")
    );
    assert_eq!(
        engine_family("game.exe", &e(&[("www", true), ("nw.dll", false)]), None),
        Some("rpgmaker-mv")
    );
    assert_eq!(
        engine_family("g.exe", &e(&[("g.pck", false)]), None),
        Some("godot")
    );
    assert_eq!(
        engine_family("g.exe", &e(&[("readme.txt", false)]), None),
        None
    );
    // UE layout on disk: <root>/Engine/Binaries + <root>/<Game>/Binaries/Win64/<game>.exe
    let root = std::env::temp_dir().join(format!("vmm-cdb-ue-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("Engine/Binaries")).unwrap();
    let win64 = root.join("Phoenix/Binaries/Win64");
    std::fs::create_dir_all(&win64).unwrap();
    assert_eq!(engine_family("hl.exe", &[], Some(&win64)), Some("unreal"));
    // Source: bin/engine.dll beside the exe
    let src = root.join("hl2");
    std::fs::create_dir_all(src.join("bin")).unwrap();
    std::fs::write(src.join("bin/engine.dll"), b"MZ").unwrap();
    assert_eq!(
        engine_family("hl2.exe", &e(&[("bin", true)]), Some(&src)),
        Some("source1")
    );
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(
        engine_family("heaven.exe", &e(&[("unigine_x86.dll", false)]), None),
        Some("unigine")
    );
    assert_eq!(
        engine_family("superposition.exe", &e(&[("unigine_x64.dll", false)]), None),
        Some("unigine")
    );
}

/// A minimal PE header: MZ, e_lfanew = 0x40, "PE\0\0" + machine.
fn pe(machine: u16, placeholder: bool) -> Vec<u8> {
    let mut v = vec![0u8; 0x200];
    v[0] = b'M';
    v[1] = b'Z';
    v[0x3c] = 0x80;
    if placeholder {
        v[0x40..0x40 + 20].copy_from_slice(b"Wine placeholder DLL");
    }
    v[0x80..0x84].copy_from_slice(b"PE\0\0");
    v[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
    v
}

#[test]
fn facts_from_a_folder() {
    let d = std::env::temp_dir().join(format!("vmm-cdb-facts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("Game2.exe"), pe(0x8664, false)).unwrap();
    std::fs::write(d.join("dinput8.dll"), pe(0x8664, false)).unwrap();
    std::fs::write(d.join("DXGI.dll"), pe(0x8664, false)).unwrap();
    std::fs::write(d.join("version.dll"), pe(0x014c, false)).unwrap(); // other machine
    std::fs::write(d.join("winmm.dll"), pe(0x8664, true)).unwrap(); // Wine's placeholder
    std::fs::write(d.join("steam_appid.txt"), b"990080\n").unwrap();
    std::fs::write(d.join("goggame-1207658924.info"), b"{}").unwrap();
    std::fs::create_dir_all(d.join(".egstore")).unwrap();
    std::fs::write(d.join(".egstore/x.mancpn"), br#"{"AppName":"Fortnite"}"#).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/hosts", d.join("dsound.dll")).unwrap();
    let f = crate::facts::gather(&d.join("Game2.exe")).unwrap();
    assert_eq!(f.exe, "game2.exe");
    assert_eq!(f.machine_raw, 0x8664);
    assert_eq!(f.proxies, ["dinput8", "dxgi"]);
    assert_eq!(f.steam_appid, Some(990080));
    assert_eq!(f.gog_id, Some(1207658924));
    assert_eq!(f.epic.as_deref(), Some("Fortnite"));
    assert_eq!(f.sha256.as_ref().map(String::len), Some(64));
    // cached until the folder changes
    let a = crate::facts::cached(&d.join("Game2.exe")).unwrap();
    let b = crate::facts::cached(&d.join("Game2.exe")).unwrap();
    assert!(std::sync::Arc::ptr_eq(&a, &b));
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(d.join("xinput1_3.dll"), pe(0x8664, false)).unwrap();
    let c = crate::facts::cached(&d.join("Game2.exe")).unwrap();
    assert!(
        c.proxies.contains(&"xinput1_3".to_string()),
        "{:?}",
        c.proxies
    );
    // a link as the exe is refused
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(d.join("Game2.exe"), d.join("link.exe")).unwrap();
        assert!(crate::facts::gather(&d.join("link.exe")).is_none());
    }
    // the probe never follows a link and refuses "..": dsound.dll is one
    let probe = crate::facts::FsProbe(&d);
    use crate::facts::DirProbe;
    assert!(probe.has(".egstore/x.mancpn"));
    assert!(!probe.has("dsound.dll"));
    assert!(!probe.has("../x"));
    let _ = std::fs::remove_dir_all(&d);
}

/// Resolution cost with an index: many profiles, one lookup.
/// An x64 PE of `len` bytes whose only section, .rsrc, sits at file offset `at` and holds one
/// RT_VERSION resource with these String entries (written sparse: the rest reads as zeros).
fn big_pe_with_version(path: &std::path::Path, len: u64, at: u32, strings: &[(&str, &str)]) {
    use std::os::unix::fs::FileExt;
    let w16 = |v: &mut Vec<u8>, o: usize, x: u16| v[o..o + 2].copy_from_slice(&x.to_le_bytes());
    let w32 = |v: &mut Vec<u8>, o: usize, x: u32| v[o..o + 4].copy_from_slice(&x.to_le_bytes());
    let u16z = |s: &str| -> Vec<u8> {
        s.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    };
    // String structs, each 4-aligned: wLength, wValueLength, wType = 1, key, padding, value
    let mut blob = vec![];
    for (k, val) in strings {
        let start = blob.len();
        blob.extend_from_slice(&[0; 6]);
        blob.extend_from_slice(&u16z(k));
        blob.resize(blob.len().next_multiple_of(4), 0);
        blob.extend_from_slice(&u16z(val));
        let n = blob.len() - start;
        w16(&mut blob, start, n as u16);
        w16(&mut blob, start + 2, val.encode_utf16().count() as u16 + 1);
        w16(&mut blob, start + 4, 1);
        blob.resize(blob.len().next_multiple_of(4), 0);
    }
    const VA: u32 = 0x1000;
    // root → type 16 → id 1 → language 1033 → data entry at 0x48 → blob at 0x60
    let mut body = vec![0u8; 0x60];
    for (dir, id, target) in [
        (0x00, 16, 0x8000_0018),
        (0x18, 1, 0x8000_0030),
        (0x30, 1033, 0x48),
    ] {
        w16(&mut body, dir + 14, 1);
        w32(&mut body, dir + 16, id);
        w32(&mut body, dir + 20, target);
    }
    w32(&mut body, 0x48, VA + 0x60);
    w32(&mut body, 0x4c, blob.len() as u32);
    body.extend_from_slice(&blob);
    let mut h = vec![0u8; 0x400];
    h[0] = b'M';
    h[1] = b'Z';
    w32(&mut h, 0x3c, 0x40);
    h[0x40..0x44].copy_from_slice(b"PE\0\0");
    let fh = 0x44;
    w16(&mut h, fh, 0x8664);
    w16(&mut h, fh + 2, 1);
    w16(&mut h, fh + 16, 240);
    w16(&mut h, fh + 18, 0x22);
    let o = fh + 20;
    w16(&mut h, o, 0x20b);
    h[o + 24..o + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
    w32(&mut h, o + 32, 0x1000);
    w32(&mut h, o + 36, 0x200);
    w32(
        &mut h,
        o + 56,
        VA + (body.len() as u32).next_multiple_of(0x1000),
    );
    w32(&mut h, o + 60, 0x400);
    w16(&mut h, o + 68, 2);
    w32(&mut h, o + 108, 16);
    w32(&mut h, o + 112 + 2 * 8, VA);
    w32(&mut h, o + 112 + 2 * 8 + 4, body.len() as u32);
    let s = o + 240;
    h[s..s + 5].copy_from_slice(b".rsrc");
    w32(&mut h, s + 8, body.len() as u32);
    w32(&mut h, s + 12, VA);
    w32(&mut h, s + 16, (body.len() as u32).next_multiple_of(0x200));
    w32(&mut h, s + 20, at);
    let f = std::fs::File::create(path).unwrap();
    f.write_all_at(&h, 0).unwrap();
    f.write_all_at(&body, at as u64).unwrap();
    f.set_len(len).unwrap();
}

/// The VKF1 Mac pass resolved no profile for Blender: blender.exe 5.2.3 is 108 MiB with
/// its version resource at 107 MiB, past the facts' 64 MiB head read, so the controller had only
/// {exe: blender.exe, machine: x64} (its profile_explain), and both Blender profiles need a
/// version. The facts now read the resource section of a program over the head too.
#[test]
fn a_version_resource_past_the_head_read_resolves_the_blender_profiles() {
    use crate::profile::VkFeatures;
    let db = Db::bundled();
    let mac = ExeFacts {
        machine: Some("x64".into()),
        ..facts("blender.exe")
    };
    assert_eq!(resolve(db, &mac, &NoDir, 0, &[]).title, None);
    let d = std::env::temp_dir().join(format!("vmm-cdb-bigpe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    for (v, len, at, id, vk) in [
        (
            "5.2",
            113_041_880,
            112_434_176,
            "title:blender-5-2",
            VkFeatures::Blender,
        ),
        (
            "5.3",
            127_347_160,
            126_681_600,
            "title:blender-5-3",
            VkFeatures::Geometry,
        ),
    ] {
        let exe = d.join(format!("{v}/blender.exe"));
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        big_pe_with_version(
            &exe,
            len,
            at,
            &[("ProductName", "Blender"), ("FileVersion", v)],
        );
        let f = crate::facts::gather(&exe).unwrap();
        assert_eq!(f.machine.as_deref(), Some("x64"));
        assert_eq!(f.file_version.as_deref(), Some(v));
        assert_eq!(f.product.as_deref(), Some("Blender"));
        assert_eq!(f.sha256, None, "over HASH_MAX: no hash");
        let r = resolve(db, &f, &NoDir, 0, &[]);
        assert_eq!(r.title.as_deref(), Some(id));
        let sw: Vec<Switch> = r.switches.iter().map(|s| s.value.clone()).collect();
        assert_eq!(sw, [Switch::VkFeatures(vk)]);
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn resolution_uses_the_exe_index() {
    let many: Vec<Value> = (0..5000)
        .map(|i| {
            title(
                &format!("title:t{i}"),
                json!({"exe": [format!("t{i}.exe")]}),
                json!({"d3d9": "wine"}),
            )
        })
        .collect();
    let db = db_with(Value::Array(many));
    assert_eq!(db.profiles.len(), 5000);
    assert_eq!(db.title_candidates("t4999.exe").count(), 1);
    let t = std::time::Instant::now();
    for _ in 0..1000 {
        let r = resolve(&db, &facts("t4999.exe"), &NoDir, 0, &[]);
        assert!(r.title.is_some());
    }
    // 1000 resolutions well under a second even in a debug build
    assert!(
        t.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        t.elapsed()
    );
}

#[test]
fn qualifier_keys_alone_never_identify_a_title() {
    let g = json!({"d3d11": "vmmate"});
    let db = db_with(json!([
        title("title:a", json!({"version": ">=0"}), g.clone()),
        title("title:b", json!({"company": "x"}), g.clone()),
        title("title:c", json!({"dir_has": ["data"]}), g.clone()),
        title(
            "title:d",
            json!({"exe": ["d.exe"], "dir_has": ["data"]}),
            g.clone()
        ),
        title("title:d", json!({"exe": ["e.exe"]}), g),
    ]));
    let kept: Vec<&str> = db.profiles.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(kept, ["title:d"]);
    assert_eq!(db.skipped_profiles.len(), 4, "three keyless, one duplicate");
    assert!(!dll_allowed("msvcrt") && !dll_allowed("msvcp_win") && dll_allowed("msvcp140"));
    let mut s = Settings::default();
    assert!(s.check().is_ok());
    s.args = Some(vec!["bad\nline".into()]);
    assert!(s.check().is_err());
}

#[test]
fn review_round_two_rules() {
    // "=1.2" is the 1.2 series
    let r = Range::parse("=1.2").unwrap();
    assert!(r.contains(&[1, 2]) && r.contains(&[1, 2, 3]) && r.contains(&[1, 2, 0, 5]));
    assert!(!r.contains(&[1, 3]) && !r.contains(&[1]));
    // launcher/subprocess/exec flag families never pass
    use crate::profile::arg_ok;
    for bad in [
        "--gpu-launcher=x",
        "--renderer-cmd-prefix=x",
        "--browser-subprocess-path=x",
        "+exec",
        "-ExecCmds=quit",
        "--remote-debugging-port=9222",
    ] {
        assert!(!arg_ok(bad), "{bad}");
    }
    assert!(arg_ok("-dx11") && arg_ok("-windowed"));
    assert!(arg_ok("-nolauncher") && arg_ok("-skiplauncher") && !arg_ok("--no-sandbox"));
    // a person's own record keeps its tokens (only printable and bounded)
    let own = Settings {
        args: Some(vec!["-ExecCmds=stat fps".into()]),
        ..Settings::default()
    };
    assert!(own.check().is_ok());
    // a generic exe with only weak facts identifies nothing; with product it does
    let g = json!({"d3d11": "vmmate"});
    let db = db_with(json!([
        title(
            "title:w",
            json!({"exe": ["game.exe"], "company": "x", "dir_has": ["data"]}),
            g.clone()
        ),
        title(
            "title:s",
            json!({"exe": ["game.exe"], "product": "Some Game"}),
            g
        ),
    ]));
    let kept: Vec<&str> = db.profiles.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(kept, ["title:s"]);
    // a downloaded DB's args are dropped
    let ps = json!([{"id": "title:a", "match": {"exe": ["a.exe"]},
        "args": {"append": ["-dx11"]}, "why": "w", "evidence": "e"}]);
    assert!(db_with(ps.clone()).profiles[0].args.is_some());
    assert!(update_with(ps, 0).profiles[0].args.is_none());
    // local layers: runtime ids are slugs
    let s = Settings {
        runtimes: vec!["../x".into()],
        ..Settings::default()
    };
    assert!(s.check().is_err());
}

/// The install screen's "Set up automatically for this title" (§3.9): a title profile by its
/// DB entry; engine profiles and other entries do not count.
#[test]
fn profile_for_entry_finds_the_title_profile() {
    let db = db_with(json!([
        {"id": "title:a", "entry": "app-a", "match": {"exe": ["a.exe"]}, "runtimes": ["vcredist-x64"], "why": "w", "evidence": "e"},
        {"id": "engine:unity", "entry": "app-b", "match": {"engine_family": "unity"}, "why": "w", "evidence": "e"},
    ]));
    let p = db.profile_for_entry("app-a").expect("title:a");
    assert_eq!(p.runtimes, vec!["vcredist-x64".to_string()]);
    assert!(db.profile_for_entry("app-b").is_none());
    assert!(db.profile_for_entry("nope").is_none());
}

/// main's apps/compat/d3d.json and upscale.json keys as profile fields: the
/// legacy fold in scripts/build-compatdb.py writes them, the resolver carries them with their
/// layer, and a scale outside 50-99 or an unknown mode skips the profile.
#[test]
fn upscale_and_present_filter_are_profile_fields() {
    use crate::profile::{PresentFilter, Upscale};
    let db = db_with(json!([
        {"id": "title:old", "match": {"exe": ["old.exe"]},
         "graphics": {"d3d11": "wine", "d3d9": "wine", "d3d12": "none", "upscale": "temporal", "upscale_scale": 59},
         "why": "w", "evidence": "apps/compat/d3d.json"},
        title("title:pixel", json!({"exe": ["pixel.exe"]}), json!({"present_filter": "nearest"})),
        title("title:big", json!({"exe": ["big.exe"]}), json!({"upscale": "spatial", "upscale_scale": 120})),
        title("title:dlss", json!({"exe": ["dlss.exe"]}), json!({"upscale": "dlss"})),
        title("title:lanczos", json!({"exe": ["l.exe"]}), json!({"present_filter": "lanczos"})),
    ]));
    assert_eq!(db.skipped_profiles.len(), 3, "{:?}", db.skipped_profiles);
    let r = resolve(&db, &facts("old.exe"), &NoDir, 0, &[]);
    assert_eq!(r.d3d11.as_ref().map(|f| f.value), Some(Renderer::Wine));
    assert_eq!(r.d3d9.as_ref().map(|f| f.value), Some(Renderer::Wine));
    let up = r.upscale.as_ref().unwrap();
    assert_eq!(
        (up.value, up.from.as_str()),
        (Upscale::Temporal, "title:old")
    );
    assert_eq!(r.upscale_scale.as_ref().map(|f| f.value), Some(59));
    assert!(r.present_filter.is_none());
    let r = resolve(&db, &facts("pixel.exe"), &NoDir, 0, &[]);
    assert_eq!(
        r.present_filter.as_ref().map(|f| f.value),
        Some(PresentFilter::Nearest)
    );
    assert!(r.upscale.is_none() && r.sets_anything());
    // a person's override turns it off above the title's profile; a bad scale is refused there too
    let off = Settings {
        upscale: Some(Upscale::Off),
        ..Settings::default()
    };
    let r = resolve(&db, &facts("old.exe"), &NoDir, 0, &[("override", &off)]);
    let up = r.upscale.unwrap();
    assert_eq!((up.value, up.from.as_str()), (Upscale::Off, "override"));
    let bad = Settings {
        upscale_scale: Some(100),
        ..Settings::default()
    };
    assert!(bad.check().is_err());
    let s: Settings = serde_json::from_value(
        json!({"upscale": "spatial", "upscale_scale": 50, "present_filter": "bicubic"}),
    )
    .unwrap();
    assert!(s.check().is_ok());
    assert_eq!(Upscale::Spatial.text(), "spatial");
    assert_eq!(PresentFilter::Bicubic.text(), "bicubic");
}

/// `graphics.perfmode` (off|spatial|temporal|interp, docs/designs/perfmode.md): resolved with
/// its layer, a person's override wins, an unknown word skips the profile.
#[test]
fn perfmode_is_a_profile_field() {
    use crate::profile::PerfMode;
    let db = db_with(json!([
        title(
            "title:perf",
            json!({"exe": ["perf.exe"]}),
            json!({"perfmode": "interp", "upscale_scale": 59})
        ),
        title(
            "title:null",
            json!({"exe": ["null.exe"]}),
            json!({"perfmode": null})
        ),
        title(
            "title:bad",
            json!({"exe": ["bad.exe"]}),
            json!({"perfmode": "dlss"})
        ),
    ]));
    assert_eq!(db.skipped_profiles.len(), 1, "{:?}", db.skipped_profiles);
    let r = resolve(&db, &facts("perf.exe"), &NoDir, 0, &[]);
    let p = r.perfmode.as_ref().unwrap();
    assert_eq!((p.value, p.from.as_str()), (PerfMode::Interp, "title:perf"));
    assert!(r.sets_anything());
    let r = resolve(&db, &facts("null.exe"), &NoDir, 0, &[]);
    assert!(r.perfmode.is_none());
    let off = Settings {
        perfmode: Some(PerfMode::Off),
        ..Settings::default()
    };
    let r = resolve(&db, &facts("perf.exe"), &NoDir, 0, &[("override", &off)]);
    let p = r.perfmode.unwrap();
    assert_eq!((p.value, p.from.as_str()), (PerfMode::Off, "override"));
    let s: Settings = serde_json::from_value(json!({"perfmode": "temporal"})).unwrap();
    assert!(s.check().is_ok());
    assert!(serde_json::from_value::<Settings>(json!({"perfmode": "fsr"})).is_err());
    for (m, t) in [
        (PerfMode::Off, "off"),
        (PerfMode::Spatial, "spatial"),
        (PerfMode::Temporal, "temporal"),
        (PerfMode::Interp, "interp"),
    ] {
        assert_eq!(m.text(), t);
    }
}

/// `graphics.d3d_a8: "r8"` (A8_UNORM stored as R8 for one title, the controller sets
/// VMMATE_D3D_A8_R8=1 for it): resolved with its layer; an unknown value skips the profile. A
/// controller older than the key sees an unknown graphics field: it skips that whole profile
/// and loads the rest of the DB (shown with a field this build does not know either).
#[test]
fn d3d_a8_is_a_profile_field_and_older_builds_skip_only_its_profile() {
    use crate::profile::D3dA8;
    let db = db_with(json!([
        title(
            "title:ffx",
            json!({"exe": ["ffx.exe"]}),
            json!({"d3d_a8": "r8", "d3d11": "vmmate"})
        ),
        title(
            "title:bad",
            json!({"exe": ["bad.exe"]}),
            json!({"d3d_a8": "a8"})
        ),
        title(
            "title:newer",
            json!({"exe": ["newer.exe"]}),
            json!({"d3d_a9": "r8", "d3d11": "wine"})
        ),
        title(
            "title:plain",
            json!({"exe": ["plain.exe"]}),
            json!({"d3d9": "wine"})
        ),
    ]));
    let skipped: Vec<&str> = db.skipped_profiles.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        skipped,
        ["title:bad", "title:newer"],
        "{:?}",
        db.skipped_profiles
    );
    let r = resolve(&db, &facts("ffx.exe"), &NoDir, 0, &[]);
    let a8 = r.d3d_a8.as_ref().unwrap();
    assert_eq!((a8.value, a8.from.as_str()), (D3dA8::R8, "title:ffx"));
    assert!(r.sets_anything());
    assert!(
        resolve(&db, &facts("plain.exe"), &NoDir, 0, &[])
            .d3d_a8
            .is_none()
    );
    assert!(
        resolve(&db, &facts("newer.exe"), &NoDir, 0, &[])
            .d3d11
            .is_none()
    );
    // a person's override may set it too, and it round-trips as the DB's word
    let s: Settings = serde_json::from_value(json!({"d3d_a8": "r8"})).unwrap();
    assert!(s.check().is_ok());
    let r = resolve(&db, &facts("plain.exe"), &NoDir, 0, &[("override", &s)]);
    assert_eq!(
        r.d3d_a8.map(|f| (f.value, f.from)),
        Some((D3dA8::R8, "override".into()))
    );
    assert_eq!(serde_json::to_value(&s).unwrap(), json!({"d3d_a8": "r8"}));
    assert_eq!(D3dA8::R8.text(), "r8");
}

fn update_with(profiles: Value, app_build: u64) -> Db {
    let f = json!({"format": 2, "version": 1, "entries": [], "profiles": profiles});
    Db::parse_update(serde_json::to_vec(&f).unwrap().as_slice(), app_build).unwrap()
}

#[test]
fn an_update_profile_for_a_newer_app_build_is_skipped_and_named() {
    let ps = json!([
        {"id": "title:new", "match": {"exe": ["new.exe"]}, "graphics": {"d3d_a8": "r8"},
         "min_app_build": 202612011200u64, "keys": ["graphics.d3d_a8"], "why": "w", "evidence": "e"},
        {"id": "title:same", "match": {"exe": ["same.exe"]}, "graphics": {"d3d11": "wine"},
         "min_app_build": 202611211200u64, "why": "w", "evidence": "e"},
        {"id": "title:old", "match": {"exe": ["old.exe"]}, "why": "w", "evidence": "e"},
    ]);
    // the app of 21 Nov: above it skipped with its build and keys, at or below it applies
    let db = update_with(ps.clone(), 202611211200);
    let kept: Vec<&str> = db.profiles.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(kept, ["title:same", "title:old"]);
    assert_eq!(db.skipped_profiles.len(), 1);
    let s = &db.skipped_profiles[0];
    assert_eq!(s.id, "title:new");
    assert_eq!(s.needs_app_build, Some(202612011200));
    assert_eq!(
        s.reason,
        "needs app build 202612011200 (keys: graphics.d3d_a8)"
    );
    assert_eq!(db.title_candidates("new.exe").count(), 0);
    // the next build applies all three
    let db = update_with(ps.clone(), 202612011200);
    assert_eq!(db.profiles.len(), 3);
    assert!(db.skipped_profiles.is_empty(), "{:?}", db.skipped_profiles);
    assert_eq!(
        db.profile("title:new").unwrap().min_app_build,
        Some(202612011200)
    );
    // a development build (app build 0) applies every profile
    assert_eq!(update_with(ps, 0).profiles.len(), 3);
}

#[test]
fn a_gated_profile_with_unknown_keys_is_skipped_not_unreadable() {
    let ps = json!([
        {"id": "title:future", "match": {"exe": ["f.exe"]}, "graphics": {"d3d_zz": "on"},
         "dll_v2": [{"x": 1}], "min_app_build": 203001010000u64, "why": "w", "evidence": "e"},
        {"id": "title:broken", "match": {"exe": ["b.exe"]}, "graphics": {"d3d_zz": "on"},
         "why": "w", "evidence": "e"},
        {"id": "title:bad-build", "match": {"exe": ["c.exe"]}, "min_app_build": "soon",
         "why": "w", "evidence": "e"},
    ]);
    let db = update_with(ps, 202611211200);
    assert!(db.profiles.is_empty());
    let gated: Vec<&str> = db
        .skipped_profiles
        .iter()
        .filter(|s| s.needs_app_build.is_some())
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(gated, ["title:future"]);
    assert_eq!(
        db.skipped_profiles[0].reason,
        "needs app build 203001010000"
    );
    // without a gate the unknown key is what it always was: unreadable
    let unreadable: Vec<&str> = db
        .skipped_profiles
        .iter()
        .filter(|s| s.needs_app_build.is_none())
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(unreadable, ["title:broken", "title:bad-build"]);
}

#[test]
fn the_built_in_profile_answers_for_a_gated_one_and_the_built_in_db_is_never_gated() {
    let built_in = Db::bundled()
        .profile("title:steam-client")
        .expect("the shipped DB has the Steam client profile")
        .clone();
    let ps = json!([
        {"id": "title:steam-client", "match": {"exe": ["steam.exe"]}, "launcher": false,
         "graphics": {"d3d_a8": "r8"}, "min_app_build": 203001010000u64, "why": "w", "evidence": "e"},
        {"id": "title:other", "match": {"exe": ["other.exe"]},
         "args": {"append": ["-dx11"]}, "why": "w", "evidence": "e"},
    ]);
    let db = update_with(ps.clone(), 202611211200);
    assert_eq!(db.profile("title:steam-client"), Some(&built_in));
    assert_eq!(db.title_candidates("steam.exe").count(), 1);
    assert!(
        db.skipped_profiles[0]
            .reason
            .ends_with("; the built-in profile answers")
    );
    // an update's own profiles lose their args
    assert!(db.profile("title:other").unwrap().args.is_none());
    // the built-in parse (and so the DB compiled into the app) applies every profile
    let f = json!({"format": 2, "version": 1, "entries": [], "profiles": ps});
    let db = Db::parse(serde_json::to_vec(&f).unwrap().as_slice()).unwrap();
    assert_eq!(db.profiles.len(), 2);
    assert!(db.skipped_profiles.is_empty(), "{:?}", db.skipped_profiles);
    assert!(db.profile("title:other").unwrap().args.is_some());
}

#[test]
fn a_built_in_profile_that_inherits_never_answers_for_a_gated_one() {
    let built_in = [
        serde_json::from_value::<crate::profile::Profile>(json!({"id": "title:base",
            "match": {"exe": ["base.exe"]}, "why": "w", "evidence": "e"}))
        .unwrap(),
        serde_json::from_value::<crate::profile::Profile>(json!({"id": "title:kid",
            "inherits": "title:base", "match": {"exe": ["kid.exe"]}, "why": "w", "evidence": "e"}))
        .unwrap(),
    ];
    let gated = |id: &str, exe: &str| {
        json!({"id": id, "match": {"exe": [exe]},
        "min_app_build": 203001010000u64, "why": "w", "evidence": "e"})
    };
    let update = crate::profile::Update {
        app_build: 202611211200,
        built_in: &built_in,
    };
    let (kept, skipped) = crate::profile::parse_all(
        vec![
            gated("title:base", "base.exe"),
            gated("title:kid", "kid.exe"),
        ],
        Some(&update),
    );
    let kept: Vec<&str> = kept.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(kept, ["title:base"]);
    assert_eq!(skipped.len(), 2);
    assert_eq!(skipped[1].id, "title:kid");
    assert_eq!(skipped[1].reason, "needs app build 203001010000");
}

/// SR-RT: a program no profile names resolves from its folder alone unless a
/// profile without an exe name matches on the file.
#[test]
fn without_file_facts_resolve_store_profiles_and_needs_file_says_when_not_enough() {
    let d = std::env::temp_dir().join(format!("vmm-cdb-nofile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("game.exe"), [0u8; 64]).unwrap();
    std::fs::write(d.join("steam_appid.txt"), b"4242\n").unwrap();
    let f = crate::facts::without_file(&d.join("game.exe")).unwrap();
    assert_eq!((f.exe.as_str(), f.steam_appid), ("game.exe", Some(4242)));
    assert!(f.sha256.is_none() && f.product.is_none() && f.proxies.is_empty());
    assert!(crate::facts::without_file(&d.join("missing.exe")).is_none());
    assert!(crate::facts::without_file(&d).is_none());
    // as the controller's test DBs write them (no why/evidence): still parsed
    let store = db_with(
        json!([{"id": "title:s", "match": {"steam_appid": [4242]}, "graphics": {"d3d9": "wine"}}]),
    );
    assert!(
        store.skipped_profiles.is_empty(),
        "{:?}",
        store.skipped_profiles
    );
    assert!(!store.title_needs_file());
    let r = resolve(&store, &f, &NoDir, 0, &[]);
    assert!(r.d3d9.is_some());
    for m in [
        json!({"product": "P"}),
        json!({"product": "P", "company": "C"}),
        json!({"product": "P", "version": ">=1.0"}),
        json!({"sha256": ["ab".repeat(32)]}),
    ] {
        let db = db_with(json!([{"id": "title:f", "match": m, "graphics": {"d3d9": "wine"}}]));
        assert!(db.title_needs_file(), "{m}");
    }
    // a file matcher next to an exe name is found through the name instead
    let named = db_with(json!([title(
        "title:n",
        json!({"exe": ["n.exe"], "product": "P"}),
        json!({"d3d9": "wine"})
    )]));
    assert!(!named.title_needs_file());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn desktop_scale_switches_parse_and_print_back() {
    use crate::profile::{DesktopScale, Switch};
    for (t, d) in [
        ("desktop_scale:point", DesktopScale::Point),
        ("desktop_scale:pixel", DesktopScale::Pixel),
    ] {
        let s = Switch::parse(t).unwrap();
        assert_eq!(s, Switch::DesktopScale(d));
        assert_eq!(s.kind(), "desktop_scale");
        assert_eq!(s.text(), t);
    }
    assert_eq!(Switch::parse("desktop_scale"), None);
    assert_eq!(Switch::parse("desktop_scale:2"), None);
}

#[test]
fn screen_dpi_switches_parse_and_print_back() {
    use crate::profile::{ScreenDpi, Switch};
    for (t, d) in [
        ("screen_dpi:pixels", ScreenDpi::Pixels),
        ("screen_dpi:scaled", ScreenDpi::Scaled),
    ] {
        let s = Switch::parse(t).unwrap();
        assert_eq!(s, Switch::ScreenDpi(d));
        assert_eq!(s.kind(), "screen_dpi");
        assert_eq!(s.text(), t);
    }
    assert_eq!(Switch::parse("screen_dpi"), None);
    assert_eq!(Switch::parse("screen_dpi:96"), None);
}

#[test]
fn vk_layer_off_switch_parses_and_prints_back() {
    use crate::profile::Switch;
    let s = Switch::parse("vk_layer:off").unwrap();
    assert_eq!(s, Switch::VkLayerOff);
    assert_eq!(s.kind(), "vk_layer");
    assert_eq!(s.text(), "vk_layer:off");
    for bad in ["vk_layer", "vk_layer:on", "vk_layer:0", "vk_layer:1"] {
        assert_eq!(Switch::parse(bad), None, "{bad}");
    }
}

#[test]
fn dwm_off_switch_parses_and_prints_back() {
    use crate::profile::Switch;
    let s = Switch::parse("dwm:off").unwrap();
    assert_eq!(s, Switch::DwmOff);
    assert_eq!(s.kind(), "dwm");
    assert_eq!(s.text(), "dwm:off");
    for bad in ["dwm", "dwm:on", "dwm:0"] {
        assert_eq!(Switch::parse(bad), None, "{bad}");
    }
}

#[test]
fn placement_work_switch_parses_and_prints_back() {
    use crate::profile::Switch;
    let s = Switch::parse("placement:work").unwrap();
    assert_eq!(s, Switch::PlacementWork);
    assert_eq!(s.kind(), "placement");
    assert_eq!(s.text(), "placement:work");
    for bad in ["placement", "placement:screen", "placement:1"] {
        assert_eq!(Switch::parse(bad), None, "{bad}");
    }
}

/// VLC compares its window's placement with its rectangle; no other program gets the switch.
#[test]
fn vlc_gets_its_placement_relative_to_the_work_area() {
    use crate::profile::Switch;
    let on = |exe: &str| {
        resolve(Db::bundled(), &facts(exe), &NoDir, 0, &[])
            .switches
            .iter()
            .any(|s| s.value == Switch::PlacementWork)
    };
    assert!(on("vlc.exe"));
    for exe in ["notepad.exe", "mpc-hc64.exe", "imageglass.exe"] {
        assert!(!on(exe), "{exe}");
    }
}

/// Pinta's own transparent shadow survives only a screen at its point size (Wine's enlarging of
/// a DPI-unaware window clears the alpha channel); other programs keep the pixel size.
#[test]
fn pinta_gets_the_point_size_desktop() {
    use crate::profile::{DesktopScale, Switch};
    let point = |exe: &str, product: &str| {
        let f = ExeFacts {
            product: Some(product.to_owned()),
            ..facts(exe)
        };
        resolve(Db::bundled(), &f, &NoDir, 0, &[])
            .switches
            .iter()
            .any(|s| s.value == Switch::DesktopScale(DesktopScale::Point))
    };
    assert!(point("pinta.exe", "Pinta"));
    for (exe, product) in [
        ("pinta.exe", "Other"),
        ("bleachbit.exe", "BleachBit"),
        ("notepad.exe", ""),
    ] {
        assert!(!point(exe, product), "{exe}");
    }
}

/// Paint.NET and SumatraPDF draw their own title bar only with composition off; no other program
/// is told so.
#[test]
fn programs_with_a_glass_title_bar_get_composition_off() {
    use crate::profile::Switch;
    let off_for = |exe: &str, product: Option<&str>| {
        let f = ExeFacts {
            product: product.map(str::to_owned),
            ..facts(exe)
        };
        resolve(Db::bundled(), &f, &NoDir, 0, &[])
            .switches
            .iter()
            .any(|s| s.value == Switch::DwmOff)
    };
    let off = |exe: &str| off_for(exe, None);
    assert!(off("paintdotnet.exe"));
    // the portable SumatraPDF carries its version in its file name
    for exe in ["sumatrapdf.exe", "sumatrapdf-3.6.1-64.exe"] {
        assert!(off_for(exe, Some("SumatraPDF")), "{exe}");
    }
    for exe in ["notepad.exe", "pinta.exe", "bleachbit.exe", "blender.exe"] {
        assert!(!off(exe), "{exe}");
    }
}
