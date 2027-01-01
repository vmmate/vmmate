//! The keyboard layout file (crates/vmmate-kbdus, docs/designs/keyboard-layout-file.md):
//! vmmate_kbdus.dll in system32 and syswow64 and its "Layout File" entry, so programs that read a
//! layout's tables themselves (GTK 3 and 4) find them and their letter shortcuts work. On unless
//! VMMATE_KBDLAYOUT=0; written in a stopped environment when it is made or reset and again at each
//! cold start (runtime.rs refresh_registry_edits).
//!
//! Every key under Keyboard Layouts shows as one more layout in every program's list, except the
//! one of the environment's own language, which is there anyway. So there is one key, for the
//! language Wine saved last (HKCU\Control Panel\International, Locale), and the user's
//! Keyboard Layout\Substitutes point every other language to it: after a change of the Mac's
//! language the first start still finds the tables. Keys and values somebody else set stay.

use crate::comcompat::{Module, Sources};
use crate::error::Result;
use serde_json::{Value, json};
use std::path::Path;

const KBDUS: Module = Module {
    name: "vmmate_kbdus",
    switch: "KBDLAYOUT",
    default_on: true,
};

// keys as the hive files spell them (backslashes doubled)
const LAYOUTS: &str = "System\\\\ControlSet001\\\\Control\\\\Keyboard Layouts";
const SUBSTITUTES: &str = "Keyboard Layout\\\\Substitutes";
const INTERNATIONAL: &str = "Control Panel\\\\International";
const LAYOUT_FILE: &str = "\"Layout File\"=\"vmmate_kbdus.dll\"";
const US: &str = "00000409";

/// The languages a Windows user can have (Microsoft's language identifiers, [MS-LCID]), and 0x1000,
/// which Wine gives a language and region pair without a number of its own (English in Spain).
#[rustfmt::skip]
const LANGUAGES: [u16; 264] = [
    0x0401, 0x0402, 0x0403, 0x0404, 0x0405, 0x0406, 0x0407, 0x0408, 0x0409, 0x040a, 0x040b, 0x040c,
    0x040d, 0x040e, 0x040f, 0x0410, 0x0411, 0x0412, 0x0413, 0x0414, 0x0415, 0x0416, 0x0417, 0x0418,
    0x0419, 0x041a, 0x041b, 0x041c, 0x041d, 0x041e, 0x041f, 0x0420, 0x0421, 0x0422, 0x0423, 0x0424,
    0x0425, 0x0426, 0x0427, 0x0428, 0x0429, 0x042a, 0x042b, 0x042c, 0x042d, 0x042e, 0x042f, 0x0430,
    0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437, 0x0438, 0x0439, 0x043a, 0x043b, 0x043d,
    0x043e, 0x043f, 0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447, 0x0448, 0x0449,
    0x044a, 0x044b, 0x044c, 0x044d, 0x044e, 0x044f, 0x0450, 0x0451, 0x0452, 0x0453, 0x0454, 0x0455,
    0x0456, 0x0457, 0x0458, 0x0459, 0x045a, 0x045b, 0x045c, 0x045d, 0x045e, 0x0460, 0x0461, 0x0462,
    0x0463, 0x0464, 0x0465, 0x0466, 0x0467, 0x0468, 0x046a, 0x046b, 0x046c, 0x046d, 0x046e, 0x046f,
    0x0470, 0x0471, 0x0472, 0x0473, 0x0474, 0x0475, 0x0476, 0x0477, 0x0478, 0x047a, 0x047c, 0x047e,
    0x0480, 0x0481, 0x0482, 0x0483, 0x0484, 0x0485, 0x0486, 0x0487, 0x0488, 0x048c, 0x0491, 0x0492,
    0x0801, 0x0803, 0x0804, 0x0807, 0x0809, 0x080a, 0x080c, 0x0810, 0x0813, 0x0814, 0x0816, 0x0818,
    0x0819, 0x081d, 0x0820, 0x082c, 0x082e, 0x0832, 0x083b, 0x083c, 0x083e, 0x0843, 0x0845, 0x0846,
    0x0849, 0x0850, 0x0859, 0x085d, 0x085f, 0x0860, 0x0861, 0x0867, 0x086b, 0x0873, 0x0c01, 0x0c04,
    0x0c07, 0x0c09, 0x0c0a, 0x0c0c, 0x0c3b, 0x0c50, 0x0c51, 0x0c6b, 0x1000, 0x1001, 0x1004, 0x1007,
    0x1009, 0x100a, 0x100c, 0x101a, 0x103b, 0x1401, 0x1404, 0x1407, 0x1409, 0x140a, 0x140c, 0x141a,
    0x143b, 0x1801, 0x1809, 0x180a, 0x180c, 0x181a, 0x183b, 0x1c01, 0x1c09, 0x1c0a, 0x1c0c, 0x1c1a,
    0x1c3b, 0x2001, 0x2009, 0x200a, 0x200c, 0x201a, 0x203b, 0x2401, 0x2409, 0x240a, 0x240c, 0x241a,
    0x243b, 0x2801, 0x2809, 0x280a, 0x280c, 0x281a, 0x2c01, 0x2c09, 0x2c0a, 0x2c0c, 0x2c1a, 0x3001,
    0x3009, 0x300a, 0x300c, 0x301a, 0x3401, 0x3409, 0x340a, 0x340c, 0x3801, 0x3809, 0x380a, 0x380c,
    0x3c01, 0x3c09, 0x3c0a, 0x3c0c, 0x4001, 0x4009, 0x400a, 0x4409, 0x440a, 0x4809, 0x480a, 0x4c09,
    0x4c0a, 0x500a, 0x540a, 0x580a, 0x5c0a, 0x641a, 0x681a, 0x6c1a, 0x701a, 0x703b, 0x742c, 0x743b,
];

