//! Mac Steam's non-Steam shortcuts (`~/Library/Application Support/Steam/userdata/*/config/shortcuts.vdf`):
//! which entries open a vmmate launcher, and the `steam://rungameid/<id>` that starts each from Mac
//! Steam's library (protocol step 6). Read only; account ids and Mac paths stay out of the output.

use crate::bvdf;
use crate::fsx;
use serde_json::{Value as J, json};
use std::path::Path;

fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xedb8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// The 64-bit game id Steam's library and `steam://rungameid/` use for a shortcut: the entry's own
/// `appid` when the file has one (Steam since 2020), else the legacy CRC of exe and name.
pub fn rungameid(appid: Option<i32>, exe: &str, name: &str) -> u64 {
    let hi = match appid {
        Some(a) => a as u32,
        None => crc32(format!("{exe}{name}").as_bytes()) | 0x8000_0000,
    };
    ((hi as u64) << 32) | 0x0200_0000
}

/// `steam_root`: Mac Steam's data folder. `marker`: a case-insensitive substring of a vmmate launcher's
/// path (e.g. "/Applications/vmmate/").
pub fn state(steam_root: &Path, marker: &str) -> J {
    let marker = marker.to_ascii_lowercase();
    let mut total = 0usize;
    let mut ours = Vec::new();
    let mut files = 0usize;
    for user in fsx::list(steam_root, "userdata", true)
        .into_iter()
        .filter(|u| u.bytes().all(|b| b.is_ascii_digit()))
    {
        let Some(b) = fsx::read_bytes(steam_root, &format!("userdata/{user}/config/shortcuts.vdf"))
        else {
            continue;
        };
        files += 1;
        let Ok(v) = bvdf::parse(&b) else { continue };
        for (_, e) in v
            .get("shortcuts")
            .map(bvdf::BValue::children)
            .unwrap_or(&[])
        {
            total += 1;
            let exe = e.str("Exe").unwrap_or("");
            let name = e.str("AppName").or_else(|| e.str("appname")).unwrap_or("");
            if !exe.to_ascii_lowercase().contains(&marker) {
                continue;
            }
            let app = exe
                .trim_matches('"')
                .rsplit('/')
                .find(|s| !s.is_empty())
                .unwrap_or("")
                .to_string();
            ours.push(json!({"name": name, "launcher": app, "rungameid": rungameid(e.int("appid"), exe, name).to_string()}));
        }
    }
    json!({"store": "mac-steam", "shortcut_files": files, "shortcuts": total, "vmmate": ours})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bvdf::shortcut_file;
    use crate::fsx::{put, tmp};

    #[test]
    fn known_ids_and_redaction() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(rungameid(Some(-1), "", ""), 0xffff_ffff_0200_0000);
        let d = tmp("macsteam");
        let f = shortcut_file(&[
            (
                "Spacewar",
                "\"/Users/someone/Applications/vmmate/Spacewar.app\"",
                Some(-5),
            ),
            ("Other", "\"/Applications/Other.app\"", None),
        ]);
        put(&d, "userdata/4242/config/shortcuts.vdf", &f);
        let s = state(&d, "/applications/vmmate/");
        assert_eq!(s["shortcuts"], 2);
        let v = s["vmmate"].as_array().unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["launcher"], "Spacewar.app");
        assert_eq!(
            v[0]["rungameid"],
            ((0xffff_fffbu64 << 32) | 0x0200_0000).to_string()
        );
        let t = s.to_string();
        assert!(!t.contains("someone") && !t.contains("4242"), "{t}");
    }
}
