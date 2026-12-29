use super::*;
use std::collections::HashSet;

fn env_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |k| {
        pairs
            .iter()
            .find(|&&(pk, _)| pk == k)
            .map(|&(_, v)| v.to_string())
    }
}

#[test]
fn default_on_exact_zero_disables() {
    let sw = Switch {
        suffix: "TEST_ON",
        default: Default::On,
        c_reader: false,
    };
    assert!(sw.on_in(env_from(&[])));
    assert!(sw.on_in(env_from(&[("VMMATE_TEST_ON", "1")])));
    assert!(sw.on_in(env_from(&[("VMMATE_TEST_ON", "")])));
    assert!(sw.on_in(env_from(&[("VMMATE_TEST_ON", " 0")])));
    assert!(!sw.on_in(env_from(&[("VMMATE_TEST_ON", "0")])));
}

#[test]
fn default_off_exact_one_enables() {
    let sw = Switch {
        suffix: "TEST_OFF",
        default: Default::Off,
        c_reader: false,
    };
    assert!(!sw.on_in(env_from(&[])));
    assert!(!sw.on_in(env_from(&[("VMMATE_TEST_OFF", "0")])));
    assert!(!sw.on_in(env_from(&[("VMMATE_TEST_OFF", "2")])));
    assert!(!sw.on_in(env_from(&[("VMMATE_TEST_OFF", " 1")])));
    assert!(sw.on_in(env_from(&[("VMMATE_TEST_OFF", "1")])));
}

#[test]
fn value_in_reads_raw_value() {
    let sw = Switch {
        suffix: "VAL",
        default: Default::Value,
        c_reader: false,
    };
    assert_eq!(sw.value_in(env_from(&[])), None);
    assert_eq!(
        sw.value_in(env_from(&[("VMMATE_VAL", "v")])),
        Some(String::from("v"))
    );
    assert_eq!(
        sw.value_in(env_from(&[("VMMATE_VAL", "")])),
        Some(String::new())
    );
}

#[test]
fn value_kill_in_matches_value_in() {
    let sw = Switch {
        suffix: "VK",
        default: Default::Value,
        c_reader: false,
    };
    assert_eq!(sw.value_kill_in(env_from(&[])), None);
    for raw in ["0", "1", "1,64", "off", ""] {
        assert_eq!(
            sw.value_kill_in(env_from(&[("VMMATE_VK", raw)])),
            sw.value_in(env_from(&[("VMMATE_VK", raw)]))
        );
    }
}

#[test]
fn export_bool_in_formats_explicit_one_or_zero() {
    let on_sw = Switch {
        suffix: "EXP_ON",
        default: Default::On,
        c_reader: false,
    };
    assert_eq!(on_sw.export_bool_in(env_from(&[])), "1");
    assert_eq!(
        on_sw.export_bool_in(env_from(&[("VMMATE_EXP_ON", "0")])),
        "0"
    );

    let off_sw = Switch {
        suffix: "EXP_OFF",
        default: Default::Off,
        c_reader: false,
    };
    assert_eq!(off_sw.export_bool_in(env_from(&[])), "0");
    assert_eq!(
        off_sw.export_bool_in(env_from(&[("VMMATE_EXP_OFF", "1")])),
        "1"
    );
}

#[test]
fn name_includes_prefix() {
    assert_eq!(X86_FUNC.vmmate_name(), "VMMATE_X86_FUNC");
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "Default::Value")]
fn on_in_on_value_debug_asserts() {
    let _ = X86_FUNC.on_in(env_from(&[]));
}

#[test]
fn all_suffixes_are_unique_and_prefix_free() {
    let mut seen = HashSet::new();
    for sw in ALL {
        assert!(!sw.suffix.is_empty(), "empty suffix");
        assert!(
            !sw.suffix.starts_with("VMMATE_"),
            "suffix must not carry a prefix: {}",
            sw.suffix
        );
        assert!(
            sw.suffix
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
            "suffix must be uppercase ASCII/digits/underscores: {}",
            sw.suffix
        );
        assert!(seen.insert(sw.suffix), "duplicate suffix: {}", sw.suffix);
    }
}

#[test]
fn registered_switches_exact_zero_and_raw_value() {
    let (mut on_count, mut off_count, mut val_count) = (0usize, 0usize, 0usize);
    for &sw in ALL {
        let name = sw.vmmate_name();
        let a = name.as_str();
        assert!(!sw.c_reader, "{}", sw.suffix);
        match sw.default {
            Default::On => {
                on_count += 1;
                let cases: &[(&[(&str, &str)], bool)] = &[
                    (&[], true),
                    (&[(a, "1")], true),
                    (&[(a, " 0")], true),
                    (&[(a, "off")], true),
                    (&[(a, "0")], false),
                ];
                for &(pairs, want) in cases {
                    assert_eq!(sw.on_in(env_from(pairs)), want, "{} {pairs:?}", sw.suffix);
                }
            }
            Default::Off => {
                off_count += 1;
                let cases: &[(&[(&str, &str)], bool)] = &[
                    (&[], false),
                    (&[(a, "0")], false),
                    (&[(a, " 1")], false),
                    (&[(a, "on")], false),
                    (&[(a, "1")], true),
                ];
                for &(pairs, want) in cases {
                    assert_eq!(sw.on_in(env_from(pairs)), want, "{} {pairs:?}", sw.suffix);
                }
            }
            Default::Value => {
                val_count += 1;
                assert_eq!(sw.value_in(env_from(&[])), None, "{}", sw.suffix);
                assert_eq!(sw.value_kill_in(env_from(&[])), None, "{}", sw.suffix);
                for raw in ["0", "1", " off ", "32"] {
                    assert_eq!(sw.value_in(env_from(&[(a, raw)])).as_deref(), Some(raw));
                    assert_eq!(
                        sw.value_kill_in(env_from(&[(a, raw)])).as_deref(),
                        Some(raw)
                    );
                }
            }
        }
    }
    assert!(on_count > 0 && off_count > 0 && val_count > 0);
}
