//! Is Mac Steam running? The process list by name, read with libproc (proc_listallpids, then
//! proc_pidpath of each): no task port, no Developer Tools prompt, nothing sent to Steam.

/// Whether a process whose program is named `steam_osx` (Mac Steam's client, which Steam.app
/// starts from its `Steam.AppBundle`) runs. None when the list cannot be read.
#[cfg(target_os = "macos")]
pub fn steam_osx_running() -> Option<bool> {
    let pid_size = std::mem::size_of::<libc::pid_t>();
    // SAFETY: a null buffer asks for the count only.
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return None;
    }
    let mut pids: Vec<libc::pid_t> = vec![0; n as usize + 256];
    let bytes = libc::c_int::try_from(pids.len() * pid_size).ok()?;
    // SAFETY: the buffer holds pids.len() pids and its size in bytes is passed.
    let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if got <= 0 {
        return None;
    }
    let got = (got as usize).min(pids.len());
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    for &pid in &pids[..got] {
        if pid <= 0 {
            continue;
        }
        // SAFETY: buf is PROC_PIDPATHINFO_MAXSIZE bytes and its size is passed.
        let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if len <= 0 {
            continue;
        }
        let path = &buf[..(len as usize).min(buf.len())];
        if is_steam_client(path) {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(not(target_os = "macos"))]
pub fn steam_osx_running() -> Option<bool> {
    None
}

/// Whether a program path is Mac Steam's client (its file name is `steam_osx`).
pub fn is_steam_client(path: &[u8]) -> bool {
    path.rsplit(|&c| c == b'/').next() == Some(b"steam_osx".as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_is_named_steam_osx() {
        assert!(is_steam_client(
            b"/Users/p/Library/Application Support/Steam/Steam.AppBundle/Steam/Contents/MacOS/steam_osx"
        ));
        assert!(is_steam_client(b"steam_osx"));
        assert!(!is_steam_client(
            b"/Applications/Steam.app/Contents/MacOS/steam_osx_helper"
        ));
        assert!(!is_steam_client(b"/x/steam_osx/other"));
    }
}
