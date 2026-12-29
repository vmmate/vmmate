// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-regf/LICENSE)
//! The in-memory hive: an arena of keys (children kept sorted by upcased name, so a lookup is a
//! binary search), values in insertion order, and security descriptors deduplicated by their
//! canonical bytes with reference counts. Parsed whole from a file (`read`), written fresh by
//! `write`: no cell allocator, free lists or fragmentation to maintain.
//!
//! Every operation returns a Win32 error code on failure, as the OR* exports do.

use std::collections::HashMap;

use crate::err;
use crate::regf::{self, MAX_DEPTH, MAX_KEY_NAME, MAX_VALUE_NAME};
use crate::sd;

pub type KeyId = u32;
pub const ROOT: KeyId = 0;
const NONE: u32 = u32::MAX;

#[derive(Clone, Debug)]
pub struct Value {
    pub name: Vec<u16>,
    pub uname: Vec<u16>,
    pub ty: u32,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Key {
    pub name: Vec<u16>,
    /// `name` upcased: the sort and lookup key.
    pub uname: Vec<u16>,
    pub class: Option<Vec<u16>>,
    pub last_write: u64,
    /// nk flags kept from a parsed key or set at creation (KEY_SYM_LINK, ...), without the
    /// ones the writer computes (`regf::KEY_FLAGS_COMPUTED`).
    pub flags: u16,
    /// CM_KEY_NODE UserFlags (bits 16-19 of the max-name field: the Wow64 flags).
    pub user_flags: u8,
    /// CM_KEY_NODE VirtControlFlags (bits 20-23: REG_KEY_DONT_VIRTUALIZE 2,
    /// REG_KEY_DONT_SILENT_FAIL 4, REG_KEY_RECURSE_FLAG 8).
    pub virt_flags: u8,
    /// CM_KEY_NODE Debug (bits 24-31).
    pub debug: u8,
    pub sd: u32,
    pub parent: KeyId,
    pub children: Vec<KeyId>,
    pub values: Vec<Value>,
    pub alive: bool,
    /// Open key handles naming this key (api.rs): a deleted key's slot is reused only at 0.
    pub handles: u32,
}

#[derive(Clone, Debug)]
pub struct Sd {
    pub bytes: Vec<u8>,
    pub refs: u32,
}

#[derive(Clone, Debug)]
pub struct Hive {
    pub keys: Vec<Key>,
    pub sds: Vec<Sd>,
    sd_index: HashMap<Vec<u8>, u32>,
    free_sds: Vec<u32>,
    /// Deleted keys no handle names: their arena slots are reused by `push_key`.
    free_keys: Vec<KeyId>,
}

/// What ORQueryInfoKey reports (lengths in UTF-16 units, data in bytes).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyInfo {
    pub subkeys: u32,
    pub max_subkey_len: u32,
    pub max_class_len: u32,
    pub values: u32,
    pub max_value_name_len: u32,
    pub max_value_len: u32,
    pub sd_len: u32,
    pub last_write: u64,
}

/// A caller-sized copy that fails with ERROR_NOT_ENOUGH_MEMORY instead of aborting.
fn copy(data: &[u8]) -> Result<Vec<u8>, u32> {
    let mut v = Vec::new();
    v.try_reserve_exact(data.len())
        .map_err(|_| err::NOT_ENOUGH_MEMORY)?;
    v.extend_from_slice(data);
    Ok(v)
}

fn cmp_names(a: &[u16], b: &[u16]) -> std::cmp::Ordering {
    a.cmp(b)
}

/// Splits a subkey path into components: a leading backslash is ERROR_BAD_PATHNAME (as
/// RegOpenKeyEx), empty components between backslashes are skipped.
fn components(path: &[u16]) -> Result<Vec<&[u16]>, u32> {
    if path.first() == Some(&u16::from(b'\\')) {
        return Err(err::BAD_PATHNAME);
    }
    let mut out = Vec::new();
    for c in path.split(|&u| u == u16::from(b'\\')) {
        if c.is_empty() {
            continue;
        }
        if c.len() > MAX_KEY_NAME {
            return Err(err::INVALID_PARAMETER);
        }
        out.push(c);
    }
    Ok(out)
}

