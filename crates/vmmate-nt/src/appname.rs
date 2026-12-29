// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The name a Windows program goes by on the Mac (Dock, menu bar, app switcher, Activity Monitor):
//! its version resource's `FileDescription`, else its `ProductName`, else the file name of its
//! executable without the extension. winemac.drv asks once per process, before Cocoa starts
//! (engine patch 0204 "winemac-app-name"); before it, every program was
//! named by the loader's embedded Info.plist.
//!
//! The image is the process's own mapped main executable (in-memory layout: offsets are RVAs),
//! but untrusted all the same: every read goes through `mach_vm_read_overwrite` (an unreadable or
//! unmapped page is a failed read, never a fault) and is bounds-checked against `SizeOfImage`;
//! directory walks are capped. No allocation (a stack buffer for the version block).

/// Longest name handed out, in bytes of UTF-8 (the Dock truncates long names anyway).
pub const MAX_NAME: usize = 96;
/// Bytes of the version resource looked at (the string tables come early in it).
const VERSION_MAX: usize = 8192;
const RT_VERSION: u32 = 16;

/// Reads `buf.len()` bytes at offset `off` of the image; false when any byte is unreadable.
pub trait Image {
    fn read(&self, off: u32, buf: &mut [u8]) -> bool;
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn read_u32(img: &dyn Image, off: u32) -> Option<u32> {
    let mut b = [0u8; 4];
    img.read(off, &mut b).then(|| u32::from_le_bytes(b))
}

/// The version resource's (offset, size) in the image: the first `RT_VERSION` entry's first
/// language.
fn version_resource(img: &dyn Image) -> Option<(u32, u32)> {
    let mut dos = [0u8; 64];
    if !img.read(0, &mut dos) || &dos[..2] != b"MZ" {
        return None;
    }
    let nt = u32_at(&dos, 0x3c)?;
    if nt > 0x1000_0000 {
        return None;
    }
    let mut h = [0u8; 4 + 20 + 240];
    if !img.read(nt, &mut h) || &h[..4] != b"PE\0\0" {
        return None;
    }
    let opt = 24;
    let (count_at, dirs_at) = match u16_at(&h, opt)? {
        0x10b => (opt + 92, opt + 96),
        0x20b => (opt + 108, opt + 112),
        _ => return None,
    };
    let size_of_image = u32_at(&h, opt + 56)?;
    if u32_at(&h, count_at)? < 3 {
        return None;
    }
    let rsrc = u32_at(&h, dirs_at + 16)?;
    let rsrc_size = u32_at(&h, dirs_at + 20)?;
    if rsrc == 0 || rsrc_size < 16 || rsrc.checked_add(rsrc_size)? > size_of_image {
        return None;
    }
    // directory -> entry: (subdirectory?, offset from rsrc)
    let entry = |dir: u32, want: Option<u32>| -> Option<(bool, u32)> {
        let mut d = [0u8; 16];
        if dir.checked_add(16)? > rsrc_size || !img.read(rsrc + dir, &mut d) {
            return None;
        }
        let named = u32::from(u16_at(&d, 12)?);
        let ids = u32::from(u16_at(&d, 14)?);
        let total = (named + ids).min(512);
        let first = if want.is_some() { named } else { 0 };
        for i in first..total {
            let at = dir + 16 + i * 8;
            if at + 8 > rsrc_size {
                return None;
            }
            let mut e = [0u8; 8];
            if !img.read(rsrc + at, &mut e) {
                return None;
            }
            let name = u32_at(&e, 0)?;
            let data = u32_at(&e, 4)?;
            if want.is_none_or(|w| name == w) {
                return Some((data & 0x8000_0000 != 0, data & 0x7fff_ffff));
            }
        }
        None
    };
    let (sub, types) = entry(0, Some(RT_VERSION))?;
    if !sub {
        return None;
    }
    let (sub, names) = entry(types, None)?;
    if !sub {
        return None;
    }
    let (sub, data) = entry(names, None)?;
    if sub || data.checked_add(16)? > rsrc_size {
        return None;
    }
    let rva = read_u32(img, rsrc + data)?;
    let size = read_u32(img, rsrc + data + 4)?;
    if size == 0 || rva.checked_add(size)? > size_of_image {
        return None;
    }
    Some((rva, size))
}

/// One block of a version resource at `at` within `b` (bounded by `end`): its key (as UTF-16
/// code units, offset and length), the offset of its value and of its first child, and its end.
struct Block {
    key: usize,
    key_len: usize,
    value: usize,
    children: usize,
    end: usize,
}

fn align4(x: usize) -> usize {
    (x + 3) & !3
}

fn block(b: &[u8], at: usize, end: usize) -> Option<Block> {
    let len = usize::from(u16_at(b, at)?);
    if len < 6 {
        return None;
    }
    let bend = (at + len).min(end).min(b.len());
    let value_len = usize::from(u16_at(b, at + 2)?);
    let text = u16_at(b, at + 4)? == 1;
    let key = at + 6;
    let mut k = key;
    while k + 2 <= bend && u16_at(b, k)? != 0 {
        k += 2;
    }
    if k + 2 > bend {
        return None;
    }
    let value = align4(k + 2);
    let value_bytes = if text { value_len * 2 } else { value_len };
    let children = align4(value + value_bytes).min(bend);
    Some(Block {
        key,
        key_len: (k - key) / 2,
        value,
        children,
        end: bend,
    })
}

fn key_is(b: &[u8], blk: &Block, s: &str) -> bool {
    blk.key_len == s.len()
        && s.bytes()
            .enumerate()
            .all(|(i, c)| u16_at(b, blk.key + 2 * i) == Some(u16::from(c)))
}

/// Every child block of `parent`.
fn children<'a>(b: &'a [u8], parent: &Block) -> impl Iterator<Item = Block> + 'a {
    let (mut at, end) = (parent.children, parent.end);
    let mut n = 0;
    core::iter::from_fn(move || {
        n += 1;
        if n > 256 || at + 6 > end {
            return None;
        }
        let c = block(b, at, end)?;
        at = align4(c.end).max(at + 4);
        Some(c)
    })
}

