//! Windows that are hidden although their frame still says shown.
//!
//! winemagic marks a frame hidden when it places the window's own surface; a window that is
//! hidden while another holder keeps that surface (a cached device context: Qt's menus, a main
//! window closed to the tray) gets a dummy surface first, so its frame keeps saying shown. Its
//! style is written in the same call, without WS_VISIBLE: that is what this module goes by.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use vmmate_display::{FrameInfo, winmeta::WinInfo};

const WS_VISIBLE: u32 = 0x1000_0000;
/// How long a window's style must lack WS_VISIBLE before the window counts as hidden: programs
/// replace a style and add the bit back a moment later (a game going borderless), and the Mac
/// window must not go and come back for that.
pub const SETTLE: Duration = Duration::from_millis(200);
/// The same for a window that draws meanwhile, or into an in-process layer: it may well be such
/// a program.
pub const SETTLE_DRAWING: Duration = Duration::from_millis(500);

/// A window whose style lacks WS_VISIBLE.
#[derive(Debug)]
struct Unseen {
    /// Since when the style has lacked it.
    since: Instant,
    /// The picture's publish counter at that time.
    seq: Option<u64>,
    settle: Duration,
    hidden: bool,
}

/// The windows whose style lacks WS_VISIBLE.
#[derive(Debug, Default)]
pub struct Hidden {
    unseen: HashMap<u64, Unseen>,
}

impl Hidden {
    /// Whether the window of frame `f` (which says shown) is hidden by its style. Not without
    /// metadata ever read, with another process's, or with a style never reported (0). Only its
    /// style brings a hidden window back: a video closed to the tray goes on drawing (VLC).
    /// `seq` reads the frame's publish counter.
    pub fn is(
        &mut self,
        f: &FrameInfo,
        meta: Option<&WinInfo>,
        seq: impl FnOnce() -> Option<u64>,
        now: Instant,
    ) -> bool {
        let Some(m) = meta else {
            // being written just now: as at the last look
            return self.unseen.get(&f.hwnd).is_some_and(|w| w.hidden);
        };
        if m.style == 0 || m.style & WS_VISIBLE != 0 || (f.owner != 0 && m.pid != f.owner) {
            self.unseen.remove(&f.hwnd);
            return false;
        }
        let Some(w) = self.unseen.get_mut(&f.hwnd) else {
            self.unseen.insert(
                f.hwnd,
                Unseen {
                    since: now,
                    seq: seq(),
                    settle: SETTLE,
                    hidden: false,
                },
            );
            return false;
        };
        if !w.hidden {
            if f.offer.is_some() || seq() != w.seq {
                w.settle = SETTLE_DRAWING;
            }
            w.hidden = now.saturating_duration_since(w.since) >= w.settle;
        }
        w.hidden
    }

    /// Forget windows that have no frame any more.
    pub fn keep(&mut self, has_frame: impl Fn(u64) -> bool) {
        self.unseen.retain(|h, _| has_frame(*h));
    }