impl Hive {
    /// ORCreateHive's hive: the root key "ROOT" with [`sd::default_root_sd`].
    #[must_use]
    pub fn new() -> Self {
        let mut h = Self::empty();
        let sd = h.intern_sd(sd::default_root_sd());
        h.keys.push(Key::new(
            &"ROOT".encode_utf16().collect::<Vec<_>>(),
            NONE,
            sd,
        ));
        h
    }

    /// No keys (the reader fills it; it must push the root first).
    #[doc(hidden)] // (vmmate-offreg's handle table)
    pub fn empty() -> Self {
        Self {
            keys: Vec::new(),
            sds: Vec::new(),
            sd_index: HashMap::new(),
            free_sds: Vec::new(),
            free_keys: Vec::new(),
        }
    }

    /// The sk slot of a canonical descriptor, with one more reference.
    #[doc(hidden)] // (vmmate-offreg's handle table)
    pub fn intern_sd(&mut self, bytes: Vec<u8>) -> u32 {
        if let Some(&i) = self.sd_index.get(&bytes) {
            self.sds[i as usize].refs += 1;
            return i;
        }
        let i = if let Some(i) = self.free_sds.pop() {
            self.sds[i as usize] = Sd {
                bytes: bytes.clone(),
                refs: 1,
            };
            i
        } else {
            self.sds.push(Sd {
                bytes: bytes.clone(),
                refs: 1,
            });
            (self.sds.len() - 1) as u32
        };
        self.sd_index.insert(bytes, i);
        i
    }

    fn release_sd(&mut self, i: u32) {
        let s = &mut self.sds[i as usize];
        s.refs = s.refs.saturating_sub(1);
        if s.refs == 0 {
            let bytes = std::mem::take(&mut s.bytes);
            self.sd_index.remove(&bytes);
            self.free_sds.push(i);
        }
    }

    #[doc(hidden)] // (vmmate-offreg's handle table)
    pub fn push_key(&mut self, k: Key) -> KeyId {
        if let Some(id) = self.free_keys.pop() {
            self.keys[id as usize] = k;
            return id;
        }
        self.keys.push(k);
        (self.keys.len() - 1) as KeyId
    }

    /// One more open handle on `k` (taken under the hive's lock, with the lookup that found `k`,
    /// so a concurrent delete cannot hand its slot to another key first).
    #[doc(hidden)] // (vmmate-offreg's handle table)
    pub fn hold(&mut self, k: KeyId) {
        if let Some(key) = self.keys.get_mut(k as usize) {
            key.handles = key.handles.saturating_add(1);
        }
    }

    /// A handle on `k` closed: a deleted key with no handle left gives its slot back.
    #[doc(hidden)] // (vmmate-offreg's handle table)
    pub fn unhold(&mut self, k: KeyId) {
        if let Some(key) = self.keys.get_mut(k as usize) {
            key.handles = key.handles.saturating_sub(1);
            if !key.alive && key.handles == 0 {
                self.reclaim(k);
            }
        }
    }

    fn reclaim(&mut self, k: KeyId) {
        let key = &mut self.keys[k as usize];
        key.name = Vec::new();
        key.uname = Vec::new();
        key.children = Vec::new();
        self.free_keys.push(k);
    }

    #[must_use]
    pub fn key(&self, k: KeyId) -> &Key {
        &self.keys[k as usize]
    }

    /// Ok when `k` is a live key, ERROR_KEY_DELETED otherwise.
    pub fn check(&self, k: KeyId) -> Result<(), u32> {
        match self.keys.get(k as usize) {
            Some(key) if key.alive => Ok(()),
            Some(_) => Err(err::KEY_DELETED),
            None => Err(err::INVALID_HANDLE),
        }
    }

