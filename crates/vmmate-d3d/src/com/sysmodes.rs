//! The system's display modes for Direct3D 9 and DXGI (`EnumDisplaySettingsEx`,
//! `ChangeDisplaySettingsEx`), instead of a fixed list.
//!
//! With winemagic (the headless display) win32u emulates the modes and a change is virtual:
//! the Mac display never changes. On a visible desktop (winemac.drv) a
//! change would switch the Mac's real display, so there vmmate's Direct3D only reads the
//! modes and never changes them (`can_change`).

use super::*;
use crate::modes::Mode;
use windows::Win32::Graphics::Gdi::{
    CDS_FULLSCREEN, CDS_TYPE, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
    DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE, ENUM_REGISTRY_SETTINGS,
    EnumDisplaySettingsExW,
};

fn devmode() -> DEVMODEW {
    DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    }
}

fn read(index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<Mode> {
    let mut dm = devmode();
    // SAFETY: dm is a sized DEVMODEW; NULL device name: the primary display.
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR::null(),
            index,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    (ok.as_bool() && dm.dmPelsWidth > 0 && dm.dmPelsHeight > 0).then_some(Mode {
        width: dm.dmPelsWidth,
        height: dm.dmPelsHeight,
        bpp: if dm.dmBitsPerPel == 0 {
            32
        } else {
            dm.dmBitsPerPel
        },
        hz: dm.dmDisplayFrequency,
    })
}

/// The virtual screen as the environment describes it (no display driver answer).
fn env_mode() -> Mode {
    let (width, height) = env_screen();
    Mode {
        width,
        height,
        bpp: 32,
        hz: display_clock().hz(),
    }
}

/// The current display mode of the primary display.
pub(crate) fn current() -> Mode {
    read(ENUM_CURRENT_SETTINGS).unwrap_or_else(env_mode)
}

/// The mode the display returns to (its registry settings).
pub(crate) fn registry() -> Mode {
    read(ENUM_REGISTRY_SETTINGS).unwrap_or_else(current)
}

/// Every mode of the primary display (all depths), or the fallback list when the driver
/// lists none.
pub(crate) fn all() -> Vec<Mode> {
    let mut v = Vec::new();
    for i in 0..4096u32 {
        match read(ENUM_DISPLAY_SETTINGS_MODE(i)) {
            Some(m) => v.push(m),
            None => break,
        }
    }
    if v.is_empty() {
        let e = env_mode();
        return crate::modes::fallback(e.width, e.height, e.hz);
    }
    v
}

/// Whether vmmate's Direct3D changes display modes: only on winemagic, the headless display
/// whose modes win32u emulates, and never when winemac.drv is loaded (a
/// change there switches the Mac's real display) or with `VMMATE_D3D_MODE_SWITCH=0`.
/// Checked on every call (two module lookups): the display driver loads lazily, so an early
/// answer could be wrong.
pub(crate) fn can_change() -> bool {
    if std::env::var("VMMATE_D3D_MODE_SWITCH").is_ok_and(|v| v == "0") || desktop_display() {
        return false;
    }
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    // SAFETY: a user32 call without arguments (loads the display driver) and module lookups.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow();
        GetModuleHandleW(windows::core::w!("winemagic.drv")).is_ok()
            && GetModuleHandleW(windows::core::w!("winemac.drv")).is_err()
    }
}

