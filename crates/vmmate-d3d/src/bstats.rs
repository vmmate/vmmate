//! Boundary counters on the Windows side (BC1, `VMMATE_BOUNDARY_STATS=1`; crates/vmmate-bstats):
//! the recorder's readbacks and fence waits by cause, gpucmd commands and bytes, upload copies.
//!
//! The face maps its own file of the vmmate-bstats layout, `C:\\windows\\vmmate\\bstats\\w<pid>.bstats`
//! (`pid`: the Windows pid), on first use; each thread counts into its own row (a thread-local,
//! returned when the thread exits). The process's unix-side sampler finds the file by the Windows
//! pid and adds it to the process's `boundary:` line. Off (one OnceLock read, an acquire load, per call site) when
//! the switch is unset, and always off in host builds (tests).

pub use vmmate_bstats::col;

/// Adds `n` to column `c` for the calling thread (nothing when counting is off).
#[inline]
pub fn add(c: usize, n: u64) {
    #[cfg(test)]
    if capture::add(c, n) {
        return;
    }
    #[cfg(windows)]
    pe::add(c, n);
    #[cfg(not(windows))]
    let _ = (c, n);
}

/// Counting is on (opens the file on the first call).
#[inline]
pub fn on() -> bool {
    #[cfg(test)]
    if capture::on() {
        return true;
    }
    #[cfg(windows)]
    return pe::on();
    #[cfg(not(windows))]
    false
}

/// Test builds only: the calling thread's counts while [`capture::run`] runs, so a test can
/// drive a call site and read its columns (counting stays off everywhere else, and on other
/// threads).
#[cfg(test)]
pub(crate) mod capture {
    use std::cell::RefCell;
    use vmmate_bstats::COLS;

    thread_local! {
        static ROW: RefCell<Option<Vec<u64>>> = const { RefCell::new(None) };
    }

    pub(super) fn on() -> bool {
        ROW.with(|r| r.borrow().is_some())
    }

    /// Adds to the captured row; false when this thread is not capturing.
    pub(super) fn add(c: usize, n: u64) -> bool {
        ROW.with(|r| match r.borrow_mut().as_mut() {
            Some(row) => {
                if let Some(v) = row.get_mut(c) {
                    *v = v.wrapping_add(n);
                }
                true
            }
            None => false,
        })
    }

    /// Runs `f` with counting on for this thread; returns its result and the counts.
    pub(crate) fn run<R>(f: impl FnOnce() -> R) -> (R, Vec<u64>) {
        ROW.with(|r| *r.borrow_mut() = Some(vec![0; COLS]));
        let out = f();
        let row = ROW.with(|r| r.borrow_mut().take()).unwrap_or_default();
        (out, row)
    }
}

/// A wait being timed: [`Timer::stop`] adds the elapsed nanoseconds to a column.
pub struct Timer(Option<std::time::Instant>);

impl Timer {
    #[inline]
    pub fn start() -> Timer {
        Timer(on().then(std::time::Instant::now))
    }

    #[inline]
    pub fn stop(self, c: usize) {
        if let Some(t) = self.0 {
            add(c, t.elapsed().as_nanos() as u64);
        }
    }
}

/// A synchronous GPU->CPU readback in progress: counted in its cause column (`col::RB_*`) at
/// the start, its time added to `col::RB_NS` when dropped, and, given a [`Readback::site`],
/// counted at its call site for the exit dump (`boundary-site:` lines,
/// docs/designs/stall-counters.md).
pub struct Readback(Option<(std::time::Instant, usize, Option<SiteOf>)>);

/// A readback's resource, bytes and box ([`Readback::site`]).
type SiteOf = (u32, u64, [u32; 3]);

impl Readback {
    #[inline]
    pub fn start(cause: usize) -> Readback {
        if !on() {
            return Readback(None);
        }
        add(cause, 1);
        Readback(Some((std::time::Instant::now(), cause, None)))
    }

    /// The readback is of `bytes` of resource `resource` (recorder id), `dims` its box (a
    /// buffer: `[bytes, 1, 1]`; indirect arguments: `[offset, bytes, 1]`).
    #[inline]
    pub fn site(mut self, resource: u32, bytes: u64, dims: [u32; 3]) -> Readback {
        if let Some(r) = &mut self.0 {
            r.2 = Some((resource, bytes, dims));
        }
        self
    }
}

impl Drop for Readback {
    fn drop(&mut self) {
        let Some((t, cause, site)) = self.0 else {
            return;
        };
        let ns = t.elapsed().as_nanos() as u64;
        add(col::RB_NS, ns);
        if let Some((resource, bytes, dims)) = site
            && let Some(table) = vmmate_bstats::table()
        {
            let (key, label) = site_label(cause, resource, bytes, dims);
            table.site(key, label.as_bytes(), bytes, ns);
        }
    }
}

