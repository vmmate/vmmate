//! The early desktop hold (`helper.exe NUL hold <helper pid>`, started by `helper.exe NUL serve
//! hold`): a non-system process that uses the environment's desktop from the boot until the
//! app shows a window on it. The wineserver closes a desktop a second after its explorer's
//! threads are its only users (server/winstation.c close_desktop_timeout), and the helper
//! cannot hold it itself: it makes itself a system process, whose threads are never counted
//! as desktop users. Without the hold, an app that first needs the desktop after that second
//! (Rockstar's Launcher.exe at ~1.8 s) started a second explorer and the helper listed no
//! window (launchers lane, 2026-11-05). VMMate's controller: `early_desktop_hold`.

/// The longest hold: an app that never shows a window (a console program, a service host)
/// must not keep the environment up.
pub const HOLD_MAX_MS: u32 = 30_000;

/// Whether the hold ends: the app (a process other than `ignore`: this one, the helper, the
/// desktop window's owner) owns a top-level window, or the hold reached `HOLD_MAX_MS`.
pub fn done(elapsed_ms: u32, owners: &[u32], ignore: &[u32]) -> bool {
    elapsed_ms >= HOLD_MAX_MS || owners.iter().any(|p| *p != 0 && !ignore.contains(p))
}

/// Start the hold as a child of the helper, with no handle of the helper's pipes.
#[cfg(windows)]
pub fn spawn() {
    use std::process::{Command, Stdio};
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // SAFETY: argument-less query of this process's id.
    let pid = unsafe { crate::win::GetCurrentProcessId() };
    let _ = Command::new(exe)
        .args(["NUL", "hold", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// The hold itself: attach to the desktop, wait, and exit (the thread leaves the desktop with
/// the process).
#[cfg(windows)]
pub fn run(helper_pid: u32) -> ! {
    until_window(helper_pid);
    // SAFETY: ends this process (nothing to clean up).
    unsafe { crate::win::ExitProcess(0) }
}

/// Attach this thread to the desktop (its desktop window), then poll the top-level windows
/// until `done`.
#[cfg(windows)]
pub fn until_window(helper_pid: u32) {
    use crate::win;
    let t0 = std::time::Instant::now();
    // SAFETY: argument-less queries; GetDesktopWindow attaches this thread to its desktop.
    let (me, desk) = unsafe { (win::GetCurrentProcessId(), win::GetDesktopWindow()) };
    loop {
        let mut owner = 0u32;
        // SAFETY: desk is a window handle (or 0, which yields no owner); owner is a valid out.
        unsafe { win::GetWindowThreadProcessId(desk, &mut owner) };
        let mut wins: Vec<win::Hwnd> = Vec::new();
        // SAFETY: collect only pushes into wins, which outlives the call.
        unsafe { win::EnumWindows(crate::imp::collect, &mut wins as *mut _ as isize) };
        let owners: Vec<u32> = wins
            .iter()
            .map(|&h| {
                let mut p = 0u32;
                // SAFETY: h came from EnumWindows; p is a valid out.
                unsafe { win::GetWindowThreadProcessId(h, &mut p) };
                p
            })
            .collect();
        let elapsed = t0.elapsed().as_millis().min(u32::MAX as u128) as u32;
        if done(elapsed, &owners, &[me, helper_pid, owner]) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_until_another_process_has_a_window() {
        let ignore = [10, 20, 30];
        assert!(!done(0, &[], &ignore));
        assert!(!done(500, &[10, 20, 30, 0], &ignore));
        assert!(done(500, &[10, 44], &ignore));
    }

    #[test]
    fn never_longer_than_the_cap() {
        assert!(!done(HOLD_MAX_MS - 1, &[10], &[10]));
        assert!(done(HOLD_MAX_MS, &[10], &[10]));
    }
}
