// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Registry hive files: Windows' regf format behind NtSaveKey, NtLoadKey and
//! NtRestoreKey. Wine reads and writes only its own `.reg` text there, and its NtRestoreKey is a
//! stub, so an app that stages its registry in a file and restores it, such as Office's installer,
//! got an empty key.
//!
//! The format code is vmmate-regf (LGPL-2.1-or-later): a strict
//! reader (every offset, length and count bounded, no recursion on file data, fuzzed) and a fresh
//! serialiser. This file only maps between its in-memory `Hive` and the server's keys:
//! - import: the file's root values go into the target key, each nk becomes one key created with
//!   `create_key_object` (one name per level, never split at `\`; links not followed), with its
//!   class, last write time, symlink flag, values and security descriptor; names the server cannot
//!   hold are skipped and counted. Nothing is created or deleted before the whole file parsed.
//! - export: the key's subtree without its volatile keys (as Wine's save skips them), each key's
//!   descriptor or the server's default key descriptor (what a query of the key returns).

use super::*;
use vmmate_regf::hive::{Hive, KeyId as HKey, ROOT as HROOT};
use vmmate_regf::{err as werr, read, regf as rf, sd as wsd, write};

pub const STATUS_REGISTRY_CORRUPT: u32 = 0xc000_014c;
pub const STATUS_INSUFFICIENT_RESOURCES: u32 = 0xc000_009a;

/// The biggest hive file NtLoadKey/NtRestoreKey take (Windows' own hives are a few hundred MB at most):
/// a bigger one gets STATUS_INSUFFICIENT_RESOURCES before any parse or allocation for it.
pub const MAX_HIVE_FILE: usize = 512 << 20;

/// Keys a save left out: their count and the first one's name.
type Skipped = Option<(u32, Vec<u16>)>;

/// NtRestoreKey flags (winnt.h REG_*).
pub const REG_WHOLE_HIVE_VOLATILE: u32 = 0x1;
pub const REG_REFRESH_HIVE: u32 = 0x2;
pub const REG_NO_LAZY_FLUSH: u32 = 0x4;
pub const REG_FORCE_RESTORE: u32 = 0x8;
pub const RESTORE_FLAGS: u32 =
    REG_WHOLE_HIVE_VOLATILE | REG_REFRESH_HIVE | REG_NO_LAZY_FLUSH | REG_FORCE_RESTORE;

/// NtSaveKeyEx's REG_LATEST_FORMAT (winnt.h); 0 (NtSaveKey) and REG_STANDARD_FORMAT 1 save 1.3.
pub const REG_LATEST_FORMAT: u32 = 2;

/// The text a Wine `.reg` file starts with (`load_keys`).
const WINE_TEXT: &[u8] = b"WINE REGISTRY Version 2";

/// Content kind of a file handed to NtLoadKey/NtRestoreKey.
pub fn is_regf(content: &[u8]) -> bool {
    content.starts_with(b"regf")
}

/// `VMMATE_SRV_SAVE_TEXT=1`: NtSaveKey writes Wine's text again (escape hatch).
fn save_text() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VMMATE_SRV_SAVE_TEXT").is_some_and(|v| v == "1"))
}

/// The hive minor version a save format asks for.
pub fn minor_for_format(format: u32) -> u32 {
    // 1.5 (lh lists, Windows XP on) for REG_LATEST_FORMAT, else the standard 1.3 (lf lists)
    if format & REG_LATEST_FORMAT != 0 {
        5
    } else {
        3
    }
}

/// Parses a regf file: corrupt -> STATUS_REGISTRY_CORRUPT, out of memory -> resources.
pub fn parse(content: &[u8]) -> Result<Hive, u32> {
    read::parse(content).map_err(|_| STATUS_REGISTRY_CORRUPT)
}

fn win32_to_status(e: u32) -> u32 {
    match e {
        werr::NOT_ENOUGH_MEMORY => STATUS_NO_MEMORY,
        werr::INVALID_PARAMETER => STATUS_INVALID_PARAMETER,
        _ => STATUS_INSUFFICIENT_RESOURCES,
    }
}

