//! Window metadata for an on-screen presenter (`vmmate-present`): what a Mac window needs
//! besides pixels. winemagic's glue reports a top-level window's title, styles, owner,
//! minimized/maximized state, its activations and its icon; this module keeps them per window
//! and, once the window has a frame, writes them into a side file next to it. The presenter
//! reads the side file to give the Mac window its title, its kind (titled or borderless,
//! popup level, owned), its place in the window order and the Dock its icon.
//!
//! Side file `<VMMATE_FRAMES>/<hwnd as hex>.win`, little-endian, written only by the window's
//! own process (Wine runs these hooks in the window's thread) with `pwrite`:
//! ```text
//!   0  magic "VMMW"       4  version (1)
//!   8  seq (u64): odd while a write is in progress, even when stable (the reader re-reads the
//!      header and accepts it only when seq is even and the same before and after)
//!  16  style (u32)        20  exstyle (u32)
//!  24  owner (u32): the owner window's handle (0 none)
//!  28  state (u32): bit 0 minimized, bit 1 maximized, bit 2 the desktop window
//!  32  activated (u64): CLOCK_MONOTONIC nanoseconds of the window's last activation (0 never);
//!      the newest across an environment's windows is its foreground window
//!  40  pid (u32): the writing process (a file whose process is gone is stale)
//!  44  title length (u32, UTF-8 bytes, at most TITLE_MAX)
//!  48  icon width (u16)   50  icon height (u16) (0: no icon; at most ICON_MAX)
//!  52  icon serial (u32): bumped at each icon change, so a reader re-reads the pixels only then
//!  56  reserved (8 bytes)
//!  64  title (UTF-8, TITLE_MAX bytes)
//! 1088 icon pixels: width x height BGRA, straight (not premultiplied) alpha, top-down
//! ```
//! Everything in the file is the guest's: the reader bounds every length and sanitizes the
//! title (no control characters, at most [`TITLE_SHOWN`] characters).

use std::collections::HashMap;
use std::io::{Error, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const MAGIC: &[u8; 4] = b"VMMW";
pub const VERSION: u32 = 1;
/// Header and title.
pub const HEAD: usize = 1088;
const TITLE_OFF: usize = 64;
pub const TITLE_MAX: usize = HEAD - TITLE_OFF;
/// Largest icon side kept (the Dock shows at most 128 points; 128 px is enough at 1x and the
/// presenter's NSImage scales it).
pub const ICON_MAX: u32 = 128;
/// Characters of a title a presenter shows.
pub const TITLE_SHOWN: usize = 256;
pub const STATE_MINIMIZED: u32 = 1;
pub const STATE_MAXIMIZED: u32 = 2;
/// The environment's desktop window (never presented; a fullscreen window has the same rect).
pub const STATE_DESKTOP: u32 = 4;

/// What the window's process knows about one top-level window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meta {
    pub style: u32,
    pub exstyle: u32,
    pub owner: u32,
    pub state: u32,
    pub activated: u64,
    pub title: String,
    /// width, height, BGRA pixels
    pub icon: Option<(u32, u32, Vec<u8>)>,
    pub icon_serial: u32,
}

impl Meta {
    /// The file's header and title (HEAD bytes), seq left 0.
    fn head(&self, pid: u32) -> Vec<u8> {
        let mut h = vec![0u8; HEAD];
        h[..4].copy_from_slice(MAGIC);
        h[4..8].copy_from_slice(&VERSION.to_le_bytes());
        h[16..20].copy_from_slice(&self.style.to_le_bytes());
        h[20..24].copy_from_slice(&self.exstyle.to_le_bytes());
        h[24..28].copy_from_slice(&self.owner.to_le_bytes());
        h[28..32].copy_from_slice(&self.state.to_le_bytes());
        h[32..40].copy_from_slice(&self.activated.to_le_bytes());
        h[40..44].copy_from_slice(&pid.to_le_bytes());
        let t = truncate_utf8(&self.title, TITLE_MAX);
        h[44..48].copy_from_slice(&(t.len() as u32).to_le_bytes());
        let (iw, ih) = self.icon.as_ref().map_or((0, 0), |(w, h, _)| (*w, *h));
        h[48..50].copy_from_slice(&(iw as u16).to_le_bytes());
        h[50..52].copy_from_slice(&(ih as u16).to_le_bytes());
        h[52..56].copy_from_slice(&self.icon_serial.to_le_bytes());
        h[TITLE_OFF..TITLE_OFF + t.len()].copy_from_slice(t.as_bytes());
        h
    }
}

