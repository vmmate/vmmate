// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Native code sections of engine PE modules mapped from signed carriers (OPT-LAUNCH step 2,
//! docs/designs/opt-launch-shared-image.md, "Step 2").
//!
//! Under the hardened runtime macOS refuses PROT_EXEC on pages of an unsigned file, so patches-arm64
//! 0011 copies every native code section into anonymous memory ([`crate::execcopy`]) in every
//! process. A carrier (crates/vmmate-carrier) holds a module's code sections at byte offset = RVA in
//! an arm64 Mach-O signed with the engine. Here, for a section ntdll is about to make executable, the
//! module's carrier is found and checked, its signature registered once (`F_ADDFILESIGS_RETURN`), and
//! the section's host pages mapped `MAP_PRIVATE | MAP_FIXED` R|X from it: file-backed, validated by the
//! kernel page by page, shared with every other process and the page cache. Anything unexpected is a
//! fallback (0), and 0011's glue copies the section as before.
//!
//! **Lookup.** The engine directory comes only from `dladdr` of this function
//! (`<lib>/wine/aarch64-unix/ntdll.so`). Any regular PE file (`fstat(fd)` is `S_IFREG`) whose
//! ASCII-lowercased last path component (`F_GETPATH`) names a regular carrier
//! `<lib>/wine/aarch64-carriers/<name>.vmmcar` (opened with `O_NOFOLLOW`, never symlinks) is
//! eligible — covering both `<lib>/wine/aarch64-windows/<name>` (`ntdll.dll`) and Wine's
//! byte-identical prefix copies under `drive_c/windows/system32/` (mapped in place by patch 0071 /
//! K5.3a). No app or prefix path ever chooses which carrier is opened beyond that file name.
//!
//! **Identity.** First a cheap filter, before any section lookup or section-byte read: the PE
//! file's size against the carrier's recorded `pe_size`, then the view's header against the
//! carrier's identity (section count, timestamp, SizeOfImage, alignment — so an app-shipped native
//! DLL with the same name fails cheaply as [`Reason::Stale`] without comparing MBs), then `Machine`
//! (distinguishing an ARM64X x64 view as [`Reason::Relocated`]), then the section's record (name,
//! rva, file offset, Wine's file size, flags). Then the check that decides (review C2): the
//! carrier's bytes for the section, every host page that will be mapped, are compared with the
//! bytes Wine already put in the view at `base + rva` (the PE's raw data with relocations and
//! Wine's zero fill), and the pages are mapped only when they are equal. So a carrier never serves
//! other code than the PE's, whatever the prefix holds and whenever the PE file changed, and no
//! state is kept outside the process. The cost is reading the section's carrier pages and the
//! view's pages once, both from the page cache when warm: about what the first execution would
//! touch anyway, and no copy.
//!
//! **Page hashes** are not checked here (accepted risk, plan "Risks"): a carrier whose page hashes
//! do not match its bytes comes only from a broken bundle seal; the kernel then kills the process at
//! the first execution of such a page (a denial of service, never other code: only signed bytes run).
//! The packaging gates (`codesign --verify --strict`, `vmmate-carrier check`) catch it before release.
//!
//! **Fallbacks.** The section is copied (0) when: the switch is off (`VMMATE_IMG_CARRIER=0`);
//! the engine directory is unknown, `fd` is not a regular file with a
//! usable name, or the engine has no regular carrier for its lowercased name (identical prefix
//! copies map; a foreign same-name DLL finds the carrier and falls back as [`Reason::Stale`]); the
//! carrier is damaged, stale (filter or bytes) or unsigned, or the kernel refuses its signature or
//! the mapping; the image
//! is not at its preferred base and the section has base relocations (review C1), or the view is not
//! the one the carrier holds (the header's Machine differs: an ARM64X module's x64 view, whose code
//! the DVRT rewrote, C5); or the section's pages do not fit the host's page size. -1 only when a
//! failed fixed mapping left the section without its bytes and they could not be put back: the glue
//! then fails the section instead of copying.
//!
//! **Writes to carrier code** need nothing here. VirtualProtect to a writable protection makes
//! virtual.c's mprotect_exec ask for RW (W^X: macOS refuses RWX), a write then copies the page
//! (MAP_PRIVATE), and the W^X fault handler's later RX applies to that private copy (probe p2cow and
//! the hardened test below: RW, write, RX and execute succeed; untouched pages still run from the
//! carrier; the file is unchanged).
//!
//! **Wine's tail clear** (0023) has already run when ntdll sets the protection: the carrier's pages
//! replace the section's pages with the same bytes (Wine's zero fill included); nothing writes them.
//!
//! Counters (the `VMMATE_RUST_VM_STATS=1` line, [`stats`]): sections and bytes mapped (undone when the
//! glue copies the section after all because its protection could not be set), bytes copied by
//! 0011's fallback, and fallbacks by [`Reason`].

use crate::image::{CPath, Fd, PATH_MAX, fstat, is_reg, pread_all};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use vmmate_carrier::format::{self, Identity, PAGE, Record};

const CARRIER_DIR: &[u8] = b"/aarch64-carriers/";
const UNIX_DIR: &[u8] = b"/aarch64-unix";
const SUFFIX: &[u8] = b".vmmcar";
const SECTOR: u64 = 0x200;
const OPT64_MAGIC: u16 = 0x20b;

/// Why a section was copied instead of mapped from its carrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// `VMMATE_IMG_CARRIER=0`.
    Off,
    /// No engine directory, `fd` is not a regular file with a usable name, or no regular carrier
    /// exists for its lowercased name (identical prefix copies map; foreign same-name DLLs yield
    /// [`Reason::Stale`]).
    Missing,
    /// The carrier's header page does not parse.
    Damaged,
    /// The carrier does not hold the code the view holds.
    Stale,
    /// No signature, or the kernel refused the signature or the mapping.
    Unsigned,
    /// Not at the preferred base with relocations in the section, or another view of the image.
    Relocated,
    /// A section the carrier does not hold, or pages that do not fit the host page size.
    Shape,
    /// The mapping failed and the section's bytes could not be put back (the section is lost).
    Lost,
}

const REASONS: usize = 8;
static MAPS: AtomicU64 = AtomicU64::new(0);
static MAP_BYTES: AtomicU64 = AtomicU64::new(0);
/// Bytes 0011's fallback copied ([`crate::execcopy::vmm_exec_copy`]).
static COPY_BYTES: AtomicU64 = AtomicU64::new(0);
static FALLBACKS: [AtomicU64; REASONS] = [const { AtomicU64::new(0) }; REASONS];
/// Start and length of the last section mapped from a carrier (under the virtual mutex).
static LAST_MAP: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