fn filetime_to_modif(t: u64, now: i64) -> i64 {
    match i64::try_from(t) {
        Ok(0) | Err(_) => now,
        Ok(m) => m,
    }
}

/// A hive's self-relative SECURITY_DESCRIPTOR (Windows layout: offsets) as the server keeps
/// descriptors (Wine's `struct security_descriptor`: control, then the four lengths, then owner,
/// group, SACL, DACL in that order); `None` when it is not a valid descriptor.
pub fn sd_from_windows(b: &[u8]) -> Option<Vec<u8>> {
    let p = wsd::parse(b)?;
    let control = u32::from(p.control & !wsd::SE_SELF_RELATIVE);
    let parts = [&p.owner, &p.group, &p.sacl, &p.dacl];
    let mut out = control.to_le_bytes().to_vec();
    for part in parts {
        out.extend_from_slice(&(part.as_ref().map_or(0, Vec::len) as u32).to_le_bytes());
    }
    for part in parts.into_iter().flatten() {
        out.extend_from_slice(part);
    }
    sec::sd_is_valid(&out).then_some(out)
}

/// The server's descriptor in a hive's self-relative layout (canonical, as the writer wants it).
pub fn sd_to_windows(b: &[u8]) -> Option<Vec<u8>> {
    if !sec::sd_is_valid(b) {
        return None;
    }
    let d = sec::Sd::parse(b)?;
    let present =
        |on: bool, part: Option<&[u8]>| on.then(|| part.map(<[u8]>::to_vec).unwrap_or_default());
    let p = wsd::Parts {
        control: (d.control & 0xffff) as u16,
        owner: d.owner.map(<[u8]>::to_vec),
        group: d.group.map(<[u8]>::to_vec),
        sacl: present(d.sacl_present(), d.sacl),
        dacl: present(d.dacl_present(), d.dacl),
    };
    Some(wsd::build(&p))
}

/// What an import skipped (names the server cannot hold), for the tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Import {
    pub keys: u32,
    pub values: u32,
    pub skipped_keys: u32,
    pub skipped_values: u32,
}

impl Reg {
    /// The values of hive key `hk` into server key `key` (a value of the same name is replaced).
    fn import_values(&mut self, key: KeyId, h: &Hive, hk: HKey, st: &mut Import) {
        for v in &h.key(hk).values {
            if v.name.len() > MAX_VALUE_LEN {
                st.skipped_values += 1;
                continue;
            }
            let data = (!v.data.is_empty()).then(|| self.sh8(&v.data));
            let (found, index) = self.find_value(key, &v.name);
            match found {
                Some(i) => {
                    let val = &mut self.km(key).values_mut()[i];
                    val.ty = v.ty;
                    val.data = data;
                }
                None => {
                    let name = self.sh16(&v.name);
                    grow_snug(self.km(key).values_mut());
                    self.km(key).values_mut().insert(
                        index,
                        Value {
                            name,
                            ty: v.ty,
                            data,
                        },
                    );
                }
            }
            st.values += 1;
        }
    }

