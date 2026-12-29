//! Probes for per-title DLL choices (docs/designs/no-bottles.md §5, M4/M5):
//!
//! - `--loaded-dll <name> <out>`: `LoadLibraryW(name)` and write the loaded module's full path to
//!   `out` (C:\ path), or `none <error>`. With a copy of a PE named `dinput8.dll` beside the exe
//!   and `dinput8=n,b`, the path is the app folder's (the mod-loader rule); without, system32.
//! - `--spawn-child <exe> [args...]`: start `exe` as a child (a launcher starting its game) and
//!   exit with its exit code: the parent-starts-child fixture for AppDefaults vs the inherited
//!   `WINEDLLOVERRIDES` (§3.6 A1).

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, LoadLibraryW};
use windows::core::HSTRING;

pub fn loaded_dll(name: &str, out: &str) -> i32 {
    // SAFETY: a NUL-terminated wide string; the module stays loaded until the process ends.
    let r = unsafe { LoadLibraryW(&HSTRING::from(name)) };
    let text = match r {
        Ok(h) => path_of(h).unwrap_or_else(|| "none GetModuleFileNameW failed".into()),
        Err(e) => format!("none {e}"),
    };
    match std::fs::write(out, format!("{text}\n")) {
        Ok(()) if !text.starts_with("none") => 0,
        Ok(()) => 1,
        Err(_) => 2,
    }
}

fn path_of(h: HMODULE) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    // SAFETY: buf is writable for its length.
    let n = unsafe { GetModuleFileNameW(Some(h), &mut buf) } as usize;
    (n > 0 && n < buf.len()).then(|| String::from_utf16_lossy(&buf[..n]))
}

pub fn spawn_child(exe: &str, args: &[String]) -> i32 {
    match std::process::Command::new(exe).args(args).status() {
        Ok(s) => s.code().unwrap_or(3),
        Err(_) => 4,
    }
}
