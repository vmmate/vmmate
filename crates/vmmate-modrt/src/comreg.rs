// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-modrt/LICENSE)
//! COM classes of a front module stay on the front.
//!
//! A front `<m>.dll` hands what it does not implement to Wine's own copy, `<m>_wine.dll`. Wine's
//! `DllRegisterServer` runs inside that copy and writes its own path (widl's `%MODULE%`, the
//! GetModuleFileName of the registering module: winecrt0 register.c) as every class's
//! InprocServer32; COM then loads Wine's copy directly in every later process and the front never
//! sees the class (seen for dsound, windowscodecs and uianimation, `scripts/comreg-probe.py`).
//! [`register_server`] runs Wine's registration, then points those values back at the front in
//! the same directory (`...\syswow64\dsound_wine.dll` -> `...\syswow64\dsound.dll`: what Wine
//! alone writes there). Values that name any other file are left alone.
//!
//! [`front_value`] is the pure rule; the controller applies it to a stopped environment's
//! `system.reg` text too (crates/vmmate/src/rustmods.rs: registrations made before this fix, and
//! a set taken out, whose `<m>_wine.dll` is gone).

/// The InprocServer32 value pointed back at the front: `Some` when `value` names
/// `<module>_wine.dll` (any directory, any case, quoted or not), with only that file name changed
/// to `<module>.dll`; `None` for every other value. Works on `system.reg`'s escaped text too (its
/// `\\` separators end in the same `\`).
#[must_use]
pub fn front_value(value: &str, module: &str) -> Option<String> {
    let v = value.trim_end_matches('\0');
    let body = v.trim_end_matches('"');
    let quote = &v[body.len()..];
    let start = body.rfind(['\\', '/']).map_or_else(
        || body.len() - body.trim_start_matches('"').len(),
        |i| i + 1,
    );
    let file = &body[start..];
    let wine = file.len() == module.len() + "_wine.dll".len()
        && file.is_char_boundary(module.len())
        && file[..module.len()].eq_ignore_ascii_case(module)
        && file[module.len()..].eq_ignore_ascii_case("_wine.dll");
    if module.is_empty() || !wine {
        return None;
    }
    // the front's name in the case Wine's value used for the module part
    let ext = &file[module.len() + "_wine".len()..];
    Some(format!(
        "{}{}{ext}{quote}",
        &body[..start],
        &file[..module.len()]
    ))
}

#[cfg(windows)]
pub use imp::{fix_wine_servers, register_server};

#[cfg(windows)]
mod imp {
    use core::ffi::c_void;