    /// The parsed hive's root values and subkeys into `target` (which keeps its own name, class
    /// and descriptor). Iterative: the reader bounds the depth, but no recursion on file data.
    /// `with_sd`: the hive's descriptors are kept (a regf file); a hive built from Wine's text has
    /// none, so its keys keep the server's default as the text load gives them. Only keys the import
    /// creates get the file's class, last write, symlink flag and descriptor; a key that already
    /// existed (OBJ_OPENIF) keeps its own and only takes the values.
    pub fn import_hive(
        &mut self,
        target: KeyId,
        h: &Hive,
        volatile: bool,
        with_sd: bool,
    ) -> Import {
        let mut st = Import::default();
        self.import_values(target, h, HROOT, &mut st);
        // (a volatile target only takes volatile children: STATUS_CHILD_MUST_BE_VOLATILE)
        let volatile = volatile || self.k(target).flags & KEY_VOLATILE != 0;
        let options = if volatile { REG_OPTION_VOLATILE } else { 0 };
        let mut stack: Vec<(HKey, KeyId)> = vec![(HROOT, target)];
        while let Some((hk, sk)) = stack.pop() {
            for &c in &h.key(hk).children {
                let ck = h.key(c);
                if !ck.alive {
                    continue;
                }
                let name = &ck.name;
                if name.is_empty() || name.len() > MAX_NAME_LEN || name.contains(&(b'\\' as u16)) {
                    st.skipped_keys += 1;
                    continue;
                }
                let modif = filetime_to_modif(ck.last_write, self.now);
                // OBJ_OPENLINK: a link key of the target (or one this import made) is never
                // followed into another part of the registry
                self.clear_error();
                let made = self.create_key_object(
                    Some(sk),
                    name,
                    OBJ_OPENIF | OBJ_OPENLINK,
                    options,
                    modif,
                    None,
                    None,
                );
                let existed = self.err == STATUS_OBJECT_NAME_EXISTS;
                self.clear_error();
                let Some(nk) = made else {
                    st.skipped_keys += 1;
                    continue;
                };
                if !existed {
                    let k = self.km(nk);
                    k.modif = modif;
                    k.set_class(ck.class.clone().filter(|c| !c.is_empty()));
                    if ck.flags & rf::KEY_SYM_LINK != 0 {
                        k.flags |= KEY_SYMLINK;
                    }
                    if with_sd
                        && let Some(sd) = h
                            .sds
                            .get(ck.sd as usize)
                            .and_then(|s| sd_from_windows(&s.bytes))
                    {
                        self.km(nk).set_sd(Some(sd));
                    }
                }
                self.import_values(nk, h, c, &mut st);
                st.keys += 1;
                stack.push((c, nk));
            }
        }
        // (load_keys changes keys without touching them: the mirror and watchers are told once)
        self.vmm_reset();
        let linked = self.watched_links();
        self.note_change(layout::CHG_ALL | linked);
        st
    }

    /// The subtree of `key` as a regf hive of minor version `minor`.
    pub fn export_hive(&self, key: KeyId, minor: u32) -> Result<Vec<u8>, u32> {
        let (h, skipped) = self.build_hive(key, true)?;
        if let Some((n, first)) = skipped {
            eprintln!(
                "vmmate-server: NtSaveKey left out {n} key(s) regf cannot hold (a name over the format's \
                 limits, too deep, or two names its case table folds together), first '{}'",
                String::from_utf16_lossy(&first)
            );
        }
        write::serialize(&h, minor).map_err(win32_to_status)
    }

    /// The subtree of `key` (its volatile and deleted keys left out) as an in-memory hive, with each
    /// key's descriptor when `with_sd`; plus how many keys regf could not take and the first name.
    fn build_hive(&self, key: KeyId, with_sd: bool) -> Result<(Hive, Skipped), u32> {
        fn class_of(k: &Key) -> Option<Vec<u16>> {
            // (a class loaded from Wine's text keeps the 0 parse_strW counts)
            k.class()
                .map(|c| c.strip_suffix(&[0]).unwrap_or(c).to_vec())
        }
        fn sd_of(k: &Key, default: &[u8]) -> Vec<u8> {
            k.sd()
                .and_then(|s| sd_to_windows(s))
                .unwrap_or_else(|| default.to_vec())
        }
        let default = sd_to_windows(&sec::key_default_sd()).unwrap_or_else(wsd::default_root_sd);
        let mut h = Hive::new();
        let k = self.k(key);
        let name: &[u16] = k.name.as_deref().unwrap_or(&[]);
        // a root name over the format's limit (none of the server's are) is cut, not refused
        let name = &name[..name.len().min(rf::MAX_KEY_NAME)];
        h.set_root(
            name,
            class_of(k).as_deref(),
            k.modif.max(0) as u64,
            with_sd.then(|| sd_of(k, &default)).as_deref(),
        )
        .map_err(win32_to_status)?;
        let mut skipped: Skipped = None;
        let mut stack: Vec<(KeyId, HKey)> = vec![(key, HROOT)];
        while let Some((sk, hk)) = stack.pop() {
            let k = self.k(sk);
            for v in k.values.iter() {
                h.set_value(hk, &v.name, v.ty, v.data.as_deref().unwrap_or(&[]))
                    .map_err(win32_to_status)?;
            }
            h.set_last_write(hk, k.modif.max(0) as u64)
                .map_err(win32_to_status)?;
            for &s in k.subkeys.iter() {
                let c = self.k(s);
                if c.flags & (KEY_VOLATILE | KEY_DELETED) != 0 {
                    continue;
                }
                let Some(cname) = c.name.as_deref() else {
                    continue;
                };
                let flags = if c.flags & KEY_SYMLINK != 0 {
                    rf::KEY_SYM_LINK
                } else {
                    0
                };
                match h.add_key(
                    hk,
                    cname,
                    class_of(c).as_deref(),
                    c.modif.max(0) as u64,
                    flags,
                    with_sd.then(|| sd_of(c, &default)).as_deref(),
                ) {
                    Ok(nh) => stack.push((s, nh)),
                    // a name regf cannot hold, or two names one case table folds together and
                    // the other does not: that branch is left out, the save goes on
                    Err(werr::INVALID_PARAMETER | werr::ALREADY_EXISTS) => match &mut skipped {
                        Some((n, _)) => *n += 1,
                        None => skipped = Some((1, cname.to_vec())),
                    },
                    Err(e) => return Err(win32_to_status(e)),
                }
            }
        }
        Ok((h, skipped))
    }