/// A text value's UTF-16 code units: (offset, count), up to its NUL or its block's end.
fn text_value(b: &[u8], blk: &Block) -> (usize, usize) {
    let mut n = 0;
    while blk.value + 2 * n + 2 <= blk.end && u16_at(b, blk.value + 2 * n).is_some_and(|c| c != 0) {
        n += 1;
    }
    (blk.value, n)
}

/// The `FileDescription` (else `ProductName`) of a version resource: the US English string table
/// when there is one, else the first table that has either.
fn version_name(b: &[u8]) -> Option<(usize, usize)> {
    let root = block(b, 0, b.len())?;
    if !key_is(b, &root, "VS_VERSION_INFO") {
        return None;
    }
    let mut best = None;
    for sfi in children(b, &root).filter(|c| key_is(b, c, "StringFileInfo")) {
        for table in children(b, &sfi) {
            let mut desc = None;
            let mut product = None;
            for s in children(b, &table) {
                let v = text_value(b, &s);
                if v.1 == 0 || is_blank(b, v) {
                    continue;
                }
                if key_is(b, &s, "FileDescription") {
                    desc = Some(v);
                } else if key_is(b, &s, "ProductName") {
                    product = Some(v);
                }
            }
            let found = desc.or(product);
            let english = table.key_len >= 4
                && (0..4).all(|i| u16_at(b, table.key + 2 * i) == Some(u16::from(b"0409"[i])));
            if found.is_some() && (english || best.is_none()) {
                best = found;
                if english {
                    return best;
                }
            }
        }
    }
    best
}

fn is_blank(b: &[u8], (at, n): (usize, usize)) -> bool {
    (0..n).all(|i| u16_at(b, at + 2 * i).is_none_or(|c| c <= 0x20))
}

/// Unicode format characters (general category Cf: bidi overrides and isolates, zero-width
/// characters, the byte order mark, ...), which can disguise a name or make it render empty.
fn is_format(c: char) -> bool {
    matches!(u32::from(c),
        0x00ad | 0x0600..=0x0605 | 0x061c | 0x06dd | 0x070f | 0x0890..=0x0891 | 0x08e2 | 0x180e
        | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x2064 | 0x2066..=0x206f | 0xfeff
        | 0xfff9..=0xfffb | 0x110bd | 0x110cd | 0x13430..=0x1343f | 0x1bca0..=0x1bca3
        | 0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f)
}

