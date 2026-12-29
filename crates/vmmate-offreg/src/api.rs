//! The OR* semantics on safe types, with the handle table the exports hand out.
//!
//! An ORHKEY is a slot index and a generation packed into a pointer-sized integer (never a
//! pointer): a stale or forged handle is ERROR_INVALID_HANDLE, never a use after free. A hive
//! handle is also the handle of its root key (as the ORCreateHive/OROpenHive documentation
//! describes the root key handle); ORCloseHive invalidates
//! every key handle of the hive. Locks: the table's mutex is held only to look a handle up or
//! change the table; each hive has its own mutex; the two are never held together.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::err;
use crate::hive::{Hive, KeyId, KeyInfo, ROOT};
use crate::sd;
use crate::{read, regf, write};

pub type Handle = usize;

const SLOT_BITS: u32 = 20;
const SLOT_MASK: usize = (1 << SLOT_BITS) - 1;
const GEN_BITS: u32 = usize::BITS - SLOT_BITS;

struct HiveBox {
    hive: Hive,
    closed: bool,
}

type Shared = Arc<Mutex<HiveBox>>;

struct Entry {
    hive: Shared,
    key: KeyId,
    is_hive: bool,
}

struct Slot {
    generation: u32,
    entry: Option<Entry>,
}

struct Table {
    slots: Vec<Slot>,
    free: Vec<u32>,
}

static TABLE: Mutex<Table> = Mutex::new(Table {
    slots: Vec::new(),
    free: Vec::new(),
});

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // panic=abort: a poisoned lock cannot be observed, but never unwrap
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn generation_mask(g: u32) -> usize {
    (g as usize) & ((1usize << GEN_BITS.min(usize::BITS - 1)) - 1)
}

fn encode(slot: u32, generation: u32) -> Handle {
    (generation_mask(generation) << SLOT_BITS) | (slot as usize + 1)
}

fn insert(e: Entry) -> Result<Handle, u32> {
    let mut t = lock(&TABLE);
    let slot = if let Some(s) = t.free.pop() {
        s
    } else {
        if t.slots.len() >= SLOT_MASK {
            return Err(err::NOT_ENOUGH_MEMORY);
        }
        t.slots.push(Slot {
            generation: 1,
            entry: None,
        });
        (t.slots.len() - 1) as u32
    };
    let s = &mut t.slots[slot as usize];
    s.entry = Some(e);
    Ok(encode(slot, s.generation))
}

/// The slot of a live handle.
fn slot_of(t: &Table, h: Handle) -> Option<usize> {
    let idx = (h & SLOT_MASK).checked_sub(1)?;
    let s = t.slots.get(idx)?;
    (s.entry.is_some() && generation_mask(s.generation) == h >> SLOT_BITS).then_some(idx)
}

fn get(h: Handle) -> Result<(Shared, KeyId, bool), u32> {
    let t = lock(&TABLE);
    let i = slot_of(&t, h).ok_or(err::INVALID_HANDLE)?;
    let e = t.slots[i].entry.as_ref().ok_or(err::INVALID_HANDLE)?;
    Ok((e.hive.clone(), e.key, e.is_hive))
}

fn remove(h: Handle) -> Option<Entry> {
    let mut t = lock(&TABLE);
    let i = slot_of(&t, h)?;
    let s = &mut t.slots[i];
    let e = s.entry.take();
    s.generation = s.generation.wrapping_add(1);
    // a slot whose generation would wrap within the handle's bits (12 on i386) is retired, so
    // a stale handle can never name a later key
    if generation_mask(s.generation) != 0 {
        t.free.push(i as u32);
    }
    e
}

/// Runs `f` on the live hive of `h` and its key.
fn with<R>(h: Handle, f: impl FnOnce(&mut Hive, KeyId) -> Result<R, u32>) -> Result<R, u32> {
    with_shared(h, f).map(|(r, _)| r)
}

/// `with`, also giving back the hive it ran on (so a hold taken inside can be given back on the
/// same hive even when `h` is closed meanwhile).
fn with_shared<R>(
    h: Handle,
    f: impl FnOnce(&mut Hive, KeyId) -> Result<R, u32>,
) -> Result<(R, Shared), u32> {
    let (shared, key, _) = get(h)?;
    let r = {
        let mut b = lock(&shared);
        if b.closed {
            return Err(err::INVALID_HANDLE);
        }
        f(&mut b.hive, key)?
    };
    Ok((r, shared))
}

