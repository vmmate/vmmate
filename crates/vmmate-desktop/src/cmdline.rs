// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/win32u/winstation.c
//   Copyright 2002 Alexandre Julliard
//! What an `explorer.exe` command line asks for.
//!
//! win32u starts `"C:\windows\system32\explorer.exe" /desktop` (exactly that) whenever a
//! process first needs the desktop window of a desktop that has none
//! (`dlls/win32u/winstation.c`, `get_desktop_window`), with the process's desktop set to
//! that desktop. That is the only form served here. Everything else explorer.exe does
//! (folder windows, `/desktop=name,WxH` virtual desktops, `/desktop` with a command to
//! run) is handed to Wine's own explorer.
//!
//! One more form is ours: `explorer.exe /shellwindows -Embedding`, the ShellWindows local
//! server the controller registers (`HKCR\CLSID\{9BA05972-...}\LocalServer32`) so that
//! RpcSs starts it when an app first asks for `CLSID_ShellWindows` (COM appends
//! `-Embedding`), instead of every desktop registering the class at its start (app-v7).

/// What to do for one command line.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Serve the desktop this process was started on.
    Desktop,
    /// Serve `CLSID_ShellWindows` (started by COM on demand).
    ShellWindows,
    /// Run Wine's explorer with the same command line.
    Delegate,
}

/// The arguments after the program name (Windows command-line rules for argv[0]: a quoted
/// program name ends at the closing quote, an unquoted one at the first blank).
pub fn args(cmdline: &str) -> &str {
    let s = cmdline.trim_start_matches([' ', '\t']);
    let rest = if let Some(q) = s.strip_prefix('"') {
        match q.find('"') {
            Some(i) => &q[i + 1..],
            None => "",
        }
    } else {
        match s.find([' ', '\t']) {
            Some(i) => &s[i..],
            None => "",
        }
    };
    rest.trim_matches([' ', '\t'])
}

pub fn parse(cmdline: &str) -> Action {
    let a = args(cmdline);
    if a.eq_ignore_ascii_case("/desktop") {
        Action::Desktop
    } else if a
        .split([' ', '\t'])
        .next()
        .is_some_and(|t| t.eq_ignore_ascii_case("/shellwindows"))
    {
        Action::ShellWindows
    } else {
        Action::Delegate
    }
}

/// The display driver a desktop is served with.
#[derive(Debug, PartialEq, Eq)]
pub enum Display {
    /// `winemagic.drv`, VMMate's headless driver (`VMMATE_DISPLAY=magic`).
    Magic,
    /// Wine's null driver (`VMMATE_DISPLAY=null`).
    Null,
    /// Anything else (winemac's real macOS windows, `display: "desktop"` runs): its
    /// clipboard bridge, status-bar tray icons and display changes live in Wine's
    /// explorer, so that desktop goes to Wine's explorer.
    Other,
}

/// The driver Wine's explorer would load first: `VMMATE_DISPLAY` (engine patch 0004),
/// else `HKCU\Software\Wine\Drivers` `Graphics`, else Wine's default list ("mac,x11").
pub fn display(env: Option<&str>, registry: Option<&str>) -> Display {
    let list = env
        .filter(|s| !s.is_empty())
        .or(registry.filter(|s| !s.is_empty()))
        .unwrap_or("mac,x11");
    match list.split(',').next().unwrap_or("").trim() {
        "magic" => Display::Magic,
        "null" => Display::Null,
        _ => Display::Other,
    }
}

/// `WINEDLLOVERRIDES` for the delegated child: Wine's builtin explorer, whatever the
/// environment's own overrides say (they keep applying to everything else). Last entry
/// wins in ntdll (`add_load_order` replaces), so ours goes last.
pub fn builtin_override(existing: Option<&str>) -> String {
    match existing.map(str::trim).filter(|s| !s.is_empty()) {
        Some(e) => format!("{e};explorer.exe=b"),
        None => "explorer.exe=b".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_win32us_form_is_served() {
        assert_eq!(
            parse("\"C:\\windows\\system32\\explorer.exe\" /desktop"),
            Action::Desktop
        );
        assert_eq!(parse("explorer.exe /DESKTOP  "), Action::Desktop);
        assert_eq!(
            parse("C:\\windows\\system32\\explorer.exe /shellwindows -Embedding"),
            Action::ShellWindows
        );
        assert_eq!(parse("explorer.exe /ShellWindows"), Action::ShellWindows);
        assert_eq!(
            parse("explorer.exe -Embedding /shellwindows"),
            Action::Delegate
        );
        assert_eq!(parse("explorer.exe /shellwindowsx"), Action::Delegate);
        assert_eq!(
            parse("C:\\windows\\explorer.exe\t/desktop"),
            Action::Desktop
        );
        for other in [
            "explorer.exe",
            "explorer.exe /desktop=shell,800x600",
            "explorer.exe /desktop notepad.exe",
            "explorer.exe /n,/e,C:\\",
            "\"C:\\windows\\explorer.exe /desktop",
            "",
            "\"explorer.exe\"/desktopx",
        ] {
            assert_eq!(parse(other), Action::Delegate, "{other:?}");
        }
        assert_eq!(args("\"a b.exe\" x y"), "x y");
        assert_eq!(args("  a.exe"), "");
    }

    #[test]
    fn display_follows_explorers_choice() {
        assert_eq!(display(Some("magic"), Some("mac")), Display::Magic);
        assert_eq!(display(Some("null"), None), Display::Null);
        assert_eq!(display(None, Some("magic,mac")), Display::Magic);
        assert_eq!(display(Some(""), Some("null")), Display::Null);
        assert_eq!(display(None, None), Display::Other);
        assert_eq!(display(Some("mac"), None), Display::Other);
        assert_eq!(display(Some("x11,magic"), None), Display::Other);
    }

    #[test]
    fn override_appends_explorer_builtin() {
        assert_eq!(builtin_override(None), "explorer.exe=b");
        assert_eq!(builtin_override(Some(" ")), "explorer.exe=b");
        assert_eq!(builtin_override(Some("d3d11=n")), "d3d11=n;explorer.exe=b");
    }
}
