//! VMMate's menu-bar app (product design item 3 "Packaging", UI design spec 1A-7B, tasks
//! T20-T26). A native AppKit `NSStatusItem` plus one small task window, in Rust through
//! objc2: no Electron, no webview. Budget: ~0 % CPU idle; memory (`footprint`, not RSS)
//! 10 MB until a window has been opened and 40 MB after normal use. Measured on
//! macOS 27.4 (2026-12-24, release build): 23 MB after one window, 35 MB from 30 to 100 rounds of
//! opening and closing every window, with about 10 KB per round still kept by AppKit. The old
//! interface's release build kept 17 MB after a use; the rest is AppKit's own state for the
//! toolbar, Settings and About. Those numbers are from builds that started themselves a second
//! time to set malloc's space-efficient mode; an app opened by LaunchServices lost its menu bar
//! icon that way (macOS 27.4), so the app runs with the default allocator and keeps more.
//!
//! Layout: everything that decides what the user sees is plain Rust and unit-tested without
//! AppKit: the state machine (`model`), what each state shows (`view`), the copy (`copy`),
//! remembered settings (`prefs`), data removal and pruning (`data`). The controller is reached
//! only through the `backend::Backend` trait: `cli` shells out to the bundled `vmmate` binary,
//! `fake` scripts every outcome for tests and `--dev`. `app` (macOS only) is the thin AppKit
//! layer that renders `view` and carries out the model's effects.

pub mod agentask;
pub mod apps;
pub mod backend;
pub mod cli;
pub mod copy;
pub mod data;
pub mod drive;
pub mod fake;
pub mod fixtures;
pub mod model;
pub mod open_with;
pub mod prefs;
pub mod report;
pub mod view;

#[cfg(target_os = "macos")]
pub mod app;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_apps;
#[cfg(test)]
mod tests_licence;
#[cfg(test)]
mod tests_store;
#[cfg(test)]
mod tests_updates;
