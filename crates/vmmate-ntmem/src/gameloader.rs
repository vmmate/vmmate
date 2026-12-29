// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Game Mode's loader bundle (docs/designs/gm1-game-mode.md): with `game_bundle` in
//! `VMMATE_NT_ON`, every process this one starts runs the loader through `<unix dir>/wine-game`,
//! a symlink into `wine-game.app`, whose Info.plist carries the games category. The C glue in
//! ntdll's `init_paths` replaces `wineloader` with the path this module writes; spares (patch
//! 0045) are started from the same path. There is no fallback to the bundle's real path: exec'd by
//! it, CoreFoundation's main bundle would be wine-game.app again (the Metal-cache and TCC identity
//! patch 0161 removed), and both packagers always create the symlink.

use core::ffi::CStr;

/// The name in `VMMATE_NT_ON` (the controller's `apply_gamemode` adds it).
pub const SWITCH: &[u8] = b"game_bundle";

/// The game loader's path, relative to the unix directory (ntdll.so's own): `wine-game`, a symlink
/// into the bundle as `wine` is into wine.app (CoreFoundation's main bundle stays the unbundled
/// loader, patch 0161, while the kernel and LaunchServices see the bundle's file).
pub const REL: &[u8] = b"/wine-game";

/// The stage-2 game loader (K7e's `wine-low.app` loader in `wine-low-game.app`, games category),
/// relative to the unix directory: the loader of a process that has both [`SWITCH`] and
/// [`LOW_IMAGE`] in its list. The game loader ([`REL`]) is a stage-1 loader whose path is not
/// `wine.app`, so it never enters stage 2 (patch 0024): such a process starts on stage 2
/// directly, or, when the engine has no stage-2 game loader, on the plain loader (stage 2 wins:
/// correctness over Game Mode).
pub const REL_LOW: &[u8] = b"/wine-low-game";

/// K7e's stage-2 switch (vmmate-nt layout.rs).
pub const LOW_IMAGE: &[u8] = b"low_image";

/// Whether `list` (`VMMATE_NT_ON`: names separated by commas or spaces) names [`SWITCH`].
#[must_use]
pub fn listed(list: &[u8]) -> bool {
    names(list, SWITCH)
}

/// Whether `list` names `word`.
fn names(list: &[u8], word: &[u8]) -> bool {
    list.split(|&b| b == b',' || b == b' ').any(|w| w == word)
}

/// The loader path (relative to the unix directory) for a process whose `VMMATE_NT_ON` is
/// `list`: None without [`SWITCH`], [`REL_LOW`] with [`LOW_IMAGE`] too, else [`REL`].
#[must_use]
pub fn rel_for(list: &[u8]) -> Option<&'static [u8]> {
    if !listed(list) {
        return None;
    }
    Some(if names(list, LOW_IMAGE) { REL_LOW } else { REL })
}

/// `dir` + `rel` and a NUL into `out`; the path's length, or `None` when it does not fit or `dir`
/// is empty or not absolute.
#[must_use]
pub fn path_into(dir: &[u8], rel: &[u8], out: &mut [u8]) -> Option<usize> {
    if dir.first() != Some(&b'/') {
        return None;
    }
    let dir = dir.strip_suffix(b"/").unwrap_or(dir);
    let len = dir.len().checked_add(rel.len())?;
    if len >= out.len() {
        return None;
    }
    out[..dir.len()].copy_from_slice(dir);
    out[dir.len()..len].copy_from_slice(rel);
    out[len] = 0;
    Some(len)
}