fn new_hive(h: Hive) -> Result<Handle, u32> {
    let shared = Arc::new(Mutex::new(HiveBox {
        hive: h,
        closed: false,
    }));
    insert(Entry {
        hive: shared,
        key: ROOT,
        is_hive: true,
    })
}

pub fn create_hive() -> Result<Handle, u32> {
    new_hive(Hive::new())
}

/// OROpenHive on a file's bytes.
pub fn open_hive_bytes(file: &[u8]) -> Result<Handle, u32> {
    new_hive(read::parse(file).map_err(|_| err::BADDB)?)
}

pub fn close_hive(h: Handle) -> u32 {
    match get(h) {
        Ok((_, _, true)) => {}
        Ok(_) => return err::INVALID_HANDLE,
        Err(e) => return e,
    }
    let Some(e) = remove(h) else {
        return err::INVALID_HANDLE;
    };
    let mut b = lock(&e.hive);
    b.closed = true;
    b.hive = Hive::empty(); // the memory goes now; key handles left open see INVALID_HANDLE
    err::SUCCESS
}

/// ORSaveHive's bytes for a target Windows version.
pub fn save_hive(h: Handle, os_major: u32, os_minor: u32) -> Result<Vec<u8>, u32> {
    let minor = regf::hive_minor_for_os(os_major, os_minor).ok_or(err::INVALID_PARAMETER)?;
    with(h, |hive, _| write::serialize(hive, minor))
}

/// A handle on `key` of `shared`, which the caller already `hold`s (under the hive lock that found
/// it); the hold is given back when no handle can be made. `shared` is the hive the hold was taken
/// on, not looked up again through the parent handle: that handle may be closed meanwhile, and the
/// hold would leak (the key's slot never reused).
fn new_key(shared: Shared, key: KeyId) -> Result<Handle, u32> {
    let r = insert(Entry {
        hive: shared.clone(),
        key,
        is_hive: false,
    });
    if r.is_err() {
        let mut b = lock(&shared);
        if !b.closed {
            b.hive.unhold(key);
        }
    }
    r
}

/// REG_OPTION_CREATE_LINK
pub const OPTION_CREATE_LINK: u32 = 2;
pub const CREATED_NEW_KEY: u32 = 1;
pub const OPENED_EXISTING_KEY: u32 = 2;

pub fn create_key(
    h: Handle,
    path: &[u16],
    class: Option<&[u16]>,
    options: u32,
    creator: Option<&sd::Parts>,
) -> Result<(Handle, u32), u32> {
    let ((k, created), shared) = with_shared(h, |hive, key| {
        let r = hive.create(key, path, class, creator, options & OPTION_CREATE_LINK != 0)?;
        hive.hold(r.0);
        Ok(r)
    })?;
    Ok((
        new_key(shared, k)?,
        if created {
            CREATED_NEW_KEY
        } else {
            OPENED_EXISTING_KEY
        },
    ))
}

pub fn open_key(h: Handle, path: &[u16]) -> Result<Handle, u32> {
    let (k, shared) = with_shared(h, |hive, key| {
        let k = hive.open(key, path)?;
        hive.hold(k);
        Ok(k)
    })?;
    new_key(shared, k)
}

pub fn close_key(h: Handle) -> u32 {
    match get(h) {
        Ok((_, _, false)) => {}
        Ok(_) => return err::INVALID_HANDLE,
        Err(e) => return e,
    }
    let Some(e) = remove(h) else {
        return err::INVALID_HANDLE;
    };
    let mut b = lock(&e.hive);
    if !b.closed {
        b.hive.unhold(e.key);
    }
    err::SUCCESS
}

/// ORDeleteKey: the subkey at `path`, or the key itself for None or an empty path.
pub fn delete_key(h: Handle, path: Option<&[u16]>) -> Result<(), u32> {
    with(h, |hive, key| {
        let k = match path {
            Some(p) if !p.is_empty() => hive.open(key, p)?,
            _ => key,
        };
        hive.delete(k)
    })
}

pub fn rename_key(h: Handle, name: &[u16]) -> Result<(), u32> {
    with(h, |hive, key| hive.rename(key, name))
}

/// OREnumKey: (name, class, last write).
pub fn enum_key(h: Handle, i: u32) -> Result<(Vec<u16>, Vec<u16>, u64), u32> {
    with(h, |hive, key| {
        let k = hive.subkey(key, i)?;
        Ok((
            k.name.clone(),
            k.class.clone().unwrap_or_default(),
            k.last_write,
        ))
    })
}

