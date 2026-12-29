//! Windows notification-area icons presented as macOS menu bar status items (`NSStatusItem`).
//!
//! In a presented environment (`VMMATE_PRESENTED=1`, unless `VMMATE_DESKTOP_TRAY=0`),
//! `vmmate-desktop` keeps one small top-level `Shell_TrayWnd` item window per tray icon with
//! title [`ITEM_TITLE`] followed by the tooltip and its icon set via `WM_SETICON`. This module
//! intercepts those frames before they become Mac windows, renders each as an `NSStatusItem`
//! in the Mac menu bar, anchors the underlying Windows item window right under the status bar
//! button so popup menus open there, and translates clicks and Dock reopens into `inputwire`
//! records.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::path::Path;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::{MainThreadMarker, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSCellImagePosition, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType,
    NSImage, NSImageScaling, NSScreen, NSStatusBar, NSStatusBarButton, NSStatusItem,
    NSVariableStatusItemLength,
};
use objc2_foundation::{NSPoint, NSSize, NSString};
use vmmate_display::winmeta::{self, WinInfo};

use crate::inputwire::Input;
use crate::map;

/// Title prefix marking per-icon tray windows. Must equal `vmmate-desktop`'s
/// `notify::ITEM_TITLE`.
pub const ITEM_TITLE: &str = "VMMate tray icon|";
/// Maximum number of tray status items shown in the Mac menu bar at once.
pub const MAX_ITEMS: usize = 8;

const WS_POPUP: u32 = 0x8000_0000;
/// Height of a tray item window in Windows pixels.
const ITEM_HEIGHT: i32 = 4;
/// Maximum height of a menu bar status item image in points.
const ICON_HEIGHT_PT: f64 = 18.0;
/// Maximum width of a menu bar status item image in points.
const ICON_MAX_WIDTH_PT: f64 = 24.0;
/// Maximum queued tray clicks kept at once.
const MAX_CLICKS: usize = 8;
/// Minimum time the app must be active before delivering a click (when also anchored).
const ACTIVE_SETTLE: Duration = Duration::from_millis(60);
/// Fallback deadline after which a queued click goes out even if activation or placement lagged.
const CLICK_FALLBACK: Duration = Duration::from_millis(400);
/// Minimum interval between repeating the same `Input::Place` for an item window.
const PLACE_REPEAT: Duration = Duration::from_secs(1);
/// Delay after a Dock-reopen single click before escalating once to a double click.
const REOPEN_DOUBLE_DELAY: Duration = Duration::from_millis(700);
/// How long after a tray click the key window waits before it gets the Windows foreground back,
/// when the clicked program neither took it nor shows a menu.
const REFOCUS_DELAY: Duration = Duration::from_millis(600);

/// How long after a tray click a popup still counts as its menu (a slow program's first one).
const MENU_WAIT: Duration = Duration::from_secs(3);

// ---------------- pure rules ----------------

/// Whether `info` describes one of `vmmate-desktop`'s per-icon tray windows: its title begins
/// with [`ITEM_TITLE`], its style has `WS_POPUP` without the full `WS_CAPTION`, and its
/// extended style has both `WS_EX_NOACTIVATE` and `WS_EX_TOOLWINDOW`.
pub fn is_item(info: &WinInfo) -> bool {
    info.title.starts_with(ITEM_TITLE)
        && info.style & WS_POPUP != 0
        && info.style & map::WS_CAPTION != map::WS_CAPTION
        && info.exstyle & map::WS_EX_NOACTIVATE != 0
        && info.exstyle & map::WS_EX_TOOLWINDOW != 0
}

/// The tray item windows of one listing.
pub struct Seen {
    pub items: Vec<(vmmate_display::FrameInfo, WinInfo)>,
    /// Known items whose metadata was being written just then: they stay as they are.
    pub unread: Vec<u64>,
}

/// Remove every tray item window from `infos` and return up to [`MAX_ITEMS`] of them ordered by
/// window handle. Any surplus items beyond [`MAX_ITEMS`] are still removed from `infos` so they
/// never appear as Mac windows.
pub fn take(
    infos: &mut Vec<(vmmate_display::FrameInfo, Option<WinInfo>)>,
) -> Vec<(vmmate_display::FrameInfo, WinInfo)> {
    let mut items = Vec::new();
    let mut keep = Vec::with_capacity(infos.len());
    for (f, meta) in std::mem::take(infos) {
        match meta {
            Some(m) if is_item(&m) && (f.owner == 0 || m.pid == f.owner) => items.push((f, m)),
            other => keep.push((f, other)),
        }
    }
    *infos = keep;
    items.sort_by_key(|(f, _)| f.hwnd);
    items.truncate(MAX_ITEMS);
    items
}

/// Tooltip and accessibility text for a tray item: the tip after [`ITEM_TITLE`], with
/// `"\n<app_name>"` appended when the tip does not already contain `app_name`
/// (case-insensitively), or just `app_name` when the tip is empty.
pub fn tooltip(title: &str, app_name: &str) -> String {
    let tip = title.strip_prefix(ITEM_TITLE).unwrap_or(title).trim();
    let app = app_name.trim();
    if tip.is_empty() {
        return app.to_string();
    }
    if app.is_empty() || tip.to_lowercase().contains(&app.to_lowercase()) {
        return tip.to_string();
    }
    format!("{tip}\n{app}")
}

