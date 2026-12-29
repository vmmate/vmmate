//! Under Wine (scripts/wine-tests.py): the export against a real registry and real files, in
//! the prefix the runner throws away. HKLM is written, so every test holds one lock.

use std::sync::Mutex;

use super::*;
use crate::pe::synth_pe;
use crate::squash_guid;

const KEY_ALL_ACCESS: u32 = 0x000f_003f;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegCreateKeyExW(
        key: isize,
        sub: *const u16,
        reserved: u32,
        class: *const u16,
        options: u32,
        sam: u32,
        sa: *const c_void,
        out: *mut Hkey,
        disposition: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        key: Hkey,
        name: *const u16,
        reserved: u32,
        kind: u32,
        data: *const u8,
        len: u32,
    ) -> i32;
    fn RegDeleteValueW(key: Hkey, name: *const u16) -> i32;
    fn RegDeleteTreeW(key: Hkey, sub: *const u16) -> i32;
    fn RegDeleteKeyExW(key: isize, sub: *const u16, sam: u32, reserved: u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
}

static SERIAL: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    forget_index();
    g
}

fn create(path: &str, sam: u32) -> Key {
    let mut h: Hkey = std::ptr::null_mut();
    let p = wz(&wide(path));
    // SAFETY: NUL-terminated path, out pointer, no class or attributes
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            p.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_ALL_ACCESS | sam,
            std::ptr::null(),
            &raw mut h,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(r, 0, "create {path}");
    Key(h)
}

fn set_sz(k: &Key, name: &str, data: &str) {
    let n = wz(&wide(name));
    let d = wz(&wide(data));
    // SAFETY: NUL-terminated name; d is d.len() * 2 readable bytes
    let r = unsafe {
        RegSetValueExW(
            k.0,
            n.as_ptr(),
            0,
            REG_SZ,
            d.as_ptr().cast(),
            (d.len() * 2) as u32,
        )
    };
    assert_eq!(r, 0);
}

fn set_dword(k: &Key, name: &str, v: u32) {
    let n = wz(&wide(name));
    // SAFETY: NUL-terminated name; 4 readable bytes
    let r = unsafe { RegSetValueExW(k.0, n.as_ptr(), 0, REG_DWORD, (&raw const v).cast(), 4) };
    assert_eq!(r, 0);
}

fn delete_value(k: &Key, name: &str) {
    let n = wz(&wide(name));
    // SAFETY: NUL-terminated name
    unsafe { RegDeleteValueW(k.0, n.as_ptr()) };
}

/// Deletes the key at `path` in the 64-bit view (where msi registers; a 32-bit process's plain
/// delete would go to the 32-bit one).
fn delete_tree(path: &str) {
    if let Some(k) = Key::open(&wide(path), KEY_ALL_ACCESS | KEY_WOW64_64KEY) {
        // SAFETY: an open key; NULL deletes everything under it
        unsafe { RegDeleteTreeW(k.0, std::ptr::null()) };
    }
    let p = wz(&wide(path));
    // SAFETY: NUL-terminated path
    unsafe { RegDeleteKeyExW(HKEY_LOCAL_MACHINE, p.as_ptr(), KEY_WOW64_64KEY, 0) };
}

fn sq(product: &str) -> String {
    String::from_utf16(&squash_guid(&wide(product)).unwrap()).unwrap()
}

/// A file in the temp directory, removed on drop.
struct Tmp(std::path::PathBuf);