pub fn query_info(h: Handle) -> Result<(Vec<u16>, KeyInfo), u32> {
    with(h, |hive, key| {
        let info = hive.info(key)?;
        Ok((hive.key(key).class.clone().unwrap_or_default(), info))
    })
}

/// ORGetValue: (type, data) of `name` in the subkey `sub` (the key itself when empty).
pub fn get_value(h: Handle, sub: &[u16], name: &[u16]) -> Result<(u32, Vec<u8>), u32> {
    with(h, |hive, key| {
        let k = if sub.is_empty() {
            key
        } else {
            hive.open(key, sub)?
        };
        let v = hive.get_value(k, name)?;
        Ok((v.ty, v.data.clone()))
    })
}

pub fn set_value(h: Handle, name: &[u16], ty: u32, data: &[u8]) -> Result<(), u32> {
    with(h, |hive, key| hive.set_value(key, name, ty, data))
}

pub fn delete_value(h: Handle, name: &[u16]) -> Result<(), u32> {
    with(h, |hive, key| hive.delete_value(key, name))
}

/// OREnumValue: (name, type, data).
pub fn enum_value(h: Handle, i: u32) -> Result<(Vec<u16>, u32, Vec<u8>), u32> {
    with(h, |hive, key| {
        let v = hive.value_at(key, i)?;
        Ok((v.name.clone(), v.ty, v.data.clone()))
    })
}

pub fn get_security(h: Handle, info: u32) -> Result<Vec<u8>, u32> {
    with(h, |hive, key| hive.security(key, info))
}

pub fn set_security(h: Handle, info: u32, parts: &sd::Parts) -> Result<(), u32> {
    with(h, |hive, key| hive.set_security(key, info, parts))
}

pub fn virtual_flags(h: Handle) -> Result<u32, u32> {
    with(h, |hive, key| hive.virtual_flags(key))
}

pub fn set_virtual_flags(h: Handle, flags: u32) -> Result<(), u32> {
    with(h, |hive, key| hive.set_virtual_flags(key, flags))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn handles() {
        let h = create_hive().expect("hive");
        let (k, d) = create_key(h, &w("REGISTRY\\MACHINE"), None, 0, None).expect("key");
        assert_eq!(d, CREATED_NEW_KEY);
        assert_eq!(close_key(h), err::INVALID_HANDLE); // a hive handle is not a key handle
        assert_eq!(close_hive(k), err::INVALID_HANDLE);
        set_value(k, &w("v"), 4, &[42, 0, 0, 0]).expect("set");
        assert_eq!(
            get_value(h, &w("registry\\machine"), &w("V")),
            Ok((4, vec![42, 0, 0, 0]))
        );
        assert_eq!(close_hive(h), err::SUCCESS);
        assert_eq!(close_hive(h), err::INVALID_HANDLE);
        // the key handle outlives its hive but is dead
        assert_eq!(get_value(k, &[], &w("v")), Err(err::INVALID_HANDLE));
        assert_eq!(close_key(k), err::SUCCESS);
        assert_eq!(close_key(k), err::INVALID_HANDLE);
        // forged handles
        assert_eq!(close_key(0), err::INVALID_HANDLE);
        assert_eq!(close_key(usize::MAX), err::INVALID_HANDLE);
        assert_eq!(query_info(12345).err(), Some(err::INVALID_HANDLE));
    }

    #[test]
    fn reused_slot_rejects_old_handle() {
        let h1 = create_hive().expect("h1");
        assert_eq!(close_hive(h1), err::SUCCESS);
        let h2 = create_hive().expect("h2");
        assert_ne!(h1, h2);
        assert_eq!(query_info(h1).err(), Some(err::INVALID_HANDLE));
        assert!(query_info(h2).is_ok());
        assert_eq!(close_hive(h2), err::SUCCESS);
    }

    #[test]
    fn save_versions() {
        let h = create_hive().expect("hive");
        assert_eq!(save_hive(h, 0, 0).err(), Some(err::INVALID_PARAMETER));
        assert_eq!(save_hive(h, 7, 0).err(), Some(err::INVALID_PARAMETER));
        let b = save_hive(h, 6, 1).expect("save");
        assert_eq!(&b[..4], b"regf");
        assert_eq!(b[24], 5);
        let h2 = open_hive_bytes(&b).expect("reopen");
        assert_eq!(open_hive_bytes(&b[..100]).err(), Some(err::BADDB));
        assert_eq!(close_hive(h), err::SUCCESS);
        assert_eq!(close_hive(h2), err::SUCCESS);
    }
}
