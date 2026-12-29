//! The host's font files, listed natively for every environment.
//!
//! Engine patch 0011 makes the first GUI process of a wineserver list the Mac's fonts
//! through CoreText and record the files in a volatile registry value
//! (`HKCU\Software\Wine\Fonts\HostFonts`, `Files`: NUL-terminated POSIX paths) that later
//! processes replay. "First process" meant every boot: the listing cost ~110 ms (and ~3 MB of
//! CoreText objects) on the boot's critical path, once per wineserver. The controller now
//! lists them itself, natively and once per font-set fingerprint, with the same CoreText
//! calls in the same order as Wine (`list_mac_fonts` in win32u: available fonts without
//! duplicates, their URLs collected in a set, `.pfa`/`.pfb` skipped, the set's order), and
//! puts the list in the environment (`<prefix>/.vmmate-host-fonts`); the Rust boot step
//! (vmmate-svchost) loads it into the volatile value before any process starts, so every
//! process of every boot replays.
//!
//! Nothing flows back: the controller never reads the file from an environment. A list that
//! would not fit the engine's 512 KB recording limit is not written (the engine then lists as
//! before). The fingerprint covers the font directories CoreText reads: each directory's
//! modification time, and the size and modification time of every file under it (`stat` only,
//! decided 11 Nov 2026), so a font installed, removed or rewritten in place changes
//! it.

use std::ffi::{c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

type CFTypeRef = *const c_void;

#[repr(C)]
struct Opaque {
    _p: [u8; 0],
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: Opaque;
    static kCFTypeDictionaryValueCallBacks: Opaque;
    static kCFTypeSetCallBacks: Opaque;
    fn CFDictionaryCreate(
        alloc: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        n: isize,
        kcb: *const Opaque,
        vcb: *const Opaque,
    ) -> CFTypeRef;
    fn CFArrayGetCount(a: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(a: CFTypeRef, i: isize) -> CFTypeRef;
    fn CFSetCreateMutable(alloc: CFTypeRef, cap: isize, cb: *const Opaque) -> CFTypeRef;
    fn CFSetAddValue(set: CFTypeRef, v: CFTypeRef);
    fn CFSetApplyFunction(
        set: CFTypeRef,
        f: extern "C" fn(CFTypeRef, *mut c_void),
        ctx: *mut c_void,
    );
    fn CFURLCopyPathExtension(url: CFTypeRef) -> CFTypeRef;
    fn CFURLCopyFileSystemPath(url: CFTypeRef, style: isize) -> CFTypeRef;
    fn CFStringCompare(a: CFTypeRef, b: CFTypeRef, flags: usize) -> isize;
    fn CFStringCreateWithCString(alloc: CFTypeRef, s: *const c_char, enc: u32) -> CFTypeRef;
    fn CFStringGetMaximumSizeOfFileSystemRepresentation(s: CFTypeRef) -> isize;
    fn CFStringGetFileSystemRepresentation(s: CFTypeRef, buf: *mut c_char, max: isize) -> bool;
    fn CFRelease(t: CFTypeRef);
}

#[link(name = "CoreText", kind = "framework")]
unsafe extern "C" {
    static kCTFontCollectionRemoveDuplicatesOption: CFTypeRef;
    static kCTFontURLAttribute: CFTypeRef;
    fn CTFontCollectionCreateFromAvailableFonts(options: CFTypeRef) -> CFTypeRef;
    fn CTFontCollectionCreateMatchingFontDescriptors(col: CFTypeRef) -> CFTypeRef;
    fn CTFontDescriptorCopyAttribute(desc: CFTypeRef, attr: CFTypeRef) -> CFTypeRef;
}

const UTF8: u32 = 0x0800_0100;
const COMPARE_CASE_INSENSITIVE: usize = 1;
const POSIX_PATH_STYLE: isize = 0;
/// win32u's recording limit (`HOST_FONTS_MAX`, patch 0011).
pub const MAX_LIST: usize = 512 * 1024;
/// The file the boot step loads (vmmate-svchost `bootwin.rs` reads the same name).
pub const FILE: &str = ".vmmate-host-fonts";

/// Releases a CoreFoundation object when dropped.
struct Cf(CFTypeRef);

impl Drop for Cf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: an owned (Create/Copy) reference, released once.
            unsafe { CFRelease(self.0) };
        }
    }
}

extern "C" fn collect(url: CFTypeRef, ctx: *mut c_void) {
    // SAFETY: `ctx` is the `Vec<u8>` `list()` passes; `url` a CFURL from the set.
    let out = unsafe { &mut *ctx.cast::<Vec<u8>>() };
    // SAFETY: `url` is a CFURL from the set; the copied string is owned (released by Cf's drop)
    let path = Cf(unsafe { CFURLCopyFileSystemPath(url, POSIX_PATH_STYLE) });
    if path.0.is_null() {
        return;
    }
    // SAFETY: `path.0` is a non-null CFString
    let max = unsafe { CFStringGetMaximumSizeOfFileSystemRepresentation(path.0) };
    if max <= 0 || max > 64 * 1024 {
        return;
    }
    let mut buf = vec![0u8; max as usize];
    // SAFETY: `buf` holds `max` bytes, the size CF reported for this string
    if !unsafe { CFStringGetFileSystemRepresentation(path.0, buf.as_mut_ptr().cast(), max) } {
        return;
    }
    let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    out.extend_from_slice(&buf[..n]);
    out.push(0);
}

