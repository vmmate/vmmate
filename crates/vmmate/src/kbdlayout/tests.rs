use super::*;
use std::path::PathBuf;

const SYSTEM: &str = "WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n\n#arch=win64\n\n[System\\\\ControlSet001\\\\Control\\\\Print] 1793258858\n#time=1dd6776f985be3c\n\"a\"=\"b\"\n";
const USER: &str = "WINE REGISTRY Version 2\n;; All keys relative to \\\\User\\\\S-1-5-21-0-0-0-1000\n\n#arch=win64\n\n[Control Panel\\\\International] 1793258858\n#time=1dd6776f985be3c\n\"Locale\"=\"00000c0a\"\n\"sCountry\"=\"Spain\"\n\n[Keyboard Layout\\\\Preload] 1793258858\n#time=1dd6776f985be3c\n\"1\"=\"00000409\"\n";

fn key(id: &str) -> String {
    format!("[{LAYOUTS}\\\\{id}]")
}

#[test]
fn languages_are_sorted_and_hold_the_first_ones_asked_for() {
    assert!(LANGUAGES.is_sorted());
    // English (US, UK), Spanish (traditional, Spain, Mexico), French, German, a pair without a number
    for id in [0x409, 0x809, 0x40a, 0xc0a, 0x80a, 0x40c, 0x407, 0x1000] {
        assert!(LANGUAGES.contains(&id), "{id:#x}");
    }
}

#[test]
fn the_saved_language_names_the_key() {
    assert_eq!(language(USER), "00000C0A");
    assert_eq!(language(SYSTEM), US, "no value");
    assert_eq!(language(&USER.replace("00000c0a", "nonsense")), US);
    assert_eq!(
        language(&USER.replace("00000c0a", "0000fffe")),
        US,
        "not a language"
    );
    assert_eq!(
        language(&USER.replace("00000c0a", "00010407")),
        "00000407",
        "a sort order is no layout"
    );
}

#[test]
fn one_key_and_a_pointer_from_every_other_language() {
    let (s, written, before) = system_text(SYSTEM, Some("00000C0A"), 1);
    assert!(written && before.is_empty());
    assert_eq!(s.matches("Keyboard Layouts").count(), 1, "{s}");
    assert!(s.starts_with(SYSTEM) && s.contains(&key("00000C0A")) && s.contains(LAYOUT_FILE));
    let u = user_text(USER, Some("00000C0A"), &[], 1);
    assert!(u.starts_with(USER));
    assert_eq!(u.matches("=\"00000C0A\"").count(), LANGUAGES.len() - 1);
    assert!(u.contains("\"00000409\"=\"00000C0A\"") && !u.contains("\"00000C0A\"=\"00000C0A\""));
    // again: nothing to write, also after Wine sorted the values
    assert_eq!(system_text(&s, Some("00000C0A"), 2).0, s);
    assert_eq!(user_text(&u, Some("00000C0A"), &["00000C0A".into()], 2), u);
}

#[test]
fn a_new_language_moves_the_key_and_the_pointers() {
    let (s, ..) = system_text(SYSTEM, Some("00000C0A"), 1);
    let u = user_text(USER, Some("00000C0A"), &[], 1);
    let (s, written, before) = system_text(&s, Some("00000407"), 2);
    assert!(written);
    assert_eq!(before, ["00000C0A"]);
    assert_eq!(s.matches("Keyboard Layouts").count(), 1, "{s}");
    assert!(s.contains(&key("00000407")));
    let u = user_text(&u, Some("00000407"), &before, 2);
    assert_eq!(u.matches("Substitutes]").count(), 1);
    assert_eq!(u.matches("=\"00000407\"").count(), LANGUAGES.len() - 1);
    assert!(!u.contains("=\"00000C0A\""));
}

