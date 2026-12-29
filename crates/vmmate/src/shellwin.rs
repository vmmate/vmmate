//! ShellWindows on demand (app-v7): `CLSID_ShellWindows` gets a LocalServer32 in environments
//! whose desktop is vmmate-desktop (the `rust-desktop` profile, system32\explorer.exe), so COM
//! starts `explorer.exe /shellwindows -Embedding` (vmmate-desktop serving only that class) the
//! first time an app asks for it, through RpcSs. The desktop used to register the class at its
//! start, which made combase start RpcSs on every desktop: about +19 ms to the first window
//! (app-v5 review item 5). ImageGlass 10 creates it at start.
//!
//! Only our own value is ever written or removed: a LocalServer32 somebody else set stays. With
//! Wine's explorer as the desktop (other profiles) the entry is removed: that explorer registers
//! the class itself and does not know `/shellwindows`.

use crate::error::Result;
use serde_json::{Value, json};
use std::path::Path;

const KEY: &str =
    "Software\\\\Classes\\\\CLSID\\\\{9BA05972-F6A8-11CF-A442-00A0C90A8F39}\\\\LocalServer32";
const LINE: &str = "@=\"C:\\\\windows\\\\system32\\\\explorer.exe /shellwindows\"";

/// `system` (system.reg text) with our LocalServer32 on or off.
pub fn set_server(system: &str, on: bool, now: u64) -> String {
    let mut lines: Vec<String> = system.lines().map(str::to_string).collect();
    let head = format!("[{}]", KEY.to_ascii_lowercase());
    let start = lines.iter().position(|l| {
        l.to_ascii_lowercase()
            .strip_prefix(&head)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    });
    let mut append = String::new();
    match start {
        Some(s) => {
            let end = lines[s + 1..]
                .iter()
                .position(|l| l.starts_with('['))
                .map_or(lines.len(), |p| s + 1 + p);
            let at = (s + 1..end).find(|&i| lines[i].starts_with("@="));
            match (at, on) {
                // ours already, or somebody else's: kept
                (Some(_), true) => {}
                (Some(i), false) if lines[i].eq_ignore_ascii_case(LINE) => {
                    lines.remove(i);
                }
                (Some(_), false) => {}
                (None, true) => {
                    let at = if lines.get(s + 1).is_some_and(|l| l.starts_with("#time=")) {
                        s + 2
                    } else {
                        s + 1
                    };
                    lines.insert(at, LINE.to_string());
                }
                (None, false) => {}
            }
        }
        None if on => {
            let filetime = (now + 11_644_473_600) * 10_000_000;
            append = format!("\n[{KEY}] {now}\n#time={filetime:x}\n{LINE}\n");
        }
        None => {}
    }
    let mut out = lines.join("\n");
    if system.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&append);
    out
}

/// Install (`desktop`: the environment's desktop is vmmate-desktop) or remove our entry in the
/// stopped environment `dir`. `VMMATE_SHELLWINDOWS=eager` (the desktop registers the class at its
/// start) removes it too.
pub fn install(dir: &Path, desktop: bool) -> Result<Value> {
    let eager = vmmate_brand::var_os("VMMATE_SHELLWINDOWS").is_some_and(|v| v == "eager");
    let on = desktop && !eager;
    let p = dir.join("system.reg");
    let mut changed = false;
    if let Some(text) = crate::services::read_reg(&p)? {
        let new = set_server(&text, on, crate::media::unix_now());
        if new != text {
            crate::services::write_reg(&p, &new)?;
            changed = true;
        }
    }
    Ok(json!({"on_demand": on, "registry_changed": changed}))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYSTEM: &str = "WINE REGISTRY Version 2\n\n[Software\\\\Classes\\\\CLSID\\\\{9BA05972-F6A8-11CF-A442-00A0C90A8F39}] 1793293865\n#time=1dd67c87b84c80a\n@=\"ShellWindows\"\n\n[Software\\\\Classes\\\\CLSID\\\\{9BA05972-F6A8-11CF-A442-00A0C90A8F39}\\\\InprocServer32] 1793293865\n#time=1dd67c87bab5556\n@=\"C:\\\\windows\\\\system32\\\\ieframe.dll\"\n";

    #[test]
    fn server_added_once_and_removed() {
        let on = set_server(SYSTEM, true, 1_793_300_000);
        assert!(on.contains(LINE), "{on}");
        assert!(on.contains(&format!("[{KEY}] 1793300000\n#time=")));
        assert!(on.contains("ieframe.dll"), "Wine's entries stay");
        assert_eq!(set_server(&on, true, 5), on, "idempotent");
        let off = set_server(&on, false, 6);
        assert!(!off.contains(LINE));
        assert!(off.contains("ieframe.dll"));
        assert_eq!(set_server(&off, false, 7), off);
        // the key stays (empty) after a removal; switching on again fills it
        let again = set_server(&off, true, 8);
        assert_eq!(again.matches(LINE).count(), 1, "{again}");
        assert_eq!(again.matches(&format!("[{KEY}]")).count(), 1);
    }

    #[test]
    fn somebody_elses_server_is_kept() {
        let other = format!(
            "{SYSTEM}\n[{KEY}] 1\n#time=1\n@=\"C:\\\\windows\\\\system32\\\\explorer.exe\"\n"
        );
        assert_eq!(set_server(&other, true, 2), other);
        assert_eq!(set_server(&other, false, 2), other);
        assert_eq!(set_server(SYSTEM, false, 2), SYSTEM, "nothing to remove");
    }
}