impl Tmp {
    fn new(name: &str, bytes: &[u8]) -> Tmp {
        let p = std::env::temp_dir().join(format!("vmmate-msiref-{}-{name}", std::process::id()));
        std::fs::write(&p, bytes).unwrap();
        Tmp(p)
    }
    fn path(&self) -> String {
        self.0.to_str().unwrap().to_string()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn call(path: &str, version: Option<&str>, product: &str) -> u32 {
    let p = wz(&wide(path));
    let v = version.map(|v| wz(&wide(v)));
    let pr = wz(&wide(product));
    // SAFETY: NUL-terminated strings or NULL
    unsafe {
        vmmate_msiref_keep(
            p.as_ptr(),
            v.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            pr.as_ptr(),
        )
    }
}

const ME: &str = "{A26896FB-0000-4000-8000-000000001428}";
const OTHER: &str = "{5D5C3F51-0000-4000-8000-000000001451}";

/// A component of `product` registered for SYSTEM with key path `path` (and the product's key unless
/// `stale`); returns the keys to delete.
fn register(comp: &str, product: &str, path: &str, stale: bool) -> Vec<String> {
    let c = format!("{USER_DATA}\\S-1-5-18\\Components\\{}", sq(comp));
    set_sz(&create(&c, KEY_WOW64_64KEY), &sq(product), path);
    let mut keys = vec![c];
    if !stale && product != "permanent" {
        let p = format!("{USER_DATA}\\S-1-5-18\\Products\\{}", sq(product));
        create(&p, KEY_WOW64_64KEY);
        keys.push(p);
    }
    keys
}

#[test]
fn version_and_bad_arguments() {
    // SAFETY: no arguments
    assert_eq!(unsafe { vmmate_msiref_version() }, ABI_VERSION);
    // SAFETY: NULLs are allowed
    let r = unsafe { vmmate_msiref_keep(std::ptr::null(), std::ptr::null(), std::ptr::null()) };
    assert_eq!(r, Keep::Delete as u32);
    assert_eq!(call("01:\\Software\\x", None, ME), 0);
}

#[test]
fn shared_dlls_count_keeps_a_different_file_in_either_view() {
    let _g = lock();
    // an older file than the package's (another installer's): a count keeps it
    let f = Tmp::new("shared.dll", &synth_pe(true, 0x8664, 1 << 16, 0));
    let v = Some("14.28.29334.0");
    assert_eq!(call(&f.path(), v, ME), Keep::Delete as u32);
    for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
        let k = create(SHARED_DLLS, view);
        set_dword(&k, &f.path().to_uppercase(), 1);
        forget_index();
        assert_eq!(call(&f.path(), v, ME), Keep::SharedDlls as u32, "{view:#x}");
        // Wine's repair drift: the package's own file (same version) or an unversioned one is deleted
        assert_eq!(
            call(&f.path(), Some("1.0.0.0"), ME),
            Keep::Delete as u32,
            "{view:#x}"
        );
        assert_eq!(call(&f.path(), None, ME), Keep::Delete as u32, "{view:#x}");
        set_dword(&k, &f.path().to_uppercase(), 0);
        forget_index();
        assert_eq!(call(&f.path(), v, ME), Keep::Delete as u32, "{view:#x}");
        delete_value(&k, &f.path().to_uppercase());
    }
    // a string value of the same name is not a count
    let k = create(SHARED_DLLS, KEY_WOW64_64KEY);
    set_sz(&k, &f.path(), "1");
    forget_index();
    assert_eq!(call(&f.path(), v, ME), Keep::Delete as u32);
    delete_value(&k, &f.path());
}

#[test]
fn the_snapshot_follows_its_keys_stamps() {
    let _g = lock();
    let f = Tmp::new("snap.dll", &synth_pe(true, 0x8664, 1 << 16, 0));
    let v = Some("14.28.29334.0");
    let k = create(SHARED_DLLS, KEY_WOW64_64KEY);
    assert_eq!(call(&f.path(), v, ME), Keep::Delete as u32);
    // a count written later (a second uninstall of the same product): seen once the stamp is checked
    set_dword(&k, &f.path(), 2);
    std::thread::sleep(STAMP_EVERY + Duration::from_millis(100));
    assert_eq!(call(&f.path(), v, ME), Keep::SharedDlls as u32);
    // and by another product at once
    delete_value(&k, &f.path());
    assert_eq!(call(&f.path(), v, OTHER), Keep::Delete as u32);
}

#[test]
fn a_newer_file_on_disk_is_kept() {
    let _g = lock();
    let f = Tmp::new(
        "vcruntime140.dll",
        &synth_pe(true, 0xaa64, 14 << 16 | 51, 36247 << 16),
    );
    assert_eq!(
        call(&f.path(), Some("14.28.29334.0"), ME),
        Keep::NewerOnDisk as u32
    );
    assert_eq!(
        call(&f.path(), Some("14.51.36247.0"), ME),
        Keep::Delete as u32
    );
    assert_eq!(call(&f.path(), Some("14.60.0.0"), ME), Keep::Delete as u32);
    assert_eq!(
        call(&f.path(), Some("vcruntime140.dll"), ME),
        Keep::Delete as u32
    );
    let g = Tmp::new("plain.dll", b"MZ not an image");
    assert_eq!(call(&g.path(), Some("1.0.0.0"), ME), Keep::Delete as u32);
}

#[test]
fn another_installed_products_component_keeps_it() {
    let _g = lock();
    let f = Tmp::new("concrt140.dll", b"x");
    let comp = "{11111111-2222-3333-4444-555555555555}";
    let keys = register(comp, OTHER, &f.path().to_lowercase(), false);
    assert_eq!(
        call(&f.path(), Some("14.28.29334.0"), ME),
        Keep::OtherOwner as u32
    );
    // the same product's own registration is not another owner
    assert_eq!(call(&f.path(), None, OTHER), Keep::Delete as u32);
    // the product is gone (a stale registration): read again after the index's product changes
    delete_tree(&keys[1]);
    assert_eq!(call(&f.path(), None, ME), Keep::Delete as u32);
    for k in keys {
        delete_tree(&k);
    }
    forget_index();
    assert_eq!(call(&f.path(), None, ME), Keep::Delete as u32);
}

#[test]
fn the_permanent_client_keeps_it() {
    let _g = lock();
    let f = Tmp::new("vcomp140.dll", b"x");
    let comp = "{11111111-2222-3333-4444-666666666666}";
    let c = format!("{USER_DATA}\\S-1-5-18\\Components\\{}", sq(comp));
    set_sz(
        &create(&c, KEY_WOW64_64KEY),
        "00000000000000000000000000000000",
        &f.path(),
    );
    assert_eq!(call(&f.path(), None, ME), Keep::OtherOwner as u32);
    delete_tree(&c);
}

#[test]
fn the_index_is_per_product_and_follows_new_registrations() {
    let _g = lock();
    let f = Tmp::new("msvcp140_1.dll", b"x");
    let comp = "{11111111-2222-3333-4444-777777777777}";
    let keys = register(comp, OTHER, &f.path(), false);
    assert_eq!(call(&f.path(), None, ME), Keep::OtherOwner as u32);
    // a component registered later (a new key under Components) is seen once the stamp is checked
    let g = Tmp::new("late.dll", b"x");
    let late = register(
        "{11111111-2222-3333-4444-888888888888}",
        OTHER,
        &g.path(),
        false,
    );
    std::thread::sleep(STAMP_EVERY + Duration::from_millis(100));
    assert_eq!(call(&g.path(), None, ME), Keep::OtherOwner as u32);
    // and by the next product's at once
    let third = "{7F7F7F7F-0000-4000-8000-000000000003}";
    assert_eq!(call(&g.path(), None, third), Keep::OtherOwner as u32);
    for k in keys.into_iter().chain(late) {
        delete_tree(&k);
    }
}

/// The glue's view of the export (L5): its C signature through a function pointer, on every face's
/// calling convention (cdecl on i386), and, given a built module (`VMMATE_MSIREF_TEST_DLL`, e.g.
/// build-module.py's `vmmate_msiref_x86.dll`), `GetProcAddress` by the names the glue uses.
#[test]
fn the_glue_signature_and_export_names() {
    let _g = lock();
    type KeepFn = unsafe extern "C" fn(*const u16, *const u16, *const u16) -> u32;
    type VersionFn = unsafe extern "C" fn() -> u32;
    let f = Tmp::new("glue.dll", &synth_pe(false, 0x14c, 14 << 16 | 51, 0));
    let check = |keep: KeepFn, version: VersionFn| {
        // SAFETY: no arguments
        assert_eq!(unsafe { version() }, 1);
        let p = wz(&wide(&f.path()));
        let v = wz(&wide("14.28.29334.0"));
        let pr = wz(&wide(ME));
        // SAFETY: NUL-terminated strings
        let newer = unsafe { keep(p.as_ptr(), v.as_ptr(), pr.as_ptr()) };
        assert_eq!(newer, Keep::NewerOnDisk as u32);
        // SAFETY: NULL version is allowed
        let none = unsafe { keep(p.as_ptr(), std::ptr::null(), pr.as_ptr()) };
        assert_eq!(none, Keep::Delete as u32);
    };
    check(vmmate_msiref_keep, vmmate_msiref_version);
    let Ok(dll) = std::env::var("VMMATE_MSIREF_TEST_DLL") else {
        println!("SKIP export by name: VMMATE_MSIREF_TEST_DLL unset");
        return;
    };
    let name = wz(&wide(&dll));
    // SAFETY: NUL-terminated path
    let m = unsafe { LoadLibraryW(name.as_ptr()) };
    assert!(!m.is_null(), "load {dll}");
    // SAFETY: a loaded module and NUL-terminated names
    let (k, v) = unsafe {
        (
            GetProcAddress(m, c"vmmate_msiref_keep".as_ptr().cast()),
            GetProcAddress(m, c"vmmate_msiref_version".as_ptr().cast()),
        )
    };
    assert!(!k.is_null() && !v.is_null(), "exports of {dll}");
    // SAFETY: the exports have exactly these C signatures (exports! abi "C")
    check(
        unsafe { std::mem::transmute::<*mut c_void, KeepFn>(k) },
        unsafe { std::mem::transmute::<*mut c_void, VersionFn>(v) },
    );
}
