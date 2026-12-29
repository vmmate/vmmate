// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/explorer/appbar.c
//   Copyright 2008 Vincent Povirk for CodeWeavers
// - dlls/shell32/appbar.c
//   Copyright 2008 Vincent Povirk for CodeWeavers
// - dlls/shell32/tests/appbar.c
//   Copyright 2008 Vincent Povirk for CodeWeavers
//! Appbars (`SHAppBarMessage`): the wire format shell32 uses to reach the desktop and the
//! desktop's list of docked bars. docs/designs/desktop-appbar.md (Licence: an interoperability
//! reimplementation; the behaviour comes from Microsoft's SHAppBarMessage / ABM_* documentation,
//! checked against Wine's shell32 conformance test).
//!
//! shell32 finds the message-only window of class [`CLASS`] on the caller's desktop and sends it
//! `WM_COPYDATA`: `dwData` is the ABM_* message and the data a fixed 48-byte record
//! ([`CMD_SIZE`]) that is the same from 32- and 64-bit callers (an 8-byte field at offset 40 pads
//! it on i686 too). The answer goes back through a mapping the caller created and named in the
//! record ([`encode`]). Every byte comes from an untrusted application: the size is checked
//! before anything is read and the list holds at most [`MAX_BARS`] bars.
//!
//! The model: bars are kept in the order they registered. A reservation takes the band between a
//! screen edge and the bar's inner side; the space a bar may use is what the reservations of the
//! bars registered before it leave free ([`Bars::free_space`]). Whenever the reserved layout
//! changes, the other bars get ABN_POSCHANGED so they re-query. Each ABM_* message maps to one
//! entry of a rule table ([`RULES`]). A bar whose window is gone is dropped ([`Bars::prune`]).
//! No OS calls here (appbar_sys.rs does them), so the fuzz targets include this file as is.

/// The class of the window shell32 looks for.
pub const CLASS: &str = "WineAppBar";
/// The request record shell32 sends: return_map, return_process, then the bar data ([`Data`]).
pub const CMD_SIZE: usize = 48;
/// The reply record: the result (64 bits), then the bar data ([`Data`]).
pub const RESPONSE_SIZE: usize = 48;
/// Bars kept at once (every application of the desktop together).
pub const MAX_BARS: usize = 64;

pub const ABM_NEW: usize = 0;
pub const ABM_REMOVE: usize = 1;
pub const ABM_QUERYPOS: usize = 2;
pub const ABM_SETPOS: usize = 3;
pub const ABM_GETSTATE: usize = 4;
pub const ABM_GETTASKBARPOS: usize = 5;
pub const ABM_ACTIVATE: usize = 6;
pub const ABM_GETAUTOHIDEBAR: usize = 7;
pub const ABM_SETAUTOHIDEBAR: usize = 8;
pub const ABM_WINDOWPOSCHANGED: usize = 9;

pub const ABN_POSCHANGED: usize = 1;

pub const ABE_LEFT: u32 = 0;
pub const ABE_TOP: u32 = 1;
pub const ABE_RIGHT: u32 = 2;
pub const ABE_BOTTOM: u32 = 3;

pub const ABS_AUTOHIDE: u64 = 1;
pub const ABS_ALWAYSONTOP: u64 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// The bar data of APPBARDATA in fixed-width form: `hwnd` is the caller's handle truncated to
/// 32 bits; it is echoed back as is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Data {
    pub hwnd: u32,
    pub callback: u32,
    pub edge: u32,
    pub rc: Rect,
    pub lparam: u64,
}

/// One request: where the answer goes and its data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cmd {
    /// A handle value (32 bits) in the caller's process of a mapping of at least
    /// [`RESPONSE_SIZE`] bytes.
    pub return_map: u32,
    /// The caller's process id.
    pub return_process: u32,
    pub data: Data,
}

/// Offset of the bar data in both the request and the reply.
const DATA: usize = 8;

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn i32_at(b: &[u8], at: usize) -> i32 {
    u32_at(b, at) as i32
}

/// The WM_COPYDATA payload, or None unless it is exactly [`CMD_SIZE`] bytes (shell32 always
/// sends exactly that; anything else is not a request).
/// `VMMATE_DESKTOP_APPBAR`'s value: on unless exactly `0` (on by default since the all-on build,
/// docs/release/all-on-switches.md).
pub fn switch_on(v: Option<&str>) -> bool {
    v != Some("0")
}