/// A readback call site's key and label: the API call (by cause column), the resource and its
/// box. One resource read back at one size is one site.
fn site_label(cause: usize, resource: u32, bytes: u64, [w, h, d]: [u32; 3]) -> (u64, String) {
    let api = match cause {
        col::RB_MAP => "Map(READ)/Lock texture",
        col::RB_BUF => "Map(READ) buffer",
        col::RB_IND => "indirect args",
        _ => "readback",
    };
    let key = vmmate_bstats::site_key(&[
        api.as_bytes(),
        &resource.to_le_bytes(),
        &bytes.to_le_bytes(),
        &w.to_le_bytes(),
        &h.to_le_bytes(),
        &d.to_le_bytes(),
    ]);
    let label = match cause {
        col::RB_IND => format!("{api} res {resource} @{w} {h} B"),
        col::RB_BUF => format!("{api} res {resource} {bytes} B"),
        _ => format!("{api} res {resource} {w}x{h}x{d} {bytes} B"),
    };
    (key, label)
}

/// The submission cause (`col::SUBMIT_*`) of a recorder wait timed under `wait` (a
/// `col::FW_*_NS`): the submission made so that the wait can end.
pub fn submit_cause_of_wait(wait: usize) -> usize {
    match wait {
        col::FW_RB_NS => col::SUBMIT_RB,
        col::FW_MAPDYN_NS => col::SUBMIT_DYN,
        col::FW_HEAP_NS => col::SUBMIT_HEAP,
        col::FW_PRESENT_NS => col::SUBMIT_PRESENT,
        _ => col::SUBMIT_OTHER,
    }
}

/// Whether a flush for submission cause `cause` splits the app's render pass (a pass the app
/// did not end: a readback, a GetData poll, a dynamic Map or a full upload heap).
pub fn splits_pass(cause: usize) -> bool {
    matches!(
        cause,
        col::SUBMIT_RB | col::SUBMIT_GD | col::SUBMIT_DYN | col::SUBMIT_HEAP
    )
}

/// The device locks whose contended acquisitions are counted (`col::LOCK_WAITS_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lock {
    /// The D3D11/D3D12 recorder mutex (`com::Gpu`).
    Recorder,
    /// The D3D12 replay lock (`core.replay`).
    Replay,
    /// The D3D9 device mutex.
    D9,
}

impl Lock {
    fn columns(self) -> (usize, usize) {
        match self {
            Lock::Recorder => (col::LOCK_WAITS_D11, col::LOCK_WAIT_D11_NS),
            Lock::Replay => (col::LOCK_WAITS_D12, col::LOCK_WAIT_D12_NS),
            Lock::D9 => (col::LOCK_WAITS_D9, col::LOCK_WAIT_D9_NS),
        }
    }
}

/// One contended acquisition of `which` that waited `ns` (F3's `unlocked_wait::lock_counted`).
pub fn lock_waited(which: Lock, ns: u64) {
    let (waits, wait_ns) = which.columns();
    add(waits, 1);
    add(wait_ns, ns);
}

/// `Mutex::lock` that counts a contended acquisition and its wait under `which`: a `try_lock`
/// first, so an uncontended one costs what it did and reads no clock.
pub trait CountedLock<T> {
    fn lock_counted(&self, which: Lock) -> std::sync::LockResult<std::sync::MutexGuard<'_, T>>;
}

