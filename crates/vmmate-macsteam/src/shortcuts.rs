//! Mac Steam's non-Steam games: the entries of `userdata/<id>/config/shortcuts.vdf` (binary
//! KeyValues, [`crate::vdf`]): a map `shortcuts` whose children are named `"0"`, `"1"`, ... and
//! each hold the fields Steam's "Add a Non-Steam Game" writes. An entry vmmate adds points at a
//! vmmate launcher (`~/Applications/vmmate/<game>.app`) and is recognised by that `Exe`.

use crate::vdf::{self, Value};

/// CRC-32 (IEEE 802.3, reflected), as Steam computes a shortcut's id.
pub fn crc32(b: &[u8]) -> u32 {
    let mut c = !0u32;
    for &x in b {
        c ^= u32::from(x);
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

/// The shortcut's app id the way Steam derives it (and names its grid images by it):
/// `crc32(Exe + AppName) | 0x80000000`. Written into the entry, so Steam keeps it.
pub fn shortcut_appid(exe: &str, name: &str) -> u32 {
    let mut b = exe.as_bytes().to_vec();
    b.extend_from_slice(name.as_bytes());
    crc32(&b) | 0x8000_0000
}

/// One entry to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    pub name: String,
    /// The program, quoted as Steam writes it (`"\"/path/Game.app\""`).
    pub exe: String,
    pub start_dir: String,
}

impl Shortcut {
    /// An entry for the launcher bundle at `launcher` (a path without quotes or NUL).
    pub fn for_launcher(name: &str, launcher: &std::path::Path) -> Shortcut {
        let q = |p: &std::path::Path| format!("\"{}\"", p.to_string_lossy().replace('"', ""));
        Shortcut {
            name: name.replace('\0', ""),
            exe: q(launcher),
            start_dir: q(launcher.parent().unwrap_or(launcher)),
        }
    }

    pub fn appid(&self) -> u32 {
        shortcut_appid(&self.exe, &self.name)
    }

    /// The entry's fields, in the order Steam writes them.
    pub fn value(&self) -> Value {
        let s = |k: &str, v: &str| (k.as_bytes().to_vec(), Value::Str(vdf::clean(v)));
        let i = |k: &str, v: i32| (k.as_bytes().to_vec(), Value::I32(v));
        Value::Map(vec![
            i("appid", self.appid() as i32),
            s("AppName", &self.name),
            s("Exe", &self.exe),
            s("StartDir", &self.start_dir),
            s("icon", ""),
            s("ShortcutPath", ""),
            s("LaunchOptions", ""),
            i("IsHidden", 0),
            i("AllowDesktopConfig", 1),
            i("AllowOverlay", 1),
            i("OpenVR", 0),
            i("Devkit", 0),
            s("DevkitGameID", ""),
            i("DevkitOverrideAppID", 0),
            i("LastPlayTime", 0),
            s("FlatpakAppID", ""),
            (b"tags".to_vec(), Value::Map(vec![])),
        ])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Vdf(vdf::Error),
    /// The file parses but is not a shortcuts file (another top-level key, or a non-map list).
    NotShortcuts,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Vdf(e) => write!(f, "shortcuts.vdf is damaged ({e})"),
            Error::NotShortcuts => write!(f, "shortcuts.vdf has an unexpected layout"),
        }
    }
}

/// The person's shortcuts file, parsed: every node kept as it was (unknown fields, other
/// entries, their order), so [`Shortcuts::bytes`] changes only what vmmate added or removed.
#[derive(Debug, Clone, PartialEq)]
pub struct Shortcuts {
    top: Vec<(Vec<u8>, Value)>,
}

impl Shortcuts {
    /// An empty file is an empty list; a damaged one is an error (never overwritten).
    pub fn parse(b: &[u8]) -> Result<Shortcuts, Error> {
        let mut top = vdf::parse(b).map_err(Error::Vdf)?;
        if top.is_empty() {
            top.push((b"shortcuts".to_vec(), Value::Map(vec![])));
        }
        match top.as_slice() {
            [(k, Value::Map(list))]
                if k.eq_ignore_ascii_case(b"shortcuts")
                    && list.iter().all(|(_, v)| matches!(v, Value::Map(_))) =>
            {
                Ok(Shortcuts { top })
            }
            _ => Err(Error::NotShortcuts),
        }
    }

    fn list(&self) -> &Vec<(Vec<u8>, Value)> {
        match &self.top[0].1 {
            Value::Map(l) => l,
            _ => unreachable!("checked in parse"),
        }
    }