/// Target Windows rect (screen pixels) for a tray item window anchored to a menu bar button at
/// `button = (x, y, w, h)` in Cocoa points, with `menu_bar_bottom` points below the top of the
/// main screen: as wide as the button, [`ITEM_HEIGHT`] (4) px tall with its bottom edge at the
/// menu bar bottom, `y` never below `0` (hidden menu bar gives `0..4`), and `x` clamped inside
/// `desktop`.
pub fn anchor(
    button: (f64, f64, f64, f64),
    map: &map::ScreenMap,
    menu_bar_bottom: f64,
    desktop: [i32; 4],
) -> [i32; 4] {
    let (bx, _by, bw, _bh) = button;
    let r = map::windows_rect(bx, map.screen_h - menu_bar_bottom, bw, 0.0, map);
    let dw = (desktop[2].saturating_sub(desktop[0])).max(1);
    let min_w = 2.min(dw);
    let w = (r[2].saturating_sub(r[0])).clamp(min_w, dw);
    let max_left = desktop[2].saturating_sub(w).max(desktop[0]);
    let left = r[0].clamp(desktop[0], max_left);
    let top = (r[1].saturating_sub(ITEM_HEIGHT)).max(0);
    [
        left,
        top,
        left.saturating_add(w),
        top.saturating_add(ITEM_HEIGHT),
    ]
}

/// Screen pixel to click a tray item window: horizontal centre on its last row, never on the
/// inert leftmost column (`x == rect[0]`).
pub fn click_point(rect: [i32; 4]) -> (i32, i32) {
    let mid = rect[0].saturating_add(rect[2].saturating_sub(rect[0]) / 2);
    let x = mid.max(rect[0].saturating_add(1));
    let y = rect[3].saturating_sub(1).max(rect[1]);
    (x, y)
}

/// Screen pixel on the inert leftmost column (`x == 0` in client coordinates), last row:
/// clicking here dismisses an open Windows popup menu without notifying the tray icon's owner.
pub fn inert_point(rect: [i32; 4]) -> (i32, i32) {
    let y = rect[3].saturating_sub(1).max(rect[1]);
    (rect[0], y)
}