    /// Wine's text `content` as an in-memory hive, read the way NtLoadKey reads it into `target`
    /// (same key-name prefix), but into a detached scratch key, so nothing of the registry changes.
    /// Any line the reader logs as malformed, or a key it cannot create: STATUS_REGISTRY_CORRUPT.
    fn parse_text_hive(&mut self, target: KeyId, content: &[u8]) -> Result<Hive, u32> {
        let first = content.split(|&c| c == b'\n').find_map(|l| {
            let l = l.strip_suffix(b"\r").unwrap_or(l);
            let t = &l[l.iter().position(|&c| !is_space(c)).unwrap_or(l.len())..];
            t.strip_prefix(b"[")
        });
        let prefix = first.map_or(0, |l| self.get_prefix_len(target, l, None, 0));
        let name = self.sh16(&[]);
        let tmp = self.alloc_key(name, self.now);
        let errors = READ_ERRORS.with(std::cell::Cell::get);
        self.clear_error();
        self.load_keys(tmp, None, content, prefix);
        let bad = self.err != 0 || READ_ERRORS.with(std::cell::Cell::get) != errors;
        let built = if bad {
            Err(STATUS_REGISTRY_CORRUPT)
        } else {
            self.build_hive(tmp, false).map(|(h, _)| h)
        };
        // the scratch tree is unlinked: destroying its root destroys every key the load made
        self.km(tmp).name = None;
        self.maybe_destroy(tmp);
        self.clear_error();
        built
    }

    /// NtSaveKey's file: regf (`format` as NtSaveKeyEx's), or Wine's text with the escape hatch.
    pub fn save_key_file(&mut self, key: KeyId, format: u32) -> Vec<u8> {
        if save_text() {
            return self.save_all_subkeys(key);
        }
        match self.export_hive(key, minor_for_format(format)) {
            Ok(b) => b,
            Err(e) => {
                self.set_error(e);
                Vec::new()
            }
        }
    }

    /// NtLoadKey's content into a new key: regf is parsed first (a corrupt file creates no key);
    /// `create` makes the key once the content is known to be good.
    pub fn load_key_file(
        &mut self,
        content: &[u8],
        create: impl FnOnce(&mut Self) -> Option<KeyId>,
    ) {
        if content.len() > MAX_HIVE_FILE {
            self.set_error(STATUS_INSUFFICIENT_RESOURCES);
            return;
        }
        if is_regf(content) {
            let h = match parse(content) {
                Ok(h) => h,
                Err(e) => {
                    self.set_error(e);
                    return;
                }
            };
            if self.keys.try_reserve(h.keys.len()).is_err() {
                self.set_error(STATUS_INSUFFICIENT_RESOURCES);
                return;
            }
            if let Some(key) = create(self) {
                // (create's status, e.g. STATUS_OBJECT_NAME_EXISTS, is the reply's, as for text)
                let e = self.err;
                self.import_hive(key, &h, false, true);
                self.err = e;
            }
        } else if let Some(key) = create(self) {
            self.load_keys(key, None, content, -1);
            self.vmm_reset(); // load_keys changes keys without touching them
            let linked = self.watched_links();
            self.note_change(layout::CHG_ALL | linked);
        }
    }

