//! The Windows side: the mailbox folder and the app's message loop while a panel is up.

use super::flow::Mailbox;
use core::ffi::c_void;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};
use vmmate_filewire as wire;

const CP_ACP: u32 = 0;
const PM_REMOVE: u32 = 1;
const QS_ALLINPUT: u32 = 0x04FF;
const WM_QUIT: u32 = 0x0012;

#[repr(C)]
#[derive(Default)]
struct Msg {
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: [i32; 2],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn MultiByteToWideChar(
        cp: u32,
        flags: u32,
        src: *const u8,
        src_len: i32,
        dst: *mut u16,
        dst_len: i32,
    ) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn EnableWindow(w: *mut c_void, enable: i32) -> i32;
    fn SetForegroundWindow(w: *mut c_void) -> i32;
    fn PeekMessageW(m: *mut Msg, w: *mut c_void, min: u32, max: u32, remove: u32) -> i32;
    fn TranslateMessage(m: *const Msg) -> i32;
    fn DispatchMessageW(m: *const Msg) -> isize;
    fn MsgWaitForMultipleObjects(
        n: u32,
        handles: *const *mut c_void,
        all: i32,
        ms: u32,
        wake: u32,
    ) -> u32;
    fn PostQuitMessage(code: i32);
}

/// The product switch, read once (`=1`: on; anything else: every call goes to Wine).
pub fn switched_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VMMATE_FILE_DIALOGS").is_some_and(|v| v == "1"))
}

/// Text of the app's ANSI string, in the process code page.
pub fn ansi_to_string(units: &[u8]) -> String {
    let Ok(len) = i32::try_from(units.len()) else {
        return String::new();
    };
    if len == 0 {
        return String::new();
    }
    // SAFETY: a sizing call on the app's bytes, with their length.
    let need =
        unsafe { MultiByteToWideChar(CP_ACP, 0, units.as_ptr(), len, core::ptr::null_mut(), 0) };
    let Ok(n) = usize::try_from(need) else {
        return String::new();
    };
    let mut w = vec![0u16; n];
    // SAFETY: w holds exactly `need` units.
    let got = unsafe { MultiByteToWideChar(CP_ACP, 0, units.as_ptr(), len, w.as_mut_ptr(), need) };
    String::from_utf16_lossy(w.get(..usize::try_from(got).unwrap_or(0)).unwrap_or(&[]))
}

/// The program's own name, for the panel's message (the guest's word: the broker treats it so).
pub fn app_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// A dialog id: unique among this environment's processes (not a secret: the guest may forge
/// anything in its own mailbox and gains nothing).
pub fn new_id() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = u64::from(NEXT.fetch_add(1, Ordering::Relaxed));
    let t = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let v = (u64::from(std::process::id()) << 40) ^ (n << 32) ^ t;
    format!("{v:016x}")
}

/// `chdir` to the picked folder, as the dialog does without OFN_NOCHANGEDIR.
pub fn set_current_dir(dir: &str) {
    let _ = std::env::set_current_dir(dir);
}

/// Notes why a dialog object went to Wine (an interface or call the native panel cannot serve),
/// one line per event in \`C:\\ProgramData\\vmmate\\wine-only.log\`, beside the mailbox so the
/// broker never reads it. Only while the switch is on, and capped at 64 KiB.
pub fn note_wine_only(why: &str) {
    if !switched_on() {
        return;
    }
    let p = mailbox_dir().with_file_name("wine-only.log");
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > 64 * 1024) {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
    {
        let _ = writeln!(f, "{} {why}", app_name());
    }
}

fn mailbox_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map_or_else(|| PathBuf::from("C:\\ProgramData"), PathBuf::from);
    base.join(wire::MAILBOX_GUEST_REL)
}

/// One dialog's wait: the mailbox folder and the owner window disabled, as a modal dialog does.
pub struct WinMailbox {
    dir: PathBuf,
    owner: *mut c_void,
    disabled: bool,
    quit: Option<i32>,
}

impl WinMailbox {
    pub fn new(owner: *mut c_void) -> Self {
        Self {
            dir: mailbox_dir(),
            owner,
            disabled: false,
            quit: None,
        }
    }

    fn take_owner(&mut self) {
        if !self.disabled && !self.owner.is_null() {
            // SAFETY: a window handle the app gave; a stale one is an error return.
            unsafe { EnableWindow(self.owner, 0) };
            self.disabled = true;
        }
    }
}

impl Drop for WinMailbox {
    fn drop(&mut self) {
        if self.disabled {
            // SAFETY: the same handle; a stale one is an error return.
            unsafe {
                EnableWindow(self.owner, 1);
                SetForegroundWindow(self.owner);
            }
        }
        if let Some(code) = self.quit {
            // the app's WM_QUIT arrived during the wait: its own loop must still see it
            // SAFETY: no pointers.
            unsafe { PostQuitMessage(code) };
        }
    }
}

impl Mailbox for WinMailbox {
    fn broker_alive(&mut self) -> bool {
        std::fs::metadata(self.dir.join(wire::ALIVE_FILE))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age <= Duration::from_secs(wire::STALE_S))
    }

    fn publish(&mut self, id: &str, request: &[u8]) -> bool {
        let tmp = self.dir.join(format!("tmp-{id}"));
        let done = std::fs::File::create(&tmp)
            .and_then(|mut f| f.write_all(request))
            .and_then(|()| std::fs::rename(&tmp, self.dir.join(wire::request_name(id))));
        if done.is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        self.take_owner();
        true
    }

    fn acked(&mut self, id: &str) -> bool {
        self.dir.join(wire::ack_name(id)).exists()
    }

    fn response(&mut self, id: &str) -> Option<Vec<u8>> {
        let f = std::fs::File::open(self.dir.join(wire::response_name(id))).ok()?;
        let mut out = Vec::new();
        f.take(wire::MAX_RECORD as u64 + 1)
            .read_to_end(&mut out)
            .ok()?;
        Some(out)
    }

    fn clean(&mut self, id: &str) {
        for n in [
            wire::request_name(id),
            wire::ack_name(id),
            wire::response_name(id),
            format!("tmp-{id}"),
        ] {
            let _ = std::fs::remove_file(self.dir.join(n));
        }
    }

    fn pump(&mut self, ms: u32) {
        // SAFETY: no handles; returns on input or after `ms`.
        unsafe { MsgWaitForMultipleObjects(0, core::ptr::null(), 0, ms, QS_ALLINPUT) };
        let mut m = Msg::default();
        // SAFETY: m is a valid out buffer; the rest is the standard message loop.
        unsafe {
            while PeekMessageW(&mut m, core::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if m.message == WM_QUIT {
                    self.quit = Some(m.wparam as i32);
                    break;
                }
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
    }

    fn quit_seen(&mut self) -> bool {
        self.quit.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quit_during_the_wait_is_seen_and_posted_again() {
        // SAFETY: no pointers; this test thread's own queue.
        unsafe { PostQuitMessage(7) };
        let mut m = WinMailbox::new(core::ptr::null_mut());
        m.pump(0);
        assert!(m.quit_seen());
        drop(m);
        let mut msg = Msg::default();
        // SAFETY: msg is a valid out buffer.
        let got = unsafe { PeekMessageW(&mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) };
        assert_ne!(got, 0);
        assert_eq!((msg.message, msg.wparam), (WM_QUIT, 7));
    }
}