    fn find_child(&self, k: KeyId, uname: &[u16]) -> Result<usize, usize> {
        self.keys[k as usize]
            .children
            .binary_search_by(|&c| cmp_names(&self.keys[c as usize].uname, uname))
    }

    /// Sorts a parent's children (after a parse: the file's order is not trusted). Err on two
    /// children with the same name.
    pub(crate) fn sort_children(&mut self, k: KeyId) -> Result<(), ()> {
        let mut ch = std::mem::take(&mut self.keys[k as usize].children);
        ch.sort_by(|&a, &b| cmp_names(&self.keys[a as usize].uname, &self.keys[b as usize].uname));
        let dup = ch
            .windows(2)
            .any(|w| self.keys[w[0] as usize].uname == self.keys[w[1] as usize].uname);
        self.keys[k as usize].children = ch;
        if dup { Err(()) } else { Ok(()) }
    }

    fn depth(&self, mut k: KeyId) -> usize {
        let mut d = 0;
        while k != ROOT && k != NONE && d <= MAX_DEPTH {
            k = self.keys[k as usize].parent;
            d += 1;
        }
        d
    }

    /// Appends one key below `parent` with exactly these attributes: no path parsing, no
    /// inheritance, no timestamp of its own (an exporter builds a tree from another registry:
    /// vmmate-server's NtSaveKey). `sd` is canonicalised; `None` or an invalid one gives the
    /// key its parent's descriptor. Err ERROR_ALREADY_EXISTS for a name the parent already has,
    /// ERROR_INVALID_PARAMETER for one the format cannot hold (empty, `\\`, over 255) or past
    /// the depth limit.
    pub fn add_key(
        &mut self,
        parent: KeyId,
        name: &[u16],
        class: Option<&[u16]>,
        last_write: u64,
        flags: u16,
        sd: Option<&[u8]>,
    ) -> Result<KeyId, u32> {
        self.check(parent)?;
        if name.is_empty()
            || name.len() > MAX_KEY_NAME
            || name.contains(&u16::from(b'\\'))
            || class.is_some_and(|c| c.len() > regf::MAX_CLASS)
            || self.depth(parent) + 1 > MAX_DEPTH
        {
            return Err(err::INVALID_PARAMETER);
        }
        let u = regf::upcase_name(name);
        let pos = match self.find_child(parent, &u) {
            Ok(_) => return Err(err::ALREADY_EXISTS),
            Err(pos) => pos,
        };
        let sdi = match sd.and_then(sd::canonical) {
            Some(b) => self.intern_sd(b),
            None => {
                let i = self.keys[parent as usize].sd;
                self.sds[i as usize].refs += 1;
                i
            }
        };
        let mut key = Key::new(name, parent, sdi);
        key.class = class.filter(|c| !c.is_empty()).map(<[u16]>::to_vec);
        key.flags = flags & !regf::KEY_FLAGS_COMPUTED;
        key.last_write = last_write;
        self.keys
            .try_reserve(1)
            .map_err(|_| err::NOT_ENOUGH_MEMORY)?;
        let id = self.push_key(key);
        self.keys[parent as usize].children.insert(pos, id);
        Ok(id)
    }

    /// The root's own attributes, for an exporter (the root of a saved key carries the key's name,
    /// class, time and descriptor; `None`/invalid keeps the current descriptor).
    pub fn set_root(
        &mut self,
        name: &[u16],
        class: Option<&[u16]>,
        last_write: u64,
        sd: Option<&[u8]>,
    ) -> Result<(), u32> {
        self.check(ROOT)?;
        if name.len() > MAX_KEY_NAME || class.is_some_and(|c| c.len() > regf::MAX_CLASS) {
            return Err(err::INVALID_PARAMETER);
        }
        if let Some(b) = sd.and_then(sd::canonical) {
            let old = self.keys[ROOT as usize].sd;
            let new = self.intern_sd(b);
            self.release_sd(old);
            self.keys[ROOT as usize].sd = new;
        }
        let r = &mut self.keys[ROOT as usize];
        r.name = name.to_vec();
        r.uname = regf::upcase_name(name);
        r.class = class.filter(|c| !c.is_empty()).map(<[u16]>::to_vec);
        r.last_write = last_write;
        Ok(())
    }

