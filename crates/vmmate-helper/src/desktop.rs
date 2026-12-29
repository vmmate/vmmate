//! Detect when this helper's desktop was closed by Wine's wineserver (`close_desktop_timeout`
//! in `server/winstation.c`: the name is unlinked, then the desktop window gets `WM_CLOSE`).
//! A program that first needs user32 later gets a new desktop of the same name, while a
//! persistent helper started at boot stays attached to the closed one and lists no windows.

/// Win32 `ERROR_FILE_NOT_FOUND`: the desktop name is no longer linked in the window station.
const ERROR_FILE_NOT_FOUND: u32 = 2;
/// Win32 `ERROR_PATH_NOT_FOUND`.
const ERROR_PATH_NOT_FOUND: u32 = 3;

/// Result of reopening this thread's desktop by name and comparing object identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// Reopened the same desktop object.
    SameObject,
    /// Reopened a different desktop object with the same name.
    DifferentObject,
    /// `OpenDesktopW` failed with this Win32 error code.
    OpenFailed(u32),
    /// This thread's desktop has no name any more: the wineserver unlinked it. Every desktop is
    /// created with a name.
    Unnamed,
    /// Could not run the check (`CompareObjectHandles`, `GetThreadDesktop`, or `UOI_NAME`
    /// unavailable/failed).
    Unavailable,
}

