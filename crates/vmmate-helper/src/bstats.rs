//! The input pump's boundary counters (CEN1, `VMMATE_BOUNDARY_STATS=1`, crates/vmmate-bstats):
//! records replayed (`input_pumped`) and the time of their SendInput calls (`input_send_ns`), in
//! the pump's own file of the Windows side's layout (`C:\\windows\\vmmate\\bstats\\w<pid>.bstats`,
//! as the Direct3D face's), which the process's unix-side sampler adds to its `boundary:` line.
//! The pump is one thread: one row, claimed when the file opens. Off: one load per record.

use std::sync::OnceLock;
use std::time::Instant;
use vmmate_bstats::{KIND_PE, Row, SIZE, Table, col, module};

static ROW: OnceLock<Row> = OnceLock::new();

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileMappingW(
        file: isize,
        attrs: *const core::ffi::c_void,
        protect: u32,
        size_high: u32,
        size_low: u32,
        name: *const u16,
    ) -> isize;
    fn MapViewOfFile(
        map: isize,
        access: u32,
        off_high: u32,
        off_low: u32,
        bytes: usize,
    ) -> *mut core::ffi::c_void;
    fn CloseHandle(h: isize) -> i32;
    fn GetCurrentThreadId() -> u32;
}

const PAGE_READWRITE: u32 = 0x04;
const FILE_MAP_ALL_ACCESS: u32 = 0x000f_001f;

fn row() -> Row {
    *ROW.get_or_init(open)
}

fn open() -> Row {
    if !vmmate_bstats::switch_on_in(vmmate_bstats::SWITCH, |n| {
        std::env::var_os(n).map(|v| v.into_encoded_bytes())
    }) {
        return Row::NONE;
    }
    let Some(base) = map() else {
        eprintln!("vmmate-helper: cannot open the boundary counters (VMMATE_BOUNDARY_STATS=1)");
        return Row::NONE;
    };
    // SAFETY: a writable view of SIZE bytes of our own file, kept for the process.
    let t = unsafe { Table::from_raw(base) };
    let start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    if !t.init(KIND_PE, std::process::id(), start) {
        return Row::NONE;
    }
    vmmate_bstats::set_table(t);
    // SAFETY: argument-less query of the calling thread.
    t.claim(u64::from(unsafe { GetCurrentThreadId() }), module::HELPER)
}

/// The pump's file, created fresh (a file of an earlier process with this pid is replaced),
/// mapped shared.
fn map() -> Option<*mut u8> {
    use std::os::windows::io::AsRawHandle;
    let dir = std::path::Path::new("C:\\windows\\vmmate\\bstats");
    std::fs::create_dir_all(dir).ok()?;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.join(format!("w{}.bstats", std::process::id())))
        .ok()?;
    f.set_len(SIZE as u64).ok()?;
    // SAFETY: a file-backed section of the open file; the view outlives both handles (the
    // section is closed below, the file when `f` drops: Windows keeps both while a view exists).
    unsafe {
        let h = CreateFileMappingW(
            f.as_raw_handle() as isize,
            core::ptr::null(),
            PAGE_READWRITE,
            0,
            0,
            core::ptr::null(),
        );
        if h == 0 {
            return None;
        }
        let v = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, SIZE);
        CloseHandle(h);
        (!v.is_null()).then_some(v.cast())
    }
}

/// The start of one record's SendInput call when counting (None: off).
pub(crate) fn start() -> Option<Instant> {
    (!row().is_none()).then(Instant::now)
}

/// The record begun at `t` ([`start`]) was replayed.
pub(crate) fn sent(t: Option<Instant>) {
    if let Some(t) = t {
        let r = row();
        r.add(col::INPUT_PUMPED, 1);
        r.add(col::INPUT_SEND_NS, t.elapsed().as_nanos() as u64);
    }
}