    /// A key's last write time as given (`set_value` stamps the current time).
    pub fn set_last_write(&mut self, k: KeyId, t: u64) -> Result<(), u32> {
        self.check(k)?;
        self.keys[k as usize].last_write = t;
        Ok(())
    }

    /// OROpenKey: the key at `path` below `from` (`from` itself for an empty path).
    pub fn open(&self, from: KeyId, path: &[u16]) -> Result<KeyId, u32> {
        self.check(from)?;
        let mut k = from;
        for c in components(path)? {
            let u = regf::upcase_name(c);
            match self.find_child(k, &u) {
                Ok(i) => k = self.keys[k as usize].children[i],
                Err(_) => return Err(err::FILE_NOT_FOUND),
            }
        }
        Ok(k)
    }

    /// ORCreateKey: opens or creates every component of `path` below `from`. The last key gets
    /// `class` and the creator's descriptor (both only when it is new); intermediate keys inherit.
    /// Returns the key and whether it was created.
    pub fn create(
        &mut self,
        from: KeyId,
        path: &[u16],
        class: Option<&[u16]>,
        creator_sd: Option<&sd::Parts>,
        link: bool,
    ) -> Result<(KeyId, bool), u32> {
        self.check(from)?;
        let comps = components(path)?;
        if class.is_some_and(|c| c.len() > regf::MAX_CLASS) {
            return Err(err::INVALID_PARAMETER);
        }
        let mut k = from;
        let mut created = false;
        let base_depth = self.depth(from);
        if base_depth + comps.len() > MAX_DEPTH {
            return Err(err::INVALID_PARAMETER);
        }
        let n = comps.len();
        let mut made: Vec<KeyId> = Vec::new();
        for (i, c) in comps.into_iter().enumerate() {
            let last = i + 1 == n;
            let u = regf::upcase_name(c);
            match self.find_child(k, &u) {
                Ok(j) => {
                    k = self.keys[k as usize].children[j];
                    created = false;
                }
                Err(pos) => {
                    let parent_sd = self.sds[self.keys[k as usize].sd as usize].bytes.clone();
                    let Some(bytes) = sd::inherit(&parent_sd, if last { creator_sd } else { None })
                    else {
                        // nothing half-made stays: the keys this call created go again
                        for &m in made.iter().rev() {
                            let _ = self.delete(m);
                        }
                        return Err(err::INVALID_ACL);
                    };
                    let sdi = self.intern_sd(bytes);
                    let mut key = Key::new(c, k, sdi);
                    if last {
                        key.class = class.filter(|c| !c.is_empty()).map(<[u16]>::to_vec);
                        if link {
                            key.flags |= regf::KEY_SYM_LINK;
                        }
                    }
                    let id = self.push_key(key);
                    let now = regf::now_filetime();
                    let p = &mut self.keys[k as usize];
                    p.children.insert(pos, id);
                    p.last_write = now;
                    k = id;
                    made.push(id);
                    created = true;
                }
            }
        }
        Ok((k, created))
    }

    /// ORDeleteKey: a key without subkeys (ERROR_ACCESS_DENIED for the root or a key that has
    /// subkeys).
    pub fn delete(&mut self, k: KeyId) -> Result<(), u32> {
        self.check(k)?;
        if k == ROOT || !self.keys[k as usize].children.is_empty() {
            return Err(err::ACCESS_DENIED);
        }
        let parent = self.keys[k as usize].parent;
        let u = self.keys[k as usize].uname.clone();
        if let Ok(i) = self.find_child(parent, &u) {
            self.keys[parent as usize].children.remove(i);
        }
        self.keys[parent as usize].last_write = regf::now_filetime();
        let sdi = self.keys[k as usize].sd;
        self.release_sd(sdi);
        let key = &mut self.keys[k as usize];
        key.alive = false;
        key.values = Vec::new();
        key.class = None;
        if key.handles == 0 {
            self.reclaim(k);
        }
        Ok(())
    }