/// The longest prefix of `s` of at most `max` bytes that ends on a character boundary.
fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A title as a presenter may show it: control characters, bidi overrides, isolates and marks
/// (U+202A-E, U+2066-9, U+200E/F, U+061C) and line or paragraph separators (U+2028/9) become
/// spaces; zero-width and invisible characters (U+200B-D, U+2060-4, U+FEFF, U+180E, soft
/// hyphen) are dropped, so a title cannot hide or reorder text; at most [`TITLE_SHOWN`]
/// characters.
pub fn sanitize_title(raw: &str) -> String {
    raw.chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{200B}'..='\u{200D}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}' | '\u{180E}' | '\u{00AD}'
            )
        })
        .map(|c| {
            let hidden = matches!(
                c,
                '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{061C}'
                    | '\u{2028}'
                    | '\u{2029}'
            );
            if c.is_control() || hidden { ' ' } else { c }
        })
        .take(TITLE_SHOWN)
        .collect::<String>()
        .trim()
        .to_string()
}

// ---------------- the window's process: keep and write ----------------

struct Entry {
    meta: Meta,
    /// The side file, once the window has a frame (written from then on).
    file: Option<std::fs::File>,
    seq: u64,
    /// The icon serial last written to the file.
    icon_written: u32,
}

fn table() -> &'static Mutex<HashMap<u64, Entry>> {
    static T: OnceLock<Mutex<HashMap<u64, Entry>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

/// At most this many windows are kept per process (a guest creating windows without bound).
const MAX_ENTRIES: usize = 4096;

fn meta_path(dir: &Path, hwnd: u64) -> PathBuf {
    dir.join(format!("{hwnd:x}.win"))
}

/// Create (or truncate) the side file without following a link; mode 0600.
fn create_file(dir: &Path, hwnd: u64) -> Option<std::fs::File> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(meta_path(dir, hwnd).as_os_str().as_bytes()).ok()?;
    // SAFETY: a valid path; the result is checked and owned.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: just opened, owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let file = std::fs::File::from(fd);
    let m = file.metadata().ok()?;
    if !m.file_type().is_file() {
        return None;
    }
    file.set_len(0).ok()?;
    Some(file)
}

/// Write `e` into its file under the seqlock (header, title, and the icon when it changed).
fn write_entry(e: &mut Entry, pid: u32) {
    let Some(f) = e.file.as_ref() else { return };
    let odd = e.seq | 1;
    let _ = f.write_all_at(&odd.to_le_bytes(), 8);
    let mut head = e.meta.head(pid);
    head[8..16].copy_from_slice(&odd.to_le_bytes());
    let _ = f.write_all_at(&head, 0);
    if e.icon_written != e.meta.icon_serial {
        if let Some((_, _, px)) = e.meta.icon.as_ref() {
            let _ = f.write_all_at(px, HEAD as u64);
        }
        e.icon_written = e.meta.icon_serial;
    }
    e.seq = odd + 1;
    let _ = f.write_all_at(&e.seq.to_le_bytes(), 8);
}

fn frames_dir() -> Option<PathBuf> {
    let d = std::env::var_os("VMMATE_FRAMES")?;
    Some(PathBuf::from(d))
}

