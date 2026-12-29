// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Which InprocServer32 values our DllRegisterServer points back at the front DLL (wic-heif2).

use vmmate_wic::is_wine_server;

#[test]
fn wine_server_paths() {
    for v in [
        "C:\\windows\\system32\\windowscodecs_wine.dll",
        "C:\\WINDOWS\\SysWOW64\\WindowsCodecs_Wine.DLL",
        "\"c:\\windows\\system32\\windowscodecs_wine.dll\"",
        "windowscodecs_wine.dll",
    ] {
        assert!(is_wine_server(v), "{v}");
    }
    for v in [
        "C:\\windows\\system32\\windowscodecs.dll",
        "C:\\windows\\system32\\windowscodecsext.dll",
        "C:\\windows\\system32\\xwindowscodecs_wine.dll",
        "C:\\windows\\system32\\windowscodecs_wine.dll.bak",
        "",
    ] {
        assert!(!is_wine_server(v), "{v}");
    }
}