    fn list_mut(&mut self) -> &mut Vec<(Vec<u8>, Value)> {
        match &mut self.top[0].1 {
            Value::Map(l) => l,
            _ => unreachable!("checked in parse"),
        }
    }

    pub fn bytes(&self) -> Vec<u8> {
        vdf::write(&self.top)
    }

    pub fn len(&self) -> usize {
        self.list().len()
    }

    pub fn is_empty(&self) -> bool {
        self.list().is_empty()
    }

    /// The `Exe` of every entry, in order.
    pub fn exes(&self) -> Vec<Vec<u8>> {
        self.list()
            .iter()
            .filter_map(|(_, e)| match e {
                Value::Map(m) => match vdf::get(m, "Exe") {
                    Some(Value::Str(s)) => Some(s.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    pub fn has_exe(&self, exe: &str) -> bool {
        self.exes().iter().any(|e| e == exe.as_bytes())
    }

    /// Index of the first entry with this `Exe` and this `appid` (the one vmmate wrote).
    fn find(&self, exe: &str, appid: u32) -> Option<usize> {
        self.list().iter().position(|(_, e)| {
            let Value::Map(m) = e else { return false };
            matches!(vdf::get(m, "Exe"), Some(Value::Str(s)) if s.as_slice() == exe.as_bytes())
                && matches!(vdf::get(m, "appid"), Some(Value::I32(v)) if *v as u32 == appid)
        })
    }

    /// Whether an entry with this `Exe` and `appid` is there.
    pub fn has(&self, exe: &str, appid: u32) -> bool {
        self.find(exe, appid).is_some()
    }

    /// Append `s` unless an entry with its `Exe` is there already (then false).
    pub fn add(&mut self, s: &Shortcut) -> bool {
        if self.has_exe(&s.exe) {
            return false;
        }
        let list = self.list_mut();
        // after the highest numbered key (a file may skip numbers)
        let next = list
            .iter()
            .filter_map(|(k, _)| std::str::from_utf8(k).ok()?.parse::<usize>().ok())
            .max()
            .map_or(0, |m| m + 1)
            .max(list.len());
        let key = next.to_string().into_bytes();
        list.push((key, s.value()));
        true
    }

    /// Remove, for each (`Exe`, `appid`) of `entries`, the first entry with both (one the person
    /// added by hand with the same program stays), then renumber the rest `"0"`.. in order (as
    /// Steam does). The count removed.
    pub fn remove(&mut self, entries: &[(String, u32)]) -> usize {
        let mut n = 0;
        for (exe, appid) in entries {
            if let Some(i) = self.find(exe, *appid) {
                self.list_mut().remove(i);
                n += 1;
            }
        }
        if n > 0 {
            let list = self.list_mut();
            for (i, (k, _)) in list.iter_mut().enumerate() {
                *k = i.to_string().into_bytes();
            }
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_and_shortcut_ids_match_known_values() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
        // Steam ROM Manager's documented example: "\"C:\\x.exe\"" + "x"
        let id = shortcut_appid("\"C:\\x.exe\"", "x");
        assert_eq!(id & 0x8000_0000, 0x8000_0000);
        assert_eq!(id, crc32(b"\"C:\\x.exe\"x") | 0x8000_0000);
    }

    #[test]
    fn add_and_remove_keep_the_persons_entries_byte_for_byte() {
        // a file the person has: one entry with a field vmmate does not know
        let theirs = Value::Map(vec![
            (b"appid".to_vec(), Value::I32(-5)),
            (b"AppName".to_vec(), Value::Str(b"Emu".to_vec())),
            (
                b"Exe".to_vec(),
                Value::Str(b"\"/Applications/Emu.app\"".to_vec()),
            ),
            (b"sortas".to_vec(), Value::Str(b"emu".to_vec())),
            (
                b"tags".to_vec(),
                Value::Map(vec![(b"0".to_vec(), Value::Str(b"fav".to_vec()))]),
            ),
        ]);
        let orig = vdf::write(&[(
            b"shortcuts".to_vec(),
            Value::Map(vec![(b"0".to_vec(), theirs)]),
        )]);
        let mut s = Shortcuts::parse(&orig).unwrap();
        assert_eq!(s.bytes(), orig);
        let a = Shortcut::for_launcher(
            "Spacewar",
            std::path::Path::new("/Users/p/Applications/vmmate/Spacewar.app"),
        );
        assert_eq!(a.exe, "\"/Users/p/Applications/vmmate/Spacewar.app\"");
        assert_eq!(a.start_dir, "\"/Users/p/Applications/vmmate\"");
        assert!(s.add(&a));
        assert!(!s.add(&a), "idempotent");
        assert_eq!(s.len(), 2);
        let back = Shortcuts::parse(&s.bytes()).unwrap();
        assert_eq!(back, s);
        let b = Shortcut::for_launcher(
            "Other",
            std::path::Path::new("/Users/p/Applications/vmmate/Other.app"),
        );
        assert!(s.add(&b));
        assert_eq!(s.remove(&[(a.exe.clone(), a.appid())]), 1);
        // the person's entry is unchanged, the last one renumbered to "1"
        let top = vdf::parse(&s.bytes()).unwrap();
        let Value::Map(list) = &top[0].1 else {
            panic!("list")
        };
        assert_eq!(list[1].0, b"1");
        assert_eq!(s.remove(&[(b.exe.clone(), b.appid())]), 1);
        assert_eq!(s.bytes(), orig);
    }

    #[test]
    fn removal_takes_only_vmmates_entry_not_a_hand_added_duplicate() {
        let a = Shortcut::for_launcher("G", std::path::Path::new("/A/G.app"));
        let mut s = Shortcuts::parse(b"").unwrap();
        assert!(s.add(&a));
        // the person adds the same program by hand under another name (another appid), and once
        // more under the same name (the same appid)
        let mut theirs = Shortcut::for_launcher("Mine", std::path::Path::new("/A/G.app"));
        let mut v = theirs.value();
        let list = s.list_mut();
        list.push((b"1".to_vec(), v.clone()));
        theirs.name = "G".into();
        v = theirs.value();
        list.push((b"2".to_vec(), v));
        assert_eq!(s.remove(&[(a.exe.clone(), a.appid())]), 1);
        assert_eq!(s.len(), 2);
        assert!(s.has(&a.exe, a.appid()), "the same-named duplicate stays");
        let other = Shortcut::for_launcher("Mine", std::path::Path::new("/A/G.app"));
        assert!(s.has(&other.exe, other.appid()));
        assert_eq!(s.remove(&[(a.exe.clone(), 7)]), 0);
    }

    #[test]
    fn the_entry_has_steams_fields() {
        let a = Shortcut::for_launcher("G\0x", std::path::Path::new("/A/G.app"));
        let Value::Map(m) = a.value() else {
            panic!("map")
        };
        assert_eq!(vdf::get(&m, "appid"), Some(&Value::I32(a.appid() as i32)));
        assert_eq!(vdf::get(&m, "AppName"), Some(&Value::Str(b"Gx".to_vec())));
        assert_eq!(vdf::get(&m, "AllowOverlay"), Some(&Value::I32(1)));
        assert!(matches!(vdf::get(&m, "tags"), Some(Value::Map(t)) if t.is_empty()));
    }

    #[test]
    fn empty_damaged_and_foreign_files() {
        assert!(Shortcuts::parse(b"").unwrap().is_empty());
        assert_eq!(
            Shortcuts::parse(b"\x00shortcuts\x00\x08\x08")
                .unwrap()
                .bytes(),
            b"\x00shortcuts\x00\x08\x08"
        );
        assert_eq!(
            Shortcuts::parse(b"").unwrap().bytes(),
            b"\x00shortcuts\x00\x08\x08"
        );
        assert!(matches!(
            Shortcuts::parse(b"\x00shortcuts\x00"),
            Err(Error::Vdf(_))
        ));
        let other = vdf::write(&[(b"other".to_vec(), Value::Map(vec![]))]);
        assert_eq!(Shortcuts::parse(&other), Err(Error::NotShortcuts));
        let flat = vdf::write(&[(
            b"shortcuts".to_vec(),
            Value::Map(vec![(b"0".to_vec(), Value::I32(1))]),
        )]);
        assert_eq!(Shortcuts::parse(&flat), Err(Error::NotShortcuts));
    }

    #[test]
    fn a_new_entry_goes_after_the_highest_key() {
        let top = vdf::write(&[(
            b"shortcuts".to_vec(),
            Value::Map(vec![
                (b"0".to_vec(), Value::Map(vec![])),
                (b"2".to_vec(), Value::Map(vec![])),
            ]),
        )]);
        let mut s = Shortcuts::parse(&top).unwrap();
        assert!(s.add(&Shortcut::for_launcher(
            "G",
            std::path::Path::new("/A/G.app")
        )));
        let t = vdf::parse(&s.bytes()).unwrap();
        let Value::Map(list) = &t[0].1 else {
            panic!("list")
        };
        assert_eq!(list[2].0, b"3");
    }
}