/// The host's font files in win32u's order, NUL-terminated each (patch 0011's format).
pub fn list() -> Option<Vec<u8>> {
    // SAFETY: CoreFoundation/CoreText calls with objects owned by `Cf` guards; borrowed
    // values (array elements) are not released.
    unsafe {
        let key = kCTFontCollectionRemoveDuplicatesOption;
        let value = kCFBooleanTrue;
        let options = Cf(CFDictionaryCreate(
            std::ptr::null(),
            &key,
            &value,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        ));
        let col = Cf(CTFontCollectionCreateFromAvailableFonts(options.0));
        if col.0.is_null() {
            return None;
        }
        let descs = Cf(CTFontCollectionCreateMatchingFontDescriptors(col.0));
        if descs.0.is_null() {
            return None;
        }
        let urls = Cf(CFSetCreateMutable(
            std::ptr::null(),
            0,
            &kCFTypeSetCallBacks,
        ));
        if urls.0.is_null() {
            return None;
        }
        let pfa = Cf(CFStringCreateWithCString(
            std::ptr::null(),
            c"pfa".as_ptr(),
            UTF8,
        ));
        let pfb = Cf(CFStringCreateWithCString(
            std::ptr::null(),
            c"pfb".as_ptr(),
            UTF8,
        ));
        for i in 0..CFArrayGetCount(descs.0) {
            let desc = CFArrayGetValueAtIndex(descs.0, i);
            let url = Cf(CTFontDescriptorCopyAttribute(desc, kCTFontURLAttribute));
            if url.0.is_null() {
                continue;
            }
            let ext = Cf(CFURLCopyPathExtension(url.0));
            if !ext.0.is_null()
                && (CFStringCompare(ext.0, pfa.0, COMPARE_CASE_INSENSITIVE) == 0
                    || CFStringCompare(ext.0, pfb.0, COMPARE_CASE_INSENSITIVE) == 0)
            {
                continue;
            }
            CFSetAddValue(urls.0, url.0);
        }
        let mut out: Vec<u8> = Vec::new();
        CFSetApplyFunction(urls.0, collect, (&mut out as *mut Vec<u8>).cast());
        Some(out)
    }
}

/// The directories CoreText lists fonts from (system, downloadable assets, local, user):
/// their modification times change when a font is added or removed.
fn font_dirs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = [
        "/System/Library/Fonts",
        "/System/Library/Fonts/Supplemental",
        "/Library/Fonts",
        "/Network/Library/Fonts",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    if let Ok(rd) = std::fs::read_dir("/System/Library/AssetsV2") {
        let mut assets: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("com_apple_MobileAsset_Font"))
            })
            .collect();
        assets.sort();
        v.extend(assets);
    }
    if let Some(h) = std::env::var_os("HOME") {
        v.push(Path::new(&h).join("Library/Fonts"));
    }
    v
}

thread_local! {
    /// The fingerprint of the launch running on this thread: `None` outside a
    /// [`launch_scope`], `Some(None)` until it is first needed.
    static LAUNCH: std::cell::Cell<Option<Option<u64>>> = const { std::cell::Cell::new(None) };
}

/// While the returned guard lives, this thread computes the fingerprint at most once: a launch
/// asks for it for the host list, the face cache and the font index. A scope inside
/// another is part of it.
pub fn launch_scope() -> LaunchScope {
    LaunchScope {
        outer: LAUNCH.with(|l| {
            let outer = l.get().is_none();
            if outer {
                l.set(Some(None));
            }
            outer
        }),
    }
}

/// See [`launch_scope`].
pub struct LaunchScope {
    outer: bool,
}

impl Drop for LaunchScope {
    fn drop(&mut self) {
        if self.outer {
            LAUNCH.with(|l| l.set(None));
        }
    }
}

/// The font set's fingerprint, once per launch (see [`launch_scope`]).
pub fn fingerprint() -> u64 {
    match LAUNCH.with(std::cell::Cell::get) {
        Some(Some(fp)) => fp,
        Some(None) => {
            let fp = walk_fingerprint();
            LAUNCH.with(|l| l.set(Some(Some(fp))));
            fp
        }
        None => walk_fingerprint(),
    }
}

