use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use vmmate_update::crypto::PublicKey;

use crate::format::{Key, KeyError, Versions, clean, date_text, read};
use crate::store::{
    EARLIEST_START, EnterError, KEY_FILE, Licence, SavedKey, State, TRIAL_DAYS, TRIAL_FILE,
    begin_trial, claim_notice, current, enter, release_notice,
};

const VECTORS: &str = include_str!("../tests/key-vectors.json");

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_home(tag: &str) -> PathBuf {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("vmmate-key-{tag}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn parse_vectors() -> serde_json::Value {
    serde_json::from_str(VECTORS).expect("valid key-vectors.json")
}

fn trusted_from_vectors(v: &serde_json::Value) -> Vec<PublicKey> {
    let t = v["trusted"].as_object().unwrap();
    let everyday = PublicKey::from_hex(t["everyday"].as_str().unwrap()).unwrap();
    let reserve = PublicKey::from_hex(t["reserve"].as_str().unwrap()).unwrap();
    vec![everyday, reserve]
}

#[cfg(target_os = "macos")]
fn iso_date(day: u16) -> String {
    let (y, m, d) = crate::format::civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(target_os = "macos")]
fn check_good(v: &serde_json::Value, keys: &[PublicKey]) {
    for entry in v["good"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        let text = entry["key"].as_str().unwrap();
        let want = &entry["want"];
        let key = read(text, keys).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(key.order_text(), want["order"].as_str().unwrap(), "{name}");
        assert_eq!(
            iso_date(key.bought),
            want["bought"].as_str().unwrap(),
            "{name}"
        );
        match want["kind"].as_str().unwrap() {
            "dated" => {
                let Versions::Until(until) = key.versions else {
                    panic!("{name}: expected dated key");
                };
                assert_eq!(iso_date(until), want["until"].as_str().unwrap(), "{name}");
            }
            "lifetime" => {
                assert_eq!(key.versions, Versions::Lifetime, "{name}");
                assert!(want["until"].is_null(), "{name}");
            }
            other => panic!("{name}: unexpected kind {other}"),
        }
    }
}

/// Keys made by the licence service's own code.
#[cfg(target_os = "macos")]
#[test]
fn service_keys_read() {
    let v: serde_json::Value =
        serde_json::from_str(include_str!("../tests/service-keys.json")).unwrap();
    let keys = [PublicKey::from_hex(v["trusted"]["everyday"].as_str().unwrap()).unwrap()];
    assert_eq!(v["good"].as_array().unwrap().len(), 4);
    check_good(&v, &keys);
}

#[cfg(target_os = "macos")]
#[test]
fn key_vectors_good_and_bad() {
    let v = parse_vectors();
    let keys = trusted_from_vectors(&v);

    assert_eq!(v["good"].as_array().unwrap().len(), 12);
    check_good(&v, &keys);

    let bad = v["bad"].as_array().unwrap();
    assert_eq!(bad.len(), 19);
    for entry in bad {
        let name = entry["name"].as_str().unwrap();
        let text = entry["key"].as_str().unwrap();
        let want = match entry["error"].as_str().unwrap() {
            "incomplete" => KeyError::Incomplete,
            "not_genuine" => KeyError::NotGenuine,
            "newer_version" => KeyError::NewerVersion,
            other => panic!("{name}: unexpected error {other}"),
        };
        assert_eq!(read(text, &keys), Err(want), "{name}");
    }
}

#[test]
fn clean_on_vectors_and_odd_input() {
    let v = parse_vectors();
    let base = clean(v["good"][0]["key"].as_str().unwrap()).unwrap();
    assert_eq!(base.len(), 128);

    for entry in v["good"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        let cleaned = clean(entry["key"].as_str().unwrap()).unwrap_or_else(|| panic!("{name}"));
        assert_eq!(cleaned.len(), 128, "{name}");
    }
    for entry in v["bad"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        let got = clean(entry["key"].as_str().unwrap());
        if entry["error"].as_str().unwrap() == "incomplete" {
            assert!(got.is_none(), "{name}");
        } else {
            assert!(got.is_some(), "{name}");
        }
    }

    let dropped = concat!(
        " \t\r\n\u{00A0}",
        "\u{0000}\u{0007}\u{001F}\u{007F}",
        "\u{002D}\u{00AD}\u{2010}\u{2011}\u{2012}\u{2013}\u{2014}\u{2015}\u{2212}\u{FE58}\u{FE63}\u{FF0D}",
        "\"'`\u{2018}\u{2019}\u{201A}\u{201B}\u{201C}\u{201D}\u{201E}\u{201F}\u{00AB}\u{00BB}\u{2039}\u{203A}",
        "<>",
        "\u{200B}\u{200C}\u{200D}\u{200E}\u{200F}\u{2028}\u{2029}\u{202A}\u{202E}\u{2060}\u{2064}\u{FEFF}",
    );
    let noisy = format!("{dropped}vmmate{dropped}{base}{dropped}");
    assert_eq!(clean(&noisy).as_deref(), Some(base.as_str()));

    let mapped_in = format!("VMMATE-{}", "OoIiLl".repeat(21) + "01");
    assert_eq!(
        clean(&mapped_in).as_deref(),
        Some(("001111".repeat(21) + "01").as_str())
    );

    let bare_vmmate = format!("VMMATE{}", "0".repeat(122));
    assert_eq!(clean(&bare_vmmate).as_deref(), Some(bare_vmmate.as_str()));

    let wrong_prefix = format!("XMMATE{base}");
    assert!(clean(&wrong_prefix).is_none());

    let padded_ok = format!("{}{base}", " ".repeat(4096 - 128));
    assert_eq!(padded_ok.len(), 4096);
    assert_eq!(clean(&padded_ok).as_deref(), Some(base.as_str()));

    let padded_too_long = format!("{}{base}", " ".repeat(4097 - 128));
    assert_eq!(padded_too_long.len(), 4097);
    assert!(clean(&padded_too_long).is_none());

    for bad in [
        format!("VMMATE-U{}", &base[1..]),
        format!("VMMATE-u{}", &base[1..]),
        format!("VMMATE-é{}", &base[1..]),
        format!("VMMATE-ß{}", &base[1..]),
        format!("VMMATE-İ{}", &base[1..]),
    ] {
        assert!(clean(&bad).is_none(), "{bad}");
    }
}

#[test]
fn date_text_known_days() {
    assert_eq!(date_text(0), "January 1, 1970");
    assert_eq!(date_text(20_891), "March 14, 2027");
    assert_eq!(date_text(21_243), "February 29, 2028");
    assert_eq!(date_text(65_535), "June 6, 2149");
}

#[test]
fn covers_boundary_day() {
    let dated = Key {
        order: [0; 10],
        bought: 20_891,
        versions: Versions::Until(21_257),
    };
    assert!(dated.covers(0));
    assert!(dated.covers(21_256));
    assert!(dated.covers(21_257));
    assert!(!dated.covers(21_258));
    assert!(!dated.covers(u16::MAX));

    let lifetime = Key {
        order: [0; 10],
        bought: 20_891,
        versions: Versions::Lifetime,
    };
    assert!(lifetime.covers(0));
    assert!(lifetime.covers(21_257));
    assert!(lifetime.covers(u16::MAX));
}

#[test]
fn state_boundaries_and_precedence() {
    let day = 86_400u64;
    let start = 1_800_000_000u64;

    let fresh = Licence {
        key: SavedKey::None,
        trial_started: None,
    };
    assert_eq!(fresh.state(start), State::NotStarted);
    assert!(fresh.state(start).allows_start());

    let trial = Licence {
        key: SavedKey::None,
        trial_started: Some(start),
    };
    assert_eq!(
        trial.state(start - 1),
        State::Trial {
            days_left: TRIAL_DAYS
        }
    );
    assert_eq!(
        trial.state(start),
        State::Trial {
            days_left: TRIAL_DAYS
        }
    );
    assert_eq!(
        trial.state(start + day - 1),
        State::Trial {
            days_left: TRIAL_DAYS
        }
    );
    assert_eq!(
        trial.state(start + day),
        State::Trial {
            days_left: TRIAL_DAYS - 1
        }
    );
    assert_eq!(trial.state(start + 13 * day), State::Trial { days_left: 1 });
    assert_eq!(
        trial.state(start + TRIAL_DAYS * day - 1),
        State::Trial { days_left: 1 }
    );
    assert!(trial.state(start + TRIAL_DAYS * day - 1).allows_start());
    assert_eq!(trial.state(start + TRIAL_DAYS * day), State::Ended);
    assert!(!trial.state(start + TRIAL_DAYS * day).allows_start());
    assert_eq!(trial.state(u64::MAX), State::Ended);

    let max_start = Licence {
        key: SavedKey::None,
        trial_started: Some(u64::MAX),
    };
    assert_eq!(max_start.state(u64::MAX), State::Ended);
    assert_eq!(
        max_start.state(0),
        State::Trial {
            days_left: TRIAL_DAYS
        }
    );

    let good = Key {
        order: [1; 10],
        bought: 20_891,
        versions: Versions::Lifetime,
    };
    let licensed = Licence {
        key: SavedKey::Good(good),
        trial_started: Some(start),
    };
    assert_eq!(
        licensed.state(start + TRIAL_DAYS * day),
        State::Licensed(good)
    );
    assert!(licensed.state(start + TRIAL_DAYS * day).allows_start());

    let unreadable = Licence {
        key: SavedKey::Unreadable,
        trial_started: Some(start),
    };
    assert_eq!(
        unreadable.state(start + TRIAL_DAYS * day),
        State::KeyUnreadable
    );
    assert!(unreadable.state(start + TRIAL_DAYS * day).allows_start());
}

#[test]
fn a_clock_in_the_past_never_uses_up_the_trial() {
    let home = tmp_home("clock");
    for wrong in [0, 1_000_000_000, EARLIEST_START - 1] {
        begin_trial(&home, wrong).unwrap();
        assert!(!home.join(TRIAL_FILE).exists(), "{wrong}");
        let saved = Licence {
            key: SavedKey::None,
            trial_started: Some(wrong),
        };
        assert_eq!(saved.state(1_800_000_000), State::NotStarted);
    }
    begin_trial(&home, EARLIEST_START).unwrap();
    let started = Licence::load(&home, &[]);
    assert_eq!(started.trial_started, Some(EARLIEST_START));
    assert!(matches!(started.state(EARLIEST_START), State::Trial { .. }));
    assert!(matches!(started.state(0), State::Trial { .. }));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn load_missing_damaged_and_linked_files() {
    let home = tmp_home("load");

    let empty = Licence::load(&home, &[]);
    assert_eq!(empty.key, SavedKey::None);
    assert_eq!(empty.trial_started, None);

    begin_trial(&home, 1_800_000_000).unwrap();
    let trial_mode = std::fs::metadata(home.join(TRIAL_FILE))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(trial_mode, 0o600);
    assert_eq!(Licence::load(&home, &[]).trial_started, Some(1_800_000_000));

    for bad_trial in [
        b"".as_slice(),
        b"abc\n".as_slice(),
        b"+123\n".as_slice(),
        b"-5\n".as_slice(),
        &[0xff, 0xfe],
        &[b'1'; 100],
    ] {
        std::fs::write(home.join(TRIAL_FILE), bad_trial).unwrap();
        assert_eq!(Licence::load(&home, &[]).trial_started, None);
    }

    let real_trial = home.join("real-trial.txt");
    std::fs::write(&real_trial, b"1700000000\n").unwrap();
    std::fs::remove_file(home.join(TRIAL_FILE)).unwrap();
    std::os::unix::fs::symlink(&real_trial, home.join(TRIAL_FILE)).unwrap();
    assert_eq!(Licence::load(&home, &[]).trial_started, None);

    for bad_key in [b"not a key".as_slice(), &[0xff, 0xfe], &[b'0'; 4097]] {
        std::fs::write(home.join(KEY_FILE), bad_key).unwrap();
        assert_eq!(Licence::load(&home, &[]).key, SavedKey::Unreadable);
    }

    let real_key = home.join("real-key.txt");
    std::fs::write(&real_key, b"anything").unwrap();
    std::fs::remove_file(home.join(KEY_FILE)).unwrap();
    std::os::unix::fs::symlink(&real_key, home.join(KEY_FILE)).unwrap();
    assert_eq!(Licence::load(&home, &[]).key, SavedKey::Unreadable);

    std::fs::remove_file(home.join(KEY_FILE)).unwrap();
    std::fs::create_dir(home.join(KEY_FILE)).unwrap();
    assert_eq!(Licence::load(&home, &[]).key, SavedKey::Unreadable);

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn enter_rejects_invalid_key_without_writing() {
    let home = tmp_home("bad-enter");
    let err = enter(&home, "VMMATE-short", &[]).unwrap_err();
    assert!(matches!(err, EnterError::Key(KeyError::Incomplete)));
    assert!(!home.join(KEY_FILE).exists());
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(target_os = "macos")]
#[test]
fn enter_keeps_better_key_and_writes_mode_0600() {
    let v = parse_vectors();
    let keys = trusted_from_vectors(&v);
    let good = v["good"].as_array().unwrap();
    let by_name = |wanted: &str| -> &str {
        good.iter()
            .find(|e| e["name"].as_str() == Some(wanted))
            .unwrap()["key"]
            .as_str()
            .unwrap()
    };

    let k_2027 = by_name("until equals purchase day");
    let k_2028 = by_name("12 months");
    let k_2028_alt = by_name("same order signed twice, other characters");
    let k_2029 = by_name("bought on 29 February");
    let k_life = by_name("lifetime");

    let home = tmp_home("enter");

    let first = enter(&home, k_2027, &keys).unwrap();
    assert_eq!(first.versions, Versions::Until(20_891));
    let mode = std::fs::metadata(home.join(KEY_FILE))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let saved = std::fs::read_to_string(home.join(KEY_FILE)).unwrap();
    assert_eq!(saved, format!("VMMATE-{}\n", clean(k_2027).unwrap()));

    let second = enter(&home, k_2028, &keys).unwrap();
    assert_eq!(second.versions, Versions::Until(21_257));
    assert_eq!(Licence::load(&home, &keys).key, SavedKey::Good(second));

    let same_day = enter(&home, k_2028_alt, &keys).unwrap();
    assert_eq!(same_day, second);
    let saved_alt = std::fs::read_to_string(home.join(KEY_FILE)).unwrap();
    assert_eq!(
        saved_alt,
        format!("VMMATE-{}\n", clean(k_2028_alt).unwrap())
    );

    let kept_later = enter(&home, k_2027, &keys).unwrap();
    assert_eq!(kept_later, second);
    assert_eq!(Licence::load(&home, &keys).key, SavedKey::Good(second));

    let life = enter(&home, k_life, &keys).unwrap();
    assert_eq!(life.versions, Versions::Lifetime);
    assert_eq!(Licence::load(&home, &keys).key, SavedKey::Good(life));

    let kept_life = enter(&home, k_2029, &keys).unwrap();
    assert_eq!(kept_life, life);
    assert_eq!(Licence::load(&home, &keys).key, SavedKey::Good(life));

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn only_our_release_and_a_development_switch_turn_licensing_on() {
    let on = |licensed, release, v: Option<&'static str>| {
        crate::store::on_for(licensed, release, |_| v.map(str::to_string))
    };
    for v in [None, Some("0"), Some("1"), Some("")] {
        assert!(on(true, true, v), "our release, {v:?}");
        assert!(!on(false, true, v), "somebody else's release, {v:?}");
        assert_eq!(on(false, false, v), v == Some("1"), "self-built, {v:?}");
    }
}

#[test]
fn a_licensed_build_needs_real_keys() {
    let key = "0".repeat(182);
    assert!(!crate::store::keys_listed(&[]));
    assert!(!crate::store::keys_listed(&["TODO"]));
    assert!(!crate::store::keys_listed(&[&key, ""]));
    assert!(crate::store::keys_listed(&[&key, &key[..130]]));
}

#[test]
fn a_test_key_never_gets_into_a_release() {
    let key = "0".repeat(130);
    let allowed = crate::store::test_key_allowed;
    assert!(allowed(None, true) && allowed(None, false));
    assert!(allowed(Some(&key), false));
    assert!(!allowed(Some(&key), true));
    assert!(!allowed(Some(""), false));
}

#[test]
fn current_off_leaves_folder_empty() {
    let home = tmp_home("off");
    assert!(current(false, &home).is_none());
    assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
    let missing = home.join("does-not-exist");
    assert!(current(false, &missing).is_none());
    assert!(!missing.exists());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn no_panic_on_random_and_mutated_inputs() {
    let v = parse_vectors();
    let keys = trusted_from_vectors(&v);
    let sample = v["good"][0]["key"].as_str().unwrap();
    let mut seed = 0x5eed_cafe_1234_5678u64;
    let mut next = || -> u64 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let pool: &[char] = &[
        '0', '1', '9', 'A', 'V', 'M', 'T', 'E', 'O', 'I', 'L', 'U', 'a', 'z', '-', ' ', '\n',
        '\x00', '"', '\'', '>', '<', '\u{2013}', '\u{200B}', '\u{FEFF}', 'é', 'ß',
    ];

    for i in 0..20_000 {
        let s = if i & 1 == 0 {
            let len = match i % 10 {
                0 => 4096 + (next() as usize % 32),
                1 => 126 + (next() as usize % 12),
                _ => next() as usize % 200,
            };
            let mut out = String::with_capacity(len);
            for _ in 0..len {
                out.push(pool[next() as usize % pool.len()]);
            }
            out
        } else {
            let mut chars: Vec<char> = sample.chars().collect();
            let edits = 1 + (next() as usize % 4);
            for _ in 0..edits {
                if chars.is_empty() {
                    break;
                }
                let pos = next() as usize % chars.len();
                match next() % 4 {
                    0 => chars[pos] = pool[next() as usize % pool.len()],
                    1 => chars.insert(pos, pool[next() as usize % pool.len()]),
                    2 => {
                        chars.remove(pos);
                    }
                    _ => chars.truncate(pos),
                }
            }
            chars.into_iter().collect()
        };
        let _ = clean(&s);
        let _ = read(&s, &keys);
    }
}

#[test]
fn the_reminder_is_shown_once() {
    let home = std::env::temp_dir().join(format!("vmmate-key-notice-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    assert!(
        !claim_notice(&home),
        "no data folder: nobody could remember it"
    );
    std::fs::create_dir_all(&home).unwrap();
    assert!(claim_notice(&home));
    assert!(!claim_notice(&home));
    release_notice(&home);
    assert!(claim_notice(&home), "nobody saw it: the next may try");
    let _ = std::fs::remove_dir_all(&home);
}