pub fn parse(b: &[u8]) -> Option<Cmd> {
    if b.len() != CMD_SIZE {
        return None;
    }
    let d = DATA;
    Some(Cmd {
        return_map: u32_at(b, 0),
        return_process: u32_at(b, 4),
        data: Data {
            hwnd: u32_at(b, d),
            callback: u32_at(b, d + 4),
            edge: u32_at(b, d + 8),
            rc: Rect {
                left: i32_at(b, d + 12),
                top: i32_at(b, d + 16),
                right: i32_at(b, d + 20),
                bottom: i32_at(b, d + 24),
            },
            // d + 28 .. d + 32: alignment padding
            lparam: u32_at(b, d + 32) as u64 | (u32_at(b, d + 36) as u64) << 32,
        },
    })
}

/// `struct appbar_response` for `result` and the (possibly updated) data; padding is zero.
pub fn encode(result: u64, data: &Data) -> [u8; RESPONSE_SIZE] {
    let mut b = [0u8; RESPONSE_SIZE];
    let d = DATA;
    b[..8].copy_from_slice(&result.to_le_bytes());
    b[d..d + 4].copy_from_slice(&data.hwnd.to_le_bytes());
    b[d + 4..d + 8].copy_from_slice(&data.callback.to_le_bytes());
    b[d + 8..d + 12].copy_from_slice(&data.edge.to_le_bytes());
    b[d + 12..d + 16].copy_from_slice(&data.rc.left.to_le_bytes());
    b[d + 16..d + 20].copy_from_slice(&data.rc.top.to_le_bytes());
    b[d + 20..d + 24].copy_from_slice(&data.rc.right.to_le_bytes());
    b[d + 24..d + 28].copy_from_slice(&data.rc.bottom.to_le_bytes());
    b[d + 32..d + 40].copy_from_slice(&data.lparam.to_le_bytes());
    b
}

/// A registered bar: its window, its callback message and, once ABM_SETPOS has run, the edge and
/// rectangle it reserved.
#[derive(Clone, Copy, Debug)]
struct Bar {
    hwnd: u32,
    callback: u32,
    reserved: Option<(u32, Rect)>,
}

/// A posted notification: (bar window, its callback message, wParam).
pub type Notify = (u32, u32, usize);

/// What a request answers and whom to tell.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub result: u64,
    pub notify: Vec<Notify>,
}

/// What one ABM_* message does (Microsoft's SHAppBarMessage documentation; the answers of the
/// stubbed ones are what Windows reports for an always-on-top, auto-hidden taskbar with no
/// auto-hide bars, and what Wine's conformance test accepts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    /// Add the window and its callback message; FALSE when it is already a bar or the list is full.
    Register,
    /// Forget the window; the remaining bars re-query.
    Unregister,
    /// Shrink the proposed rectangle to the space left free for this bar.
    Propose,
    /// `Propose`, then hold the result as this bar's reservation (registered bars with a valid
    /// edge only; anything else answers TRUE and changes nothing).
    Reserve,
    /// The taskbar's rectangle and edge.
    Taskbar,
    /// A fixed answer, no state.
    Fixed(u64),
}

/// The rule table; a message not listed answers 0.
const RULES: [(usize, Rule); 10] = [
    (ABM_NEW, Rule::Register),
    (ABM_REMOVE, Rule::Unregister),
    (ABM_QUERYPOS, Rule::Propose),
    (ABM_SETPOS, Rule::Reserve),
    (ABM_GETSTATE, Rule::Fixed(ABS_ALWAYSONTOP | ABS_AUTOHIDE)),
    (ABM_GETTASKBARPOS, Rule::Taskbar),
    (ABM_ACTIVATE, Rule::Fixed(1)),
    (ABM_GETAUTOHIDEBAR, Rule::Fixed(0)),
    (ABM_SETAUTOHIDEBAR, Rule::Fixed(1)),
    (ABM_WINDOWPOSCHANGED, Rule::Fixed(1)),
];

fn rule(msg: usize) -> Rule {
    RULES
        .iter()
        .find(|(m, _)| *m == msg)
        .map_or(Rule::Fixed(0), |&(_, r)| r)
}