/// Names of macOS's own apps: a Windows program may not pass itself off as one of them.
const APPLE_NAMES: &[&str] = &[
    "Finder",
    "Dock",
    "System Settings",
    "System Preferences",
    "Keychain Access",
    "Terminal",
    "Activity Monitor",
    "Safari",
    "App Store",
    "Software Update",
    "loginwindow",
    "SystemUIServer",
    "Control Center",
    "Notification Center",
    "Spotlight",
    "Siri",
    "Passwords",
    "Installer",
    "Archive Utility",
    "Disk Utility",
    "Console",
    "Script Editor",
    "Mail",
    "Messages",
];
const WINDOWS_SUFFIX: &str = " (Windows)";

/// " (Windows)" after a name that is (case-insensitively) an Apple app's; the name is cut on a
/// character boundary when the suffix would not fit.
fn mark_apple_name(out: &mut [u8], len: &mut usize) {
    let name = core::str::from_utf8(&out[..*len]).unwrap_or("");
    if !APPLE_NAMES
        .iter()
        .any(|a| a.eq_ignore_ascii_case(name.trim()))
    {
        return;
    }
    let mut keep = (*len).min(out.len().saturating_sub(WINDOWS_SUFFIX.len()));
    while keep > 0 && !name.is_char_boundary(keep) {
        keep -= 1;
    }
    if keep + WINDOWS_SUFFIX.len() > out.len() {
        return;
    }
    out[keep..keep + WINDOWS_SUFFIX.len()].copy_from_slice(WINDOWS_SUFFIX.as_bytes());
    *len = keep + WINDOWS_SUFFIX.len();
}

/// Appends UTF-16 `units` as UTF-8 to `out` (from `*len`), control characters dropped, runs of
/// white space folded to one space, cut on a character boundary at `out.len()`.
fn push_utf16(out: &mut [u8], len: &mut usize, units: impl Iterator<Item = u16>) {
    let mut space = false;
    for r in core::char::decode_utf16(units) {
        let c = r.unwrap_or(char::REPLACEMENT_CHARACTER);
        if c.is_whitespace() {
            space = *len > 0;
            continue;
        }
        if c.is_control() || is_format(c) {
            continue;
        }
        let mut tmp = [0u8; 4];
        let s = c.encode_utf8(&mut tmp);
        let need = s.len() + usize::from(space);
        if *len + need > out.len() {
            return;
        }
        if space {
            out[*len] = b' ';
            *len += 1;
            space = false;
        }
        out[*len..*len + s.len()].copy_from_slice(s.as_bytes());
        *len += s.len();
    }
}

/// The program's name into `out` (UTF-8, no NUL); returns its length (0: no name at all).
/// `path`: the image's path (NT or DOS form, UTF-16), the fallback.
pub fn display_name(img: Option<&dyn Image>, path: &[u16], out: &mut [u8]) -> usize {
    let out_len = out.len().min(MAX_NAME);
    let out = &mut out[..out_len];
    let mut len = 0;
    if let Some((rva, size)) = img.and_then(version_resource) {
        let mut buf = [0u8; VERSION_MAX];
        let n = (size as usize).min(VERSION_MAX);
        if img.is_some_and(|i| i.read(rva, &mut buf[..n])) {
            let b = &buf[..n];
            if let Some((at, count)) = version_name(b) {
                push_utf16(
                    out,
                    &mut len,
                    (0..count).filter_map(|i| u16_at(b, at + 2 * i)),
                );
            }
        }
    }
    if len == 0 {
        let start = path
            .iter()
            .rposition(|&c| c == u16::from(b'\\') || c == u16::from(b'/'))
            .map_or(0, |p| p + 1);
        let file = &path[start..];
        let stem = match file.iter().rposition(|&c| c == u16::from(b'.')) {
            Some(dot) if dot > 0 => &file[..dot],
            _ => file,
        };
        push_utf16(out, &mut len, stem.iter().copied());
    }
    mark_apple_name(out, &mut len);
    len
}

/// The current process's memory at `base` (its mapped main image), read through
/// `mach_vm_read_overwrite` so that an unreadable page fails the read instead of faulting.
struct Mapped {
    base: usize,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_vm_read_overwrite(
        task: u32,
        address: u64,
        size: u64,
        data: u64,
        out_size: *mut u64,
    ) -> i32;
}