    /// ORRenameKey: a new name for `k` (not the root; no sibling may have it).
    pub fn rename(&mut self, k: KeyId, name: &[u16]) -> Result<(), u32> {
        self.check(k)?;
        if k == ROOT {
            return Err(err::ACCESS_DENIED);
        }
        if name.is_empty() || name.len() > MAX_KEY_NAME || name.contains(&u16::from(b'\\')) {
            return Err(err::INVALID_PARAMETER);
        }
        let parent = self.keys[k as usize].parent;
        let new_u = regf::upcase_name(name);
        if new_u != self.keys[k as usize].uname && self.find_child(parent, &new_u).is_ok() {
            return Err(err::ALREADY_EXISTS);
        }
        let old_u = self.keys[k as usize].uname.clone();
        if let Ok(i) = self.find_child(parent, &old_u) {
            self.keys[parent as usize].children.remove(i);
        }
        let key = &mut self.keys[k as usize];
        key.name = name.to_vec();
        key.uname = new_u.clone();
        key.last_write = regf::now_filetime();
        let pos = self.find_child(parent, &new_u).unwrap_or_else(|p| p);
        self.keys[parent as usize].children.insert(pos, k);
        Ok(())
    }

    /// OREnumKey: the `i`th subkey.
    pub fn subkey(&self, k: KeyId, i: u32) -> Result<&Key, u32> {
        self.check(k)?;
        let ch = &self.keys[k as usize].children;
        ch.get(i as usize)
            .map(|&c| &self.keys[c as usize])
            .ok_or(err::NO_MORE_ITEMS)
    }

    pub fn info(&self, k: KeyId) -> Result<KeyInfo, u32> {
        self.check(k)?;
        let key = &self.keys[k as usize];
        let ch = key.children.iter().map(|&c| &self.keys[c as usize]);
        let len32 = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Ok(KeyInfo {
            subkeys: len32(key.children.len()),
            max_subkey_len: len32(ch.clone().map(|c| c.name.len()).max().unwrap_or(0)),
            max_class_len: len32(
                ch.map(|c| c.class.as_ref().map_or(0, Vec::len))
                    .max()
                    .unwrap_or(0),
            ),
            values: len32(key.values.len()),
            max_value_name_len: len32(key.values.iter().map(|v| v.name.len()).max().unwrap_or(0)),
            max_value_len: len32(key.values.iter().map(|v| v.data.len()).max().unwrap_or(0)),
            sd_len: len32(self.sds[key.sd as usize].bytes.len()),
            last_write: key.last_write,
        })
    }

    fn value_index(&self, k: KeyId, name: &[u16]) -> Option<usize> {
        let u = regf::upcase_name(name);
        self.keys[k as usize]
            .values
            .iter()
            .position(|v| v.uname == u)
    }

    pub fn get_value(&self, k: KeyId, name: &[u16]) -> Result<&Value, u32> {
        self.check(k)?;
        let i = self.value_index(k, name).ok_or(err::FILE_NOT_FOUND)?;
        Ok(&self.keys[k as usize].values[i])
    }

    pub fn set_value(&mut self, k: KeyId, name: &[u16], ty: u32, data: &[u8]) -> Result<(), u32> {
        self.check(k)?;
        if name.len() > MAX_VALUE_NAME || data.len() >= 0x8000_0000 {
            return Err(err::INVALID_PARAMETER);
        }
        let i = self.value_index(k, name);
        let key = &mut self.keys[k as usize];
        match i {
            Some(i) => {
                let v = &mut key.values[i];
                v.ty = ty;
                v.data = copy(data)?;
            }
            None => {
                let data = copy(data)?;
                key.values
                    .try_reserve(1)
                    .map_err(|_| err::NOT_ENOUGH_MEMORY)?;
                key.values.push(Value {
                    name: name.to_vec(),
                    uname: regf::upcase_name(name),
                    ty,
                    data,
                });
            }
        }
        key.last_write = regf::now_filetime();
        Ok(())
    }