/// Point size for a menu bar icon of pixel dimensions `(w, h)`: 18 pt tall keeping the aspect
/// ratio, with width capped at 24 pt.
pub fn icon_size(w: u32, h: u32) -> (f64, f64) {
    if w == 0 || h == 0 {
        return (ICON_HEIGHT_PT, ICON_HEIGHT_PT);
    }
    let scale = (ICON_HEIGHT_PT / f64::from(h)).min(ICON_MAX_WIDTH_PT / f64::from(w));
    (f64::from(w) * scale, f64::from(h) * scale)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Click {
    hwnd: u64,
    right: bool,
    since: Instant,
}

/// Pure click-delivery, menu-dismissal and Dock-reopen state machine, wrapped by [`Tray`] and
/// unit-tested without AppKit.
#[derive(Debug, Default)]
struct Queue {
    clicks: VecDeque<Click>,
    /// A click went out whose menu, if it opened one, has not been seen closing.
    opened: bool,
    /// When that click went out, and whether a popup window has been seen since.
    clicked_at: Option<Instant>,
    popup_seen: bool,
    last_clicked: Option<u64>,
    active_since: Option<Instant>,
    reopen: Option<Instant>,
}

impl Queue {
    /// Queue a click on `hwnd`. Returns `true` when the app is not active yet and should be
    /// activated by the caller outside any state borrow.
    fn press(&mut self, hwnd: u64, right: bool, active: bool, now: Instant) -> bool {
        if self.clicks.len() < MAX_CLICKS {
            self.clicks.push_back(Click {
                hwnd,
                right,
                since: now,
            });
        }
        if active {
            self.active_since.get_or_insert(now);
        }
        !active
    }

    fn activated(&mut self, now: Instant) {
        self.active_since.get_or_insert(now);
    }

    fn item_gone(&mut self, hwnd: u64) {
        self.clicks.retain(|c| c.hwnd != hwnd);
        if self.last_clicked == Some(hwnd) {
            self.last_clicked = None;
            self.opened = false;
        }
    }

    /// Dock click with no visible presented window left: queue a single left click on
    /// `first_hwnd` and arm the 700 ms double-click escalation. Returns `Some(needs_activate)`
    /// when a click was queued, or `None` when there is no tray item.
    fn reopen(&mut self, first_hwnd: Option<u64>, active: bool, now: Instant) -> Option<bool> {
        let hwnd = first_hwnd?;
        let activate = self.press(hwnd, false, active, now);
        self.reopen = Some(now);
        Some(activate)
    }

    /// Deliver ready queued clicks (and escalate a pending Dock reopen to a double click after
    /// 700 ms if no window or popup appeared). Returns `(records, delivered_clicks, again)`.
    fn deliver(
        &mut self,
        active: bool,
        has_window: bool,
        now: Instant,
        first_hwnd: Option<u64>,
        rect_of: impl Fn(u64) -> Option<([i32; 4], [i32; 4])>,
    ) -> (Vec<Input>, Vec<(u64, bool)>, bool) {
        if active {
            self.active_since.get_or_insert(now);
        } else {
            self.active_since = None;
        }
        if let Some(since) = self.reopen {
            if has_window || first_hwnd.is_none() {
                self.reopen = None;
            } else if now.saturating_duration_since(since) >= REOPEN_DOUBLE_DELAY {
                self.reopen = None;
                if let Some(hwnd) = first_hwnd {
                    for _ in 0..2 {
                        if self.clicks.len() < MAX_CLICKS {
                            self.clicks.push_back(Click {
                                hwnd,
                                right: false,
                                since: now,
                            });
                        }
                    }
                }
            }
        }

        let mut records = Vec::new();
        let mut delivered = Vec::new();
        while let Some(&front) = self.clicks.front() {
            let Some((visible, anchor)) = rect_of(front.hwnd) else {
                self.clicks.pop_front();
                continue;
            };
            let settled = self
                .active_since
                .is_some_and(|t| now.saturating_duration_since(t) >= ACTIVE_SETTLE)
                && visible == anchor;
            let timed_out = now.saturating_duration_since(front.since) >= CLICK_FALLBACK;
            if !(settled || timed_out) {
                break;
            }
            self.clicks.pop_front();
            let rect = if visible[2] > visible[0] && visible[3] > visible[1] {
                visible
            } else {
                anchor
            };
            let (x, y) = click_point(rect);
            let button = u8::from(front.right);
            // As a click on the Windows taskbar does: the program in front loses the foreground,
            // which closes a menu it still has open; the clicked program takes it back itself.
            records.push(Input::Activate {
                hwnd: front.hwnd as u32,
            });
            records.push(Input::Button {
                x,
                y,
                button,
                down: true,
            });
            records.push(Input::Button {
                x,
                y,
                button,
                down: false,
            });
            self.opened = true;
            self.clicked_at = Some(now);
            self.popup_seen = false;
            self.last_clicked = Some(front.hwnd);
            delivered.push((front.hwnd, front.right));
        }
        let again = !self.clicks.is_empty() || self.reopen.is_some();
        (records, delivered, again)
    }

    /// Forget the last click once its menu closed, or when none opened within [`MENU_WAIT`]: a
    /// later popup (a tooltip, a program's own menu) is not the tray's.
    fn note_popup(&mut self, open: bool, now: Instant) {
        if !self.opened {
            return;
        }
        let waited = self
            .clicked_at
            .is_none_or(|t| now.saturating_duration_since(t) >= MENU_WAIT);
        if open {
            self.opened = self.popup_seen || !waited;
            self.popup_seen = self.opened;
        } else if self.popup_seen || waited {
            self.opened = false;
        }
    }

    /// App resigned active: if a tray click opened a popup window that is still open, close it
    /// without notifying the icon's owner: a click on the inert leftmost column of the last
    /// clicked item (ends a classic menu's capture), then the foreground to that item (toolkit
    /// menus close when their program loses it), then a pointer move over the menu (`popup`, its
    /// rect): Windows Forms looks at the lost foreground only when the next message comes.
    fn resigned(
        &mut self,
        popup: Option<[i32; 4]>,
        rect_of: impl Fn(u64) -> Option<([i32; 4], [i32; 4])>,
    ) -> Vec<Input> {
        self.active_since = None;
        // the person went elsewhere: nothing more is clicked behind their back
        self.clicks.clear();
        self.reopen = None;
        let was_opened = std::mem::replace(&mut self.opened, false);
        let Some(popup) = popup.filter(|_| was_opened) else {
            return Vec::new();
        };
        let Some(hwnd) = self.last_clicked else {
            return Vec::new();
        };
        let Some((visible, anchor)) = rect_of(hwnd) else {
            return Vec::new();
        };
        let rect = if visible[2] > visible[0] && visible[3] > visible[1] {
            visible
        } else {
            anchor
        };
        let (x, y) = inert_point(rect);
        let (mx, my) = (
            popup[0].saturating_add(popup[2].saturating_sub(popup[0]) / 2),
            popup[1].saturating_add(popup[3].saturating_sub(popup[1]) / 2),
        );
        vec![
            Input::Button {
                x,
                y,
                button: 0,
                down: true,
            },
            Input::Button {
                x,
                y,
                button: 0,
                down: false,
            },
            Input::Activate { hwnd: hwnd as u32 },
            Input::Move { x: mx, y: my },
        ]
    }
}

// ---------------- AppKit side ----------------

struct Item {
    status: Retained<NSStatusItem>,
    icon_serial: Option<u32>,
    tip: String,
    visible: [i32; 4],
    anchor: [i32; 4],
    placed: Option<([i32; 4], Instant)>,
}

/// Active Mac menu bar status items and click delivery state for the environment's tray icons.
#[derive(Default)]
pub struct Tray {
    items: BTreeMap<u64, Item>,
    queue: Queue,
    /// When the Windows foreground last went to a tray item (a click, a closed menu): the key
    /// Mac window gets it back once that is over ([`Tray::refocus`]).
    took_focus: Option<Instant>,
}

/// Bring the presenter to the front so Windows tray popups float and receive clicks. Must be
/// called outside any `STATE` borrow (AppKit notifies the delegate synchronously).
pub fn activate_app(mtm: MainThreadMarker) {
    #[allow(
        deprecated,
        reason = "activateIgnoringOtherApps is deprecated on macOS 14+ but still needed to take focus"
    )]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
}

fn fallback_image() -> Option<Retained<NSImage>> {
    NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str("app.dashed"),
        None,
    )
}

fn item_image(mtm: MainThreadMarker, frames: &Path, meta: &WinInfo) -> Option<Retained<NSImage>> {
    let px = winmeta::read_icon(frames, meta)?;
    let src = vmmate_dockicon::Image::from_bgra(meta.icon_size.0, meta.icon_size.1, &px)?;
    let rep = crate::app::bitmap_rep(&src)?;
    let (pt_w, pt_h) = icon_size(src.w(), src.h());
    let sz = NSSize::new(pt_w, pt_h);
    let img = NSImage::initWithSize(mtm.alloc(), sz);
    // SAFETY: rep is a valid NSBitmapImageRep from app::bitmap_rep and img is a valid NSImage;
    // setSize: and addRepresentation: are documented AppKit methods.
    unsafe {
        let _: () = msg_send![&*rep, setSize: sz];
        let _: () = msg_send![&*img, addRepresentation: &*rep];
    }
    img.setTemplate(false);
    Some(img)
}