    /// Whether a window is about to count as hidden: look again after [`SETTLE`].
    pub fn settling(&self, now: Instant) -> bool {
        self.unseen
            .values()
            .any(|w| !w.hidden && now.saturating_duration_since(w.since) < w.settle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(style: u32) -> WinInfo {
        WinInfo {
            hwnd: 1,
            style,
            exstyle: 0,
            owner: 0,
            state: 0,
            activated: 0,
            pid: 1,
            title: String::new(),
            icon_size: (0, 0),
            icon_serial: 0,
        }
    }

    fn frame(owner: u32, offer: Option<u32>) -> FrameInfo {
        FrameInfo {
            hwnd: 1,
            width: 10,
            height: 10,
            window: [0, 0, 10, 10],
            visible: [0, 0, 10, 10],
            hidden: false,
            owner,
            offer,
        }
    }

    #[test]
    fn a_video_closed_to_the_tray_stays_hidden() {
        let t0 = Instant::now();
        for offer in [None, Some(7)] {
            let mut h = Hidden::default();
            let m = meta(0x8600_0000);
            for ms in (0..5000).step_by(10) {
                let is = h.is(
                    &frame(1, offer.filter(|_| ms < 3000)),
                    Some(&m),
                    || Some(ms / 30),
                    t0 + Duration::from_millis(ms),
                );
                assert_eq!(is, ms >= 500, "{offer:?} at {ms} ms");
            }
            let at = t0 + Duration::from_secs(5);
            assert!(!h.is(&frame(1, offer), Some(&meta(0x9600_0000)), || Some(170), at));
        }
    }

    #[test]
    fn another_process_had_this_handle() {
        let t0 = Instant::now();
        let mut h = Hidden::default();
        let m = meta(0x8600_0000);
        assert!(!h.is(&frame(2, None), Some(&m), || Some(4), t0));
        assert!(!h.is(&frame(2, None), Some(&m), || Some(4), t0 + SETTLE * 9));
    }

    #[test]
    fn metadata_being_written_changes_nothing() {
        let t0 = Instant::now();
        let mut h = Hidden::default();
        let f = frame(1, None);
        let m = meta(0x8600_0000);
        assert!(!h.is(&f, Some(&m), || Some(4), t0));
        assert!(!h.is(&f, None, || Some(4), t0 + SETTLE / 2));
        assert!(h.is(&f, Some(&m), || Some(4), t0 + SETTLE));
        assert!(h.is(&f, None, || Some(4), t0 + SETTLE * 2));
        assert!(h.is(&f, Some(&m), || Some(4), t0 + SETTLE * 3));
    }

    #[test]
    fn a_window_with_its_own_layer_gets_more_time() {
        let t0 = Instant::now();
        let mut h = Hidden::default();
        let f = frame(1, Some(7));
        let m = meta(0x8600_0000);
        assert!(!h.is(&f, Some(&m), || Some(4), t0));
        assert!(!h.is(&f, Some(&m), || Some(4), t0 + SETTLE));
        assert!(h.settling(t0 + SETTLE));
        assert!(h.is(&f, Some(&m), || Some(4), t0 + SETTLE_DRAWING));
        assert!(!h.is(
            &f,
            Some(&meta(0x9600_0000)),
            || Some(4),
            t0 + SETTLE_DRAWING
        ));
    }

    #[test]
    fn a_style_without_visible_hides_after_a_moment() {
        let t0 = Instant::now();
        let mut h = Hidden::default();
        // qBittorrent's main window: shown, then closed to the tray
        assert!(!h.is(&frame(1, None), Some(&meta(0x96cf_0000)), || Some(4), t0));
        assert!(!h.settling(t0));
        assert!(!h.is(&frame(1, None), Some(&meta(0x86cf_0000)), || Some(4), t0));
        assert!(h.settling(t0));
        assert!(h.is(
            &frame(1, None),
            Some(&meta(0x86cf_0000)),
            || Some(4),
            t0 + SETTLE
        ));
        assert!(!h.settling(t0 + SETTLE));
        assert!(h.is(
            &frame(1, None),
            Some(&meta(0x86cf_0000)),
            || Some(4),
            t0 + SETTLE * 9
        ));
        // shown again: at once
        assert!(!h.is(
            &frame(1, None),
            Some(&meta(0x96cf_0000)),
            || Some(4),
            t0 + SETTLE * 10
        ));
    }

    #[test]
    fn a_passing_style_change_hides_nothing() {
        let t0 = Instant::now();
        let mut h = Hidden::default();
        assert!(!h.is(&frame(1, None), Some(&meta(0x8000_0000)), || Some(4), t0));
        assert!(!h.is(
            &frame(1, None),
            Some(&meta(0x9000_0000)),
            || Some(4),
            t0 + SETTLE / 2
        ));
        assert!(!h.is(
            &frame(1, None),
            Some(&meta(0x8000_0000)),
            || Some(4),
            t0 + SETTLE * 2
        ));
    }

    #[test]
    fn unreported_styles_and_gone_windows() {
        let t0 = Instant::now();
        let mut h = Hidden::default();
        assert!(!h.is(&frame(1, None), None, || Some(4), t0 + SETTLE));
        assert!(!h.is(&frame(1, None), Some(&meta(0)), || Some(4), t0 + SETTLE));
        // a handle used again starts afresh
        assert!(!h.is(&frame(1, None), Some(&meta(0x8600_0000)), || Some(4), t0));
        h.keep(|_| false);
        assert!(!h.is(
            &frame(1, None),
            Some(&meta(0x8600_0000)),
            || Some(4),
            t0 + SETTLE * 2
        ));
    }
}
