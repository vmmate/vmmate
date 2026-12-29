//! vmmate-desktop: the desktop process of a VMMate environment, in place of Wine's
//! `explorer.exe /desktop` (docs/designs/rust-services.md, phase 4).
//!
//! Installed per environment as `C:\windows\system32\explorer.exe` with a
//! `"explorer.exe"="native,builtin"` DLL override (configuration, no engine patch; profile
//! `services: "rust-desktop"`). win32u starts `explorer.exe /desktop` when a process first
//! needs the desktop window of a desktop that has none. What it does, from the suite's
//! traces (scripts/desktop-trace.py):
//! - loads the display driver, publishes it for the desktop (the volatile
//!   `Control\Video\{guid}\0000` key every process reads) and creates the desktop window
//!   and its message window, then answers the desktop window's messages;
//! - the display-settings restorer (a full-screen app's mode change is undone when it
//!   exits);
//! - the notification area (`Shell_NotifyIcon`: OBS, qBittorrent, VLC), drawn in its own
//!   window that appears while icons are shown; clicks go back to the owner.
//!
//! - the appbar server (`appbar`, `VMMATE_DESKTOP_APPBAR=1`, default off): the `WineAppBar`
//!   message window `SHAppBarMessage` talks to, with Wine's explorer's answers;
//! - the ShellWindows COM server (`shellwin`: an empty shell window list; ImageGlass needs
//!   it), on a thread of its own once the desktop window exists.
//!
//! Left out on purpose (no suite app uses them, or they do nothing under winemagic): the
//! clipboard manager (its window cannot be created without a driver clipboard), ShellDDE,
//! the taskbar and desktop launchers, the wallpaper. Other command lines and other display drivers go to Wine's
//! own explorer (`cmdline`).
//!
//! One process per desktop, as Wine's: Chromium/Firefox sandboxes put their desktop in a
//! window station of its own, and wineserver lets a thread use only desktops of its
//! process's window station, keeps display configuration per window station (written for
//! the process's station) and closes a desktop when only its owner's threads are left, so
//! one process cannot own desktops of two stations. Leaving such a desktop without a
//! process (a threadless desktop window, as services get) is not enough either: Firefox's
//! content processes then never render (measured). The sandbox desktop's process skips
//! the notification area.
//!
//! Protocol and rules are platform-independent modules tested on the build machine; only
//! `win` touches the OS.

#![cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "only the Windows build reaches the OS side; the host build compiles the rules for tests"
    )
)]
// A GUI-subsystem image: wineserver gives only those an input-idle event, and win32u waits
// for it (`WaitForInputIdle`) before it asks for the desktop window this process creates;
// with a console image it goes on at once and the desktop gets a threadless window.
#![windows_subsystem = "windows"]

mod appbar;
#[cfg(windows)]
mod appbar_sys;
mod cmdline;
mod log;
mod notify;
mod shellwin;
#[cfg(windows)]
mod win;

/// (process id, thread id) for log lines.
pub fn sys_ids() -> (u32, u32) {
    #[cfg(windows)]
    {
        win::ids()
    }
    #[cfg(not(windows))]
    {
        (std::process::id(), 0)
    }
}

/// How VMMate recognises this program in a prefix (`services::install_desktop`).
pub static MARKER: &[u8] = b"vmmate-desktop:desktop-host";

/// The registry key (under HKLM) that names the display driver of the desktop whose
/// window carries display GUID `guid`, as win32u's `load_desktop_driver` reads it.
pub fn video_key(guid: u128) -> String {
    let b = guid.to_be_bytes();
    format!(
        "System\\CurrentControlSet\\Control\\Video\\{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}\\0000",
        u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_be_bytes([b[4], b[5]]),
        u16::from_be_bytes([b[6], b[7]]),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// A random version-4 GUID (only uniqueness matters: one per desktop).
pub fn random_guid() -> u128 {
    use std::hash::{BuildHasher, RandomState};
    let s = RandomState::new();
    let hi = s.hash_one(std::time::SystemTime::now()) as u128;
    let lo = s.hash_one(sys_ids()) as u128;
    let g = (hi << 64) | lo;
    (g & !(0xf000u128 << 64) & !(0xc000u128 << 48)) | (0x4000u128 << 64) | (0x8000u128 << 48)
}

fn main() {
    std::hint::black_box(MARKER);
    #[cfg(windows)]
    std::process::exit(win::main());
    #[cfg(not(windows))]
    {
        eprintln!("vmmate-desktop runs inside a Windows environment");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_key_matches_win32us_format() {
        assert_eq!(
            video_key(0x0662b176_2625_4c52_bceb_f9bf2ae19322),
            "System\\CurrentControlSet\\Control\\Video\\{0662b176-2625-4c52-bceb-f9bf2ae19322}\\0000"
        );
        let g = random_guid();
        assert_ne!(g, random_guid());
        assert_eq!((g >> 76) & 0xf, 4);
        assert_eq!((g >> 62) & 0x3, 2);
    }
}