/// Test hook: a mouse down on `button` and its release, in order.
pub fn click_button(mtm: MainThreadMarker, button: &NSStatusBarButton, right: bool) {
    let Some(win) = button.window() else { return };
    let size = win.frame().size;
    let at = NSPoint::new(size.width / 2.0, size.height / 2.0);
    let (down, up) = if right {
        (NSEventType::RightMouseDown, NSEventType::RightMouseUp)
    } else {
        (NSEventType::LeftMouseDown, NSEventType::LeftMouseUp)
    };
    let event = |t| {
        NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            t, at, NSEventModifierFlags::empty(), 0.0, win.windowNumber(), None, 0, 1, 1.0,
        )
    };
    let (Some(down), Some(up)) = (event(down), event(up)) else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.postEvent_atStart(&down, false);
    app.postEvent_atStart(&up, false);
}

impl Tray {
    /// Whether no tray status items are currently shown.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Whether `hwnd` is currently tracked as a tray item.
    pub fn contains(&self, hwnd: u64) -> bool {
        self.items.contains_key(&hwnd)
    }

    /// Lowest handle among the currently tracked tray items.
    pub fn first_hwnd(&self) -> Option<u64> {
        self.items.keys().next().copied()
    }

    /// The first item's menu bar button (test hook).
    pub fn first_button(&self, mtm: MainThreadMarker) -> Option<Retained<NSStatusBarButton>> {
        self.items.values().next()?.status.button(mtm)
    }

    /// Find the tray item whose status bar button matches `sender`.
    pub fn hwnd_for_button(&self, mtm: MainThreadMarker, sender: *const c_void) -> Option<u64> {
        if sender.is_null() {
            return None;
        }
        self.items.iter().find_map(|(&hwnd, item)| {
            let btn = item.status.button(mtm)?;
            (Retained::as_ptr(&btn).cast::<c_void>() == sender).then_some(hwnd)
        })
    }

    /// Reconcile the Mac menu bar status items with the tray item frames `seen`, refresh icons
    /// and tooltips, and return any `Input::Place` records needed to align the Windows item
    /// windows beneath their menu bar buttons. Unread ones stay.
    pub fn follow(
        &mut self,
        mtm: MainThreadMarker,
        seen: &Seen,
        frames: &Path,
        map: &map::ScreenMap,
        desktop: [i32; 4],
        app_name: &str,
    ) -> Vec<Input> {
        let keep: HashSet<u64> = seen
            .items
            .iter()
            .map(|(f, _)| f.hwnd)
            .chain(seen.unread.iter().copied())
            .collect();
        let bar = NSStatusBar::systemStatusBar();
        let gone: Vec<u64> = self
            .items
            .keys()
            .copied()
            .filter(|h| !keep.contains(h))
            .collect();
        for h in gone {
            if let Some(item) = self.items.remove(&h) {
                bar.removeStatusItem(&item.status);
                crate::app::diag(&format!("tray gone {h:x}"));
                self.queue.item_gone(h);
            }
        }

        for (f, meta) in &seen.items {
            let tip = tooltip(&meta.title, app_name);
            let want_serial =
                (meta.icon_size.0 > 0 && meta.icon_size.1 > 0).then_some(meta.icon_serial);
            let placed_vis = f.visible[2] > f.visible[0] && f.visible[3] > f.visible[1];

            if let Some(item) = self.items.get_mut(&f.hwnd) {
                if placed_vis {
                    item.visible = f.visible;
                }
                if item.tip != tip {
                    item.tip = tip;
                    if let Some(btn) = item.status.button(mtm) {
                        let ns = NSString::from_str(&item.tip);
                        btn.setToolTip(Some(&ns));
                        // SAFETY: NSStatusBarButton inherits NSView which implements
                        // setAccessibilityLabel:; `ns` is a valid NSString.
                        unsafe {
                            let _: () = msg_send![&*btn, setAccessibilityLabel: &*ns];
                        }
                    }
                }
                if item.icon_serial != want_serial {
                    match want_serial {
                        Some(_) => {
                            if let Some(img) = item_image(mtm, frames, meta) {
                                if let Some(btn) = item.status.button(mtm) {
                                    btn.setImage(Some(&img));
                                }
                                item.icon_serial = want_serial;
                            }
                        }
                        None => {
                            if let Some(btn) = item.status.button(mtm) {
                                btn.setImage(fallback_image().as_deref());
                            }
                            item.icon_serial = None;
                        }
                    }
                }
                continue;
            }

            let status = bar.statusItemWithLength(NSVariableStatusItemLength);
            let mut loaded_serial = None;
            if let Some(btn) = status.button(mtm) {
                btn.setImagePosition(NSCellImagePosition::ImageOnly);
                btn.setImageScaling(NSImageScaling::ScaleProportionallyDown);
                let ns = NSString::from_str(&tip);
                btn.setToolTip(Some(&ns));
                // SAFETY: NSStatusBarButton inherits NSView which implements
                // setAccessibilityLabel:; `ns` is a valid NSString.
                unsafe {
                    let _: () = msg_send![&*btn, setAccessibilityLabel: &*ns];
                }
                crate::app::with_delegate(|d| {
                    // SAFETY: the presenter's delegate lives for the process (app::DELEGATE)
                    // and implements `trayClicked:`.
                    unsafe {
                        btn.setTarget(Some(d));
                        btn.setAction(Some(sel!(trayClicked:)));
                    }
                });
                let _ = btn.sendActionOn(NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown);
                let img = want_serial.and_then(|_| item_image(mtm, frames, meta));
                if let Some(img) = img {
                    btn.setImage(Some(&img));
                    loaded_serial = want_serial;
                } else {
                    btn.setImage(fallback_image().as_deref());
                }
            }
            crate::app::diag(&format!("tray added {:x}", f.hwnd));
            self.items.insert(
                f.hwnd,
                Item {
                    status,
                    icon_serial: loaded_serial,
                    tip,
                    visible: f.visible,
                    anchor: f.visible,
                    placed: None,
                },
            );
        }

        let menu_bar_bottom = NSScreen::screens(mtm).firstObject().map_or(25.0, |s| {
            let f = s.frame();
            let v = s.visibleFrame();
            (f.size.height - (v.origin.y - f.origin.y + v.size.height)).max(0.0)
        });
        let now = Instant::now();
        let mut places = Vec::new();
        for (&hwnd, item) in &mut self.items {
            let Some(btn) = item.status.button(mtm) else {
                continue;
            };
            let Some(win) = btn.window() else {
                continue;
            };
            let wf = win.frame();
            let rect = anchor(
                (wf.origin.x, wf.origin.y, wf.size.width, wf.size.height),
                map,
                menu_bar_bottom,
                desktop,
            );
            item.anchor = rect;
            if rect == item.visible {
                item.placed = None;
                continue;
            }
            let recent = item.placed.is_some_and(|(r, at)| {
                r == rect && now.saturating_duration_since(at) < PLACE_REPEAT
            });
            if !recent {
                item.placed = Some((rect, now));
                places.push(Input::Place {
                    hwnd: hwnd as u32,
                    x: rect[0].clamp(-32768, 32767) as i16,
                    y: rect[1].clamp(-32768, 32767) as i16,
                    w: (rect[2] - rect[0]).clamp(1, 65535) as u16,
                    h: (rect[3] - rect[1]).clamp(1, 65535) as u16,
                    size: true,
                });
            }
        }
        places
    }