    pub fn delete_value(&mut self, k: KeyId, name: &[u16]) -> Result<(), u32> {
        self.check(k)?;
        let i = self.value_index(k, name).ok_or(err::FILE_NOT_FOUND)?;
        let key = &mut self.keys[k as usize];
        key.values.remove(i);
        key.last_write = regf::now_filetime();
        Ok(())
    }

    pub fn value_at(&self, k: KeyId, i: u32) -> Result<&Value, u32> {
        self.check(k)?;
        self.keys[k as usize]
            .values
            .get(i as usize)
            .ok_or(err::NO_MORE_ITEMS)
    }

    pub fn security(&self, k: KeyId, info: u32) -> Result<Vec<u8>, u32> {
        self.check(k)?;
        Ok(sd::select(
            &self.sds[self.keys[k as usize].sd as usize].bytes,
            info,
        ))
    }

    pub fn set_security(&mut self, k: KeyId, info: u32, new: &sd::Parts) -> Result<(), u32> {
        self.check(k)?;
        let old = self.keys[k as usize].sd;
        let bytes = sd::merge(&self.sds[old as usize].bytes, info, new)
            .ok_or(err::INVALID_SECURITY_DESCR)?;
        let i = self.intern_sd(bytes);
        self.release_sd(old);
        self.keys[k as usize].sd = i;
        Ok(())
    }

    pub fn virtual_flags(&self, k: KeyId) -> Result<u32, u32> {
        self.check(k)?;
        Ok(u32::from(self.keys[k as usize].virt_flags))
    }

    pub fn set_virtual_flags(&mut self, k: KeyId, flags: u32) -> Result<(), u32> {
        self.check(k)?;
        if flags & !0xe != 0 {
            return Err(err::INVALID_PARAMETER);
        }
        self.keys[k as usize].virt_flags = flags as u8;
        Ok(())
    }

    /// Live keys reachable from the root (the writer's and the tests' view).
    #[must_use]
    pub fn live_count(&self) -> usize {
        let mut n = 0;
        let mut stack = vec![ROOT];
        while let Some(k) = stack.pop() {
            n += 1;
            stack.extend(&self.keys[k as usize].children);
        }
        n
    }
}

impl Default for Hive {
    fn default() -> Self {
        Self::new()
    }
}