    type Hkey = *mut c_void;
    const HKEY_LOCAL_MACHINE: Hkey = 0x8000_0002_usize as Hkey;
    const KEY_READ: u32 = 0x2_0019;
    const KEY_WRITE: u32 = 0x2_0006;
    const KEY_WOW64_64KEY: u32 = 0x0100;
    const RRF_RT_REG_SZ: u32 = 0x2;
    const RRF_RT_REG_EXPAND_SZ: u32 = 0x4;
    const RRF_NOEXPAND: u32 = 0x1000_0000;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_MORE_DATA: i32 = 234;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(k: Hkey, sub: *const u16, opt: u32, sam: u32, out: *mut Hkey) -> i32;
        fn RegEnumKeyExW(
            k: Hkey,
            i: u32,
            name: *mut u16,
            len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            time: *mut c_void,
        ) -> i32;
        fn RegGetValueW(
            k: Hkey,
            sub: *const u16,
            value: *const u16,
            flags: u32,
            ty: *mut u32,
            data: *mut c_void,
            len: *mut u32,
        ) -> i32;
        fn RegSetKeyValueW(
            k: Hkey,
            sub: *const u16,
            value: *const u16,
            ty: u32,
            data: *const c_void,
            len: u32,
        ) -> i32;
        fn RegCloseKey(k: Hkey) -> i32;
    }

    struct Key(Hkey);
    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: a key this module opened
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// Points every InprocServer32 naming `<module>_wine.dll` back at the front (HKLM Classes
    /// CLSID, in the 64-bit and the 32-bit view, from any face); returns how many were rewritten.
    /// Other classes and values are never written.
    pub fn fix_wine_servers(module: &str) -> usize {
        let mut fixed = 0;
        for path in [
            "Software\\Classes\\CLSID",
            "Software\\Classes\\Wow6432Node\\CLSID",
        ] {
            let p = wide(path);
            let mut root: Hkey = core::ptr::null_mut();
            // SAFETY: owned path, out-pointer to a local
            if unsafe {
                RegOpenKeyExW(
                    HKEY_LOCAL_MACHINE,
                    p.as_ptr(),
                    0,
                    KEY_READ | KEY_WRITE | KEY_WOW64_64KEY,
                    &mut root,
                )
            } != ERROR_SUCCESS
            {
                continue;
            }
            let root = Key(root);
            let mut name = [0u16; 64];
            // bounded: a CLSID key has a few thousand subkeys
            for i in 0..1_000_000u32 {
                let mut len = name.len() as u32;
                // SAFETY: an open key, a local buffer of `len` characters
                let r = unsafe {
                    RegEnumKeyExW(
                        root.0,
                        i,
                        name.as_mut_ptr(),
                        &mut len,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                    )
                };
                if r == ERROR_MORE_DATA {
                    continue; // longer than a class id
                }
                if r != ERROR_SUCCESS {
                    break;
                }
                let n = (len as usize).min(name.len() - 1);
                let mut sub: Vec<u16> = name[..n].to_vec();
                sub.extend("\\InprocServer32".encode_utf16());
                sub.push(0);
                let mut buf = [0u16; 520];
                let mut bytes = (buf.len() * 2) as u32;
                let mut ty = 0u32;
                // SAFETY: an open key, owned subkey path, a local buffer of `bytes` bytes
                let r = unsafe {
                    RegGetValueW(
                        root.0,
                        sub.as_ptr(),
                        core::ptr::null(),
                        RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                        &mut ty,
                        buf.as_mut_ptr().cast(),
                        &mut bytes,
                    )
                };
                if r != ERROR_SUCCESS {
                    continue;
                }
                let v = String::from_utf16_lossy(&buf[..(bytes as usize / 2).min(buf.len())]);
                let Some(front) = super::front_value(&v, module) else {
                    continue;
                };
                let w = wide(&front);
                // SAFETY: an open key, owned subkey path and data of the given size; the value
                // keeps its type (REG_SZ or REG_EXPAND_SZ)
                let r = unsafe {
                    RegSetKeyValueW(
                        root.0,
                        sub.as_ptr(),
                        core::ptr::null(),
                        ty,
                        w.as_ptr().cast(),
                        (w.len() * 2) as u32,
                    )
                };
                fixed += usize::from(r == ERROR_SUCCESS);
            }
        }
        fixed
    }

    /// `DllRegisterServer` of a front module: Wine's registration (`wine`, its copy's export;
    /// none: nothing to register), then its classes pointed back at the front. Returns Wine's
    /// HRESULT.
    ///
    /// # Safety
    /// `wine` is Wine's `DllRegisterServer` (no arguments, an HRESULT).
    pub unsafe fn register_server(module: &str, wine: Option<usize>) -> i32 {
        let hr = match wine {
            // SAFETY: the caller's contract
            Some(p) => unsafe {
                core::mem::transmute::<usize, unsafe extern "system" fn() -> i32>(p)()
            },
            None => 0,
        };
        // also after a failed registration: what it wrote before failing names Wine's copy too
        fix_wine_servers(module);
        hr
    }
}

#[cfg(test)]
mod tests {
    use super::front_value;

    #[test]
    fn wine_copies_point_back_at_the_front() {
        for (v, m, want) in [
            (
                "C:\\windows\\system32\\dsound_wine.dll",
                "dsound",
                "C:\\windows\\system32\\dsound.dll",
            ),
            (
                "C:\\WINDOWS\\SysWOW64\\DSound_Wine.DLL",
                "dsound",
                "C:\\WINDOWS\\SysWOW64\\DSound.DLL",
            ),
            (
                "\"c:\\windows\\system32\\windowscodecs_wine.dll\"",
                "windowscodecs",
                "\"c:\\windows\\system32\\windowscodecs.dll\"",
            ),
            ("uianimation_wine.dll", "uianimation", "uianimation.dll"),
            (
                "\"uianimation_wine.dll\"",
                "uianimation",
                "\"uianimation.dll\"",
            ),
            (
                "C:\\windows\\system32\\dsound_wine.dll\0",
                "dsound",
                "C:\\windows\\system32\\dsound.dll",
            ),
            // system.reg's escaped text
            (
                "C:\\\\windows\\\\syswow64\\\\dsound_wine.dll",
                "dsound",
                "C:\\\\windows\\\\syswow64\\\\dsound.dll",
            ),
            (
                "C:/windows/system32/dsound_wine.dll",
                "dsound",
                "C:/windows/system32/dsound.dll",
            ),
        ] {
            assert_eq!(front_value(v, m).as_deref(), Some(want), "{v}");
        }
    }

    #[test]
    fn other_values_stay() {
        for (v, m) in [
            ("C:\\windows\\system32\\dsound.dll", "dsound"),
            (
                "C:\\windows\\system32\\windowscodecsext.dll",
                "windowscodecs",
            ),
            (
                "C:\\windows\\system32\\xwindowscodecs_wine.dll",
                "windowscodecs",
            ),
            (
                "C:\\windows\\system32\\windowscodecs_wine.dll.bak",
                "windowscodecs",
            ),
            ("C:\\windows\\system32\\dsound_wine.dll", "windowscodecs"),
            ("C:\\windows\\system32\\quartz.dll", "dsound"),
            ("C:\\windows\\system32\\dsound_wine.dll", ""),
            ("", "dsound"),
            ("\"", "dsound"),
            ("C:\\é\\dsoundé_wine.dll", "dsound"),
        ] {
            assert_eq!(front_value(v, m), None, "{v}");
        }
    }
}