impl<T> CountedLock<T> for std::sync::Mutex<T> {
    #[inline]
    fn lock_counted(&self, which: Lock) -> std::sync::LockResult<std::sync::MutexGuard<'_, T>> {
        if which == Lock::Recorder {
            add(col::LOCK_TAKES_D11, 1);
        }
        match self.try_lock() {
            Ok(g) => Ok(g),
            Err(std::sync::TryLockError::Poisoned(e)) => Err(e),
            Err(std::sync::TryLockError::WouldBlock) => {
                let (waits, ns) = which.columns();
                let t = Timer::start();
                let r = self.lock();
                add(waits, 1);
                t.stop(ns);
                r
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_labels_and_keys() {
        let (k1, l1) = site_label(col::RB_MAP, 7, 8_294_400, [1920, 1080, 1]);
        assert_eq!(l1, "Map(READ)/Lock texture res 7 1920x1080x1 8294400 B");
        let (k2, l2) = site_label(col::RB_IND, 9, 20, [64, 20, 1]);
        assert_eq!(l2, "indirect args res 9 @64 20 B");
        let (k3, l3) = site_label(col::RB_BUF, 9, 20, [20, 1, 1]);
        assert_eq!(l3, "Map(READ) buffer res 9 20 B");
        assert!(k1 != k2 && k2 != k3);
        assert_eq!(site_label(col::RB_IND, 9, 20, [64, 20, 1]).0, k2, "stable");
        assert_ne!(
            site_label(col::RB_IND, 9, 20, [68, 20, 1]).0,
            k2,
            "offset matters"
        );
        assert!(l1.len() < vmmate_bstats::SITE_LABEL);
    }

    #[test]
    fn wait_causes_map_to_submit_causes_and_splits() {
        assert_eq!(submit_cause_of_wait(col::FW_RB_NS), col::SUBMIT_RB);
        assert_eq!(submit_cause_of_wait(col::FW_MAPDYN_NS), col::SUBMIT_DYN);
        assert_eq!(submit_cause_of_wait(col::FW_HEAP_NS), col::SUBMIT_HEAP);
        assert_eq!(
            submit_cause_of_wait(col::FW_PRESENT_NS),
            col::SUBMIT_PRESENT
        );
        assert_eq!(submit_cause_of_wait(col::FW_OTHER_NS), col::SUBMIT_OTHER);
        // CNT1: a D3D9 Lock's submit stays where it was counted while its wait was fw_other
        assert_eq!(submit_cause_of_wait(col::FW_D9LOCK_NS), col::SUBMIT_OTHER);
        assert_eq!(submit_cause_of_wait(col::FW_RETIRE_NS), col::SUBMIT_OTHER);
        for c in [
            col::SUBMIT_RB,
            col::SUBMIT_GD,
            col::SUBMIT_DYN,
            col::SUBMIT_HEAP,
        ] {
            assert!(splits_pass(c));
        }
        for c in [col::SUBMIT_FLUSH, col::SUBMIT_PRESENT, col::SUBMIT_OTHER] {
            assert!(!splits_pass(c));
        }
    }

    /// Counting is off in host builds: the counted lock behaves as `lock`, contended,
    /// poisoned and free.
    #[test]
    fn counted_lock_is_a_lock() {
        use std::sync::{Arc, Mutex};
        let m = Arc::new(Mutex::new(0u32));
        *m.lock_counted(Lock::Recorder).unwrap() += 1;
        let g = m.lock_counted(Lock::D9).unwrap();
        let m2 = m.clone();
        let t = std::thread::spawn(move || {
            *m2.lock_counted(Lock::Replay).unwrap() += 1;
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        drop(g);
        t.join().unwrap();
        assert_eq!(*m.lock().unwrap(), 2);
        let m3 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m3.lock().unwrap();
            panic!("poison it");
        })
        .join();
        assert!(
            m.lock_counted(Lock::Recorder).is_err(),
            "poisoned stays an error"
        );
    }
}

#[cfg(windows)]
mod pe {
    use std::cell::Cell;
    use std::sync::OnceLock;
    use vmmate_bstats::{KIND_PE, Row, SIZE, Table, module};

    static OPEN: OnceLock<bool> = OnceLock::new();

    #[inline]
    pub fn on() -> bool {
        *OPEN.get_or_init(open)
    }

    fn open() -> bool {
        if !vmmate_bstats::switch_on_in(vmmate_bstats::SWITCH, |n| {
            std::env::var_os(n).map(|v| v.into_encoded_bytes())
        }) {
            return false;
        }
        let ok = map().is_some_and(|base| {
            // SAFETY: a writable view of SIZE bytes of our own file, kept for the process.
            let t = unsafe { Table::from_raw(base) };
            let start = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64);
            if t.init(KIND_PE, std::process::id(), start) {
                vmmate_bstats::set_table(t);
                return true;
            }
            if let Some(v) = t.found_version().filter(|&v| v != vmmate_bstats::VERSION) {
                let mut l = vmmate_bstats::LineBuf::default();
                vmmate_bstats::format_mismatch(&mut l, b"the Direct3D face's file", Some(v));
                eprint!("{}", String::from_utf8_lossy(l.as_bytes()));
            }
            false
        });
        if !ok {
            eprintln!("vmmate-d3d: cannot open the boundary counters (VMMATE_BOUNDARY_STATS=1)");
        }
        ok
    }

    /// `C:\\windows\\vmmate\\bstats\\w<pid>.bstats`, created fresh (a file of an earlier process
    /// with this pid is replaced), mapped shared.
    fn map() -> Option<*mut u8> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
        };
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
        // SAFETY: a file-backed section of the open file; the view outlives both handles
        // (closed below), as Windows keeps the section while a view exists.
        unsafe {
            let h = CreateFileMappingW(
                HANDLE(f.as_raw_handle()),
                None,
                PAGE_READWRITE,
                0,
                0,
                windows::core::PCWSTR::null(),
            )
            .ok()?;
            let v = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, SIZE);
            let _ = CloseHandle(h);
            (!v.Value.is_null()).then_some(v.Value.cast())
        }
    }

    /// A thread's row, returned when the thread exits.
    struct Owned(Cell<Row>);

    impl Drop for Owned {
        fn drop(&mut self) {
            if let Some(t) = vmmate_bstats::table() {
                t.release(self.0.get());
            }
        }
    }

    thread_local! {
        static ROW: Owned = const { Owned(Cell::new(Row::NONE)) };
    }

    #[inline]
    pub fn add(c: usize, n: u64) {
        if !on() {
            return;
        }
        let row = ROW
            .try_with(|r| {
                if r.0.get().is_none()
                    && let Some(t) = vmmate_bstats::table()
                {
                    r.0.set(t.claim(thread_id(), module::D3D));
                }
                r.0.get()
            })
            .ok()
            .or_else(|| vmmate_bstats::table().map(|t| t.overflow()));
        if let Some(r) = row {
            r.add(c, n);
        }
    }

    fn thread_id() -> u64 {
        // SAFETY: argument-less query of the calling thread.
        u64::from(unsafe { windows::Win32::System::Threading::GetCurrentThreadId() })
    }
}