/// Change the metadata of `hwnd` with `f`, which says whether it changed anything; written
/// (and the presenter woken) when it did and the window has a side file.
pub(crate) fn update(hwnd: u64, f: impl FnOnce(&mut Meta) -> bool) {
    let Ok(mut t) = table().lock() else { return };
    if !t.contains_key(&hwnd) && t.len() >= MAX_ENTRIES {
        return;
    }
    let e = t.entry(hwnd).or_insert_with(|| Entry {
        meta: Meta::default(),
        file: None,
        seq: 0,
        icon_written: 0,
    });
    if f(&mut e.meta) && e.file.is_some() {
        write_entry(e, std::process::id());
        drop(t);
        crate::doorbell::ring();
    }
}

/// The window got a frame: create its side file and write what is known so far.
pub(crate) fn framed(hwnd: u64) {
    let Some(dir) = frames_dir() else { return };
    let Ok(mut t) = table().lock() else { return };
    if !t.contains_key(&hwnd) && t.len() >= MAX_ENTRIES {
        return;
    }
    let e = t.entry(hwnd).or_insert_with(|| Entry {
        meta: Meta::default(),
        file: None,
        seq: 0,
        icon_written: 0,
    });
    if e.file.is_some() {
        return;
    }
    e.file = create_file(&dir, hwnd);
    e.icon_written = 0;
    write_entry(e, std::process::id());
}

/// Write `meta` as `hwnd`'s side file in `dir` (owned by the current process).
#[cfg(any(test, feature = "test-support"))]
pub fn write(dir: &Path, hwnd: u64, meta: &Meta) -> Option<()> {
    let mut e = Entry {
        meta: meta.clone(),
        file: Some(create_file(dir, hwnd)?),
        seq: 0,
        icon_written: 0,
    };
    write_entry(&mut e, std::process::id());
    Some(())
}

/// The window is destroyed: forget it and remove its side file.
pub(crate) fn destroyed(hwnd: u64) {
    let gone = table().lock().ok().and_then(|mut t| t.remove(&hwnd));
    if gone.is_some_and(|e| e.file.is_some())
        && let Some(dir) = frames_dir()
    {
        let _ = std::fs::remove_file(meta_path(&dir, hwnd));
    }
}

/// Now, in the clock every process of the Mac shares (activation order across processes).
pub fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid timespec to fill; CLOCK_MONOTONIC is system-wide (every process sees
    // the same clock).
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

/// Convert a straight-alpha icon (BGRA) that is at most [`ICON_MAX`] on each side; larger
/// icons are reduced by sampling. None for an empty icon.
pub fn fit_icon(bgra: &[u8], w: u32, h: u32) -> Option<(u32, u32, Vec<u8>)> {
    if w == 0 || h == 0 || bgra.len() < w as usize * h as usize * 4 {
        return None;
    }
    let s = (w.max(h) as f64 / ICON_MAX as f64).max(1.0);
    let (dw, dh) = (
        ((w as f64 / s).round() as u32).max(1),
        ((h as f64 / s).round() as u32).max(1),
    );
    let mut out = vec![0u8; dw as usize * dh as usize * 4];
    for y in 0..dh {
        let sy = ((y as f64 + 0.5) * s) as u32;
        for x in 0..dw {
            let sx = ((x as f64 + 0.5) * s) as u32;
            let si = (sy.min(h - 1) as usize * w as usize + sx.min(w - 1) as usize) * 4;
            let di = (y as usize * dw as usize + x as usize) * 4;
            out[di..di + 4].copy_from_slice(&bgra[si..si + 4]);
        }
    }
    Some((dw, dh, out))
}

// ---------------- the presenter: read ----------------

/// One window's metadata as read from its side file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinInfo {
    pub hwnd: u64,
    pub style: u32,
    pub exstyle: u32,
    pub owner: u64,
    pub state: u32,
    pub activated: u64,
    pub pid: u32,
    /// Sanitized ([`sanitize_title`]).
    pub title: String,
    pub icon_size: (u32, u32),
    pub icon_serial: u32,
}

