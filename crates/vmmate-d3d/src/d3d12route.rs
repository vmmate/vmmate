//! Whether a process runs VMMate's Direct3D 12 (the d3d12.dll forwarder's `ours()`), decided
//! once per process from `VMMATE_D3D12` and, for a store launcher's children, from the
//! process's own `AppDefaults` load order (docs/designs/no-bottles.md §3.6).
//!
//! The controller sets `VMMATE_D3D12=vmmate` on a direct launch with `d3d12: vmmate`. A
//! launcher's games inherit the launcher's environment instead, so a launcher launch under
//! `VMMATE_STEAM_CHILD_D3D12=1` sets `VMMATE_D3D12=appdefaults`: each child then asks
//! `HKCU\Software\Wine\AppDefaults\<its exe>\DllOverrides\d3d12`, which the controller
//! writes native-first exactly for the games whose DXGI it also made ours (vmmate's DXGI
//! only next to vmmate's d3d12). Every other process passes the exports to Wine's d3d12.

/// The value of `VMMATE_D3D12` that defers the choice to the process's AppDefaults.
pub const APPDEFAULTS: &str = "appdefaults";

/// Whether the process runs ours, given `VMMATE_D3D12` (`env`) and a reader of its own
/// AppDefaults d3d12 load order (called only for [`APPDEFAULTS`]). An explicit
/// `vmmate` or any other value wins over the registry.
pub fn ours_for(env: Option<&str>, appdefaults_d3d12: impl FnOnce() -> Option<String>) -> bool {
    match env {
        Some("vmmate") => true,
        Some(APPDEFAULTS) => appdefaults_d3d12().is_some_and(|v| native_first(&v)),
        _ => false,
    }
}

/// Whether a Wine load order (`n,b`, `native,builtin`, `n`) tries native first: Wine reads
/// each comma-separated entry by its first letter (loadorder.c `parse_load_order`).
pub fn native_first(order: &str) -> bool {
    order
        .split(',')
        .next()
        .and_then(|e| e.trim_start().chars().next())
        .is_some_and(|c| c.eq_ignore_ascii_case(&'n'))
}

/// The `AppDefaults` key name of the program at `path` (its file name, as Wine's loader
/// keys it), or None without one.
pub fn app_key(path: &str) -> Option<&str> {
    path.rsplit(['\\', '/']).next().filter(|n| !n.is_empty())
}

/// This process's `AppDefaults\<exe>\DllOverrides\d3d12` value (HKCU, through ntdll).
#[cfg(windows)]
pub fn own_appdefaults_d3d12() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let name = app_key(exe.to_str()?)?;
    crate::gpuident::user_string(
        &format!(r"Software\Wine\AppDefaults\{name}\DllOverrides"),
        "d3d12",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_vmmate_wins_and_others_never_read_the_registry() {
        let never = || -> Option<String> { panic!("registry read") };
        assert!(ours_for(Some("vmmate"), never));
        assert!(!ours_for(Some("wine"), never));
        assert!(!ours_for(None, never));
        assert!(!ours_for(Some(""), never));
        assert!(!ours_for(Some("other"), never));
    }

    #[test]
    fn appdefaults_reads_the_exe_choice() {
        let v = |s: &'static str| move || Some(s.to_string());
        assert!(ours_for(Some(APPDEFAULTS), v("n,b")));
        assert!(ours_for(Some(APPDEFAULTS), v("native,builtin")));
        assert!(ours_for(Some(APPDEFAULTS), v(" N")));
        assert!(!ours_for(Some(APPDEFAULTS), v("b,n")));
        assert!(!ours_for(Some(APPDEFAULTS), v("builtin")));
        assert!(!ours_for(Some(APPDEFAULTS), v("")));
        assert!(!ours_for(Some(APPDEFAULTS), v("disabled")));
        assert!(!ours_for(Some(APPDEFAULTS), || None));
    }

    #[test]
    fn app_key_is_the_file_name() {
        assert_eq!(
            app_key(r"C:\Steam\steamapps\common\G\Game.exe"),
            Some("Game.exe")
        );
        assert_eq!(app_key("Z:/x/game.exe"), Some("game.exe"));
        assert_eq!(app_key("game.exe"), Some("game.exe"));
        assert_eq!(app_key(r"C:\dir\"), None);
    }
}
