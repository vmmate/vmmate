// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/services/services.c
//   Copyright 2007 Google (Mikolaj Zalewski)
// - programs/services/utils.c
//   Copyright 2007 Google (Mikolaj Zalewski)
//! A service's registry values <-> its configuration (`HKLM\System\CurrentControlSet\
//! Services\<name>`), with Wine's rules: a missing value is empty, a value of the wrong
//! type makes the service unusable (skipped, logged), REG_EXPAND_SZ paths are expanded.
//! Pure: the registry I/O is the caller's.

use crate::scm::{Config, Service, W, validate_config};

pub const REG_SZ: u32 = 1;
pub const REG_EXPAND_SZ: u32 = 2;
pub const REG_BINARY: u32 = 3;
pub const REG_DWORD: u32 = 4;
pub const REG_MULTI_SZ: u32 = 7;

/// A registry value: type and raw data.
pub type Value = (u32, Vec<u8>);

fn utf16(b: &[u8]) -> W {
    let mut v: W = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    if let Some(n) = v.iter().position(|&c| c == 0) {
        v.truncate(n);
    }
    v
}

fn string(v: Option<Value>, expand: bool, ex: &dyn Fn(&[u16]) -> W) -> Result<Option<W>, ()> {
    match v {
        None => Ok(None),
        Some((REG_SZ, d)) => Ok(Some(utf16(&d))),
        Some((REG_EXPAND_SZ, d)) if expand => Ok(Some(ex(&utf16(&d)))),
        Some(_) => Err(()),
    }
}

fn multi(v: Option<Value>, allow_single: bool) -> Result<Vec<W>, ()> {
    match v {
        None => Ok(vec![]),
        Some((t, d)) if t == REG_MULTI_SZ || (t == REG_SZ && allow_single) => {
            let u: Vec<u16> = d
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            Ok(u.split(|&c| c == 0)
                .take_while(|s| !s.is_empty())
                .map(|s| s.to_vec())
                .collect())
        }
        Some(_) => Err(()),
    }
}

fn dword(v: Option<Value>) -> Result<u32, ()> {
    match v {
        None => Ok(0),
        Some((REG_DWORD | REG_BINARY, d)) if d.len() == 4 => {
            Ok(u32::from_le_bytes(d.try_into().unwrap()))
        }
        Some(_) => Err(()),
    }
}

/// Build a service from its key's values (`get(name)`), `expand` expanding environment
/// variables. Ok(None): the key has no service type (an app only wrote settings there).
pub fn load(
    name: W,
    get: &dyn Fn(&str) -> Option<Value>,
    expand: &dyn Fn(&[u16]) -> W,
) -> Result<Option<Service>, String> {
    let bad = |what: &str| format!("bad {what} value");
    let c = Config {
        binary_path: string(get("ImagePath"), true, expand).map_err(|_| bad("ImagePath"))?,
        group: string(get("Group"), false, expand).map_err(|_| bad("Group"))?,
        start_name: string(get("ObjectName"), true, expand).map_err(|_| bad("ObjectName"))?,
        display_name: string(get("DisplayName"), false, expand).map_err(|_| bad("DisplayName"))?,
        description: string(get("Description"), false, expand).map_err(|_| bad("Description"))?,
        depend_services: multi(get("DependOnService"), true).map_err(|_| bad("DependOnService"))?,
        depend_groups: multi(get("DependOnGroup"), false).map_err(|_| bad("DependOnGroup"))?,
        service_type: dword(get("Type")).map_err(|_| bad("Type"))?,
        start_type: dword(get("Start")).map_err(|_| bad("Start"))?,
        error_control: dword(get("ErrorControl")).map_err(|_| bad("ErrorControl"))?,
        tag: dword(get("Tag")).map_err(|_| bad("Tag"))?,
        preshutdown_timeout: dword(get("PreshutdownTimeout"))
            .map_err(|_| bad("PreshutdownTimeout"))?,
        wow64: dword(get("WOW64")) == Ok(1),
        delayed_autostart: dword(get("DelayedAutoStart")) == Ok(1),
        machine: 0,
    };
    if c.service_type == 0 {
        return Ok(None);
    }
    let mut c = c;
    if !validate_config(&mut c) {
        return Err("invalid configuration".into());
    }
    Ok(Some(Service::new(name, c)))
}

fn sz(s: &[u16]) -> Vec<u8> {
    let mut b: Vec<u8> = s.iter().flat_map(|c| c.to_le_bytes()).collect();
    b.extend_from_slice(&[0, 0]);
    b
}

fn msz(list: &[W]) -> Vec<u8> {
    let mut b = Vec::new();
    for s in list {
        b.extend(sz(s));
    }
    b.extend_from_slice(&[0, 0]);
    b
}