/// `rc` limited to `free` on every side.
fn fit(rc: &mut Rect, free: Rect) {
    rc.left = rc.left.max(free.left);
    rc.top = rc.top.max(free.top);
    rc.right = rc.right.min(free.right);
    rc.bottom = rc.bottom.min(free.bottom);
}

/// The desktop's appbars, in registration order.
#[derive(Debug, Default)]
pub struct Bars {
    list: Vec<Bar>,
}

impl Bars {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// The registered windows (for the liveness check [`Bars::prune`] takes).
    pub fn windows(&self) -> Vec<u32> {
        self.list.iter().map(|b| b.hwnd).collect()
    }

    /// ABN_POSCHANGED for every bar but `except`.
    fn tell(&self, except: Option<u32>) -> Vec<Notify> {
        self.list
            .iter()
            .filter(|b| Some(b.hwnd) != except)
            .map(|b| (b.hwnd, b.callback, ABN_POSCHANGED))
            .collect()
    }

    /// Drop the bars whose window `alive` denies. When one of them held a reservation the space
    /// is free again and the remaining bars are told.
    pub fn prune(&mut self, alive: impl Fn(u32) -> bool) -> Vec<Notify> {
        let freed = self
            .list
            .iter()
            .any(|b| !alive(b.hwnd) && b.reserved.is_some());
        self.list.retain(|b| alive(b.hwnd));
        if freed { self.tell(None) } else { Vec::new() }
    }

    /// The space the reservations of the bars registered before `hwnd` leave free (all bars when
    /// `hwnd` is not registered): each reservation removes the band from its screen edge to its
    /// inner side.
    pub fn free_space(&self, hwnd: u32) -> Rect {
        let mut free = Rect {
            left: i32::MIN,
            top: i32::MIN,
            right: i32::MAX,
            bottom: i32::MAX,
        };
        for (edge, r) in self
            .list
            .iter()
            .take_while(|b| b.hwnd != hwnd)
            .filter_map(|b| b.reserved)
        {
            match edge {
                ABE_LEFT => free.left = free.left.max(r.right),
                ABE_TOP => free.top = free.top.max(r.bottom),
                ABE_RIGHT => free.right = free.right.min(r.left),
                _ => free.bottom = free.bottom.min(r.top),
            }
        }
        free
    }

    /// Serve ABM_`msg` for `data`, updating it in place as the reply carries it. `taskbar` is
    /// the rectangle ABM_GETTASKBARPOS reports ([`taskbar`]).
    pub fn handle(&mut self, msg: usize, data: &mut Data, taskbar: Rect) -> Outcome {
        let me = self.list.iter().position(|b| b.hwnd == data.hwnd);
        let mut notify = Vec::new();
        let result = match rule(msg) {
            Rule::Fixed(v) => v,
            Rule::Taskbar => {
                data.rc = taskbar;
                data.edge = ABE_BOTTOM;
                1
            }
            Rule::Register if me.is_some() || self.list.len() >= MAX_BARS => 0,
            Rule::Register => {
                self.list.push(Bar {
                    hwnd: data.hwnd,
                    callback: data.callback,
                    reserved: None,
                });
                1
            }
            Rule::Unregister => {
                if let Some(i) = me {
                    self.list.remove(i);
                    notify = self.tell(None);
                }
                1
            }
            Rule::Propose => {
                fit(&mut data.rc, self.free_space(data.hwnd));
                1
            }
            Rule::Reserve => {
                if let Some(i) = me.filter(|_| data.edge <= ABE_BOTTOM) {
                    fit(&mut data.rc, self.free_space(data.hwnd));
                    // a bar that never reserved holds the empty rectangle
                    let held = self.list[i].reserved.map_or(Rect::default(), |(_, r)| r);
                    if held != data.rc {
                        notify = self.tell(Some(data.hwnd));
                    }
                    self.list[i].reserved = Some((data.edge, data.rc));
                }
                1
            }
        };
        Outcome { result, notify }
    }
}