/// The game bundle's loader for a process whose ntdll.so is in `dir` and whose `VMMATE_NT_ON` is
/// `nt_on` (null: unset), written NUL-terminated into `out` (`size` bytes): 1 when the switch is
/// on and [`REL`] is executable (a dangling symlink is not), else 0 (`out` unspecified).
///
/// # Safety
/// `dir` and `nt_on` are null or NUL-terminated; `out` holds `size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_game_loader(
    dir: *const libc::c_char,
    nt_on: *const libc::c_char,
    out: *mut libc::c_char,
    size: u32,
) -> i32 {
    if dir.is_null() || nt_on.is_null() || out.is_null() || size == 0 {
        return 0;
    }
    // SAFETY: caller contract (NUL-terminated strings).
    let (dir, on) = unsafe { (CStr::from_ptr(dir), CStr::from_ptr(nt_on)) };
    let Some(rel) = rel_for(on.to_bytes()) else {
        return 0;
    };
    // SAFETY: caller contract (`out` holds `size` bytes); the slice ends before the access.
    let fits = path_into(dir.to_bytes(), rel, unsafe {
        core::slice::from_raw_parts_mut(out.cast::<u8>(), size as usize)
    })
    .is_some();
    // SAFETY: `out` holds a NUL-terminated path when it fits.
    i32::from(fits && unsafe { libc::access(out, libc::X_OK) } == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn the_switch_is_one_word_of_the_list() {
        assert!(listed(b"game_bundle"));
        assert!(listed(b"low_image,game_bundle"));
        assert!(listed(b"io_done game_bundle pecores"));
        assert!(!listed(b""));
        assert!(!listed(b"game_bundles"));
        assert!(!listed(b"game_bundle_off,low_image"));
        assert!(!listed(b"xgame_bundle"));
    }

    #[test]
    fn low_image_processes_take_the_stage_2_game_loader() {
        assert_eq!(rel_for(b"game_bundle"), Some(REL));
        assert_eq!(rel_for(b"io_done game_bundle"), Some(REL));
        assert_eq!(rel_for(b"low_image,game_bundle"), Some(REL_LOW));
        assert_eq!(rel_for(b"game_bundle low_image"), Some(REL_LOW));
        assert_eq!(rel_for(b"low_image_x,game_bundle"), Some(REL));
        assert_eq!(rel_for(b"low_image"), None);
        assert_eq!(rel_for(b""), None);
        let mut out = [0u8; 64];
        let n = path_into(b"/e/aarch64-unix", REL_LOW, &mut out).unwrap();
        assert_eq!(&out[..n], b"/e/aarch64-unix/wine-low-game");
    }

    #[test]
    fn the_path_is_the_bundle_loader_beside_ntdll() {
        let mut out = [0u8; 128];
        let n = path_into(b"/e/lib/wine/aarch64-unix", REL, &mut out).unwrap();
        assert_eq!(&out[..=n], b"/e/lib/wine/aarch64-unix/wine-game\0");
        let n = path_into(b"/e/", REL, &mut out).unwrap();
        assert_eq!(&out[..n], b"/e/wine-game");
        assert_eq!(path_into(b"", REL, &mut out), None);
        assert_eq!(path_into(b"rel/dir", REL, &mut out), None);
        // exactly full (no room for the NUL), and one byte more
        let mut tight = [0u8; 8 + 10];
        assert_eq!(REL.len(), 10);
        assert_eq!(path_into(b"/1234567", REL, &mut tight), None);
        assert!(path_into(b"/123456", REL, &mut tight).is_some());
    }

    fn call(dir: &str, on: Option<&str>, size: u32) -> (i32, String) {
        let d = CString::new(dir).unwrap();
        let o = on.map(|s| CString::new(s).unwrap());
        let mut out = vec![0u8; size.max(1) as usize];
        // SAFETY: valid strings and a buffer of `size` bytes.
        let r = unsafe {
            vmm_game_loader(
                d.as_ptr(),
                o.as_ref().map_or(core::ptr::null(), |o| o.as_ptr()),
                out.as_mut_ptr().cast(),
                size,
            )
        };
        let s = CStr::from_bytes_until_nul(&out)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_default();
        (r, s)
    }

    #[test]
    fn an_executable_bundle_loader_with_the_switch_is_taken() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ntmem-gameloader-{}", std::process::id()));
        let macos = root.join("wine-game.app/Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        let exe = macos.join("wine");
        std::fs::write(&exe, b"").unwrap();
        let dir = root.to_str().unwrap();
        // not executable yet
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(call(dir, Some("game_bundle"), 4096).0, 0);
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // the bundle without its symlink is not taken by its real path
        assert_eq!(call(dir, Some("low_image,game_bundle"), 4096).0, 0);
        // a dangling symlink is not taken either
        std::os::unix::fs::symlink("nowhere", root.join("wine-game")).unwrap();
        assert_eq!(call(dir, Some("game_bundle"), 4096).0, 0);
        std::fs::remove_file(root.join("wine-game")).unwrap();
        std::os::unix::fs::symlink("wine-game.app/Contents/MacOS/wine", root.join("wine-game"))
            .unwrap();
        let link = root.join("wine-game");
        assert_eq!(
            call(dir, Some("game_bundle"), 4096),
            (1, link.to_str().unwrap().into())
        );
        // a stage-2 process never takes the stage-1 game loader: none without wine-low-game
        assert_eq!(call(dir, Some("low_image,game_bundle"), 4096).0, 0);
        let low = root.join("wine-low-game.app/Contents/MacOS");
        std::fs::create_dir_all(&low).unwrap();
        std::fs::write(low.join("wine"), b"").unwrap();
        std::fs::set_permissions(low.join("wine"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(
            "wine-low-game.app/Contents/MacOS/wine",
            root.join("wine-low-game"),
        )
        .unwrap();
        let low_link = root.join("wine-low-game");
        assert_eq!(
            call(dir, Some("low_image,game_bundle"), 4096),
            (1, low_link.to_str().unwrap().into())
        );
        assert_eq!(
            call(dir, Some("game_bundle"), 4096),
            (1, link.to_str().unwrap().into())
        );
        // no switch, no list, a buffer too small
        assert_eq!(call(dir, Some("low_image"), 4096).0, 0);
        assert_eq!(call(dir, None, 4096).0, 0);
        assert_eq!(call(dir, Some("game_bundle"), 8).0, 0);
        assert_eq!(call(dir, Some("game_bundle"), 0).0, 0);
        // a bundle that is not there
        assert_eq!(call("/nonexistent-gm1", Some("game_bundle"), 4096).0, 0);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