#[test]
fn off_gives_both_texts_back() {
    let (s, ..) = system_text(SYSTEM, Some(US), 1);
    let u = user_text(USER, Some(US), &[], 1);
    let (s, written, before) = system_text(&s, None, 2);
    assert!(!written);
    assert_eq!(s, SYSTEM);
    assert_eq!(user_text(&u, None, &before, 2), USER);
}

#[test]
fn what_somebody_else_set_stays() {
    // a program's own layout file for the language: ours is not written
    let theirs = format!(
        "{SYSTEM}\n{} 5\n#time=1\n\"Layout File\"=\"kbdsp.dll\"\n",
        key("00000c0a")
    );
    let (s, written, _) = system_text(&theirs, Some("00000C0A"), 1);
    assert!(!written);
    assert_eq!(s, theirs);
    // a substitution of the person's stays, before and after ours come and go
    let own = format!("{USER}\n[{SUBSTITUTES}] 5\n#time=1\n\"00000407\"=\"00010407\"\n");
    let u = user_text(&own, Some(US), &[], 1);
    assert!(u.contains("\"00000407\"=\"00010407\"") && !u.contains("\"00000407\"=\"00000409\""));
    assert_eq!(u.matches("Substitutes]").count(), 1);
    let back = user_text(&u, None, &[US.into()], 2);
    assert!(back.contains("\"00000407\"=\"00010407\"") && !back.contains("=\"00000409\"\n\"0000"));
}

fn cp(f: &Path, t: &Path) -> std::io::Result<u64> {
    std::fs::copy(f, t)
}

fn setup(name: &str) -> (PathBuf, PathBuf, Sources) {
    let root = std::env::temp_dir().join(format!("vmm-kbdlayout-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let env = root.join("env");
    std::fs::create_dir_all(&env).unwrap();
    for (sub, src) in [("system32", "a64"), ("syswow64", "x86")] {
        std::fs::create_dir_all(env.join("drive_c/windows").join(sub)).unwrap();
        std::fs::create_dir_all(root.join(src)).unwrap();
        for s in crate::comcompat::siblings(KBDUS.name, sub) {
            std::fs::write(root.join(src).join(&s), &s).unwrap();
        }
    }
    std::fs::write(env.join("system.reg"), SYSTEM).unwrap();
    std::fs::write(env.join("user.reg"), USER).unwrap();
    let src = Sources {
        a64: Some(root.join("a64")),
        x86: Some(root.join("x86")),
    };
    (root, env, src)
}

#[test]
fn installed_registered_and_taken_out_again() {
    let (root, env, src) = setup("onoff");
    let read = |f: &str| std::fs::read_to_string(env.join(f)).unwrap();
    let v = install_as(&env, "win64", true, &src, true, &cp).unwrap();
    assert_eq!(
        (&v["enabled"], &v["layout"]),
        (&json!(true), &json!("00000C0A")),
        "{v}"
    );
    for sub in ["system32", "syswow64"] {
        assert!(
            env.join("drive_c/windows")
                .join(sub)
                .join("vmmate_kbdus.dll")
                .is_file()
        );
    }
    assert!(read("system.reg").contains(LAYOUT_FILE));
    let v = install_as(&env, "win64", true, &src, false, &cp).unwrap();
    assert_eq!(v["enabled"], json!(false));
    assert!(
        !env.join("drive_c/windows/system32/vmmate_kbdus.dll")
            .exists()
    );
    assert_eq!(
        (read("system.reg").as_str(), read("user.reg").as_str()),
        (SYSTEM, USER)
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn no_entry_without_the_file() {
    let (root, env, mut src) = setup("nofile");
    src.a64 = None;
    let v = install_as(&env, "win64", true, &src, true, &cp).unwrap();
    assert_eq!(v["layout"], Value::Null, "{v}");
    assert_eq!(
        std::fs::read_to_string(env.join("system.reg")).unwrap(),
        SYSTEM
    );
    let _ = std::fs::remove_dir_all(&root);
}