    /// NtRestoreKey: `key`'s values and subkeys replaced by the file's root (regf or Wine text).
    /// All or nothing: the whole file is parsed (Wine text into a detached scratch tree) and every
    /// key of the subtree checked before anything is deleted. Without REG_FORCE_RESTORE a key of the
    /// subtree with an open handle refuses (STATUS_CANNOT_DELETE); REG_WHOLE_HIVE_VOLATILE (or a
    /// volatile `key`) makes the restored keys volatile.
    pub fn restore_key(&mut self, key: KeyId, flags: u32, content: &[u8]) {
        if flags & !RESTORE_FLAGS != 0 {
            self.set_error(STATUS_INVALID_PARAMETER);
            return;
        }
        if content.len() > MAX_HIVE_FILE {
            self.set_error(STATUS_INSUFFICIENT_RESOURCES);
            return;
        }
        let kf = self.k(key).flags;
        if kf & KEY_DELETED != 0 {
            self.set_error(STATUS_KEY_DELETED);
            return;
        }
        if kf & KEY_PREDEF != 0 {
            self.set_error(STATUS_INVALID_HANDLE);
            return;
        }
        let (hive, with_sd) = if is_regf(content) {
            match parse(content) {
                Ok(h) => (h, true),
                Err(e) => {
                    self.set_error(e);
                    return;
                }
            }
        } else if content
            .split(|&c| c == b'\n')
            .next()
            .is_some_and(|l| l.strip_suffix(b"\r").unwrap_or(l) == WINE_TEXT)
        {
            match self.parse_text_hive(key, content) {
                Ok(h) => (h, false),
                Err(e) => {
                    self.set_error(e);
                    return;
                }
            }
        } else {
            self.set_error(STATUS_NOT_REGISTRY_FILE);
            return;
        };
        // every check delete_key makes, before the first delete (a refusal halfway would leave
        // half the subtree gone): open handles (unless forced) and predefined keys
        let force = flags & REG_FORCE_RESTORE != 0;
        let mut stack: Vec<KeyId> = self.k(key).subkeys.to_vec();
        while let Some(s) = stack.pop() {
            let k = self.k(s);
            if k.flags & KEY_DELETED != 0 {
                continue;
            }
            if k.flags & KEY_PREDEF != 0 {
                self.set_error(STATUS_INVALID_HANDLE);
                return;
            }
            // (every process's deferred closes are applied first: dq.rs looks_at_others)
            if !force && k.handle_count > 0 {
                self.set_error(STATUS_CANNOT_DELETE);
                return;
            }
            stack.extend(k.subkeys.iter().copied());
        }
        if self.keys.try_reserve(hive.keys.len()).is_err() {
            self.set_error(STATUS_INSUFFICIENT_RESOURCES);
            return;
        }
        while let Some(&last) = self.k(key).subkeys.last() {
            if !self.delete_key(last, true) {
                return; // (not reached: the walk above made delete_key's checks)
            }
        }
        if !self.k(key).values.is_empty() {
            self.km(key).values_mut().clear();
        }
        let volatile = flags & REG_WHOLE_HIVE_VOLATILE != 0;
        self.import_hive(key, &hive, volatile, with_sd);
        self.clear_error();
        self.touch_key(key, REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET);
    }

    /// The key a handle of `pid` names (tests).
    #[cfg(test)]
    pub fn handle_key_for_test(&mut self, pid: u32, h: u32) -> Option<KeyId> {
        self.get_hkey_obj(pid, h, 0)
    }
}