    /// Queue a click on `hwnd`. Returns `true` when the app is not active yet so the caller can
    /// call [`activate_app`] after releasing `STATE`.
    pub fn press(&mut self, hwnd: u64, right: bool, active: bool, now: Instant) -> bool {
        self.queue.press(hwnd, right, active, now)
    }

    /// Note that the app just became active.
    pub fn activated(&mut self, now: Instant) {
        self.queue.activated(now);
    }

    /// Deliver ready queued clicks (and escalate a pending Dock reopen if 700 ms passed with no
    /// window or popup). Returns `(records, again)`.
    pub fn deliver(&mut self, active: bool, has_window: bool, now: Instant) -> (Vec<Input>, bool) {
        let first = self.first_hwnd();
        let items = &self.items;
        let (records, delivered, again) = self.queue.deliver(active, has_window, now, first, |h| {
            items.get(&h).map(|i| (i.visible, i.anchor))
        });
        for (hwnd, right) in delivered {
            crate::app::diag(&format!(
                "tray click {hwnd:x} {}",
                if right { "right" } else { "left" }
            ));
        }
        (records, again)
    }

    /// Note that the records just sent gave a tray item the Windows foreground.
    pub fn took_focus(&mut self, now: Instant) {
        self.took_focus = Some(now);
    }

    /// Whether a tray click is waiting to go out, or was just delivered and the clicked program may still be opening its
    /// menu: a late "became key" of a Mac window must not take the foreground back from it.
    pub fn busy(&self, now: Instant) -> bool {
        !self.queue.clicks.is_empty()
            || self
                .took_focus
                .is_some_and(|t| now.saturating_duration_since(t) < REFOCUS_DELAY)
    }

    /// Whether the key Mac window should get the Windows foreground back now: the presenter is
    /// active, a tray item still has it (`foreground` 0: no window of the program took it since)
    /// and no menu is open. True once per click.
    pub fn refocus(
        &mut self,
        active: bool,
        foreground: u64,
        popup_open: bool,
        now: Instant,
    ) -> bool {
        let Some(at) = self.took_focus else {
            return false;
        };
        if foreground != 0 {
            self.took_focus = None;
            return false;
        }
        if !active || popup_open || now.saturating_duration_since(at) < REFOCUS_DELAY {
            return false;
        }
        self.took_focus = None;
        true
    }

    /// Note whether a popup window is on screen ([`Queue::note_popup`]).
    pub fn note_popup(&mut self, open: bool, now: Instant) {
        self.queue.note_popup(open, now);
    }

    /// How long until [`Tray::refocus`] is due, when it only waits for time to pass.
    pub fn refocus_in(&self, active: bool, popup_open: bool, now: Instant) -> Option<Duration> {
        let at = self.took_focus.filter(|_| active && !popup_open)?;
        let left = REFOCUS_DELAY.saturating_sub(now.saturating_duration_since(at));
        Some(left.max(Duration::from_millis(20)))
    }

