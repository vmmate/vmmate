//! The `a8-r8 summary` line at process detach (DLL_PROCESS_DETACH, `super::dllmain`) for devices
//! the app never released: FFXV closes and exits without releasing its D3D11 device, so the line
//! [`super::Device`]'s Drop writes never came. A device registers here at its first A8_UNORM
//! texture stored as R8 (a weak reference to its recorder in a fixed slot table); its release
//! unregisters it. Each recorder hands its summary out once ([`Recorder::take_a8_summary`], under
//! its lock), so release and detach never both print.
//!
//! At detach the loader lock is held and, at process exit, every other thread is gone, possibly
//! inside a lock. So detach only swaps atomics, upgrades weak references (atomic), try-locks
//! each recorder (a held lock skips that device), formats into a stack buffer and writes it to
//! stderr through vmmate-gpucmd's `diag::line` (Wine's `__wine_dbg_write`: the app's
//! SetStdHandle or `freopen` cannot redirect it; a line over 512 bytes splits into parts) and
//! to the log file with one WriteFile: no allocation. The references it takes are leaked (the process or the
//! DLL is going away; freeing could take the heap lock). Not wait-free: the stderr write still
//! blocks while stderr is a full pipe whose reader is alive (diag's PE-side residual: PE code has
//! no poll; the fix is a poll-gated write behind a unix-side entry).

use super::{Gpu, Recorder};
use std::fmt::Write as _;
use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, OnceLock, TryLockError, Weak};

/// Devices registered at once; past this, a device's summary comes only from its release.
const SLOTS: usize = 32;

/// `Weak::into_raw` of each registered device's recorder (null: free).
static DEVICES: [AtomicPtr<Mutex<Recorder>>; SLOTS] = [const { AtomicPtr::new(null_mut()) }; SLOTS];

/// `VMMATE_D3D_LOG` as a NUL-terminated wide path, read at the first registration (detach reads
/// no environment).
static LOG_PATH: OnceLock<Option<Vec<u16>>> = OnceLock::new();

/// Device `gpu` touched A8-as-R8: its summary is owed at detach unless its release comes first.
pub(super) fn register(gpu: &Gpu) {
    LOG_PATH.get_or_init(|| {
        use std::os::windows::ffi::OsStrExt;
        std::env::var_os("VMMATE_D3D_LOG").map(|p| p.encode_wide().chain([0]).collect())
    });
    let p = Weak::into_raw(Arc::downgrade(gpu)).cast_mut();
    for s in &DEVICES {
        if s.compare_exchange(null_mut(), p, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return;
        }
    }
    // SAFETY: `p` came from Weak::into_raw above and was stored nowhere.
    drop(unsafe { Weak::from_raw(p) });
}

/// Device `gpu` is being released: its slot (if detach has not taken it) is freed.
pub(super) fn unregister(gpu: &Gpu) {
    let p = Arc::as_ptr(gpu).cast_mut();
    for s in &DEVICES {
        if s.compare_exchange(p, null_mut(), Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // SAFETY: the slot held `Weak::into_raw` of this recorder (Arc::as_ptr and
            // Weak::into_raw name the same pointer), and the swap made this its only owner.
            drop(unsafe { Weak::from_raw(p) });
            return;
        }
    }
}

/// Every registered device's summary its release has not printed, each passed to `out`. A
/// device whose recorder lock is held is skipped. Takes every slot (a second call finds none).
pub(super) fn summaries(out: &mut dyn FnMut(&str)) {
    for s in &DEVICES {
        let p = s.swap(null_mut(), Ordering::AcqRel);
        if p.is_null() {
            continue;
        }
        // SAFETY: the slot held `Weak::into_raw` of a recorder and the swap made this its only
        // owner; never dropped (see the module docs).
        let weak = ManuallyDrop::new(unsafe { Weak::from_raw(p) });
        let Some(gpu) = weak.upgrade().map(ManuallyDrop::new) else {
            continue;
        };
        let summary = match gpu.try_lock() {
            Ok(mut r) => r.take_a8_summary(),
            Err(TryLockError::Poisoned(e)) => e.into_inner().take_a8_summary(),
            Err(TryLockError::WouldBlock) => None,
        };
        let mut line = Line::default();
        if let Some(summary) = summary
            && write!(line, "{summary}").is_ok()
        {
            out(line.as_str());
        }
    }
}

/// [`summaries`]' writer at detach: `super::log_line`'s two places, stderr through `diag::line`
/// and the `VMMATE_D3D_LOG` file (with the process id) through WriteFile, without std's stderr
/// lock or an allocation.
pub(super) fn write_raw(msg: &str) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_ALWAYS, WriteFile,
    };
    use windows::core::PCWSTR;
    vmmate_gpucmd::diag::line("vmmate-d3d: ", format_args!("{msg}"));
    let Some(Some(path)) = LOG_PATH.get() else {
        return;
    };
    let mut line = Line::default();
    if writeln!(line, "{:5} {msg}", std::process::id()).is_err() {
        return;
    }
    // SAFETY: `path` is NUL-terminated; the handle opened here is written and closed here.
    unsafe {
        if let Ok(h) = CreateFileW(
            PCWSTR(path.as_ptr()),
            FILE_APPEND_DATA.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) {
            let mut n = 0u32;
            let _ = WriteFile(h, Some(line.as_str().as_bytes()), Some(&mut n), None);
            let _ = CloseHandle(h);
        }
    }
}

/// Room of a [`Line`]: a message as long as `diag::line` keeps, plus the log file's pid column.
const LINE_MAX: usize = vmmate_gpucmd::diag::MAX_TEXT + 16;

/// A line formatted on the stack (a longer one fails to format and is not written).
struct Line {
    buf: [u8; LINE_MAX],
    len: usize,
}

impl Default for Line {
    fn default() -> Self {
        Line {
            buf: [0; LINE_MAX],
            len: 0,
        }
    }
}

impl Line {
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl std::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(std::fmt::Error)?;
        let dst = self.buf.get_mut(self.len..end).ok_or(std::fmt::Error)?;
        dst.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}
