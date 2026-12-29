//! Code shared by vmmate-helper.exe and vmmate-capture.dll (included via #[path]).

use std::fmt::Write as _;

/// Append `s` as a JSON string literal.
pub fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn GetMenuItemCount(m: isize) -> i32;
    fn GetMenuItemID(m: isize, pos: i32) -> u32;
    fn GetSubMenu(m: isize, pos: i32) -> isize;
    fn GetMenuStringW(m: isize, item: u32, buf: *mut u16, n: i32, flags: u32) -> i32;
    fn GetMenuState(m: isize, item: u32, flags: u32) -> u32;
}
#[cfg(windows)]
const MF_BYPOSITION: u32 = 0x0400;

/// `"separator":true` / `"disabled":true` / `"checked":true` for a menu item's
/// GetMenuState flags (only the ones that are set).
pub fn menu_flags_json(out: &mut String, state: u32) {
    if state == u32::MAX {
        return; // no such item
    }
    if state & 0x0800 != 0 {
        out.push_str(",\"separator\":true"); // MF_SEPARATOR
    }
    if state & 0x0003 != 0 {
        out.push_str(",\"disabled\":true"); // MF_GRAYED | MF_DISABLED
    }
    if state & 0x0008 != 0 {
        out.push_str(",\"checked\":true"); // MF_CHECKED
    }
}

/// Append a menu as a JSON tree of `{label, id}` / `{label, items}`, with item flags.
#[cfg(windows)]
pub fn menu_json(out: &mut String, m: isize, depth: u32) {
    // SAFETY: plain menu queries.
    let n = unsafe { GetMenuItemCount(m) };
    out.push('[');
    for pos in 0..n.max(0) {
        if pos > 0 {
            out.push(',');
        }
        let mut buf = [0u16; 256];
        // SAFETY: buf writable for its length.
        let len = unsafe {
            GetMenuStringW(
                m,
                pos as u32,
                buf.as_mut_ptr(),
                buf.len() as i32,
                MF_BYPOSITION,
            )
        };
        let label = String::from_utf16_lossy(&buf[..len.max(0) as usize]);
        // SAFETY: plain menu queries.
        let (id, sub, state) = unsafe {
            (
                GetMenuItemID(m, pos),
                GetSubMenu(m, pos),
                GetMenuState(m, pos as u32, MF_BYPOSITION),
            )
        };
        out.push_str("{\"label\":");
        json_str(out, &label);
        // For a submenu the high byte holds its item count, not flags.
        menu_flags_json(out, if sub != 0 { state & 0xFF } else { state });
        if sub != 0 && depth < 8 {
            out.push_str(",\"items\":");
            menu_json(out, sub, depth + 1);
        } else {
            let _ = write!(out, ",\"id\":{id}");
        }
        out.push('}');
    }
    out.push(']');
}

/// Registered message of an input sync request (`sync: true` on input tools): the helper
/// posts it as a *thread* message (wparam = request id) behind the input, so it survives
/// the window it was typed into closing; capture.dll's hook sees it when the thread
/// retrieves it, i.e. after every earlier message was dispatched, from whichever message
/// loop is running (the app's, or a modal dialog's or menu's).
pub const SYNC_MESSAGE: &str = "vmmate_sync_v1";

/// Named event the helper waits on and capture.dll sets for request `request`.
pub fn sync_event_name(request: usize) -> String {
    format!("vmmate_sync_{request}")
}

/// Most rounds a sync marker goes through the queue before it reports idle anyway (an app
/// that keeps posting to itself is never idle).
#[allow(
    dead_code,
    reason = "used by the hook side (capture.dll), not by the helper"
)]
pub const SYNC_MAX_ROUNDS: usize = 16;

/// Queue contents that mean "not done yet": input, posted and sent messages
/// (QS_KEY | QS_MOUSEBUTTON | QS_POSTMESSAGE | QS_SENDMESSAGE). Paint and timers do not
/// count: a window repaints or ticks on its own schedule.
#[allow(
    dead_code,
    reason = "used by the hook side (capture.dll), not by the helper"
)]
pub const SYNC_BUSY_QS: u32 = 0x0001 | 0x0004 | 0x0008 | 0x0040;

/// What the hook does with a retrieved marker in round `round` (its lparam), given
/// `GetQueueStatus(SYNC_BUSY_QS)`: post it again behind what is still queued (messages the
/// input caused, e.g. the WM_CHAR TranslateMessage posts for the last key), or signal.
#[derive(Debug, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "used by the hook side (capture.dll), not by the helper"
)]
pub enum SyncStep {
    Repost(usize),
    Signal,
}

#[allow(
    dead_code,
    reason = "used by the hook side (capture.dll), not by the helper"
)]
pub fn sync_step(round: usize, queue_status: u32) -> SyncStep {
    if (queue_status >> 16) & SYNC_BUSY_QS != 0 && round + 1 < SYNC_MAX_ROUNDS {
        SyncStep::Repost(round + 1)
    } else {
        SyncStep::Signal
    }
}