/// What saving a service writes: (value name, Some(value)) or (name, None) = delete.
pub fn save(s: &Service) -> Vec<(&'static str, Option<Value>)> {
    let c = &s.config;
    let st = |v: &Option<W>, t: u32| v.as_ref().map(|x| (t, sz(x)));
    let ms = |v: &[W]| (!v.is_empty()).then(|| (REG_MULTI_SZ, msz(v)));
    let dw = |v: u32| Some((REG_DWORD, v.to_le_bytes().to_vec()));
    let mut out = vec![
        ("DisplayName", st(&c.display_name, REG_SZ)),
        ("ImagePath", st(&c.binary_path, REG_EXPAND_SZ)),
        ("Group", st(&c.group, REG_SZ)),
        ("ObjectName", st(&c.start_name, REG_SZ)),
        ("Description", st(&c.description, REG_SZ)),
        ("DependOnService", ms(&c.depend_services)),
        ("DependOnGroup", ms(&c.depend_groups)),
        ("Start", dw(c.start_type)),
        ("ErrorControl", dw(c.error_control)),
        ("Type", dw(c.service_type)),
        ("PreshutdownTimeout", dw(c.preshutdown_timeout)),
        (
            "DelayedAutoStart",
            c.delayed_autostart
                .then(|| (REG_DWORD, 1u32.to_le_bytes().to_vec())),
        ),
        (
            "Tag",
            (c.tag != 0).then(|| (REG_DWORD, c.tag.to_le_bytes().to_vec())),
        ),
    ];
    if c.wow64 {
        out.push(("WOW64", dw(1)));
    }
    out
}

/// Registry `Control` timeouts are REG_SZ decimal numbers (Wine reads them that way).
pub fn ms_value(v: Option<Value>) -> Option<u32> {
    match v? {
        (REG_SZ, d) => String::from_utf16_lossy(&utf16(&d))
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&n| n != 0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ndr::w;
    use std::collections::BTreeMap;

    fn val_sz(t: u32, s: &str) -> Value {
        (t, sz(&w(s)))
    }

    #[test]
    fn load_like_wine() {
        let mut m: BTreeMap<&str, Value> = BTreeMap::new();
        m.insert(
            "ImagePath",
            val_sz(REG_EXPAND_SZ, "%SystemRoot%\\system32\\rpcss.exe"),
        );
        m.insert("DisplayName", val_sz(REG_SZ, "Remote Procedure Call (RPC)"));
        m.insert("Type", (REG_DWORD, 0x10u32.to_le_bytes().to_vec()));
        m.insert("Start", (REG_DWORD, 3u32.to_le_bytes().to_vec()));
        m.insert("DependOnService", val_sz(REG_SZ, "Tcpip"));
        let expand = |s: &[u16]| {
            let t = String::from_utf16_lossy(s).replace("%SystemRoot%", "C:\\windows");
            w(&t)
        };
        let get = |k: &str| m.get(k).cloned();
        let s = load(w("RpcSs"), &get, &expand).unwrap().unwrap();
        assert_eq!(
            s.config.binary_path,
            Some(w("C:\\windows\\system32\\rpcss.exe"))
        );
        assert_eq!(s.config.start_name, Some(w("LocalSystem")));
        assert_eq!(s.config.depend_services, [w("Tcpip")]);
        assert!(s.hosted);
        // Round trip through what `save` writes.
        let saved: BTreeMap<&str, Value> = save(&s)
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect();
        let again = load(w("RpcSs"), &|k| saved.get(k).cloned(), &expand)
            .unwrap()
            .unwrap();
        assert_eq!(again.config, s.config);
        assert!(!saved.contains_key("Tag") && !saved.contains_key("WOW64"));
        // Wrong types make the service unusable; no Type means "not a service".
        m.insert("Start", val_sz(REG_SZ, "3"));
        assert!(load(w("RpcSs"), &|k| m.get(k).cloned(), &expand).is_err());
        assert_eq!(
            load(w("Tcpip"), &|_| None, &expand)
                .unwrap()
                .map(|s| s.name),
            None
        );
        // A Win32 service without an image is invalid.
        let only_type =
            |k: &str| (k == "Type").then(|| (REG_DWORD, 0x10u32.to_le_bytes().to_vec()));
        assert!(load(w("X"), &only_type, &expand).is_err());
    }

    #[test]
    fn timeouts_are_decimal_strings() {
        assert_eq!(ms_value(Some(val_sz(REG_SZ, "30000"))), Some(30000));
        assert_eq!(ms_value(Some(val_sz(REG_SZ, "0"))), None);
        assert_eq!(ms_value(Some((REG_DWORD, vec![1, 0, 0, 0]))), None);
        assert_eq!(ms_value(None), None);
    }
}