impl Image for Mapped {
    fn read(&self, off: u32, buf: &mut [u8]) -> bool {
        let Some(addr) = self.base.checked_add(off as usize) else {
            return false;
        };
        if buf.is_empty() || addr.checked_add(buf.len()).is_none() {
            return buf.is_empty();
        }
        kernel_read(addr, buf)
    }
}

/// `buf.len()` bytes of our own memory at `addr`, copied by the kernel: an unreadable page fails
/// the read instead of faulting.
#[cfg(target_os = "macos")]
pub(crate) fn kernel_read(addr: usize, buf: &mut [u8]) -> bool {
    let mut got = 0u64;
    // SAFETY: the kernel copies at most buf.len() bytes into the live local buffer `buf`
    // (or fails without touching it); mach_task_self_ is libSystem's initialised task port.
    let kr = unsafe {
        mach_vm_read_overwrite(
            mach_task_self_,
            addr as u64,
            buf.len() as u64,
            buf.as_mut_ptr() as u64,
            &mut got,
        )
    };
    kr == 0 && got == buf.len() as u64
}

/// The Linux test host (crate::host): the same read through `process_vm_readv` on ourselves.
#[cfg(target_os = "linux")]
pub(crate) fn kernel_read(addr: usize, buf: &mut [u8]) -> bool {
    let local = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let remote = libc::iovec {
        iov_base: addr as *mut libc::c_void,
        iov_len: buf.len(),
    };
    // SAFETY: the kernel copies at most buf.len() bytes into the live local buffer `buf`
    // (or fails without touching it); `remote` is only read through the kernel.
    let n = unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0) };
    n == buf.len() as isize
}