#[cfg(test)]
thread_local! {
    static WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Every font directory's path and modification time, and every file's path, size and
/// modification time below it (`stat` only).
fn walk_fingerprint() -> u64 {
    #[cfg(test)]
    WALKS.with(|w| w.set(w.get() + 1));
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |b: &[u8]| {
        for &x in b {
            h ^= x as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    let nanos = |m: &std::fs::Metadata| {
        m.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos())
    };
    let mut seen = 0usize;
    for d in font_dirs() {
        mix(d.as_os_str().as_encoded_bytes());
        mix(&std::fs::metadata(&d).map_or(0, |m| nanos(&m)).to_le_bytes());
        // every file below, depth first in name order, links not followed
        let mut stack = vec![(d, 0u32)];
        while let Some((dir, depth)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<std::fs::DirEntry> = rd.flatten().collect();
            entries.sort_by_key(std::fs::DirEntry::file_name);
            for e in entries {
                seen += 1;
                if seen > MAX_FINGERPRINT_ENTRIES {
                    mix(b"too many entries");
                    return h;
                }
                let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                    continue;
                };
                if m.is_dir() {
                    if depth < MAX_FINGERPRINT_DEPTH {
                        stack.push((e.path(), depth + 1));
                    }
                } else {
                    mix(e.path().as_os_str().as_encoded_bytes());
                    mix(&m.len().to_le_bytes());
                    mix(&nanos(&m).to_le_bytes());
                }
            }
        }
    }
    h
}

/// Entries the fingerprint looks at, at most (the Mac has a few thousand font files).
const MAX_FINGERPRINT_ENTRIES: usize = 200_000;
/// Directory levels below a font directory the fingerprint walks (the font assets nest a few).
const MAX_FINGERPRINT_DEPTH: u32 = 8;

/// Whether a list is what win32u could have recorded (bounded, NUL-terminated absolute
/// paths).
pub fn valid(list: &[u8]) -> bool {
    !list.is_empty()
        && list.len() <= MAX_LIST
        && list.last() == Some(&0)
        && list[..list.len() - 1]
            .split(|&b| b == 0)
            .all(|p| p.first() == Some(&b'/'))
}

static CACHE: Mutex<Option<(u64, Option<Vec<u8>>)>> = Mutex::new(None);

/// The current list (cached in the controller per fingerprint; on disk under
/// `<home>/cache/host-fonts/` so a new controller does not list again).
pub fn current(home: &Path) -> Option<Vec<u8>> {
    let fp = fingerprint();
    let mut c = CACHE.lock().ok()?;
    if let Some((f, l)) = c.as_ref()
        && *f == fp
    {
        return l.clone();
    }
    let disk = home.join("cache/host-fonts").join(format!("{fp:016x}"));
    let list = std::fs::read(&disk).ok().filter(|l| valid(l)).or_else(|| {
        let l = list().filter(|l| valid(l))?;
        if let Some(dir) = disk.parent() {
            let _ = std::fs::create_dir_all(dir);
            let tmp = disk.with_extension("tmp");
            if std::fs::write(&tmp, &l).is_ok() {
                let _ = std::fs::rename(&tmp, &disk);
            }
        }
        Some(l)
    });
    *c = Some((fp, list.clone()));
    list
}

/// Put the current list into an environment (only when it differs from what is there).
/// Returns the list's size in bytes, or 0 when there is none to give.
pub fn seed(home: &Path, prefix: &Path) -> usize {
    let target = prefix.join(FILE);
    let Some(list) = current(home) else {
        let _ = std::fs::remove_file(&target);
        return 0;
    };
    // the prefix is guest-writable: never follow a link there, never block on a FIFO (guestfs)
    if crate::guestfs::read_capped(prefix, &target, list.len() as u64).is_ok_and(|old| old == list)
    {
        return list.len();
    }
    if crate::guestfs::write_atomic(prefix, &target, &list, 0o644).is_err() {
        return 0;
    }
    list.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_like_win32u() {
        let l = list().expect("CoreText lists fonts");
        assert!(valid(&l), "{} bytes", l.len());
        let paths: Vec<&[u8]> = l[..l.len() - 1].split(|&b| b == 0).collect();
        assert!(paths.len() > 10);
        assert!(
            paths
                .iter()
                .all(|p| !p.ends_with(b".pfa") && !p.ends_with(b".pfb"))
        );
        // Deterministic: the same set in the same order on every call.
        assert_eq!(list().unwrap(), l);
    }

    #[test]
    fn validity() {
        assert!(valid(b"/a\0/b c\0"));
        assert!(!valid(b""));
        assert!(!valid(b"/a"));
        assert!(!valid(b"a\0"));
        assert!(!valid(b"/a\0\0"));
        assert!(!valid(&[b'/'; MAX_LIST + 1]));
        assert_eq!(fingerprint(), fingerprint());
        // Once per launch
        let walks = || WALKS.with(std::cell::Cell::get);
        let before = walks();
        {
            let _launch = launch_scope();
            let fp = fingerprint();
            let _inner = launch_scope();
            assert_eq!((fingerprint(), fingerprint()), (fp, fp));
        }
        assert_eq!(walks(), before + 1);
        fingerprint();
        assert_eq!(walks(), before + 2);
    }
}