/// ABM_GETTASKBARPOS's rectangle for a primary screen of `cx` x `cy` pixels: a 1-pixel bar along
/// the bottom (an auto-hidden taskbar's visible strip; our tray is not docked to an edge).
pub fn taskbar(cx: i32, cy: i32) -> Rect {
    Rect {
        left: 0,
        top: cy.saturating_sub(1),
        right: cx,
        bottom: cy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_appbar_server_is_on_unless_exactly_0() {
        assert!(switch_on(None), "on since the all-on build");
        assert!(switch_on(Some("1")));
        assert!(!switch_on(Some("0")), "the kill switch");
    }

    /// Whether `a` and `b` overlap (user32's IntersectRect answer for non-empty rectangles).
    fn intersect(a: &Rect, b: &Rect) -> bool {
        a.left.max(b.left) < a.right.min(b.right) && a.top.max(b.top) < a.bottom.min(b.bottom)
    }

    fn rc(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    fn cmd_bytes(map: u32, pid: u32, d: &Data, pad: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(map.to_le_bytes());
        b.extend(pid.to_le_bytes());
        b.extend(d.hwnd.to_le_bytes());
        b.extend(d.callback.to_le_bytes());
        b.extend(d.edge.to_le_bytes());
        for v in [d.rc.left, d.rc.top, d.rc.right, d.rc.bottom] {
            b.extend(v.to_le_bytes());
        }
        b.extend(pad.to_le_bytes());
        b.extend(d.lparam.to_le_bytes());
        b
    }

    fn data(hwnd: u32, edge: u32, r: Rect) -> Data {
        Data {
            hwnd,
            callback: 0x8000,
            edge,
            rc: r,
            lparam: 0,
        }
    }

    const TB: Rect = Rect {
        left: 0,
        top: 767,
        right: 1024,
        bottom: 768,
    };

    #[test]
    fn parse_reads_every_offset_and_only_48_bytes() {
        let d = Data {
            hwnd: 0xcccc_cccc,
            callback: 0x8001,
            edge: ABE_RIGHT,
            rc: rc(-5, 6, 1024, 768),
            lparam: 0x1122_3344_5566_7788,
        };
        let b = cmd_bytes(0x44, 0x20, &d, 0xdead_beef);
        assert_eq!(b.len(), CMD_SIZE);
        assert_eq!(
            parse(&b),
            Some(Cmd {
                return_map: 0x44,
                return_process: 0x20,
                data: d
            })
        );
        assert_eq!(parse(&b[..47]), None);
        assert_eq!(parse(&[b.as_slice(), &[0]].concat()), None);
        assert_eq!(parse(&[]), None);
    }

    #[test]
    fn encode_matches_the_response_layout() {
        let d = Data {
            hwnd: 0xcccc_cccc,
            callback: 7,
            edge: ABE_BOTTOM,
            rc: rc(1, 2, 3, 4),
            lparam: u64::MAX,
        };
        let b = encode(1, &d);
        assert_eq!(&b[..8], &1u64.to_le_bytes());
        // the response's data has the command's layout at the same offset: parse reads it back
        let mut as_cmd = b;
        as_cmd[..8].fill(0);
        assert_eq!(parse(&as_cmd).unwrap().data, d);
        assert_eq!(&b[36..40], &[0; 4], "padding is zero");
        assert_eq!(&b[8..12], &[0xcc; 4], "hwnd echoed as the raw 32 bits");
    }

    #[test]
    fn new_registers_once_and_up_to_the_cap() {
        let mut bars = Bars::default();
        let mut d = data(10, 0, Rect::default());
        assert_eq!(bars.handle(ABM_NEW, &mut d, TB).result, 1);
        assert_eq!(bars.handle(ABM_NEW, &mut d, TB).result, 0, "duplicate");
        for h in 11..(10 + MAX_BARS as u32) {
            assert_eq!(
                bars.handle(ABM_NEW, &mut data(h, 0, Rect::default()), TB)
                    .result,
                1
            );
        }
        assert_eq!(bars.len(), MAX_BARS);
        assert_eq!(
            bars.handle(ABM_NEW, &mut data(999, 0, Rect::default()), TB)
                .result,
            0
        );
        assert_eq!(bars.len(), MAX_BARS);
    }

    #[test]
    fn clip_uses_only_earlier_bars_with_reserved_space() {
        let mut bars = Bars::default();
        for h in [1, 2, 3] {
            bars.handle(ABM_NEW, &mut data(h, 0, Rect::default()), TB);
        }
        // 1 registered but no space reserved yet: nothing to clip against
        let mut q = data(2, ABE_BOTTOM, rc(0, 758, 1024, 768));
        bars.handle(ABM_QUERYPOS, &mut q, TB);
        assert_eq!(q.rc, rc(0, 758, 1024, 768));
        bars.handle(
            ABM_SETPOS,
            &mut data(1, ABE_BOTTOM, rc(0, 753, 1024, 768)),
            TB,
        );
        let mut q = data(2, ABE_BOTTOM, rc(0, 758, 1024, 768));
        bars.handle(ABM_QUERYPOS, &mut q, TB);
        assert_eq!(
            q.rc,
            rc(0, 758, 1024, 753),
            "bottom moved to the earlier bar's top"
        );
        // a bar never clips against later ones
        let mut q = data(1, ABE_BOTTOM, rc(0, 753, 1024, 768));
        bars.handle(ABM_QUERYPOS, &mut q, TB);
        assert_eq!(q.rc, rc(0, 753, 1024, 768));
        // every edge
        let mut b = Bars::default();
        for (h, e, r) in [
            (1, ABE_LEFT, rc(0, 0, 10, 768)),
            (2, ABE_TOP, rc(0, 0, 1024, 20)),
            (3, ABE_RIGHT, rc(1000, 0, 1024, 768)),
            (4, ABE_BOTTOM, rc(0, 740, 1024, 768)),
        ] {
            b.handle(ABM_NEW, &mut data(h, 0, Rect::default()), TB);
            b.handle(ABM_SETPOS, &mut data(h, e, r), TB);
        }
        let mut q = data(77, ABE_TOP, rc(-100, -100, 2000, 2000));
        assert_eq!(
            b.handle(ABM_QUERYPOS, &mut q, TB).result,
            1,
            "unregistered: all bars"
        );
        assert_eq!(q.rc, rc(10, 20, 1000, 740));
        // an invalid edge on QUERYPOS still clips (Wine only warns)
        let mut q = data(77, 9, rc(0, 0, 1024, 768));
        assert_eq!(b.handle(ABM_QUERYPOS, &mut q, TB).result, 1);
        assert_eq!(q.rc, rc(10, 20, 1000, 740));
    }

    #[test]
    fn setpos_reserves_the_clipped_rect_and_notifies_only_on_change() {
        let mut bars = Bars::default();
        for h in [1, 2] {
            bars.handle(ABM_NEW, &mut data(h, 0, Rect::default()), TB);
        }
        let o = bars.handle(ABM_SETPOS, &mut data(2, ABE_TOP, rc(0, 0, 1024, 15)), TB);
        assert_eq!(o.notify, vec![(1, 0x8000, ABN_POSCHANGED)]);
        let o = bars.handle(ABM_SETPOS, &mut data(2, ABE_TOP, rc(0, 0, 1024, 15)), TB);
        assert_eq!(
            o,
            Outcome {
                result: 1,
                notify: vec![]
            },
            "same rect: nobody told"
        );
        bars.handle(ABM_SETPOS, &mut data(1, ABE_TOP, rc(0, 0, 1024, 30)), TB);
        // 2's proposal is clipped by 1 (earlier); compared with its stored rect after clipping
        let mut d = data(2, ABE_TOP, rc(0, 0, 1024, 15));
        let o = bars.handle(ABM_SETPOS, &mut d, TB);
        assert_eq!(d.rc, rc(0, 30, 1024, 15));
        assert_eq!(o.notify.len(), 1);
        let mut d = data(2, ABE_TOP, rc(0, 0, 1024, 15));
        assert!(
            bars.handle(ABM_SETPOS, &mut d, TB).notify.is_empty(),
            "clipped rect unchanged"
        );
    }

    #[test]
    fn setpos_with_a_bad_edge_or_unregistered_answers_true_and_stores_nothing() {
        let mut bars = Bars::default();
        bars.handle(ABM_NEW, &mut data(1, 0, Rect::default()), TB);
        let o = bars.handle(ABM_SETPOS, &mut data(1, 4, rc(0, 0, 1024, 50)), TB);
        assert_eq!(
            o,
            Outcome {
                result: 1,
                notify: vec![]
            }
        );
        let o = bars.handle(ABM_SETPOS, &mut data(5, ABE_TOP, rc(0, 0, 1024, 50)), TB);
        assert_eq!(
            o,
            Outcome {
                result: 1,
                notify: vec![]
            }
        );
        assert_eq!(bars.len(), 1);
        let mut q = data(9, ABE_TOP, rc(0, 0, 1024, 768));
        bars.handle(ABM_QUERYPOS, &mut q, TB);
        assert_eq!(q.rc, rc(0, 0, 1024, 768), "nothing reserved");
    }

    #[test]
    fn remove_notifies_the_others_and_unknown_windows_answer_true() {
        let mut bars = Bars::default();
        for h in [1, 2, 3] {
            bars.handle(ABM_NEW, &mut data(h, 0, Rect::default()), TB);
        }
        let o = bars.handle(ABM_REMOVE, &mut data(2, 0, Rect::default()), TB);
        assert_eq!(o.result, 1);
        assert_eq!(
            o.notify,
            vec![(1, 0x8000, ABN_POSCHANGED), (3, 0x8000, ABN_POSCHANGED)]
        );
        let o = bars.handle(ABM_REMOVE, &mut data(2, 0, Rect::default()), TB);
        assert_eq!(
            o,
            Outcome {
                result: 1,
                notify: vec![]
            }
        );
        assert_eq!(bars.windows(), vec![1, 3]);
    }

    #[test]
    fn prune_drops_dead_bars_and_notifies_only_for_freed_space() {
        let mut bars = Bars::default();
        for h in [1, 2, 3] {
            bars.handle(ABM_NEW, &mut data(h, 0, Rect::default()), TB);
        }
        bars.handle(
            ABM_SETPOS,
            &mut data(1, ABE_BOTTOM, rc(0, 700, 1024, 768)),
            TB,
        );
        assert!(bars.prune(|h| h != 2).is_empty(), "2 reserved nothing");
        assert_eq!(bars.windows(), vec![1, 3]);
        assert_eq!(bars.prune(|h| h != 1), vec![(3, 0x8000, ABN_POSCHANGED)]);
        assert_eq!(bars.windows(), vec![3]);
        assert!(bars.prune(|_| true).is_empty());
        // dead bars never fill the cap when pruned before ABM_NEW
        let mut full = Bars::default();
        for h in 0..MAX_BARS as u32 {
            full.handle(ABM_NEW, &mut data(h, 0, Rect::default()), TB);
        }
        full.prune(|h| h != 5);
        assert_eq!(
            full.handle(ABM_NEW, &mut data(500, 0, Rect::default()), TB)
                .result,
            1
        );
    }

    #[test]
    fn taskbar_state_and_stubs_answer_as_wine() {
        let mut bars = Bars::default();
        let mut d = Data {
            hwnd: 0xcccc_cccc,
            callback: 0xcccc_cccc,
            edge: 0xcccc_cccc,
            rc: rc(-1, -1, -1, -1),
            lparam: 0,
        };
        assert_eq!(taskbar(1024, 768), TB);
        assert_eq!(bars.handle(ABM_GETTASKBARPOS, &mut d, TB).result, 1);
        assert_eq!((d.rc, d.edge, d.hwnd), (TB, ABE_BOTTOM, 0xcccc_cccc));
        let mut d = data(1, 0, Rect::default());
        assert_eq!(
            bars.handle(ABM_GETSTATE, &mut d, TB).result,
            ABS_ALWAYSONTOP | ABS_AUTOHIDE
        );
        assert_eq!(bars.handle(ABM_GETAUTOHIDEBAR, &mut d, TB).result, 0);
        for m in [ABM_ACTIVATE, ABM_SETAUTOHIDEBAR, ABM_WINDOWPOSCHANGED] {
            assert_eq!(bars.handle(m, &mut d, TB).result, 1);
        }
        for m in [10, 11, 12, 0x1_0000, usize::MAX] {
            assert_eq!(bars.handle(m, &mut d, TB).result, 0);
        }
        assert_eq!(bars.len(), 0);
    }

    /// Wine's shell32 test_setpos (dlls/shell32/tests/appbar.c:205-362) as a pure sequence: each
    /// bar answers ABN_POSCHANGED as testwindow_setpos does, until nobody is told any more.
    #[test]
    fn wine_test_setpos_replayed() {
        let (w, h) = (1024, 768);
        struct T {
            hwnd: u32,
            on: bool,
            edge: u32,
            desired: Rect,
            got: Rect,
        }
        let mut t = [10, 20, 30].map(|hwnd| T {
            hwnd,
            on: false,
            edge: 0,
            desired: Rect::default(),
            got: Rect::default(),
        });
        let mut bars = Bars::default();
        fn setpos(bars: &mut Bars, t: &mut T) -> Vec<Notify> {
            let mut d = data(t.hwnd, t.edge, t.desired);
            assert_eq!(bars.handle(ABM_QUERYPOS, &mut d, TB).result, 1);
            let ds = t.desired;
            match t.edge {
                ABE_BOTTOM => {
                    assert_eq!(ds.top, d.rc.top);
                    d.rc.top = d.rc.bottom - (ds.bottom - ds.top);
                }
                ABE_LEFT => {
                    assert_eq!(ds.right, d.rc.right);
                    d.rc.right = d.rc.left + (ds.right - ds.left);
                }
                ABE_RIGHT => {
                    assert_eq!(ds.left, d.rc.left);
                    d.rc.left = d.rc.right - (ds.right - ds.left);
                }
                _ => {
                    assert_eq!(ds.bottom, d.rc.bottom);
                    d.rc.bottom = d.rc.top + (ds.bottom - ds.top);
                }
            }
            let o = bars.handle(ABM_SETPOS, &mut d, TB);
            assert_eq!(o.result, 1);
            t.got = d.rc;
            o.notify
        }
        fn settle(bars: &mut Bars, t: &mut [T; 3], mut q: Vec<Notify>) {
            let mut steps = 0;
            while let Some((hwnd, msg, wp)) = q.first().copied() {
                q.remove(0);
                assert_eq!((msg, wp), (0x8000, ABN_POSCHANGED));
                steps += 1;
                assert!(steps < 100, "notifications never settle");
                if let Some(i) = t.iter().position(|x| x.hwnd == hwnd && x.on) {
                    q.extend(setpos(bars, &mut t[i]));
                }
            }
        }
        fn apart(t: &[T; 3]) {
            for i in 0..3 {
                for j in i + 1..3 {
                    if t[i].on && t[j].on {
                        assert!(
                            !intersect(&t[i].got, &t[j].got),
                            "{:?} / {:?}",
                            t[i].got,
                            t[j].got
                        );
                    }
                }
            }
        }
        let new = |bars: &mut Bars, hwnd| {
            let mut d = data(hwnd, 0, Rect::default());
            bars.handle(ABM_NEW, &mut d, TB).result
        };
        assert_eq!(new(&mut bars, 10), 1);
        assert_eq!(new(&mut bars, 10), 0);
        let place = |bars: &mut Bars, t: &mut [T; 3], i: usize, edge: u32, r: Rect| {
            t[i].on = true;
            t[i].edge = edge;
            t[i].desired = r;
            let q = setpos(bars, &mut t[i]);
            settle(bars, t, q);
            apart(t);
        };
        place(&mut bars, &mut t, 0, ABE_BOTTOM, rc(0, h - 15, w, h));
        assert_eq!(new(&mut bars, 20), 1);
        place(&mut bars, &mut t, 1, ABE_BOTTOM, rc(0, h - 10, w, h));
        place(&mut bars, &mut t, 0, ABE_BOTTOM, rc(0, h - 20, w, h));
        assert_eq!(new(&mut bars, 30), 1);
        place(&mut bars, &mut t, 2, ABE_BOTTOM, rc(0, h - 10, w, h));
        place(&mut bars, &mut t, 2, ABE_RIGHT, rc(w - 15, 0, w, h));
        place(&mut bars, &mut t, 1, ABE_TOP, rc(0, 0, w, 15));
        place(&mut bars, &mut t, 1, ABE_BOTTOM, rc(0, h - 10, w, h));
        let expected_bottom = t[0].got.bottom.max(t[1].got.bottom);
        assert!(
            t[0].got.bottom > t[1].got.bottom,
            "windows[0] lower than windows[1]"
        );
        let o = bars.handle(ABM_REMOVE, &mut data(10, 0, Rect::default()), TB);
        assert_eq!(o.result, 1);
        t[0].on = false;
        settle(&mut bars, &mut t, o.notify);
        assert_eq!(t[1].got.bottom, expected_bottom, "windows[1] moved down");
        apart(&t);
        for (i, hwnd) in [(1, 20), (2, 30)] {
            t[i].on = false;
            assert_eq!(
                bars.handle(ABM_REMOVE, &mut data(hwnd, 0, Rect::default()), TB)
                    .result,
                1
            );
        }
        assert_eq!(bars.len(), 0);
    }
}