/// winemac.drv (engine patch 0204 "winemac-app-name"): the name of this process's program into `out`
/// (`out_size` bytes, UTF-8, NUL-terminated); returns the length without the NUL, 0 for none.
/// `base`: the main image's address (PEB ImageBaseAddress, 0 for none); `path`/`path_len`: its
/// path in UTF-16 code units (ProcessParameters ImagePathName), the fallback.
///
/// # Safety
/// `path` points to `path_len` readable code units (or is null); `out` to `out_size` writable
/// bytes (or is null). `base` is only read through the kernel (never dereferenced).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_app_display_name(
    base: usize,
    path: *const u16,
    path_len: u32,
    out: *mut u8,
    out_size: u32,
) -> u32 {
    if out.is_null() || out_size < 2 {
        return 0;
    }
    let path: &[u16] = if path.is_null() {
        &[]
    } else {
        // SAFETY: caller contract.
        unsafe { core::slice::from_raw_parts(path, path_len.min(4096) as usize) }
    };
    // SAFETY: caller contract.
    let out = unsafe { core::slice::from_raw_parts_mut(out, out_size as usize) };
    let img = Mapped { base };
    let n = {
        let (dst, _) = out.split_at_mut(out.len() - 1);
        display_name((base != 0).then_some(&img as &dyn Image), path, dst)
    };
    out[n] = 0;
    n as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bytes(Vec<u8>);
    impl Image for Bytes {
        fn read(&self, off: u32, buf: &mut [u8]) -> bool {
            let o = off as usize;
            match self.0.get(o..o + buf.len()) {
                Some(s) => {
                    buf.copy_from_slice(s);
                    true
                }
                None => false,
            }
        }
    }

    fn w16(s: &str) -> Vec<u8> {
        s.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    }
    fn pad4(v: &mut Vec<u8>) {
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
    }
    /// A version block: key, (value bytes, text?, wValueLength), children.
    fn blk(key: &str, value: &[u8], text: bool, vlen: u16, kids: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![0, 0];
        v.extend(vlen.to_le_bytes());
        v.extend(u16::from(text).to_le_bytes());
        v.extend(w16(key));
        pad4(&mut v);
        v.extend(value);
        for k in kids {
            pad4(&mut v);
            v.extend(k);
        }
        let n = v.len() as u16;
        v[..2].copy_from_slice(&n.to_le_bytes());
        v
    }
    fn s(key: &str, val: &str) -> Vec<u8> {
        let units = val.encode_utf16().count() as u16 + 1;
        blk(key, &w16(val), true, units, &[])
    }
    fn version(tables: &[(&str, Vec<Vec<u8>>)]) -> Vec<u8> {
        let fixed = [0u8; 52];
        let t: Vec<Vec<u8>> = tables
            .iter()
            .map(|(k, v)| blk(k, &[], true, 0, v))
            .collect();
        let sfi = blk("StringFileInfo", &[], true, 0, &t);
        blk("VS_VERSION_INFO", &fixed, false, 52, &[sfi])
    }
    /// A PE32+ image (in-memory layout) with `ver` as its only resource.
    fn image(ver: Option<&[u8]>, pe32: bool) -> Bytes {
        let mut m = vec![0u8; 0x3000];
        m[..2].copy_from_slice(b"MZ");
        m[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        m[0x80..0x84].copy_from_slice(b"PE\0\0");
        let opt = 0x80 + 24;
        let (count, dirs) = if pe32 {
            (opt + 92, opt + 96)
        } else {
            (opt + 108, opt + 112)
        };
        m[opt..opt + 2].copy_from_slice(&(if pe32 { 0x10bu16 } else { 0x20b }).to_le_bytes());
        m[opt + 56..opt + 60].copy_from_slice(&0x3000u32.to_le_bytes());
        m[count..count + 4].copy_from_slice(&16u32.to_le_bytes());
        if let Some(ver) = ver {
            let r = 0x1000usize;
            m[dirs + 16..dirs + 20].copy_from_slice(&(r as u32).to_le_bytes());
            m[dirs + 20..dirs + 24].copy_from_slice(&0x1000u32.to_le_bytes());
            let dir = |m: &mut Vec<u8>, at: usize, id: u32, data: u32| {
                m[at + 14..at + 16].copy_from_slice(&1u16.to_le_bytes());
                m[at + 16..at + 20].copy_from_slice(&id.to_le_bytes());
                m[at + 20..at + 24].copy_from_slice(&data.to_le_bytes());
            };
            dir(&mut m, r, 16, 0x8000_0018);
            dir(&mut m, r + 0x18, 1, 0x8000_0030);
            dir(&mut m, r + 0x30, 0x409, 0x48);
            m[r + 0x48..r + 0x4c].copy_from_slice(&((r + 0x58) as u32).to_le_bytes());
            m[r + 0x4c..r + 0x50].copy_from_slice(&(ver.len() as u32).to_le_bytes());
            m[r + 0x58..r + 0x58 + ver.len()].copy_from_slice(ver);
        }
        Bytes(m)
    }
    fn name(img: Option<&Bytes>, path: &str) -> String {
        let p: Vec<u16> = path.encode_utf16().collect();
        let mut out = [0u8; 128];
        let n = display_name(img.map(|i| i as &dyn Image), &p, &mut out);
        String::from_utf8(out[..n].to_vec()).unwrap()
    }

    #[test]
    fn file_description_then_product_then_file_name() {
        let v = version(&[(
            "040904b0",
            vec![
                s("CompanyName", "X"),
                s("FileDescription", "Paint.NET"),
                s("ProductName", "paint.net"),
            ],
        )]);
        assert_eq!(
            name(
                Some(&image(Some(&v), false)),
                r"C:\Program Files\p\PaintDotNet.exe"
            ),
            "Paint.NET"
        );
        assert_eq!(name(Some(&image(Some(&v), true)), "x.exe"), "Paint.NET");
        let v = version(&[(
            "040904b0",
            vec![s("FileDescription", "  "), s("ProductName", "Rufus")],
        )]);
        assert_eq!(name(Some(&image(Some(&v), false)), "rufus-4.exe"), "Rufus");
        assert_eq!(
            name(
                Some(&image(None, false)),
                r"\??\C:\windows\system32\notepad.exe"
            ),
            "notepad"
        );
        assert_eq!(name(None, "/a/b/My.App.exe"), "My.App");
        assert_eq!(name(None, ".hidden"), ".hidden");
        assert_eq!(name(None, ""), "");
    }

    #[test]
    fn english_table_wins_else_first() {
        let v = version(&[
            ("040704b0", vec![s("FileDescription", "Editor DE")]),
            ("040904b0", vec![s("FileDescription", "Editor")]),
        ]);
        assert_eq!(name(Some(&image(Some(&v), false)), "e.exe"), "Editor");
        let v = version(&[
            ("040704b0", vec![s("FileDescription", "Editor DE")]),
            ("041104b0", vec![s("FileDescription", "J")]),
        ]);
        assert_eq!(name(Some(&image(Some(&v), false)), "e.exe"), "Editor DE");
    }

    #[test]
    fn names_are_cleaned_and_capped() {
        let v = version(&[(
            "040904b0",
            vec![s("FileDescription", " Foo\t\u{1}  Bar \u{e9}t\u{e9} ")],
        )]);
        assert_eq!(
            name(Some(&image(Some(&v), false)), "e.exe"),
            "Foo Bar \u{e9}t\u{e9}"
        );
        let long = "\u{e9}".repeat(200);
        let v = version(&[("040904b0", vec![s("FileDescription", &long)])]);
        let n = name(Some(&image(Some(&v), false)), "e.exe");
        assert_eq!(n.len(), MAX_NAME);
        assert!(n.chars().all(|c| c == '\u{e9}'));
    }

    #[test]
    fn format_characters_dropped_and_apple_names_marked() {
        let v = version(&[(
            "040904b0",
            vec![s(
                "FileDescription",
                "\u{202e}exe.\u{200b}doc\u{2066}x\u{2069}\u{feff}",
            )],
        )]);
        assert_eq!(name(Some(&image(Some(&v), false)), "e.exe"), "exe.docx");
        let v = version(&[(
            "040904b0",
            vec![
                s("FileDescription", "\u{200b}\u{200d}\u{202e}"),
                s("ProductName", "P"),
            ],
        )]);
        assert_eq!(
            name(Some(&image(Some(&v), false)), r"C:\x\Real Tool.exe"),
            "Real Tool"
        );
        for d in [
            "Finder",
            " finder ",
            "SYSTEM SETTINGS",
            "Activity\u{200b} Monitor",
        ] {
            let v = version(&[("040904b0", vec![s("FileDescription", d)])]);
            let n = name(Some(&image(Some(&v), false)), "e.exe");
            assert!(n.ends_with(" (Windows)"), "{d:?} -> {n:?}");
        }
        assert_eq!(name(None, r"C:\x\dock.exe"), "dock (Windows)");
        assert_eq!(name(None, r"C:\x\Finders.exe"), "Finders");
        let mut out = [0u8; 8];
        let p: Vec<u16> = "Finder.exe".encode_utf16().collect();
        let n = display_name(None, &p, &mut out);
        assert_eq!(&out[..n], b"Finder"); // a buffer too small for the suffix keeps the name (the FFI passes 256 bytes)
    }

    #[test]
    fn malformed_images_fall_back() {
        let v = version(&[("040904b0", vec![s("FileDescription", "Good")])]);
        // every truncation and every corrupted byte of the version block: no panic, some name
        for cut in 0..v.len() {
            let _ = name(Some(&image(Some(&v[..cut]), false)), "f.exe");
        }
        for i in 0..v.len() {
            for b in [0u8, 0xff, 3] {
                let mut w = v.clone();
                w[i] = b;
                assert!(!name(Some(&image(Some(&w), false)), "f.exe").is_empty());
            }
        }
        let mut img = image(Some(&v), false);
        img.0[0x80] = b'X';
        assert_eq!(name(Some(&img), "f.exe"), "f");
        let mut img = image(Some(&v), false);
        img.0.truncate(0x1060); // resource data past the readable bytes
        assert_eq!(name(Some(&img), "f.exe"), "f");
    }

    #[test]
    fn ffi_terminates_and_handles_nulls() {
        let p: Vec<u16> = r"C:\a\Tool.exe".encode_utf16().collect();
        let mut out = [0xaau8; 8];
        // SAFETY: valid buffers; base 0 = no image.
        let n = unsafe { vmm_app_display_name(0, p.as_ptr(), p.len() as u32, out.as_mut_ptr(), 8) };
        assert_eq!((n, &out[..5]), (4, &b"Tool\0"[..]));
        // SAFETY: null path is allowed.
        let n = unsafe { vmm_app_display_name(0, core::ptr::null(), 0, out.as_mut_ptr(), 8) };
        assert_eq!((n, out[0]), (0, 0));
        // the process's own memory through the kernel: an unmapped base reads nothing
        // SAFETY: base is never dereferenced.
        let n =
            unsafe { vmm_app_display_name(0x10, p.as_ptr(), p.len() as u32, out.as_mut_ptr(), 3) };
        assert_eq!((n, &out[..3]), (2, &b"To\0"[..]));
    }
}