/// Serializes mode sets and deferred restores: a deferred restore checks for newer sets
/// and restores under it, so no set lands between its check and its change. Re-entrant on
/// its thread: ChangeDisplaySettings sends WM_DISPLAYCHANGE to this thread's windows, whose
/// procedures may Reset a device (another set) before it returns.
static MODE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static MODE_OWNER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Holds MODE_LOCK unless this thread already does.
pub(crate) struct ModeGuard(Option<std::sync::MutexGuard<'static, ()>>);

/// The mode lock for a caller that makes a mode step one unit with something of its own (the
/// D3D9 activation handler's state step, a fullscreen entry's check of that state); [`set`] and
/// [`restore`] inside it re-enter the lock.
pub(crate) fn hold() -> ModeGuard {
    mode_lock()
}

fn mode_lock() -> ModeGuard {
    use std::sync::atomic::Ordering;
    // SAFETY: plain call.
    let me = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    if MODE_OWNER.load(Ordering::SeqCst) == me {
        return ModeGuard(None);
    }
    // While another thread holds the lock (inside ChangeDisplaySettings, whose
    // WM_DISPLAYCHANGE broadcast waits up to 2 s for each window that does not answer),
    // this thread keeps answering the messages sent to its windows.
    let g = loop {
        match MODE_LOCK.try_lock() {
            Ok(g) => break g,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => pump_sent(),
        }
    };
    MODE_OWNER.store(me, Ordering::SeqCst);
    ModeGuard(Some(g))
}

/// Handles the messages other threads sent to this thread's windows, or waits a few
/// milliseconds for one (nothing is removed from the posted queue).
fn pump_sent() {
    use windows::Win32::UI::WindowsAndMessaging::{
        MSG, MSG_WAIT_FOR_MULTIPLE_OBJECTS_EX_FLAGS, MsgWaitForMultipleObjectsEx, PM_NOREMOVE,
        PM_QS_SENDMESSAGE, PeekMessageW, QS_SENDMESSAGE,
    };
    let mut msg = MSG::default();
    // SAFETY: plain calls; PM_NOREMOVE with PM_QS_SENDMESSAGE only dispatches sent messages.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
        let _ = MsgWaitForMultipleObjectsEx(
            None,
            20,
            QS_SENDMESSAGE,
            MSG_WAIT_FOR_MULTIPLE_OBJECTS_EX_FLAGS(0),
        );
    }
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        if self.0.is_some() {
            MODE_OWNER.store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// Mode sets so far: a restore deferred to a helper thread skips itself when a newer set
/// happened meanwhile (it would undo another fullscreen's mode).
static SETS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tests only: pretend every `set` and `restore` succeeded without touching the host display,
/// so i686 mock tests can verify mode-change ordering even without `winemagic.drv`.
#[cfg(test)]
pub(crate) static TEST_MODE_OK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Tests only: when `TEST_MODE_OK` is set, make `set` fail as if `ChangeDisplaySettingsExW`
/// rejected the mode (without touching the host display).
#[cfg(test)]
pub(crate) static TEST_SET_FAIL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Tests only: serialize tests that mutate `TEST_MODE_OK` / `TEST_SET_FAIL`.
#[cfg(test)]
pub(crate) static TEST_MODE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
fn test_set_override() -> Option<bool> {
    TEST_MODE_OK
        .load(std::sync::atomic::Ordering::Relaxed)
        .then(|| !TEST_SET_FAIL.load(std::sync::atomic::Ordering::Relaxed))
}

#[cfg(not(test))]
fn test_set_override() -> Option<bool> {
    None
}

/// [`restore`] for a helper thread: skipped when a mode was set after this call.
pub(crate) fn deferred_restore() -> Box<dyn FnOnce() + Send> {
    deferred_restore_then(None)
}

/// [`deferred_restore`], calling `after` on the helper thread outside `MODE_LOCK` right after
/// a successful restore.
pub(crate) fn deferred_restore_then(
    after: Option<Box<dyn FnOnce() + Send>>,
) -> Box<dyn FnOnce() + Send> {
    use std::sync::atomic::Ordering;
    let at = SETS.load(Ordering::SeqCst);
    Box::new(move || {
        let restored = {
            let _g = mode_lock();
            SETS.load(Ordering::SeqCst) == at && restore_unlocked()
        };
        if restored && let Some(f) = after {
            f();
        }
    })
}

fn apply_mode(m: Mode) -> bool {
    let cur = current();
    if cur.width == m.width
        && cur.height == m.height
        && cur.bpp == m.bpp
        && (m.hz == 0 || cur.hz == m.hz)
    {
        return true;
    }
    let mut dm = devmode();
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
    dm.dmPelsWidth = m.width;
    dm.dmPelsHeight = m.height;
    dm.dmBitsPerPel = m.bpp;
    if m.hz != 0 {
        dm.dmFields |= DM_DISPLAYFREQUENCY;
        dm.dmDisplayFrequency = m.hz;
    }
    // SAFETY: dm is a filled DEVMODEW; NULL device: the primary display.
    let mut r =
        unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), Some(&dm), None, CDS_FULLSCREEN, None) };
    if r != DISP_CHANGE_SUCCESSFUL && m.hz != 0 {
        dm.dmFields &= !DM_DISPLAYFREQUENCY;
        dm.dmDisplayFrequency = 0;
        // SAFETY: as above.
        r = unsafe {
            ChangeDisplaySettingsExW(PCWSTR::null(), Some(&dm), None, CDS_FULLSCREEN, None)
        };
    }
    if r != DISP_CHANGE_SUCCESSFUL {
        log_line(&format!(
            "display mode {}x{} {} bpp {} Hz not set ({})",
            m.width, m.height, m.bpp, m.hz, r.0
        ));
    }
    r == DISP_CHANGE_SUCCESSFUL
}

/// Switches the primary display to `m` for a fullscreen device or swap chain (CDS_FULLSCREEN:
/// undone when the process exits). A mode equal to the current one is not set again. A
/// refresh rate the list lacks is retried without one. True when the display has the mode.
pub(crate) fn set(m: Mode) -> bool {
    let override_ok = test_set_override();
    if override_ok.is_none() && !can_change() {
        return false;
    }
    let _g = mode_lock();
    let ok = override_ok.unwrap_or_else(|| apply_mode(m));
    if ok {
        // Count every successful set (including one that finds its mode already current), and
        // only after it succeeds, still under mode_lock: a restore deferred before a successful
        // set must not undo it, while a failed change must not cancel a pending deferred restore.
        SETS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    ok
}

/// Back to the registry mode when the current one differs (a fullscreen device or swap
/// chain going windowed, released, or losing the focus). True when a restore succeeded.
pub(crate) fn restore() -> bool {
    let _g = mode_lock();
    restore_unlocked()
}

fn restore_unlocked() -> bool {
    #[cfg(test)]
    if TEST_MODE_OK.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    if !can_change() {
        return false;
    }
    let (cur, reg) = (current(), registry());
    if cur.width == reg.width && cur.height == reg.height && cur.bpp == reg.bpp {
        return false;
    }
    // SAFETY: all NULL: every display back to its registry settings.
    let r = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
    if r != DISP_CHANGE_SUCCESSFUL {
        log_line(&format!("display mode not restored ({})", r.0));
        return false;
    }
    true
}