impl Key {
    pub(crate) fn new(name: &[u16], parent: KeyId, sd: u32) -> Self {
        Self {
            name: name.to_vec(),
            uname: regf::upcase_name(name),
            class: None,
            last_write: regf::now_filetime(),
            flags: 0,
            user_flags: 0,
            virt_flags: 0,
            debug: 0,
            sd,
            parent,
            children: Vec::new(),
            values: Vec::new(),
            alive: true,
            handles: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn create_open_delete() {
        let mut h = Hive::new();
        let (k, new) = h
            .create(ROOT, &w("A\\b\\C"), Some(&w("cls")), None, false)
            .expect("create");
        assert!(new);
        let (k2, new2) = h
            .create(ROOT, &w("a\\B\\c"), None, None, false)
            .expect("open");
        assert_eq!((k, false), (k2, new2));
        assert_eq!(h.open(ROOT, &w("A\\B\\C")), Ok(k));
        assert_eq!(h.open(ROOT, &w("\\A")), Err(err::BAD_PATHNAME));
        assert_eq!(h.open(ROOT, &w("A\\x")), Err(err::FILE_NOT_FOUND));
        let b = h.open(ROOT, &w("a\\b")).expect("b");
        assert_eq!(h.delete(b), Err(err::ACCESS_DENIED));
        assert_eq!(h.delete(ROOT), Err(err::ACCESS_DENIED));
        h.delete(k).expect("delete");
        assert_eq!(h.delete(k), Err(err::KEY_DELETED));
        assert_eq!(h.info(k), Err(err::KEY_DELETED));
        assert_eq!(h.info(b).map(|i| i.subkeys), Ok(0));
        // every key shares one inherited descriptor (dedup) plus the root's
        assert_eq!(h.sds.iter().filter(|s| s.refs > 0).count(), 2);
    }

    #[test]
    fn sorted_children_and_rename() {
        let mut h = Hive::new();
        for n in ["b", "C", "a", "é", "E"] {
            h.create(ROOT, &w(n), None, None, false).expect("create");
        }
        let names: Vec<String> = (0..5)
            .map(|i| String::from_utf16_lossy(&h.subkey(ROOT, i).expect("enum").name))
            .collect();
        assert_eq!(names, ["a", "b", "C", "E", "é"]);
        let a = h.open(ROOT, &w("a")).expect("a");
        assert_eq!(h.rename(a, &w("B")), Err(err::ALREADY_EXISTS));
        h.rename(a, &w("z")).expect("rename");
        assert_eq!(h.open(ROOT, &w("Z")), Ok(a));
        // B, C, E, Z, É: upcased UTF-16 order
        assert_eq!(h.subkey(ROOT, 3).map(|k| k.name.clone()), Ok(w("z")));
        h.rename(a, &w("Z")).expect("case-only rename");
        assert_eq!(h.subkey(ROOT, 5).err(), Some(err::NO_MORE_ITEMS));
    }

    #[test]
    fn values() {
        let mut h = Hive::new();
        h.set_value(ROOT, &w("X"), 4, &[1, 0, 0, 0]).expect("set");
        h.set_value(ROOT, &w("x"), 1, b"a\0").expect("replace");
        h.set_value(ROOT, &[], 1, b"d\0").expect("default");
        assert_eq!(
            h.get_value(ROOT, &w("X")).map(|v| (v.ty, v.data.clone())),
            Ok((1, b"a\0".to_vec()))
        );
        assert_eq!(h.value_at(ROOT, 0).map(|v| v.name.clone()), Ok(w("X")));
        assert_eq!(
            h.info(ROOT)
                .map(|i| (i.values, i.max_value_name_len, i.max_value_len)),
            Ok((2, 1, 2))
        );
        h.delete_value(ROOT, &w("X")).expect("delete");
        assert_eq!(h.delete_value(ROOT, &w("X")), Err(err::FILE_NOT_FOUND));
    }

    #[test]
    fn depth_limit() {
        let mut h = Hive::new();
        let deep: Vec<u16> = (0..MAX_DEPTH + 1).flat_map(|_| w("k\\")).collect();
        assert_eq!(
            h.create(ROOT, &deep, None, None, false).err(),
            Some(err::INVALID_PARAMETER)
        );
        let long = vec![u16::from(b'a'); MAX_KEY_NAME + 1];
        assert_eq!(
            h.create(ROOT, &long, None, None, false).err(),
            Some(err::INVALID_PARAMETER)
        );
    }

    #[test]
    fn security_refcounts() {
        let mut h = Hive::new();
        let (k, _) = h.create(ROOT, &w("k"), None, None, false).expect("k");
        let root_sd = h.security(ROOT, 0xf).expect("sd");
        let p = sd::parse(&root_sd).expect("parts");
        h.set_security(k, 0xf, &p).expect("set");
        // k now shares the root's descriptor; the inherited one is gone
        assert_eq!(h.keys[k as usize].sd, h.keys[ROOT as usize].sd);
        assert_eq!(h.sds.iter().filter(|s| s.refs > 0).count(), 1);
        assert_eq!(h.sds[h.keys[ROOT as usize].sd as usize].refs, 2);
        assert_eq!(h.set_virtual_flags(k, 1), Err(err::INVALID_PARAMETER));
        h.set_virtual_flags(k, 0xa).expect("virt");
        assert_eq!(h.virtual_flags(k), Ok(0xa));
    }
}