    /// Handle app resignation: dismiss a tray-opened popup menu via the inert leftmost column.
    pub fn resigned(&mut self, popup: Option<[i32; 4]>) -> Vec<Input> {
        let items = &self.items;
        self.queue
            .resigned(popup, |h| items.get(&h).map(|i| (i.visible, i.anchor)))
    }

    /// Handle a Dock click when no presented window is left: queue a left click on the first
    /// tray item and arm the 700 ms double-click follow-up. Returns `Some(needs_activate)` if
    /// queued, or `None` when there is no tray item.
    pub fn reopen(&mut self, active: bool, now: Instant) -> Option<bool> {
        let first = self.first_hwnd();
        self.queue.reopen(first, active, now)
    }

    /// Format each tracked tray item for the `tray:list` test hook.
    pub fn list_lines(&self) -> Vec<String> {
        self.items
            .iter()
            .map(|(hwnd, i)| {
                format!(
                    "{hwnd:x} tip={:?} anchor={:?} visible={:?}",
                    i.tip, i.anchor, i.visible
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_display::FrameInfo;

    fn frame(hwnd: u64, vis: [i32; 4]) -> FrameInfo {
        FrameInfo {
            hwnd,
            width: (vis[2] - vis[0]).max(0) as u32,
            height: (vis[3] - vis[1]).max(0) as u32,
            window: vis,
            visible: vis,
            hidden: false,
            owner: 1,
            offer: None,
        }
    }

    fn item_meta(hwnd: u64, tip: &str) -> WinInfo {
        WinInfo {
            hwnd,
            style: WS_POPUP,
            exstyle: map::WS_EX_NOACTIVATE | map::WS_EX_TOOLWINDOW | map::WS_EX_TOPMOST,
            owner: 0,
            state: 0,
            activated: 0,
            pid: 1,
            title: format!("{ITEM_TITLE}{tip}"),
            icon_size: (16, 16),
            icon_serial: 1,
        }
    }

    #[test]
    fn is_item_checks_marker_and_styles() {
        let ok = item_meta(1, "VLC");
        assert!(is_item(&ok));

        let mut bad = ok.clone();
        bad.title = "VLC".into();
        assert!(!is_item(&bad));

        let mut no_popup = ok.clone();
        no_popup.style = 0;
        assert!(!is_item(&no_popup));

        let mut captioned = ok.clone();
        captioned.style = WS_POPUP | map::WS_CAPTION;
        assert!(!is_item(&captioned));

        // Half of WS_CAPTION (e.g. WS_BORDER only) is not the whole caption.
        let mut border_only = ok.clone();
        border_only.style = WS_POPUP | 0x0080_0000;
        assert!(is_item(&border_only));

        let mut no_noact = ok.clone();
        no_noact.exstyle = map::WS_EX_TOOLWINDOW;
        assert!(!is_item(&no_noact));

        let mut no_tool = ok.clone();
        no_tool.exstyle = map::WS_EX_NOACTIVATE;
        assert!(!is_item(&no_tool));
    }

    #[test]
    fn take_orders_caps_and_strips_surplus() {
        let mut infos = Vec::new();
        // Regular window
        let mut win = item_meta(500, "Regular");
        win.title = "Regular".into();
        win.style = map::WS_CAPTION;
        win.exstyle = 0;
        infos.push((frame(500, [0, 0, 800, 600]), Some(win)));
        // Legacy window without metadata
        infos.push((frame(600, [0, 0, 400, 300]), None));
        // 10 tray items in reverse handle order
        for h in (1..=10u64).rev() {
            infos.push((
                frame(h, [0, 0, 48, 4]),
                Some(item_meta(h, &format!("i{h}"))),
            ));
        }

        let taken = take(&mut infos);
        assert_eq!(taken.len(), MAX_ITEMS);
        let hwnds: Vec<u64> = taken.iter().map(|(f, _)| f.hwnd).collect();
        assert_eq!(hwnds, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        // All 10 items (including surplus 9 and 10) were removed from infos.
        let rem: Vec<u64> = infos.iter().map(|(f, _)| f.hwnd).collect();
        assert_eq!(rem, vec![500, 600]);
    }

    #[test]
    fn tooltips_append_app_name_when_missing() {
        assert_eq!(tooltip("VMMate tray icon|", "Steam"), "Steam");
        assert_eq!(tooltip("VMMate tray icon|   ", "Steam"), "Steam");
        assert_eq!(
            tooltip("VMMate tray icon|Connected", "Steam"),
            "Connected\nSteam"
        );
        assert_eq!(
            tooltip("VMMate tray icon|steam - online", "Steam"),
            "steam - online"
        );
        assert_eq!(tooltip("VMMate tray icon|Status", ""), "Status");
        assert_eq!(tooltip("VMMate tray icon|", ""), "");
    }

    #[test]
    fn anchor_and_click_points() {
        let m2 = map::ScreenMap::new(2.0, 982.0);
        let desk = [0, 0, 3024, 1964];
        // Normal menu bar (37 pt tall) on Retina 2x: bottom at 74 px, top at 70 px.
        let r = anchor((1200.0, 945.0, 28.0, 37.0), &m2, 37.0, desk);
        assert_eq!(r, [2400, 70, 2456, 74]);
        assert_eq!(click_point(r), (2428, 73));
        assert_eq!(inert_point(r), (2400, 73));

        // Hidden menu bar: y clamped to 0..4.
        let hidden = anchor((100.0, 982.0, 24.0, 0.0), &m2, 0.0, desk);
        assert_eq!(hidden, [200, 0, 248, 4]);

        // Off-desktop button clamped horizontally into desktop.
        let off_right = anchor((1600.0, 945.0, 28.0, 37.0), &m2, 37.0, desk);
        assert_eq!(off_right, [2968, 70, 3024, 74]);
        let off_left = anchor((-40.0, 945.0, 28.0, 37.0), &m2, 37.0, desk);
        assert_eq!(off_left, [0, 70, 56, 74]);

        // Letterboxed ScreenMap offsets apply.
        let lb = map::ScreenMap {
            ox: 100.0,
            oy: 20.0,
            ..m2
        };
        assert_eq!(
            anchor((1200.0, 945.0, 28.0, 37.0), &lb, 37.0, desk),
            [2200, 30, 2256, 34]
        );

        // click_point never lands on x == left even for a degenerate 1 px rect.
        assert_eq!(click_point([50, 10, 51, 14]), (51, 13));
        assert_eq!(inert_point([50, 10, 51, 14]), (50, 13));
    }

    #[test]
    fn icon_sizes_keep_aspect_within_bounds() {
        assert_eq!(icon_size(32, 32), (18.0, 18.0));
        assert_eq!(icon_size(16, 32), (9.0, 18.0));
        assert_eq!(icon_size(20, 16), (22.5, 18.0));
        assert_eq!(icon_size(64, 16), (24.0, 6.0));
    }

    #[test]
    fn queue_delivers_after_settle_or_timeout_and_orders_double_click() {
        let mut q = Queue::default();
        let t0 = Instant::now();
        let rect = [100, 70, 148, 74];
        let other = [0, 0, 48, 4];

        // Queue while inactive -> asks to activate.
        assert!(q.press(1, true, false, t0));
        // Still inactive after 30 ms: nothing delivered yet.
        let (recs, del, again) = q.deliver(
            false,
            false,
            t0 + Duration::from_millis(30),
            Some(1),
            |_| Some((rect, rect)),
        );
        assert!(recs.is_empty() && del.is_empty() && again);

        // Becomes active at +30 ms, not yet 60 ms active.
        q.activated(t0 + Duration::from_millis(30));
        let (recs, _, again) =
            q.deliver(true, false, t0 + Duration::from_millis(80), Some(1), |_| {
                Some((rect, rect))
            });
        assert!(recs.is_empty() && again);

        // Active >= 60 ms, but item not yet at anchor: still waiting.
        let (recs, _, again) = q.deliver(
            true,
            false,
            t0 + Duration::from_millis(100),
            Some(1),
            |_| Some((other, rect)),
        );
        assert!(recs.is_empty() && again);

        // Anchor matches -> right click (button 1) delivered at click_point.
        let (recs, del, again) = q.deliver(
            true,
            false,
            t0 + Duration::from_millis(110),
            Some(1),
            |_| Some((rect, rect)),
        );
        assert_eq!(
            recs,
            vec![
                Input::Activate { hwnd: 1 },
                Input::Button {
                    x: 124,
                    y: 73,
                    button: 1,
                    down: true,
                },
                Input::Button {
                    x: 124,
                    y: 73,
                    button: 1,
                    down: false,
                },
            ]
        );
        assert_eq!(del, vec![(1, true)]);
        assert!(!again);

        // Double click while already settled: both clicks deliver in order right behind each other.
        let t1 = t0 + Duration::from_millis(200);
        assert!(!q.press(1, false, true, t1));
        assert!(!q.press(1, false, true, t1));
        let (recs, del, again) = q.deliver(true, false, t1, Some(1), |_| Some((rect, rect)));
        assert_eq!(recs.len(), 6);
        assert_eq!(del, vec![(1, false), (1, false)]);
        assert!(!again);

        // Fallback at 400 ms even when inactive and unplaced.
        let t2 = t0 + Duration::from_millis(500);
        assert!(q.press(1, false, false, t2));
        let (recs, del, again) = q.deliver(
            false,
            false,
            t2 + Duration::from_millis(400),
            Some(1),
            |_| Some((other, rect)),
        );
        assert_eq!(
            recs,
            vec![
                Input::Activate { hwnd: 1 },
                Input::Button {
                    x: 24,
                    y: 3,
                    button: 0,
                    down: true,
                },
                Input::Button {
                    x: 24,
                    y: 3,
                    button: 0,
                    down: false,
                },
            ]
        );
        assert_eq!(del, vec![(1, false)]);
        assert!(!again);

        // Clicks for gone items are dropped.
        let t3 = t0 + Duration::from_millis(1000);
        q.press(99, false, true, t3);
        let (recs, del, again) = q.deliver(true, false, t3, Some(1), |h| {
            (h == 1).then_some((rect, rect))
        });
        assert!(recs.is_empty() && del.is_empty() && !again);
    }

    #[test]
    fn resigned_dismisses_open_popup_once() {
        let mut q = Queue::default();
        let t0 = Instant::now();
        let rect = [100, 70, 148, 74];

        // No prior click -> nothing.
        assert!(
            q.resigned(Some([200, 74, 400, 174]), |_| Some((rect, rect)))
                .is_empty()
        );

        // Deliver a click, then resign with no popup open -> clears opened, sends nothing.
        q.press(1, true, true, t0);
        let (_, del, _) = q.deliver(true, false, t0 + Duration::from_millis(60), Some(1), |_| {
            Some((rect, rect))
        });
        assert_eq!(del.len(), 1);
        assert!(q.resigned(None, |_| Some((rect, rect))).is_empty());
        assert!(
            q.resigned(Some([200, 74, 400, 174]), |_| Some((rect, rect)))
                .is_empty()
        );

        // Deliver again, then resign with popup open -> inert_point left click, once.
        let t1 = t0 + Duration::from_millis(100);
        q.press(1, true, true, t1);
        let _ = q.deliver(true, false, t1 + Duration::from_millis(60), Some(1), |_| {
            Some((rect, rect))
        });
        assert_eq!(
            q.resigned(Some([200, 74, 400, 174]), |_| Some((rect, rect))),
            vec![
                Input::Button {
                    x: 100,
                    y: 73,
                    button: 0,
                    down: true,
                },
                Input::Button {
                    x: 100,
                    y: 73,
                    button: 0,
                    down: false,
                },
                Input::Activate { hwnd: 1 },
                Input::Move { x: 300, y: 124 },
            ]
        );
        assert!(
            q.resigned(Some([200, 74, 400, 174]), |_| Some((rect, rect)))
                .is_empty()
        );
    }

    #[test]
    fn reopen_escalates_to_double_click_once_after_700ms() {
        let mut q = Queue::default();
        let t0 = Instant::now();
        let rect = [100, 70, 148, 74];

        assert_eq!(q.reopen(None, false, t0), None);
        assert_eq!(q.reopen(Some(1), false, t0), Some(true));
        q.activated(t0);

        // First left click delivers at +60 ms; reopen stays armed.
        let (recs, del, again) =
            q.deliver(true, false, t0 + Duration::from_millis(60), Some(1), |_| {
                Some((rect, rect))
            });
        assert_eq!(recs.len(), 3);
        assert_eq!(del, vec![(1, false)]);
        assert!(again);

        // At +650 ms still waiting.
        let (recs, _, again) = q.deliver(
            true,
            false,
            t0 + Duration::from_millis(650),
            Some(1),
            |_| Some((rect, rect)),
        );
        assert!(recs.is_empty() && again);

        // At +700 ms with still no window: double click delivered, once.
        let (recs, del, again) = q.deliver(
            true,
            false,
            t0 + Duration::from_millis(700),
            Some(1),
            |_| Some((rect, rect)),
        );
        assert_eq!(recs.len(), 6);
        assert_eq!(del, vec![(1, false), (1, false)]);
        assert!(!again);

        // Never escalates a second time.
        let (recs, _, again) = q.deliver(
            true,
            false,
            t0 + Duration::from_millis(2000),
            Some(1),
            |_| Some((rect, rect)),
        );
        assert!(recs.is_empty() && !again);

        // If a window or popup appears before 700 ms, escalation is cancelled.
        let t1 = t0 + Duration::from_millis(3000);
        assert_eq!(q.reopen(Some(1), true, t1), Some(false));
        let (_, del, again) = q.deliver(true, false, t1, Some(1), |_| Some((rect, rect)));
        assert_eq!(del, vec![(1, false)]);
        assert!(again);
        let (recs, _, again) =
            q.deliver(true, true, t1 + Duration::from_millis(200), Some(1), |_| {
                Some((rect, rect))
            });
        assert!(recs.is_empty() && !again);
        let (recs, _, again) = q.deliver(
            true,
            false,
            t1 + Duration::from_millis(800),
            Some(1),
            |_| Some((rect, rect)),
        );
        assert!(recs.is_empty() && !again);
    }

    #[test]
    fn the_key_window_gets_the_foreground_back_once() {
        let t0 = Instant::now();
        let late = t0 + REFOCUS_DELAY;
        let mut t = Tray::default();
        assert!(!t.refocus(true, 0, false, late), "no tray click");
        assert!(!t.busy(t0));
        t.took_focus(t0);
        assert!(t.busy(t0 + Duration::from_millis(100)));
        assert!(!t.busy(late));
        assert!(!t.refocus(true, 0, false, t0 + Duration::from_millis(100)));
        assert!(!t.refocus(true, 0, true, late), "a menu is open");
        assert!(!t.refocus(false, 0, false, late), "another app is active");
        assert!(t.refocus(true, 0, false, late));
        assert!(!t.refocus(true, 0, false, late), "once");
        // the program brought one of its own windows to the front
        t.took_focus(t0);
        assert!(!t.refocus(true, 7, false, late));
        assert!(!t.refocus(true, 0, false, late));
    }

    #[test]
    fn a_later_popup_is_not_the_trays() {
        let t0 = Instant::now();
        let rect = [100, 64, 134, 68];
        let popup = Some([200, 74, 400, 174]);
        let click = || {
            let mut q = Queue::default();
            q.press(5, true, true, t0);
            let (recs, _, _) = q.deliver(true, true, t0 + CLICK_FALLBACK, Some(5), |_| {
                Some((rect, rect))
            });
            assert!(!recs.is_empty());
            q
        };
        let at = t0 + CLICK_FALLBACK;
        // its menu opened and closed again
        let mut q = click();
        q.note_popup(false, at);
        q.note_popup(true, at + Duration::from_millis(100));
        q.note_popup(true, at + MENU_WAIT * 2);
        assert!(q.opened);
        q.note_popup(false, at + MENU_WAIT * 3);
        assert!(q.resigned(popup, |_| Some((rect, rect))).is_empty());
        // it opened none
        let mut q = click();
        q.note_popup(false, at + MENU_WAIT);
        assert!(q.resigned(popup, |_| Some((rect, rect))).is_empty());
        let mut q = click();
        q.note_popup(true, at + MENU_WAIT);
        assert!(q.resigned(popup, |_| Some((rect, rect))).is_empty());
    }
}