/// Whether `probe` shows this thread's desktop was closed.
fn is_closed(probe: Probe) -> bool {
    match probe {
        Probe::DifferentObject | Probe::Unnamed => true,
        Probe::OpenFailed(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => true,
        Probe::SameObject | Probe::OpenFailed(_) | Probe::Unavailable => false,
    }
}

/// True when this thread's desktop was closed: it has lost its name, or reopening the name
/// fails with "not found" or yields a different desktop object. Returns false on any other error,
/// or when reopening succeeds and `CompareObjectHandles` is missing from `kernelbase.dll`. Never
/// calls `GetDesktopWindow` (which can start an explorer).
#[cfg(windows)]
pub fn closed() -> bool {
    is_closed(imp::probe())
}

/// Attach this thread to the desktop that replaced its closed one, if there is one by now.
#[cfg(windows)]
pub fn rejoin() {
    if closed() {
        imp::join_default();
    }
}

#[cfg(windows)]
mod imp {
    use super::Probe;
    use crate::win::{Bool, GetCurrentThreadId, GetLastError, GetModuleHandleW, GetProcAddress};
    use std::ffi::c_void;
    use std::sync::OnceLock;

    const UOI_NAME: i32 = 2;
    const DESKTOP_READOBJECTS: u32 = 0x0001;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    type CompareObjectHandlesFn = unsafe extern "system" fn(isize, isize) -> Bool;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetThreadDesktop(tid: u32) -> isize;
        fn GetUserObjectInformationW(
            obj: isize,
            index: i32,
            info: *mut c_void,
            len: u32,
            needed: *mut u32,
        ) -> Bool;
        fn OpenDesktopW(name: *const u16, flags: u32, inherit: Bool, desired_access: u32) -> isize;
        fn CloseDesktop(desk: isize) -> Bool;
        fn SetThreadDesktop(desk: isize) -> Bool;
        fn SwitchDesktop(desk: isize) -> Bool;
    }

    /// Resolve `CompareObjectHandles` from `kernelbase.dll` once; None if missing.
    fn compare_object_handles() -> Option<CompareObjectHandlesFn> {
        static FN: OnceLock<Option<CompareObjectHandlesFn>> = OnceLock::new();
        *FN.get_or_init(|| {
            let dll: Vec<u16> = "kernelbase.dll"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: dll is NUL-terminated; kernelbase.dll stays loaded for the process lifetime.
            let module = unsafe { GetModuleHandleW(dll.as_ptr()) };
            if module == 0 {
                return None;
            }
            // SAFETY: module is a loaded DLL handle and the export name is NUL-terminated.
            let proc = unsafe { GetProcAddress(module, c"CompareObjectHandles".as_ptr().cast()) };
            if proc == 0 {
                return None;
            }
            // SAFETY: proc is kernelbase!CompareObjectHandles, matching CompareObjectHandlesFn.
            Some(unsafe { std::mem::transmute::<isize, CompareObjectHandlesFn>(proc) })
        })
    }

    /// The NUL-terminated UTF-16 name of desktop handle `desk` (`UOI_NAME`), if readable; only
    /// the NUL when it has none.
    fn desktop_name(desk: isize) -> Option<Vec<u16>> {
        // Keep one trailing NUL slot beyond the byte length passed to Win32 so the returned
        // buffer is always NUL-terminated for `OpenDesktopW`.
        let mut buf = vec![0u16; 256];
        let mut needed = 0u32;
        let cap = ((buf.len() - 1) * 2) as u32;
        // SAFETY: buf has cap writable bytes (plus a trailing NUL slot) and needed is a valid out-pointer.
        let ok = unsafe {
            GetUserObjectInformationW(desk, UOI_NAME, buf.as_mut_ptr().cast(), cap, &mut needed)
        };
        if ok == 0 {
            // SAFETY: plain query for the calling thread's last Win32 error.
            let err = unsafe { GetLastError() };
            if err != ERROR_INSUFFICIENT_BUFFER || needed == 0 || needed > 65_536 {
                return None;
            }
            let units = (needed as usize).div_ceil(2) + 1;
            buf = vec![0u16; units];
            let cap = ((buf.len() - 1) * 2) as u32;
            // SAFETY: buf has cap writable bytes (plus a trailing NUL slot) and needed is a valid out-pointer.
            let ok = unsafe {
                GetUserObjectInformationW(desk, UOI_NAME, buf.as_mut_ptr().cast(), cap, &mut needed)
            };
            if ok == 0 {
                return None;
            }
        }
        Some(buf)
    }

    /// Attach this thread to the desktop `Default`, where programs start, and make it the one
    /// that gets input: the window station keeps the closed one while a handle to it is open.
    pub fn join_default() {
        const GENERIC_ALL: u32 = 0x1000_0000;
        let name: Vec<u16> = "Default\0".encode_utf16().collect();
        // SAFETY: name is NUL-terminated; the handle is closed unless the thread uses it.
        unsafe {
            let desk = OpenDesktopW(name.as_ptr(), 0, 0, GENERIC_ALL);
            if desk != 0 && SetThreadDesktop(desk) != 0 {
                SwitchDesktop(desk);
            } else if desk != 0 {
                CloseDesktop(desk);
            }
        }
    }

    /// Reopen this thread's desktop by name and compare it against our current desktop handle.
    pub fn probe() -> Probe {
        // SAFETY: plain queries for this thread's id and desktop; GetThreadDesktop returns a
        // system-owned handle that must not be closed.
        let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        if current == 0 {
            return Probe::Unavailable;
        }
        let Some(name) = desktop_name(current) else {
            return Probe::Unavailable;
        };
        if name.first() == Some(&0) {
            return Probe::Unnamed;
        }
        // SAFETY: name is NUL-terminated; DESKTOP_READOBJECTS is minimal read access.
        let opened = unsafe { OpenDesktopW(name.as_ptr(), 0, 0, DESKTOP_READOBJECTS) };
        if opened == 0 {
            // SAFETY: plain query for the calling thread's last Win32 error.
            return Probe::OpenFailed(unsafe { GetLastError() });
        }
        let Some(compare) = compare_object_handles() else {
            // SAFETY: closing the desktop handle OpenDesktopW returned above.
            unsafe { CloseDesktop(opened) };
            return Probe::Unavailable;
        };
        // SAFETY: compare is kernelbase!CompareObjectHandles; current and opened are live handles.
        let same = unsafe { compare(current, opened) } != 0;
        // SAFETY: closing the desktop handle OpenDesktopW returned above.
        unsafe { CloseDesktop(opened) };
        if same {
            Probe::SameObject
        } else {
            Probe::DifferentObject
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_closed_verdict_matches_probe_outcomes() {
        assert!(!is_closed(Probe::SameObject));
        assert!(is_closed(Probe::DifferentObject));
        assert!(is_closed(Probe::Unnamed));
        assert!(is_closed(Probe::OpenFailed(ERROR_FILE_NOT_FOUND)));
        assert!(is_closed(Probe::OpenFailed(ERROR_PATH_NOT_FOUND)));
        assert!(!is_closed(Probe::OpenFailed(5))); // ERROR_ACCESS_DENIED
        assert!(!is_closed(Probe::OpenFailed(87))); // ERROR_INVALID_PARAMETER
        assert!(!is_closed(Probe::Unavailable));
    }
}
