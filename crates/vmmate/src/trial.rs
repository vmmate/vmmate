//! The one licence check, where start commands arrive (`mcp::dispatch`).
//!
//! It is not in `Runtime::launch_*` or `run_to_completion`, which VMMate's own setup uses. In
//! doubt a program starts.

use std::path::Path;

use serde_json::{Value, json};
use vmmate_key::{Licence, State};

use crate::error::{Error, Result};

/// Message shown when a start command is refused after the trial has ended.
pub const ENDED: &str = "The VMMate trial has ended, so Windows programs don't start. Tell the person: they can get a license or enter their key under Settings… in the VMMate menu. Only the person can do this, so wait for them and don't ask for the key here. Installed programs and their files stay on this Mac. You can still copy out a file with collect_artifacts if you know its full path.";

/// [`ENDED`] for a person in Terminal.
const ENDED_FOR_A_PERSON: &str = "The VMMate trial has ended, so Windows programs don't start. To get a license or enter your key, open VMMate and choose Settings… from its menu. Your programs and files stay on this Mac.";

fn starts(name: &str, a: &Value) -> bool {
    match name {
        "run_windows_program" | "launch" | "run" | "install_silent" | "recipe_run" => true,
        "app_setup" => a.get("app").and_then(Value::as_str) != Some("windows"),
        _ => false,
    }
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `vmmate apps import`'s registry step: VMMate's own setup, not a program the person opened.
fn import_step(name: &str, a: &Value) -> bool {
    name == "run"
        && a["exe"] == crate::apps::import::REGEDIT
        && a["args"] == json!(["/s", crate::apps::import::BOTTLE_REG])
}

fn program_ran<T>(r: &Result<T>) -> bool {
    matches!(
        r,
        Ok(_) | Err(Error::AppExitedEarly { .. } | Error::RunTimedOut { .. })
    )
}

fn check_with(licence: Option<&Licence>, now_s: u64, name: &str, a: &Value) -> Result<()> {
    if !starts(name, a) {
        return Ok(());
    }
    if let Some(lic) = licence
        && lic.state(now_s) == State::Ended
    {
        return Err(Error::NeedsLicence(ENDED.into()));
    }
    Ok(())
}

fn should_begin_trial<T>(licence: Option<&Licence>, now_s: u64, name: &str, r: &Result<T>) -> bool {
    matches!(name, "launch" | "run")
        && program_ran(r)
        && licence.is_some_and(|lic| lic.state(now_s) == State::NotStarted)
}

/// Refuse a start tool when licensing is active and the trial has ended.
pub(crate) fn check(home: &Path, agent: bool, name: &str, a: &Value) -> Result<()> {
    if !starts(name, a) {
        return Ok(());
    }
    let lic = vmmate_key::current(vmmate_key::on(), home);
    match check_with(lic.as_ref(), now_s(), name, a) {
        Err(Error::NeedsLicence(_)) if !agent => {
            Err(Error::NeedsLicence(ENDED_FOR_A_PERSON.into()))
        }
        r => r,
    }
}

/// The title of the reminder a launcher shows in the trial's last days, once and only if the
/// menu-bar app hasn't shown it.
pub(crate) fn reminder(home: &Path) -> Option<String> {
    let days = last_days(vmmate_key::current(vmmate_key::on(), home)?.state(now_s()))?;
    let s = if days == 1 { "" } else { "s" };
    vmmate_key::claim_notice(home).then(|| format!("{days} day{s} left in your VMMate trial"))
}

fn last_days(state: State) -> Option<u64> {
    match state {
        State::Trial { days_left } if days_left <= vmmate_key::NOTICE_DAYS => Some(days_left),
        _ => None,
    }
}

/// Record the start of the trial once a `launch` or `run` call has actually started a program.
/// Returns what an agent should tell the person about the trial, if anything.
pub(crate) fn started<T>(home: &Path, name: &str, a: &Value, r: &Result<T>) -> Option<Value> {
    if !matches!(name, "launch" | "run") || !program_ran(r) || import_step(name, a) {
        return None;
    }
    let now = now_s();
    let read = || vmmate_key::current(vmmate_key::on(), home);
    let lic = read();
    if !should_begin_trial(lic.as_ref(), now, name, r) {
        return note(false, lic?.state(now));
    }
    if let Err(e) = vmmate_key::begin_trial(home, now) {
        eprintln!("vmmate: couldn't record trial start: {e}");
    }
    note(true, read()?.state(now))
}

/// The `trial` field of a start's answer: when this start began the trial, and in its last days.
fn note(began: bool, state: State) -> Option<Value> {
    let State::Trial { days_left } = state else {
        return None;
    };
    if began {
        let days = vmmate_key::TRIAL_DAYS;
        return Some(
            json!({"started": true, "days_left": days_left, "note": format!(
            "This started the person's {days}-day VMMate trial. Tell them.")}),
        );
    }
    last_days(state).map(|days_left| {
        let s = if days_left == 1 { "" } else { "s" };
        json!({"days_left": days_left, "note": format!(
            "Tell the person once: {days_left} day{s} left in the VMMate trial. They can get a license or enter a key under Settings….")})
    })
}

/// Put `trial` into the answer, or into the report of a program that ended at once or was stopped.
pub(crate) fn attach(r: &mut Result<crate::mcp::Output>, trial: Value) {
    match r {
        Ok(o) => o.json["trial"] = trial,
        Err(Error::AppExitedEarly { report, .. } | Error::RunTimedOut { report, .. }) => {
            if !report.is_object() {
                *report = json!({});
            }
            report["trial"] = trial;
        }
        Err(_) => {}
    }
}

/// What an agent's session has to know, while licensing is on and no key is saved.
pub(crate) fn instructions(home: &Path) -> Option<String> {
    let lic = vmmate_key::current(vmmate_key::on(), home)?;
    needs_telling(&lic).then(rule)
}

fn needs_telling(lic: &Licence) -> bool {
    !matches!(lic.key, vmmate_key::SavedKey::Good(_))
}

pub(crate) fn rule() -> String {
    format!(
        " VMMate has a {}-day trial, which starts with the first Windows program. On `needs_license`, start nothing else: tell the person and wait. Never ask for a key in the chat.",
        vmmate_key::TRIAL_DAYS
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_key::{Key, SavedKey, Versions};

    const START: u64 = 1_800_000_000;
    const AFTER_END: u64 = START + vmmate_key::TRIAL_DAYS * 86_400;

    fn ended_licence() -> Licence {
        Licence {
            key: SavedKey::None,
            trial_started: Some(START),
        }
    }

    #[test]
    fn start_tools_and_app_setup_windows() {
        let empty = json!({});
        for tool in [
            "run_windows_program",
            "launch",
            "run",
            "install_silent",
            "recipe_run",
        ] {
            assert!(starts(tool, &empty), "{tool}");
        }
        assert!(!starts("app_setup", &json!({"app": "windows"})));
        assert!(starts("app_setup", &json!({"app": "notepad"})));
        assert!(starts("app_setup", &empty));

        for other in [
            "env_list",
            "env_create",
            "env_destroy",
            "screenshot",
            "windows",
            "base_list",
            "install_dependency",
        ] {
            assert!(!starts(other, &empty), "{other}");
        }
    }

    #[test]
    fn only_the_imports_registry_step_is_setup() {
        let step = json!({
            "env": "e1", "exe": "C:\\windows\\regedit.exe",
            "args": ["/s", "C:\\vmmate\\import\\bottle.reg"], "timeout_ms": 300_000,
        });
        assert!(import_step("run", &step));
        assert!(!import_step("launch", &step));
        for (key, other) in [
            ("exe", json!("C:\\windows\\notepad.exe")),
            ("args", json!([])),
            ("args", json!(["/s", "C:\\other.reg"])),
            ("args", json!(["/s", "C:\\vmmate\\import\\bottle.reg", "x"])),
        ] {
            let mut a = step.clone();
            a[key] = other;
            assert!(!import_step("run", &a), "{a}");
        }
        assert!(!import_step("run", &json!({})));
    }

    #[test]
    fn check_with_states_and_off() {
        let ended = ended_licence();
        let start_args = json!({});

        for tool in [
            "run_windows_program",
            "launch",
            "run",
            "install_silent",
            "recipe_run",
        ] {
            assert!(check_with(None, AFTER_END, tool, &start_args).is_ok());
            let err = check_with(Some(&ended), AFTER_END, tool, &start_args).unwrap_err();
            assert_eq!(err.kind(), "needs_license");
            assert_eq!(err.to_string(), ENDED);
        }

        assert!(
            check_with(
                Some(&ended),
                AFTER_END,
                "app_setup",
                &json!({"app": "windows"})
            )
            .is_ok()
        );
        let err = check_with(
            Some(&ended),
            AFTER_END,
            "app_setup",
            &json!({"app": "notepad"}),
        )
        .unwrap_err();
        assert_eq!(err.kind(), "needs_license");

        assert!(check_with(Some(&ended), AFTER_END, "env_list", &start_args).is_ok());

        let not_started = Licence {
            key: SavedKey::None,
            trial_started: None,
        };
        assert!(check_with(Some(&not_started), AFTER_END, "launch", &start_args).is_ok());

        let unreadable = Licence {
            key: SavedKey::Unreadable,
            trial_started: Some(START),
        };
        assert!(check_with(Some(&unreadable), AFTER_END, "launch", &start_args).is_ok());

        let active = Licence {
            key: SavedKey::None,
            trial_started: Some(START),
        };
        assert!(check_with(Some(&active), AFTER_END - 1, "launch", &start_args).is_ok());

        let licensed = Licence {
            key: SavedKey::Good(Key {
                order: [0; 10],
                bought: 20_891,
                versions: Versions::Lifetime,
            }),
            trial_started: Some(START),
        };
        assert!(check_with(Some(&licensed), AFTER_END, "launch", &start_args).is_ok());
    }

    #[test]
    fn trial_begins_only_on_launch_or_run_when_program_ran() {
        let not_started = Licence {
            key: SavedKey::None,
            trial_started: None,
        };
        let ok: Result<()> = Ok(());
        let exited: Result<()> = Err(Error::AppExitedEarly {
            code: Some(1),
            report: json!({}),
        });
        let timed_out: Result<()> = Err(Error::RunTimedOut {
            message: "timed out".into(),
            report: json!({}),
        });
        let invalid: Result<()> = Err(Error::InvalidArgument("bad".into()));

        for tool in ["launch", "run"] {
            assert!(should_begin_trial(Some(&not_started), START, tool, &ok));
            assert!(should_begin_trial(Some(&not_started), START, tool, &exited));
            assert!(should_begin_trial(
                Some(&not_started),
                START,
                tool,
                &timed_out
            ));
            assert!(!should_begin_trial(
                Some(&not_started),
                START,
                tool,
                &invalid
            ));
            assert!(!should_begin_trial(None, START, tool, &ok));
        }

        for tool in [
            "run_windows_program",
            "install_silent",
            "recipe_run",
            "app_setup",
        ] {
            assert!(!should_begin_trial(Some(&not_started), START, tool, &ok));
        }

        let started_already = ended_licence();
        assert!(!should_begin_trial(
            Some(&started_already),
            START,
            "launch",
            &ok
        ));
    }

    #[test]
    fn an_agent_hears_of_the_start_and_the_last_days() {
        let days = vmmate_key::TRIAL_DAYS;
        let n = note(true, State::Trial { days_left: days }).unwrap();
        assert_eq!(
            (&n["started"], &n["days_left"]),
            (&json!(true), &json!(days))
        );
        // the start wasn't saved, or there is no trial
        for state in [State::NotStarted, State::Ended, State::KeyUnreadable] {
            assert!(note(true, state).is_none() && note(false, state).is_none());
        }
        let last = vmmate_key::NOTICE_DAYS;
        assert!(
            note(
                false,
                State::Trial {
                    days_left: last + 1
                }
            )
            .is_none()
        );
        for days_left in 1..=last {
            let n = note(false, State::Trial { days_left }).unwrap();
            assert_eq!(n["days_left"], json!(days_left));
            assert!(n.get("started").is_none());
        }
        let one = note(false, State::Trial { days_left: 1 }).unwrap();
        assert!(one["note"].as_str().unwrap().contains(" 1 day left"));
    }

    #[test]
    fn a_launcher_reminds_in_the_last_days_only() {
        let last = vmmate_key::NOTICE_DAYS;
        assert_eq!(last_days(State::Trial { days_left: last }), Some(last));
        assert_eq!(last_days(State::Trial { days_left: 1 }), Some(1));
        let earlier = State::Trial {
            days_left: last + 1,
        };
        for s in [
            earlier,
            State::NotStarted,
            State::Ended,
            State::KeyUnreadable,
        ] {
            assert_eq!(last_days(s), None);
        }
    }

    #[test]
    fn the_trial_field_is_in_answers_and_reports() {
        let t = json!({"days_left": 2});
        let mut ok = Ok(crate::mcp::Output {
            json: json!({"run": "r"}),
            image_png: None,
        });
        attach(&mut ok, t.clone());
        assert_eq!(ok.unwrap().json, json!({"run": "r", "trial": t}));
        let mut early = Err(Error::AppExitedEarly {
            code: Some(1),
            report: Value::Null,
        });
        attach(&mut early, t.clone());
        let mut late = Err(Error::RunTimedOut {
            message: "m".into(),
            report: json!({"run": "r"}),
        });
        attach(&mut late, t.clone());
        for r in [early, late] {
            let Err(Error::AppExitedEarly { report, .. } | Error::RunTimedOut { report, .. }) = r
            else {
                panic!("the error changed");
            };
            assert_eq!(report["trial"], t);
        }
    }

    #[test]
    fn agent_texts_are_short_and_name_no_price() {
        assert!(rule().chars().count() <= 300, "{}", rule().chars().count());
        for t in [rule(), ENDED.into(), ENDED_FOR_A_PERSON.into()] {
            let low = t.to_lowercase();
            for bad in ["licence", "buy", "$", "€"] {
                assert!(!low.contains(bad), "{bad:?} in {t:?}");
            }
        }
        assert!(needs_telling(&ended_licence()));
        assert!(!needs_telling(&Licence {
            key: SavedKey::Good(Key {
                order: [0; 10],
                bought: 20_891,
                versions: Versions::Lifetime,
            }),
            trial_started: None,
        }));
    }
}
