//! vmmate's file panel helper (docs/designs/file-dialogs.md). The environment's
//! broker starts it for one dialog, with a socketpair as descriptor 3, and sends what to show. It
//! runs the system's Open or Save panel, opens what the person picked in its own process (the
//! panel's right to that file belongs to this process: no privacy prompt, no other file), and
//! sends each descriptor back (`SCM_RIGHTS`). It reads no file by path except the pick, makes a
//! Save target only after the broker accepted its path, and removes that target again only while
//! it is still the empty file it made. It exits when the socket closes.

#[cfg(target_os = "macos")]
mod app;

fn main() {
    #[cfg(target_os = "macos")]
    std::process::exit(app::run());
    #[cfg(not(target_os = "macos"))]
    std::process::exit(2);
}
