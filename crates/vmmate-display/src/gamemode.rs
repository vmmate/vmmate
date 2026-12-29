//! Game Mode's entry points for winemac's glue (engine/patches/0273): winemac
//! dlopens this library from its own directory only with `VMMATE_GAMEMODE=1` and finds these with
//! dlsym. The decisions and the AppKit calls are vmmate-gamemode's; these only cross the C boundary.
//! All on the AppKit main thread (vmmate-gamemode ignores calls from any other).

use objc2::runtime::AnyObject;
use std::ffi::c_void;
use vmmate_gamemode::space::Report;

/// winemac recomputed window `win`'s fullscreen state: `covers` (its Windows-side frame covers a
/// screen), `shown` (visible, not minimized), `active` (the app is active), `captured` (winemac
/// captured the displays); booleans as 0/1.
///
/// # Safety
/// `win` is null or a live NSWindow; main thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gm_report(
    win: *mut c_void,
    covers: i32,
    shown: i32,
    active: i32,
    captured: i32,
) {
    let r = Report {
        covers: covers != 0,
        shown: shown != 0,
        active: active != 0,
        captured: captured != 0,
    };
    // SAFETY: forwarded caller contract.
    unsafe { vmmate_gamemode::mac::report(win.cast::<AnyObject>(), r) }
}

/// AppKit's answer about `win`: 1 entered a Space, 2 left it, 3 failed to enter, 4 closing.
///
/// # Safety
/// `win` is null or the address of an NSWindow (only compared, never messaged).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gm_event(win: *mut c_void, code: i32) {
    vmmate_gamemode::mac::event(win.cast::<AnyObject>(), code);
}

/// 1 while the policy holds `win` in a Space (winemac keeps it a fullscreen-primary window and
/// leaves its collection behaviour alone), else 0.
///
/// # Safety
/// `win` is null or the address of an NSWindow (only compared, never messaged).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gm_holds(win: *mut c_void) -> i32 {
    i32::from(vmmate_gamemode::mac::holds(win.cast::<AnyObject>()))
}