/// The lines of each key's section: (header line's index, index after its last line).
fn sections(lines: &[&str]) -> Vec<(usize, usize)> {
    let heads: Vec<usize> = (0..lines.len())
        .filter(|&i| lines[i].starts_with('['))
        .collect();
    let ends = heads.iter().skip(1).copied().chain([lines.len()]);
    heads.iter().copied().zip(ends).collect()
}

/// The key's name of a header line ([name] stamp).
fn head(line: &str) -> &str {
    line.strip_prefix('[')
        .and_then(|l| l.split(']').next())
        .unwrap_or("")
}

/// The names of the layout keys of a system.reg text, each with its "Layout File" line.
fn layouts<'a>(lines: &[&'a str]) -> Vec<(&'a str, (usize, usize), Option<&'a str>)> {
    let mut out = vec![];
    for (a, b) in sections(lines) {
        let name = head(lines[a]);
        let Some(under) = name.get(..LAYOUTS.len()) else {
            continue;
        };
        let Some(id) = name[LAYOUTS.len()..].strip_prefix("\\\\") else {
            continue;
        };
        if under.eq_ignore_ascii_case(LAYOUTS) && !id.contains('\\') {
            let file = lines[a + 1..b]
                .iter()
                .find(|l| l.to_ascii_lowercase().starts_with("\"layout file\"="));
            out.push((id, (a, b), file.copied()));
        }
    }
    out
}

fn is_ours(file: Option<&str>) -> bool {
    file.is_some_and(|f| f.eq_ignore_ascii_case(LAYOUT_FILE))
}

/// The layout id of the language user.reg names, as Wine spells it; US English when it names none.
fn language(user: &str) -> String {
    crate::media::value_line(user, INTERNATIONAL, "Locale")
        .and_then(|l| u32::from_str_radix(l.split('"').nth(3)?, 16).ok())
        .map(|id| id & 0xffff)
        .filter(|id| LANGUAGES.contains(&(*id as u16)))
        .map_or_else(|| US.to_string(), |id| format!("{id:08X}"))
}

/// A key's section as Wine writes one.
fn block(key: &str, values: &[String], now: u64) -> String {
    let filetime = (now + 11_644_473_600) * 10_000_000;
    format!(
        "\n[{key}] {now}\n#time={filetime:x}\n{}\n",
        values.join("\n")
    )
}

/// lines without the sections in gone, as text.
fn without(text: &str, lines: &[&str], gone: &[(usize, usize)]) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, l) in lines.iter().enumerate() {
        if !gone.iter().any(|&(a, b)| (a..b).contains(&i)) {
            out.push_str(l);
            out.push('\n');
        }
    }
    if gone.iter().any(|g| g.1 == lines.len()) && out.ends_with("\n\n") {
        out.pop(); // the blank line that led to a last section
    }
    out
}

/// system.reg with our layout key for target only (None: with none), and the ids ours had before.
/// A key of that name somebody else made is kept, and then ours is not written: the second value.
fn system_text(text: &str, target: Option<&str>, now: u64) -> (String, bool, Vec<String>) {
    let lines: Vec<&str> = text.lines().collect();
    let all = layouts(&lines);
    let ours: Vec<_> = all.iter().filter(|l| is_ours(l.2)).collect();
    let before: Vec<String> = ours.iter().map(|l| l.0.to_string()).collect();
    let target = target.filter(|t| {
        !all.iter()
            .any(|l| !is_ours(l.2) && l.0.eq_ignore_ascii_case(t))
    });
    let same = match target {
        Some(t) => before.len() == 1 && before[0].eq_ignore_ascii_case(t),
        None => before.is_empty(),
    };
    if same {
        return (text.to_string(), target.is_some(), before);
    }
    let gone: Vec<_> = ours.iter().map(|l| l.1).collect();
    let mut out = without(text, &lines, &gone);
    if let Some(t) = target {
        let values = [
            LAYOUT_FILE.to_string(),
            "\"Layout Text\"=\"US\"".to_string(),
        ];
        out.push_str(&block(&format!("{LAYOUTS}\\\\{t}"), &values, now));
    }
    (out, target.is_some(), before)
}

