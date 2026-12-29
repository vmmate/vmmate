//! D3D11 deferred-context use, counted whatever `VMMATE_D3D11_DEFERRED_PAR` says: the
//! switch was measured on Spaceship, which never makes a deferred context (Unity without graphics
//! jobs), and nothing in a run said so. Every run now logs the first deferred context and the first
//! ExecuteCommandList, with what THREADING.DriverCommandLists answered, so any panel shows which
//! titles record command lists.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

static CONTEXTS: AtomicU64 = AtomicU64::new(0);
static EXECUTES: AtomicU64 = AtomicU64::new(0);
/// THREADING.DriverCommandLists as last answered: 0 never asked, 1 FALSE, 2 TRUE.
static ASKED: AtomicU8 = AtomicU8::new(0);

/// THREADING.DriverCommandLists: the caps contract's answer (`VMMATE_D3D11_CAPS=next`), or TRUE
/// while deferred contexts record on the calling thread (`deferred_par`, the switch on). Engines
/// that record their lists on worker threads only when the driver records command lists itself
/// (Wine and DXVK answer TRUE) otherwise keep every call on the render thread, and the switch has
/// nothing to move.
pub fn command_lists(caps: bool, deferred_par: bool) -> bool {
    caps || deferred_par
}

/// THREADING.DriverCommandLists was answered `v`.
pub fn answered(v: bool) {
    ASKED.store(1 + u8::from(v), Ordering::Relaxed);
}

/// A deferred context was made (switch mode `mode`): the line to log for the process's first.
pub fn context_made(mode: u8) -> Option<String> {
    first(&CONTEXTS).then(|| {
        line(
            "made its first deferred context",
            1,
            ASKED.load(Ordering::Relaxed),
            mode,
        )
    })
}

/// ExecuteCommandList ran on the immediate context: the line to log for the process's first.
pub fn executed(mode: u8) -> Option<String> {
    first(&EXECUTES).then(|| {
        line(
            "executes command lists",
            CONTEXTS.load(Ordering::Relaxed),
            ASKED.load(Ordering::Relaxed),
            mode,
        )
    })
}

/// Counts one event in `c`: whether it was the first.
fn first(c: &AtomicU64) -> bool {
    c.fetch_add(1, Ordering::Relaxed) == 0
}

fn line(what: &str, contexts: u64, asked: u8, mode: u8) -> String {
    let asked = match asked {
        0 => "never asked",
        1 => "answered FALSE",
        _ => "answered TRUE",
    };
    format!(
        "d3d11 deferred: the app {what} ({contexts} deferred contexts so far; THREADING.DriverCommandLists {asked}; VMMATE_D3D11_DEFERRED_PAR={mode})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_answers_driver_command_lists() {
        assert!(!command_lists(false, false));
        assert!(command_lists(false, true));
        assert!(command_lists(true, false));
        assert!(command_lists(true, true));
    }

    #[test]
    fn first_use_is_logged_once_with_the_answer() {
        assert_eq!(
            line("executes command lists", 3, 0, 0),
            "d3d11 deferred: the app executes command lists (3 deferred contexts so far; THREADING.DriverCommandLists never asked; VMMATE_D3D11_DEFERRED_PAR=0)"
        );
        assert!(line("x", 1, 1, 2).contains("answered FALSE; VMMATE_D3D11_DEFERRED_PAR=2"));
        assert!(line("x", 1, 2, 1).contains("answered TRUE"));
        // the process-wide counters are left alone: the Windows harness runs every com test in
        // this process before this one
        let c = AtomicU64::new(0);
        assert!(first(&c));
        assert!(!first(&c));
        assert!(!first(&c));
    }
}