fn open_meta(dir: &Path, hwnd: u64) -> std::io::Result<(std::fs::File, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let d = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "NUL in path"))?;
    // SAFETY: a valid path; checked and owned.
    let dfd = unsafe {
        libc::open(
            d.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dfd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: just opened.
    let dfd = unsafe { OwnedFd::from_raw_fd(dfd) };
    let name = std::ffi::CString::new(format!("{hwnd:x}.win")).expect("no NUL");
    // SAFETY: an open directory and a valid name.
    let fd = unsafe {
        libc::openat(
            dfd.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: just opened, owned by the File.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let m = file.metadata()?;
    let max = (HEAD + ICON_MAX as usize * ICON_MAX as usize * 4) as u64;
    if !m.file_type().is_file() || m.len() < HEAD as u64 || m.len() > max {
        return Err(Error::new(ErrorKind::InvalidData, "not a window file"));
    }
    Ok((file, m.len()))
}

fn parse(hwnd: u64, h: &[u8]) -> Option<WinInfo> {
    let u32_at = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().expect("4"));
    let u16_at = |o: usize| u16::from_le_bytes(h[o..o + 2].try_into().expect("2"));
    if &h[..4] != MAGIC || u32_at(4) != VERSION {
        return None;
    }
    let tl = (u32_at(44) as usize).min(TITLE_MAX);
    let title = sanitize_title(&String::from_utf8_lossy(&h[TITLE_OFF..TITLE_OFF + tl]));
    let (iw, ih) = (u32::from(u16_at(48)), u32::from(u16_at(50)));
    let icon_size = if iw == 0 || ih == 0 || iw > ICON_MAX || ih > ICON_MAX {
        (0, 0)
    } else {
        (iw, ih)
    };
    Some(WinInfo {
        hwnd,
        style: u32_at(16),
        exstyle: u32_at(20),
        owner: u64::from(u32_at(24)),
        state: u32_at(28),
        activated: u64::from_le_bytes(h[32..40].try_into().expect("8")),
        pid: u32_at(40),
        title,
        icon_size,
        icon_serial: u32_at(52),
    })
}

/// Whether a frame owned by `owner` (0: unreported) with metadata `meta` and rect `window` is the
/// guest desktop window (falls back to `window == desktop` when absent, unreported, or pid differs).
pub fn is_desktop(meta: Option<&WinInfo>, owner: u32, window: [i32; 4], desktop: [i32; 4]) -> bool {
    match meta {
        Some(m) if (m.style != 0 || m.state != 0) && (owner == 0 || m.pid == owner) => {
            m.state & STATE_DESKTOP != 0
        }
        _ => window == desktop,
    }
}

/// The metadata of `hwnd` (None: no side file, an older engine, or a write kept in progress).
pub fn read(dir: &Path, hwnd: u64) -> Option<WinInfo> {
    let (file, _) = open_meta(dir, hwnd).ok()?;
    let mut h = vec![0u8; HEAD];
    for _ in 0..4 {
        file.read_exact_at(&mut h, 0).ok()?;
        let s1 = u64::from_le_bytes(h[8..16].try_into().expect("8"));
        let mut s2 = [0u8; 8];
        file.read_exact_at(&mut s2, 8).ok()?;
        if s1 & 1 == 0 && s1 == u64::from_le_bytes(s2) {
            return parse(hwnd, &h);
        }
        std::thread::yield_now();
    }
    None
}

/// The icon pixels of `hwnd` (BGRA, straight alpha, `info.icon_size`), when they are complete.
pub fn read_icon(dir: &Path, info: &WinInfo) -> Option<Vec<u8>> {
    let (w, h) = info.icon_size;
    if w == 0 || h == 0 {
        return None;
    }
    let (file, len) = open_meta(dir, info.hwnd).ok()?;
    let n = w as usize * h as usize * 4;
    if (HEAD + n) as u64 > len {
        return None;
    }
    let mut px = vec![0u8; n];
    file.read_exact_at(&mut px, HEAD as u64).ok()?;
    // still the same, stable icon
    let again = read(dir, info.hwnd)?;
    (again.icon_serial == info.icon_serial && again.icon_size == info.icon_size).then_some(px)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-winmeta-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn entry(d: &Path, hwnd: u64, meta: Meta) -> Entry {
        let mut e = Entry {
            meta,
            file: create_file(d, hwnd),
            seq: 0,
            icon_written: 0,
        };
        write_entry(&mut e, 4242);
        e
    }

    #[test]
    fn titles_cannot_hide_or_reorder_text() {
        assert_eq!(sanitize_title("a\u{202E}b\u{2066}c"), "a b c");
        assert_eq!(sanitize_title("x\u{200E}y\u{200F}z\u{061C}w"), "x y z w");
        assert_eq!(
            sanitize_title("line\u{2028}two\u{2029}three\nfour"),
            "line two three four"
        );
        assert_eq!(
            sanitize_title("Pa\u{200B}y\u{200D}Pal\u{FEFF}\u{2060}\u{00AD}"),
            "PayPal"
        );
        assert_eq!(sanitize_title("\u{200B}  ok \u{2029}"), "ok");
        assert_eq!(sanitize_title("日本語 — ok"), "日本語 — ok");
    }

    #[test]
    fn round_trip_title_style_icon() {
        let d = dir("rt");
        let icon: Vec<u8> = (0..4 * 4 * 4).map(|i| i as u8).collect();
        let mut e = entry(
            &d,
            0x10a4,
            Meta {
                style: 0x14cf_0000,
                exstyle: 0x100,
                owner: 0x2002,
                state: STATE_MAXIMIZED,
                activated: 77,
                title: "Steam \u{202E}evil\nline".into(),
                icon: Some((4, 4, icon.clone())),
                icon_serial: 1,
            },
        );
        let w = read(&d, 0x10a4).expect("meta");
        assert_eq!(w.style, 0x14cf_0000);
        assert_eq!(w.exstyle, 0x100);
        assert_eq!(w.owner, 0x2002);
        assert_eq!(w.state, STATE_MAXIMIZED);
        assert_eq!(w.activated, 77);
        assert_eq!(w.pid, 4242);
        assert_eq!(
            w.title, "Steam  evil line",
            "controls and bidi overrides blanked"
        );
        assert_eq!(w.icon_size, (4, 4));
        assert_eq!(read_icon(&d, &w).as_deref(), Some(&icon[..]));
        // a later write of the header keeps the icon and moves seq on
        e.meta.title = "Library".into();
        write_entry(&mut e, 4242);
        let w2 = read(&d, 0x10a4).unwrap();
        assert_eq!(w2.title, "Library");
        assert_eq!(read_icon(&d, &w2).as_deref(), Some(&icon[..]));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn long_titles_are_cut_on_a_character() {
        let d = dir("long");
        let title: String = "é".repeat(2000);
        entry(
            &d,
            7,
            Meta {
                title,
                ..Meta::default()
            },
        );
        let w = read(&d, 7).unwrap();
        assert_eq!(w.title.chars().count(), TITLE_SHOWN);
        assert!(w.title.chars().all(|c| c == 'é'));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hostile_files_are_refused() {
        let d = dir("hostile");
        // a write in progress (odd seq) reads as nothing
        let mut h = Meta::default().head(1);
        h[8] = 3;
        std::fs::write(d.join("1.win"), &h).unwrap();
        assert!(read(&d, 1).is_none());
        // a link is not followed; a FIFO does not block; a short file is refused
        let outside = d.join("outside");
        std::fs::write(&outside, Meta::default().head(1)).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("2.win")).unwrap();
        assert!(read(&d, 2).is_none());
        let fifo = std::ffi::CString::new(d.join("3.win").to_str().unwrap()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(read(&d, 3).is_none());
        std::fs::write(d.join("4.win"), b"VMMW").unwrap();
        assert!(read(&d, 4).is_none());
        // an icon size past the limit or past the file is no icon
        let mut big = Meta::default().head(1);
        big[48..50].copy_from_slice(&1000u16.to_le_bytes());
        big[50..52].copy_from_slice(&1000u16.to_le_bytes());
        std::fs::write(d.join("5.win"), &big).unwrap();
        let w = read(&d, 5).unwrap();
        assert_eq!(w.icon_size, (0, 0));
        let mut short = Meta::default().head(1);
        short[48..50].copy_from_slice(&64u16.to_le_bytes());
        short[50..52].copy_from_slice(&64u16.to_le_bytes());
        std::fs::write(d.join("6.win"), &short).unwrap();
        let w = read(&d, 6).unwrap();
        assert!(
            read_icon(&d, &w).is_none(),
            "pixels past the end of the file"
        );
        // a title length past its field is clamped
        let mut tl = Meta::default().head(1);
        tl[44..48].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(d.join("8.win"), &tl).unwrap();
        assert!(read(&d, 8).is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn icons_are_fitted() {
        let px = vec![9u8; 256 * 256 * 4];
        let (w, h, out) = fit_icon(&px, 256, 256).unwrap();
        assert_eq!((w, h), (128, 128));
        assert_eq!(out.len(), 128 * 128 * 4);
        let (w, h, _) = fit_icon(&px[..32 * 16 * 4], 32, 16).unwrap();
        assert_eq!((w, h), (32, 16));
        assert!(fit_icon(&px[..10], 32, 32).is_none());
        assert!(fit_icon(&px, 0, 4).is_none());
    }

    fn sample_info(style: u32, state: u32, pid: u32) -> WinInfo {
        WinInfo {
            hwnd: 0x10020,
            style,
            exstyle: 0,
            owner: 0,
            state,
            activated: 0,
            pid,
            title: String::new(),
            icon_size: (0, 0),
            icon_serial: 0,
        }
    }

    #[test]
    fn is_desktop_uses_reported_metadata() {
        let desk = [0, 0, 3420, 2214];
        let old = [0, 0, 1920, 1080];
        let d = sample_info(0x1600_0000, STATE_DESKTOP, 42);
        assert!(is_desktop(Some(&d), 42, desk, desk));
        assert!(is_desktop(Some(&d), 42, old, desk), "stale desktop rect");
        assert!(is_desktop(Some(&d), 0, old, desk), "owner 0 trusts meta");
        let state_only = sample_info(0, STATE_DESKTOP, 42);
        assert!(is_desktop(Some(&state_only), 42, old, desk));
        let app = sample_info(0x9000_0000, 0, 42);
        assert!(!is_desktop(Some(&app), 42, desk, desk), "fullscreen app");
    }

    #[test]
    fn is_desktop_falls_back_when_unreported() {
        let desk = [0, 0, 1920, 1080];
        let app = [100, 100, 1380, 820];
        assert!(is_desktop(None, 42, desk, desk));
        assert!(!is_desktop(None, 42, app, desk));
        let empty = sample_info(0, 0, 42);
        assert!(is_desktop(Some(&empty), 42, desk, desk));
        assert!(!is_desktop(Some(&empty), 42, app, desk));
    }

    #[test]
    fn is_desktop_falls_back_on_pid_mismatch() {
        let desk = [0, 0, 1920, 1080];
        let app = [100, 100, 1380, 820];
        let stale_desk = sample_info(0x1600_0000, STATE_DESKTOP, 100);
        assert!(!is_desktop(Some(&stale_desk), 200, app, desk));
        assert!(is_desktop(Some(&stale_desk), 200, desk, desk));
        let stale_app = sample_info(0x9000_0000, 0, 100);
        assert!(
            is_desktop(Some(&stale_app), 200, desk, desk),
            "stale non-desktop meta must not unmask a desktop frame"
        );
    }
}