/// [sections mapped from carriers, their bytes, bytes copied by the fallback, then fallbacks by
/// [`Reason`] in declaration order].
pub fn stats() -> [u64; 3 + REASONS] {
    let mut v = [0; 3 + REASONS];
    v[0] = MAPS.load(Ordering::Relaxed);
    v[1] = MAP_BYTES.load(Ordering::Relaxed);
    v[2] = COPY_BYTES.load(Ordering::Relaxed);
    for (o, c) in v[3..].iter_mut().zip(&FALLBACKS) {
        *o = c.load(Ordering::Relaxed);
    }
    v
}

/// Names of [`stats`]'s counters on the stats line.
pub const STAT_NAMES: [&[u8]; 3 + REASONS] = [
    b" img-carrier-maps ",
    b" img-carrier-bytes ",
    b" img-anon-copy-bytes ",
    b" img-carrier-off ",
    b" img-carrier-missing ",
    b" img-carrier-damaged ",
    b" img-carrier-stale ",
    b" img-carrier-unsigned ",
    b" img-carrier-relocated ",
    b" img-carrier-shape ",
    b" img-carrier-lost ",
];

/// 0011's copy ran on `[start, start+len)`: counted, and when it replaces the section just mapped
/// from a carrier (its protection could not be set), that mapping is not counted any more.
pub(crate) fn copied(start: usize, len: usize) {
    COPY_BYTES.fetch_add(len as u64, Ordering::Relaxed);
    if start != 0 && LAST_MAP[0].load(Ordering::Relaxed) == start {
        let mapped = LAST_MAP[1].swap(0, Ordering::Relaxed) as u64;
        LAST_MAP[0].store(0, Ordering::Relaxed);
        MAPS.fetch_sub(1, Ordering::Relaxed);
        MAP_BYTES.fetch_sub(mapped, Ordering::Relaxed);
        FALLBACKS[Reason::Unsigned as usize].fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether the switch's value turns carriers off: exactly `0`.
pub fn switch_off(v: Option<&[u8]>) -> bool {
    v == Some(b"0")
}

fn enabled() -> bool {
    static SWITCH: AtomicU8 = AtomicU8::new(0);
    match SWITCH.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            // SAFETY: getenv with a NUL-terminated name; read before anything changes it.
            let p = unsafe { libc::getenv(c"VMMATE_IMG_CARRIER".as_ptr()) };
            // SAFETY: getenv returned a NUL-terminated string.
            let v = (!p.is_null()).then(|| unsafe { core::ffi::CStr::from_ptr(p) }.to_bytes());
            let on = !switch_off(v);
            SWITCH.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// The engine's `lib/wine` directory from ntdll.so's path: `<lib>/wine/aarch64-unix/ntdll.so`
/// gives `<lib>/wine`; any other shape (a build tree) none.
pub fn engine_dir(ntdll: &[u8]) -> Option<&[u8]> {
    if ntdll.first() != Some(&b'/') {
        return None;
    }
    let dir = &ntdll[..ntdll.iter().rposition(|&b| b == b'/')?];
    let lib = dir.strip_suffix(UNIX_DIR)?;
    (!lib.is_empty()).then_some(lib)
}

/// Last path component of a PE path, ASCII-lowercased in place for carrier lookup. Rejects empty
/// names (including a trailing `/`), `.` and `..`; since it starts past the last `/`, the result
/// never contains `/`.
fn carrier_name(path: &mut [u8]) -> Option<&[u8]> {
    let start = path.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
    let name = &mut path[start..];
    if name.is_empty() || name == b"." || name == b".." {
        return None;
    }
    name.make_ascii_lowercase();
    Some(name)
}

/// This process's engine directory, found once (caller holds the virtual mutex).
fn this_engine() -> Option<&'static [u8]> {
    struct Dir(UnsafeCell<(u8, [u8; PATH_MAX], usize)>);
    // SAFETY: only touched under ntdll's virtual mutex (vmm_exec_map_section's contract).
    unsafe impl Sync for Dir {}
    static DIR: Dir = Dir(UnsafeCell::new((0, [0; PATH_MAX], 0)));
    // SAFETY: the virtual mutex serialises every access; the buffer is never written again once
    // the state is 1.
    let d = unsafe { &mut *DIR.0.get() };
    if d.0 == 0 {
        d.0 = 2;
        // SAFETY: Dl_info is plain data dladdr fills.
        let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
        let me = vmm_exec_map_section as *const libc::c_void;
        // SAFETY: dladdr reads our own code address and fills info.
        if unsafe { libc::dladdr(me, &mut info) } != 0 && !info.dli_fname.is_null() {
            // SAFETY: dli_fname is a NUL-terminated path owned by the dynamic loader.
            let path = unsafe { core::ffi::CStr::from_ptr(info.dli_fname) }.to_bytes();
            if let Some(lib) = engine_dir(path).filter(|l| l.len() < PATH_MAX) {
                d.1[..lib.len()].copy_from_slice(lib);
                d.2 = lib.len();
                d.0 = 1;
            }
        }
    }
    (d.0 == 1).then(|| &d.1[..d.2])
}

/// A file's identity: device, inode, size, mtime and ctime (seconds and nanoseconds).
fn key(st: &libc::stat) -> [u64; 7] {
    [
        st.st_dev as u64,
        st.st_ino,
        st.st_size as u64,
        st.st_mtime as u64,
        st.st_mtime_nsec as u64,
        st.st_ctime as u64,
        st.st_ctime_nsec as u64,
    ]
}

fn align_up(v: u64, a: u64) -> u64 {
    v.div_ceil(a) * a
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(o..o.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(o..o.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// The PE32+ header fields a carrier records.
struct Headers {
    machine: u16,
    sections: u16,
    timestamp: u32,
    section_alignment: u32,
    size_of_image: u32,
    table: usize,
}

struct Section {
    name: [u8; 8],
    rva: u64,
    raw_ptr: u64,
    /// Wine's file_size (map_image_into_view), for a section at a 512-byte file offset.
    raw_size: u64,
    characteristics: u32,
}

impl Headers {
    fn parse(b: &[u8]) -> Option<Headers> {
        if b.get(..2)? != b"MZ" {
            return None;
        }
        let nt = u32_at(b, 0x3c)? as usize;
        if b.get(nt..nt.checked_add(4)?)? != b"PE\0\0" {
            return None;
        }
        let fh = nt + 4;
        let opt = fh + 20;
        if u16_at(b, opt)? != OPT64_MAGIC {
            return None;
        }
        let h = Headers {
            machine: u16_at(b, fh)?,
            sections: u16_at(b, fh + 2)?,
            timestamp: u32_at(b, fh + 4)?,
            section_alignment: u32_at(b, opt + 32)?,
            size_of_image: u32_at(b, opt + 56)?,
            table: opt + u16_at(b, fh + 16)? as usize,
        };
        let end = h.table.checked_add(40 * h.sections as usize)?;
        (end <= b.len() && h.section_alignment != 0).then_some(h)
    }

    fn matches_pe(&self, id: &Identity) -> bool {
        self.sections == id.pe_sections
            && self.timestamp == id.timestamp
            && self.size_of_image == id.size_of_image
            && self.section_alignment == id.section_alignment
    }

    fn section(&self, b: &[u8], i: usize) -> Option<Section> {
        let s = self.table + 40 * i;
        let vsize = u32_at(b, s + 8)? as u64;
        let raw = u32_at(b, s + 16)? as u64;
        let mapped = align_up(
            if vsize == 0 { raw } else { vsize },
            self.section_alignment as u64,
        );
        Some(Section {
            name: b.get(s..s + 8)?.try_into().ok()?,
            rva: u32_at(b, s + 12)? as u64,
            raw_ptr: u32_at(b, s + 20)? as u64,
            raw_size: align_up(raw, SECTOR).min(mapped),
            characteristics: u32_at(b, s + 36)?,
        })
    }
}

fn same(s: &Section, r: &Record) -> bool {
    s.name == r.name
        && s.rva == r.rva
        && s.raw_ptr == r.file_offset
        && s.raw_size == r.raw_size
        && align_up(s.raw_size, PAGE) == r.map_size
        && s.characteristics == r.characteristics
}

/// Whether the carrier open as `cfd` holds at `off` exactly the `have.len()` bytes the view holds
/// (a read-only mapping of the carrier range, never executable, compared and unmapped).
fn holds(cfd: i32, off: u64, have: &[u8]) -> bool {
    // SAFETY: a new read-only private mapping of our fd, unmapped below; off is page aligned.
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            have.len(),
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            cfd,
            off as libc::off_t,
        )
    };
    if p == libc::MAP_FAILED {
        return false;
    }
    // SAFETY: the mapping covers have.len() bytes until the munmap below.
    let equal = unsafe { core::slice::from_raw_parts(p.cast::<u8>(), have.len()) } == have;
    // SAFETY: our own mapping.
    unsafe { libc::munmap(p, have.len()) };
    equal
}

/// The carrier whose signature this process registered last (ntdll sets a module's sections one
/// after another).
#[derive(Default)]
pub struct Loader {
    registered: Option<[u64; 7]>,
}

fn host_page() -> u64 {
    // SAFETY: plain sysconf.
    let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if p > 0 { p as u64 } else { PAGE }
}

impl Loader {
    pub const fn new() -> Loader {
        Loader { registered: None }
    }

    /// Map the section at `rva` (`size` bytes, Wine's protection range) of the image viewed at `base`
    /// from the PE open as `fd`, using the carrier under the engine directory `lib`: the bytes
    /// mapped, or why not. On every error but [`Reason::Lost`] the section still holds its bytes
    /// (read-only once the comparison ran, as the fallback copy wants them).
    ///
    /// # Safety
    /// `base` is the start of a view holding the image's headers (readable) and `[base+rva,
    /// base+rva+size)` the section's pages as Wine filled them, which nothing else uses meanwhile.
    pub unsafe fn map_section(
        &mut self,
        lib: &[u8],
        fd: i32,
        base: *mut u8,
        rva: usize,
        size: usize,
    ) -> Result<usize, Reason> {
        let pe_st = fstat(fd).filter(is_reg).ok_or(Reason::Missing)?;
        let mut buf = [0u8; PATH_MAX];
        let n = crate::host::fd_path(fd, &mut buf).ok_or(Reason::Missing)?;
        let name = carrier_name(&mut buf[..n]).ok_or(Reason::Missing)?;
        let mut cpath = CPath::new(lib).ok_or(Reason::Missing)?;
        cpath.push(CARRIER_DIR).ok_or(Reason::Missing)?;
        cpath.push(name).ok_or(Reason::Missing)?;
        cpath.push(SUFFIX).ok_or(Reason::Missing)?;
        // SAFETY: NUL-terminated path.
        let cfd = unsafe {
            libc::open(
                cpath.c(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if cfd < 0 {
            return Err(Reason::Missing);
        }
        let cfd = Fd(cfd);
        let car_st = fstat(cfd.0).filter(is_reg).ok_or(Reason::Missing)?;
        let mut page = [0u8; PAGE as usize];
        if !pread_all(cfd.0, &mut page, 0) {
            return Err(Reason::Damaged);
        }
        let c = format::parse(&page, car_st.st_size as u64).map_err(|_| Reason::Damaged)?;
        let id = &c.identity;
        if pe_st.st_size as u64 != id.pe_size {
            return Err(Reason::Stale);
        }

        // SAFETY: the caller's contract: the view's headers are mapped and readable; the parse
        // stays inside the first page.
        let head = unsafe { core::slice::from_raw_parts(base.cast_const(), PAGE as usize) };
        let h = Headers::parse(head).ok_or(Reason::Stale)?;
        if !h.matches_pe(id) {
            return Err(Reason::Stale);
        }
        if h.machine != id.machine {
            return Err(Reason::Relocated);
        }
        let r = *c
            .records()
            .iter()
            .find(|r| r.rva == rva as u64)
            .ok_or(Reason::Shape)?;
        let sec = (0..h.sections as usize)
            .filter_map(|i| h.section(head, i))
            .find(|s| s.rva == rva as u64);
        if !sec.is_some_and(|s| same(&s, &r)) {
            return Err(Reason::Stale);
        }
        if base as u64 != id.image_base && r.relocs != 0 {
            return Err(Reason::Relocated);
        }
        let hp = host_page();
        let len = align_up(r.map_size, hp);
        if !(base as u64).is_multiple_of(hp)
            || !r.rva.is_multiple_of(hp)
            || !r.file_offset.is_multiple_of(SECTOR)
            || len > size as u64
            || r.rva + len > c.text_size
        {
            return Err(Reason::Shape);
        }
        let (at, len) = (base.wrapping_add(rva), len as usize);
        // The decisive check: the carrier holds what Wine put in the view, every byte to be mapped.
        // The pages are made readable first, as the fallback copy does (Wine left them as they
        // were when the protection change failed; past the file data they may be untouched).
        // SAFETY: the caller's contract on the section's pages; [rva, rva+len) is inside them.
        let view = unsafe {
            if libc::mprotect(at.cast(), len, libc::PROT_READ) != 0 {
                return Err(Reason::Shape);
            }
            core::slice::from_raw_parts(at.cast_const(), len)
        };
        if !holds(cfd.0, r.rva, view) {
            return Err(Reason::Stale);
        }

        let (sig_off, sig_size) = c.signature.ok_or(Reason::Unsigned)?;
        let car = key(&car_st);
        if self.registered != Some(car) {
            let end =
                crate::host::add_file_sigs(cfd.0, sig_off, sig_size).ok_or(Reason::Unsigned)?;
            if end < c.text_size {
                return Err(Reason::Unsigned);
            }
            self.registered = Some(car);
        }
        // SAFETY: the caller's contract on the section's pages; [rva, rva+len) is inside the view
        // (len <= size) and inside the carrier's __TEXT.
        unsafe {
            let prot = libc::PROT_READ | libc::PROT_EXEC;
            let flags = libc::MAP_PRIVATE | libc::MAP_FIXED;
            if libc::mmap(at.cast(), len, prot, flags, cfd.0, rva as libc::off_t) == at.cast() {
                return Ok(len);
            }
            // XNU keeps the old pages when a fixed mapping fails. Should the range be unmapped all
            // the same (msync: ENOMEM), it gets the same bytes back, which are the carrier's
            // (compared above), for the fallback to copy; if that fails too the section is lost.
            if libc::msync(at.cast(), len, libc::MS_ASYNC) == 0 {
                return Err(Reason::Unsigned);
            }
            let anon = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED;
            let rw = libc::PROT_READ | libc::PROT_WRITE;
            if libc::mmap(at.cast(), len, rw, anon, -1, 0) == at.cast()
                && pread_all(cfd.0, core::slice::from_raw_parts_mut(at, len), r.rva)
            {
                return Err(Reason::Unsigned);
            }
        }
        Err(Reason::Lost)
    }
}

struct Global(UnsafeCell<Loader>);
// SAFETY: only used under ntdll's virtual mutex (vmm_exec_map_section's contract).
unsafe impl Sync for Global {}
static LOADER: Global = Global(UnsafeCell::new(Loader::new()));

/// Map a native code section of the image viewed at `base` (open as `fd`) from the module's signed
/// carrier, read-execute (patches-arm64 0011, before its copy): 1 mapped; 0 not (the section keeps
/// its bytes; copy it as before); -1 the mapping failed and the section's bytes are gone (fail it,
/// do not copy). `rva` and `size` are the section's protection range in map_image_into_view.
///
/// # Safety
/// The caller holds ntdll's virtual mutex; `base` starts a view with the image's headers mapped
/// readable and `[base+rva, base+rva+size)` its section as Wine filled it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_exec_map_section(
    fd: i32,
    base: *mut libc::c_void,
    rva: usize,
    size: usize,
) -> i32 {
    let r = if !enabled() {
        Err(Reason::Off)
    } else if let Some(lib) = this_engine() {
        // SAFETY: the virtual mutex serialises LOADER; the caller's contract on the view.
        unsafe { (*LOADER.0.get()).map_section(lib, fd, base.cast(), rva, size) }
    } else {
        Err(Reason::Missing)
    };
    count(r, base as usize + rva)
}

fn count(r: Result<usize, Reason>, at: usize) -> i32 {
    match r {
        Ok(len) => {
            MAPS.fetch_add(1, Ordering::Relaxed);
            MAP_BYTES.fetch_add(len as u64, Ordering::Relaxed);
            LAST_MAP[0].store(at, Ordering::Relaxed);
            LAST_MAP[1].store(len, Ordering::Relaxed);
            1
        }
        Err(why) => {
            FALLBACKS[why as usize].fetch_add(1, Ordering::Relaxed);
            if why == Reason::Lost { -1 } else { 0 }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};

    const EXEC: u32 = 0x6000_0020;
    const RDATA: u32 = 0x4000_0040;
    /// mov w0, #42; ret
    const CODE: [u8; 8] = [0x40, 0x05, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];
    const SIZE_OF_IMAGE: usize = 0x50000;

    fn put(v: &mut [u8], off: usize, b: &[u8]) {
        v[off..off + b.len()].copy_from_slice(b);
    }

    /// (name, rva, raw data, characteristics)
    type S = (&'static [u8], u32, Vec<u8>, u32);

    /// A PE32+ ARM64 image at `base`: raw data from 0x400 (each padded to 512), SectionAlignment
    /// 64 KiB, the base relocation directory at `reloc` (rva, size).
    fn pe(base: u64, secs: &[S], reloc: (u32, u32)) -> Vec<u8> {
        let (nt, opt_len) = (0x40usize, 112 + 16 * 8);
        let table = nt + 24 + opt_len;
        let mut v = vec![0u8; 0x400];
        let mut ptrs = vec![];
        for x in secs {
            ptrs.push(v.len() as u32);
            v.extend_from_slice(&x.2);
            v.resize(v.len().div_ceil(0x200) * 0x200, 0xee);
        }
        put(&mut v, 0, b"MZ");
        put(&mut v, 0x3c, &(nt as u32).to_le_bytes());
        put(&mut v, nt, b"PE\0\0");
        let fh = nt + 4;
        put(&mut v, fh, &0xaa64u16.to_le_bytes());
        put(&mut v, fh + 2, &(secs.len() as u16).to_le_bytes());
        put(&mut v, fh + 4, &0x6566_7788u32.to_le_bytes());
        put(&mut v, fh + 16, &(opt_len as u16).to_le_bytes());
        put(&mut v, fh + 18, &0x2022u16.to_le_bytes());
        let o = fh + 20;
        put(&mut v, o, &0x20bu16.to_le_bytes());
        put(&mut v, o + 24, &base.to_le_bytes());
        put(&mut v, o + 32, &0x10000u32.to_le_bytes());
        put(&mut v, o + 36, &0x200u32.to_le_bytes());
        put(&mut v, o + 56, &(SIZE_OF_IMAGE as u32).to_le_bytes());
        put(&mut v, o + 60, &0x400u32.to_le_bytes());
        put(&mut v, o + 108, &16u32.to_le_bytes());
        put(&mut v, o + 112 + 5 * 8, &reloc.0.to_le_bytes());
        put(&mut v, o + 112 + 5 * 8 + 4, &reloc.1.to_le_bytes());
        for (i, (x, ptr)) in secs.iter().zip(ptrs).enumerate() {
            let h = table + i * 40;
            put(&mut v, h, x.0);
            put(&mut v, h + 8, &(x.2.len() as u32).to_le_bytes());
            put(&mut v, h + 12, &x.1.to_le_bytes());
            put(&mut v, h + 16, &(x.2.len() as u32).to_le_bytes());
            put(&mut v, h + 20, &ptr.to_le_bytes());
            put(&mut v, h + 36, &x.3.to_le_bytes());
        }
        v
    }

    fn code(len: usize, first: [u8; 8]) -> Vec<u8> {
        let mut c: Vec<u8> = (0..len).map(|i| (i * 7 + 1) as u8).collect();
        c[..8].copy_from_slice(&first);
        c
    }

    /// .text (exec, two relocations), .rdata, .hexpthk (exec, none), .reloc.
    fn fixture(base: u64, text: [u8; 8]) -> Vec<u8> {
        let mut rel = 0x10000u32.to_le_bytes().to_vec();
        rel.extend_from_slice(&12u32.to_le_bytes());
        rel.extend_from_slice(&0xa100u16.to_le_bytes());
        rel.extend_from_slice(&0xa108u16.to_le_bytes());
        let n = rel.len() as u32;
        pe(
            base,
            &[
                (b".text\0\0\0", 0x10000, code(0x1234, text), EXEC),
                (b".rdata\0\0", 0x20000, vec![0x55; 0x80], RDATA),
                (b".hexpthk", 0x30000, code(0x10, CODE), EXEC),
                (b".reloc\0\0", 0x40000, rel, RDATA),
            ],
            (0x40000, n),
        )
    }

    fn minos() -> u32 {
        let sh = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../engine/macos-floor.sh"),
        )
        .unwrap();
        let v = sh
            .lines()
            .find_map(|l| l.strip_prefix("MACOS_FLOOR="))
            .unwrap()
            .trim();
        format::parse_version(v).unwrap()
    }

    /// A view reserved as Wine reserves one: 64 KiB aligned, unmapped on drop.
    struct Reserve(*mut u8, usize);
    impl Reserve {
        fn new() -> Reserve {
            let len = SIZE_OF_IMAGE + 0x10000;
            // SAFETY: a fresh reservation of our own.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            assert_ne!(p, libc::MAP_FAILED);
            Reserve(p.cast(), len)
        }
        fn base(&self) -> *mut u8 {
            ((self.0 as usize).div_ceil(0x10000) * 0x10000) as *mut u8
        }
    }
    impl Drop for Reserve {
        fn drop(&mut self) {
            // SAFETY: our reservation.
            unsafe { libc::munmap(self.0.cast(), self.1) };
        }
    }

    /// An engine tree in a scratch directory: the PE and its carrier (signed ad hoc when asked and
    /// codesign exists).
    struct Engine {
        root: PathBuf,
    }
    impl Engine {
        fn new(tag: &str) -> Engine {
            let root =
                std::env::temp_dir().join(format!("vmm-carrier-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("lib/wine/aarch64-windows")).unwrap();
            std::fs::create_dir_all(root.join("lib/wine/aarch64-carriers")).unwrap();
            Engine { root }
        }
        fn lib(&self) -> Vec<u8> {
            self.root
                .join("lib/wine")
                .to_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        }
        fn pe_path(&self) -> PathBuf {
            self.root.join("lib/wine/aarch64-windows/fixture.dll")
        }
        fn carrier_path(&self) -> PathBuf {
            self.root
                .join("lib/wine/aarch64-carriers/fixture.dll.vmmcar")
        }
        fn install(&self, pe_bytes: &[u8], sign: bool) {
            std::fs::write(self.pe_path(), pe_bytes).unwrap();
            let c = vmmate_carrier_tool::writer::build(pe_bytes, minos()).unwrap();
            std::fs::write(self.carrier_path(), c).unwrap();
            if sign && signs() {
                let st = std::process::Command::new("/usr/bin/codesign")
                    .args(["-s", "-", "-f"])
                    .arg(self.carrier_path())
                    .output()
                    .unwrap();
                assert!(
                    st.status.success(),
                    "{}",
                    String::from_utf8_lossy(&st.stderr)
                );
            }
        }
        /// Break the carrier's signature blob (its magic): parse still accepts the carrier, the
        /// kernel refuses the signature.
        fn break_signature(&self) {
            let mut car = std::fs::read(self.carrier_path()).unwrap();
            let c = format::parse(&car, car.len() as u64).unwrap();
            let (off, _) = c.signature.expect("signed");
            car[off as usize] ^= 0xff;
            std::fs::write(self.carrier_path(), &car).unwrap();
            assert!(format::parse(&car, car.len() as u64).is_ok());
        }
    }
    impl Drop for Engine {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn signs() -> bool {
        cfg!(target_os = "macos") && Path::new("/usr/bin/codesign").exists()
    }

    /// Expect a carrier lookup that passes every check up to code signing: `Ok` when codesign
    /// signed the fixture, and strictly `Err(Reason::Unsigned)` otherwise (so a missing/stale/etc.
    /// regression on Linux still fails).
    fn assert_mapped(r: Result<usize, Reason>, ctx: &str) {
        if signs() {
            assert!(r.is_ok(), "{ctx}: {r:?}");
        } else {
            assert_eq!(r, Err(Reason::Unsigned), "{ctx}: {r:?}");
        }
    }

    /// The image as map_image_into_view leaves it before the protections are set: headers and
    /// every section's raw data read into the view (the fixture's file offsets are not page aligned,
    /// so Wine reads them too), the rest zero, then read-only.
    fn wine_map(base: *mut u8, pe_bytes: &[u8]) {
        // SAFETY: base starts a reservation of SIZE_OF_IMAGE bytes we own.
        unsafe {
            let rw = libc::PROT_READ | libc::PROT_WRITE;
            let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED;
            assert_eq!(
                libc::mmap(base.cast(), SIZE_OF_IMAGE, rw, flags, -1, 0),
                base.cast()
            );
            let v = std::slice::from_raw_parts_mut(base, SIZE_OF_IMAGE);
            v[..0x400].copy_from_slice(&pe_bytes[..0x400]);
            let h = Headers::parse(pe_bytes).unwrap();
            for i in 0..h.sections as usize {
                let s = h.section(pe_bytes, i).unwrap();
                let have = (pe_bytes.len() as u64 - s.raw_ptr).min(s.raw_size) as usize;
                let (r, p) = (s.rva as usize, s.raw_ptr as usize);
                v[r..r + have].copy_from_slice(&pe_bytes[p..p + have]);
            }
            libc::mprotect(base.cast(), SIZE_OF_IMAGE, libc::PROT_READ);
        }
    }

    fn map(
        e: &Engine,
        l: &mut Loader,
        f: &std::fs::File,
        base: *mut u8,
        rva: usize,
    ) -> Result<usize, Reason> {
        // SAFETY: the view at base holds the fixture as wine_map left it.
        unsafe { l.map_section(&e.lib(), f.as_raw_fd(), base, rva, 0x10000) }
    }

    fn text_of(base: *mut u8) -> [u8; 8] {
        // SAFETY: the view holds .text at base+0x10000, readable.
        unsafe { std::slice::from_raw_parts(base.add(0x10000), 8) }
            .try_into()
            .unwrap()
    }

    #[cfg(target_os = "macos")]
    fn call(at: *mut u8) -> u32 {
        unsafe extern "C" {
            fn sys_icache_invalidate(start: *mut libc::c_void, len: usize);
        }
        // SAFETY: at holds a function (mov w0, #n; ret) on an executable page.
        unsafe {
            sys_icache_invalidate(at.cast(), 8);
            core::mem::transmute::<*mut u8, extern "C" fn() -> u32>(at)()
        }
    }

    /// The fallback after a refusal: 0011's copy, R|X, and the code runs.
    #[cfg(target_os = "macos")]
    fn copy_and_run(base: *mut u8) -> u32 {
        // SAFETY: .text's 64 KiB at base+0x10000 belong to our view.
        unsafe {
            let text = base.add(0x10000);
            assert_eq!(crate::execcopy::vmm_exec_copy(text.cast(), 0x10000), 1);
            assert_eq!(
                libc::mprotect(text.cast(), 0x10000, libc::PROT_READ | libc::PROT_EXEC),
                0
            );
            call(text)
        }
    }

    /// Mapped from the carrier: .text and .hexpthk run, and a write the W^X way (RW, write, RX)
    /// gets a private copy that runs while the carrier's other pages and file stay as they were.
    #[cfg(target_os = "macos")]
    fn map_run_and_write(tag: &str) {
        let e = Engine::new(tag);
        let res = Reserve::new();
        let base = res.base();
        let bytes = fixture(base as u64, CODE);
        e.install(&bytes, true);
        wine_map(base, &bytes);
        let f = std::fs::File::open(e.pe_path()).unwrap();
        let mut l = Loader::new();
        let hp = host_page() as usize;
        assert_eq!(
            map(&e, &mut l, &f, base, 0x10000),
            Ok(0x2000usize.div_ceil(hp) * hp)
        );
        assert_eq!(map(&e, &mut l, &f, base, 0x30000), Ok(hp.max(0x1000)));
        // SAFETY: the carrier holds .text at base+0x10000 and .hexpthk at base+0x30000, mapped R|X.
        let (text, thunks) = unsafe { (base.add(0x10000), base.add(0x30000)) };
        assert_eq!(call(text), 42);
        // SAFETY: as Wine's mprotect_exec and W^X fault handler do on the section's page.
        unsafe {
            assert_eq!(
                libc::mprotect(text.cast(), hp, libc::PROT_READ | libc::PROT_WRITE),
                0
            );
            text.cast::<u32>().write(0x5280_00e0);
            assert_eq!(
                libc::mprotect(text.cast(), hp, libc::PROT_READ | libc::PROT_EXEC),
                0
            );
        }
        assert_eq!(call(text), 7, "the written private page runs");
        assert_eq!(call(thunks), 42);
        let car = std::fs::read(e.carrier_path()).unwrap();
        assert_eq!(car[0x10000..0x10008], CODE, "the carrier file is unchanged");
    }

    #[test]
    fn maps_and_runs_code_from_a_signed_carrier() {
        if !signs() {
            let e = Engine::new("ok");
            let res = Reserve::new();
            let base = res.base();
            let bytes = fixture(base as u64, CODE);
            e.install(&bytes, false);
            wine_map(base, &bytes);
            let f = std::fs::File::open(e.pe_path()).unwrap();
            assert_eq!(
                map(&e, &mut Loader::new(), &f, base, 0x10000),
                Err(Reason::Unsigned)
            );
            return;
        }
        #[cfg(target_os = "macos")]
        map_run_and_write("ok");
    }

    #[test]
    fn unsigned_damaged_and_missing_carriers_fall_back() {
        let e = Engine::new("bad");
        let res = Reserve::new();
        let base = res.base();
        let bytes = fixture(base as u64, CODE);
        e.install(&bytes, false);
        wine_map(base, &bytes);
        let f = std::fs::File::open(e.pe_path()).unwrap();
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x10000),
            Err(Reason::Unsigned)
        );
        let mut car = std::fs::read(e.carrier_path()).unwrap();
        car[0x800] ^= 1;
        std::fs::write(e.carrier_path(), &car).unwrap();
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x10000),
            Err(Reason::Damaged)
        );
        std::fs::remove_file(e.carrier_path()).unwrap();
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x10000),
            Err(Reason::Missing)
        );
        assert_eq!(text_of(base), CODE, "the view still holds the PE's bytes");
    }

    /// A signed carrier whose signature the kernel refuses (parse accepts it): the section keeps
    /// its bytes and is copied.
    #[test]
    fn a_signature_the_kernel_refuses_falls_back() {
        if !signs() {
            eprintln!("skipped: no /usr/bin/codesign");
            return;
        }
        let e = Engine::new("badsig");
        let res = Reserve::new();
        let base = res.base();
        let bytes = fixture(base as u64, CODE);
        e.install(&bytes, true);
        e.break_signature();
        wine_map(base, &bytes);
        let f = std::fs::File::open(e.pe_path()).unwrap();
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x10000),
            Err(Reason::Unsigned)
        );
        assert_eq!(text_of(base), CODE);
        #[cfg(target_os = "macos")]
        assert_eq!(copy_and_run(base), 42);
    }

    /// A byte-identical PE copy at another path (a prefix's `drive_c/windows/system32/` copy,
    /// including uppercase on-disk names) maps from the engine's carrier; a symlink at the carrier
    /// path itself is refused (`O_NOFOLLOW`).
    #[test]
    fn a_pe_copy_at_another_path_maps_and_is_case_insensitive() {
        let e = Engine::new("copy");
        let res = Reserve::new();
        let base = res.base();
        let bytes = fixture(base as u64, CODE);
        e.install(&bytes, true);
        let sys32 = e.root.join("pfx/drive_c/windows/system32");
        std::fs::create_dir_all(&sys32).unwrap();
        for name in ["fixture.dll", "FIXTURE.DLL"] {
            let copy = sys32.join(name);
            std::fs::write(&copy, &bytes).unwrap();
            wine_map(base, &bytes);
            let f = std::fs::File::open(&copy).unwrap();
            let r = map(&e, &mut Loader::new(), &f, base, 0x10000);
            assert_mapped(r, name);
            #[cfg(target_os = "macos")]
            if signs() {
                // SAFETY: .text was just mapped R|X from the carrier.
                assert_eq!(call(unsafe { base.add(0x10000) }), 42);
            }
            let _ = std::fs::remove_file(&copy);
        }
        // A symlink planted at the carrier path itself must not be followed.
        let copy = sys32.join("fixture.dll");
        std::fs::write(&copy, &bytes).unwrap();
        let moved = e.root.join("moved.vmmcar");
        std::fs::rename(e.carrier_path(), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, e.carrier_path()).unwrap();
        wine_map(base, &bytes);
        let f = std::fs::File::open(&copy).unwrap();
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x10000),
            Err(Reason::Missing)
        );
    }

    /// A different PE with the same name at another path (e.g. an app-shipped d3d11.dll) falls back
    /// as stale without mapping, whether it differs in size (even with a different section RVA),
    /// header metadata, or only section code bytes.
    #[test]
    fn a_different_pe_with_the_same_name_falls_back_stale() {
        let e = Engine::new("foreign");
        let res = Reserve::new();
        let base = res.base();
        let engine_bytes = fixture(base as u64, CODE);
        e.install(&engine_bytes, true);
        let app = e.root.join("app");
        std::fs::create_dir_all(&app).unwrap();
        let app_dll = app.join("fixture.dll");
        let other_code = [0x20, 0x00, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];

        // 1. Different file size (and uncarried RVA): fails cheaply at pe_size as Stale, not Shape.
        let mut diff_size = fixture(base as u64, other_code);
        diff_size.resize(diff_size.len() + 0x200, 0);
        std::fs::write(&app_dll, &diff_size).unwrap();
        wine_map(base, &diff_size);
        let f = std::fs::File::open(&app_dll).unwrap();
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x1000),
            Err(Reason::Stale)
        );
        assert_eq!(text_of(base), other_code);

        // 2. Same size and matching section bytes, different timestamp: only matches_pe can reject
        // it as Stale (0x30000 has matching bytes and 0 relocs; 0x1000 is uncarried -> Shape if
        // matches_pe were skipped).
        let mut diff_ts = fixture(base as u64, CODE);
        diff_ts[0x48] ^= 1;
        std::fs::write(&app_dll, &diff_ts).unwrap();
        wine_map(base, &diff_ts);
        let f = std::fs::File::open(&app_dll).unwrap();
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x30000),
            Err(Reason::Stale)
        );
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x1000),
            Err(Reason::Stale)
        );
        // Flipping Machine to x64 as well still yields Stale (not Relocated), proving matches_pe
        // runs before the Machine check.
        let mut diff_ts_x64 = diff_ts;
        put(&mut diff_ts_x64, 0x44, &0x8664u16.to_le_bytes());
        std::fs::write(&app_dll, &diff_ts_x64).unwrap();
        wine_map(base, &diff_ts_x64);
        let f = std::fs::File::open(&app_dll).unwrap();
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x30000),
            Err(Reason::Stale)
        );
        assert_eq!(text_of(base), CODE);

        // 3. Same size and identical headers, different code bytes: fails at byte compare as Stale.
        let same_hdr = fixture(base as u64, other_code);
        assert_eq!(same_hdr.len(), engine_bytes.len());
        std::fs::write(&app_dll, &same_hdr).unwrap();
        wine_map(base, &same_hdr);
        let f = std::fs::File::open(&app_dll).unwrap();
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x10000),
            Err(Reason::Stale)
        );
        assert_eq!(
            text_of(base),
            other_code,
            "the view keeps the foreign PE's code"
        );
    }

    /// A PE rebuilt with the same headers and size but other code in .text, next to the old
    /// carrier: the view's bytes differ, .text is copied; .hexpthk, the same bytes, still maps. A
    /// header that differs from the carrier's identity is caught before any comparison.
    #[test]
    fn a_stale_carrier_falls_back() {
        let e = Engine::new("stale");
        let res = Reserve::new();
        let base = res.base();
        let old = fixture(base as u64, CODE);
        e.install(&old, true);
        let new = fixture(
            base as u64,
            [0x20, 0x00, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6],
        );
        assert_eq!(old.len(), new.len());
        std::fs::write(e.pe_path(), &new).unwrap();
        wine_map(base, &new);
        let f = std::fs::File::open(e.pe_path()).unwrap();
        let mut l = Loader::new();
        assert_eq!(map(&e, &mut l, &f, base, 0x10000), Err(Reason::Stale));
        assert_eq!(
            text_of(base),
            new[0x400..0x408],
            "the view keeps the new PE's code"
        );
        let r = map(&e, &mut l, &f, base, 0x30000);
        assert_mapped(r, "0x30000");
        let mut other = new.clone();
        other[0x48] ^= 1;
        std::fs::write(e.pe_path(), &other).unwrap();
        wine_map(base, &other);
        let f = std::fs::File::open(e.pe_path()).unwrap();
        assert_eq!(
            map(&e, &mut Loader::new(), &f, base, 0x30000),
            Err(Reason::Stale)
        );
    }

    /// Not at the preferred base: the section with relocations is copied, the one without maps;
    /// another view of the image (the header's Machine rewritten, as the DVRT does for an ARM64X
    /// module's x64 view) is copied; a section the carrier does not hold is copied.
    #[test]
    fn relocated_other_views_and_uncarried_sections_fall_back() {
        let e = Engine::new("reloc");
        let res = Reserve::new();
        let base = res.base();
        let bytes = fixture(base as u64 + 0x100_0000, CODE);
        e.install(&bytes, true);
        wine_map(base, &bytes);
        let f = std::fs::File::open(e.pe_path()).unwrap();
        let mut l = Loader::new();
        assert_eq!(map(&e, &mut l, &f, base, 0x10000), Err(Reason::Relocated));
        let r = map(&e, &mut l, &f, base, 0x30000);
        assert_mapped(r, "0x30000");
        assert_eq!(map(&e, &mut l, &f, base, 0x20000), Err(Reason::Shape));
        // SAFETY: the view's header page, ours.
        unsafe {
            libc::mprotect(base.cast(), 0x1000, libc::PROT_READ | libc::PROT_WRITE);
            base.add(0x44).cast::<u16>().write_unaligned(0x8664);
        }
        // Use 0x30000 (0 relocs) so only h.machine != id.machine produces Relocated.
        assert_eq!(map(&e, &mut l, &f, base, 0x30000), Err(Reason::Relocated));
    }

    /// The counters: a mapping counts; 0011's copy over it (its protection could not be set) takes
    /// it back and counts a fallback; a lost section asks the glue to fail it.
    #[test]
    fn counts_mappings_and_their_undo() {
        let at = 0x7777_0000usize;
        let before = stats();
        assert_eq!(count(Ok(0x4000), at), 1);
        assert_eq!(stats()[0], before[0] + 1);
        copied(at, 0x10000);
        let after = stats();
        assert_eq!((after[0], after[1]), (before[0], before[1]));
        assert_eq!(
            after[3 + Reason::Unsigned as usize],
            before[3 + Reason::Unsigned as usize] + 1
        );
        assert!(after[2] >= before[2] + 0x10000);
        assert_eq!(count(Err(Reason::Lost), at), -1);
        assert_eq!(count(Err(Reason::Stale), at), 0);
    }

    #[test]
    fn the_switch_and_the_engine_directory() {
        assert!(switch_off(Some(b"0")));
        for v in [None, Some(&b"1"[..]), Some(b""), Some(b"off"), Some(b"00")] {
            assert!(!switch_off(v), "{v:?}");
        }
        assert_eq!(
            engine_dir(b"/e/lib/wine/aarch64-unix/ntdll.so"),
            Some(&b"/e/lib/wine"[..])
        );
        assert_eq!(
            engine_dir(b"/e/bin/../lib/wine/aarch64-unix/ntdll.so"),
            Some(&b"/e/bin/../lib/wine"[..])
        );
        for p in [
            &b"/b/dlls/ntdll/ntdll.so"[..],
            b"lib/wine/aarch64-unix/ntdll.so",
            b"/aarch64-unix/ntdll.so",
        ] {
            assert_eq!(engine_dir(p), None);
        }
    }

    #[test]
    fn carrier_name_lowercases_basename_and_rejects_invalid_paths() {
        let name = |s: &[u8]| {
            let mut b = s.to_vec();
            carrier_name(&mut b).map(|n| n.to_vec())
        };
        assert_eq!(name(b"FIXTURE.DLL"), Some(b"fixture.dll".to_vec()));
        assert_eq!(name(b"Fixture.Dll"), Some(b"fixture.dll".to_vec()));
        assert_eq!(name(b"fixture.dll"), Some(b"fixture.dll".to_vec()));
        let from_dir = name(b"/pfx/drive_c/Windows/System32/FIXTURE.DLL").unwrap();
        assert_eq!(from_dir, b"fixture.dll");
        assert!(!from_dir.contains(&b'/'));
        assert_eq!(
            name(b"/lib/wine/aarch64-windows/fixture.dll"),
            name(b"/pfx/drive_c/WINDOWS/SYSTEM32/FIXTURE.DLL")
        );
        assert_eq!(name(b"a/b/Kernel32.DLL"), Some(b"kernel32.dll".to_vec()));
        for bad in [
            &b""[..],
            b".",
            b"..",
            b"/dir/.",
            b"/dir/..",
            b"/",
            b"FIXTURE.DLL/",
            b"/pfx/drive_c/windows/system32/FIXTURE.DLL/",
        ] {
            assert_eq!(name(bad), None, "{:?}", String::from_utf8_lossy(bad));
        }
    }

    const ARM: &str = "VMM_CARRIER_HARDENED_ARM";

    /// This test binary copied, signed ad hoc with the hardened runtime and the loader's
    /// allow-unsigned-executable-memory, and run under scripts/nocrash.sh for [`hardened_child`]:
    /// "lvoff" also disables library validation (an ad hoc carrier needs it), "lvon" keeps it, so
    /// the kernel refuses the ad hoc carrier's mapping after registering its signature: the
    /// MAP_FIXED failure path.
    #[cfg(target_os = "macos")]
    #[test]
    fn under_the_hardened_runtime() {
        if std::env::var_os(ARM).is_some() {
            return;
        }
        if !signs() {
            eprintln!("skipped: no /usr/bin/codesign");
            return;
        }
        let d = std::env::temp_dir().join(format!("vmm-carrier-hardened-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let nocrash = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/nocrash.sh");
        let exe = std::env::current_exe().unwrap();
        for (arm, lv_off) in [("lvoff", true), ("lvon", false)] {
            let bin = d.join(format!("child-{arm}"));
            std::fs::copy(&exe, &bin).unwrap();
            let key = |k: &str| format!("<key>com.apple.security.cs.{k}</key><true/>");
            let plist = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
                 \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>{}{}</dict></plist>\n",
                key("allow-unsigned-executable-memory"),
                if lv_off {
                    key("disable-library-validation")
                } else {
                    String::new()
                },
            );
            let ent = d.join(format!("{arm}.plist"));
            std::fs::write(&ent, plist).unwrap();
            let sign = std::process::Command::new("/usr/bin/codesign")
                .args(["-f", "-s", "-", "-o", "runtime", "--entitlements"])
                .arg(&ent)
                .arg(&bin)
                .output()
                .unwrap();
            assert!(
                sign.status.success(),
                "{}",
                String::from_utf8_lossy(&sign.stderr)
            );
            let show = std::process::Command::new("/usr/bin/codesign")
                .arg("-dvv")
                .arg(&bin)
                .output()
                .unwrap();
            let show = String::from_utf8_lossy(&show.stderr);
            assert!(show.contains("runtime"), "not hardened: {show}");
            let out = std::process::Command::new(&nocrash)
                .arg(&bin)
                .args([
                    "--exact",
                    "carrier::tests::hardened_child",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(ARM, arm)
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.status.success() && text.contains(&format!("HARDENED {arm} OK")),
                "{arm}: {text}"
            );
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The hardened arms (run only by [`under_the_hardened_runtime`]).
    #[cfg(target_os = "macos")]
    #[test]
    fn hardened_child() {
        let Some(arm) = std::env::var_os(ARM) else {
            return;
        };
        if arm == "lvoff" {
            map_run_and_write("hard-lvoff");
            let e = Engine::new("hard-badsig");
            let res = Reserve::new();
            let base = res.base();
            let bytes = fixture(base as u64, CODE);
            e.install(&bytes, true);
            e.break_signature();
            wine_map(base, &bytes);
            let f = std::fs::File::open(e.pe_path()).unwrap();
            assert_eq!(
                map(&e, &mut Loader::new(), &f, base, 0x10000),
                Err(Reason::Unsigned)
            );
            assert_eq!(copy_and_run(base), 42);
        } else {
            let e = Engine::new("hard-lvon");
            let res = Reserve::new();
            let base = res.base();
            let bytes = fixture(base as u64, CODE);
            e.install(&bytes, true);
            wine_map(base, &bytes);
            let f = std::fs::File::open(e.pe_path()).unwrap();
            assert_eq!(
                map(&e, &mut Loader::new(), &f, base, 0x10000),
                Err(Reason::Unsigned)
            );
            assert_eq!(
                text_of(base),
                CODE,
                "the refused fixed mapping left the section's bytes"
            );
            assert_eq!(copy_and_run(base), 42);
        }
        println!("HARDENED {} OK", arm.to_string_lossy());
    }
}