/// A substitution line's two layout ids.
fn substitution(line: &str) -> Option<(u32, &str)> {
    let mut parts = line.split('"');
    let (_, from, eq, to) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (eq == "=").then_some((u32::from_str_radix(from, 16).ok()?, to))
}

/// user.reg with a substitution to target for every other language (None: with none of ours). A
/// line is ours when it leads from one of LANGUAGES to a key ours is or was (before).
fn user_text(text: &str, target: Option<&str>, before: &[String], now: u64) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let at = sections(&lines)
        .into_iter()
        .find(|s| head(lines[s.0]).eq_ignore_ascii_case(SUBSTITUTES));
    let ours = |l: &str| {
        substitution(l).is_some_and(|(from, to)| {
            LANGUAGES.iter().any(|&id| id as u32 == from)
                && before
                    .iter()
                    .map(String::as_str)
                    .chain(target)
                    .any(|b| b.eq_ignore_ascii_case(to))
        })
    };
    let old: Vec<&str> = at.map_or(vec![], |(a, b)| {
        lines[a + 1..b]
            .iter()
            .copied()
            .filter(|l| !l.is_empty() && !l.starts_with("#time="))
            .collect()
    });
    let foreign: Vec<&str> = old.iter().copied().filter(|l| !ours(l)).collect();
    let taken: Vec<u32> = foreign
        .iter()
        .filter_map(|l| substitution(l))
        .map(|s| s.0)
        .collect();
    let mut new: Vec<String> = foreign.iter().map(|l| l.to_string()).collect();
    if let Some(t) = target {
        let own = u32::from_str_radix(t, 16).unwrap_or(0);
        new.extend(
            LANGUAGES
                .iter()
                .map(|&id| id as u32)
                .filter(|id| *id != own && !taken.contains(id))
                .map(|id| format!("\"{id:08X}\"=\"{t}\"")),
        );
    }
    let sorted = |v: Vec<String>| {
        let mut v: Vec<String> = v.iter().map(|l| l.to_ascii_lowercase()).collect();
        v.sort_unstable();
        v
    };
    if sorted(new.clone()) == sorted(old.iter().map(|l| l.to_string()).collect()) {
        return text.to_string();
    }
    let gone: Vec<_> = at.into_iter().collect();
    let mut out = without(text, &lines, &gone);
    if !new.is_empty() {
        out.push_str(&block(SUBSTITUTES, &new, now));
    }
    out
}

/// Write both hives' text for target; the id registered, if one is.
fn register(dir: &Path, on: bool) -> Result<Option<String>> {
    let (sys, usr) = (dir.join("system.reg"), dir.join("user.reg"));
    let (Some(system), Some(user)) = (
        crate::services::read_reg(&sys)?,
        crate::services::read_reg(&usr)?,
    ) else {
        return Ok(None);
    };
    let now = crate::media::unix_now();
    let target = on.then(|| language(&user));
    let (new_system, written, before) = system_text(&system, target.as_deref(), now);
    let target = target.filter(|_| written);
    let new_user = user_text(&user, target.as_deref(), &before, now);
    // the pointers never outlive the key, nor come before it
    let write_user = || -> Result<()> {
        if new_user != user {
            crate::services::write_reg(&usr, &new_user)?;
        }
        Ok(())
    };
    if target.is_none() {
        write_user()?;
    }
    if new_system != system {
        crate::services::write_reg(&sys, &new_system)?;
    }
    if target.is_some() {
        write_user()?;
    }
    Ok(target)
}

/// Install and register, or (not wanted) unregister and remove, in the stopped environment dir.
pub fn install(
    dir: &Path,
    arch: &str,
    native_arm64: bool,
    src: &Sources,
    copy: impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    let want = crate::comcompat::wanted(&KBDUS);
    install_as(dir, arch, native_arm64, src, want, &copy)
}

fn install_as(
    dir: &Path,
    arch: &str,
    native_arm64: bool,
    src: &Sources,
    want: bool,
    copy: &impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    if !want {
        register(dir, false)?;
    }
    let mut v = crate::comcompat::install_as(dir, arch, native_arm64, src, &KBDUS, want, copy)?;
    if want {
        let on = v["system32"].is_array();
        let layout = register(dir, on)?;
        if on && layout.is_none() {
            v["enabled"] = json!(false);
            v["reason"] = json!("no registry files, or another keyboard layout file has the entry");
        }
        v["layout"] = json!(layout);
    }
    Ok(v)
}

#[cfg(test)]
mod tests;
