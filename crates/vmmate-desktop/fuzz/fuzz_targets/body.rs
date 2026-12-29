// The appbar fuzz body, shared by the libFuzzer target (appbar_msg.rs) and the i686 driver
// (tests/fuzz32.rs). Expects `crate::appbar` (src/appbar.rs).

use crate::appbar::{self, Bars, CMD_SIZE, Data, MAX_BARS, Rect};

/// The whole input as one payload, then the input as a command sequence: each step is one byte
/// for the message (low 4 bits; 0xf: a prune with the next byte as a mask of live windows) and
/// a payload of CMD_SIZE bytes. Window handles are folded onto 16 values so that bars collide.
pub fn run(data: &[u8]) {
    if let Some(cmd) = appbar::parse(data) {
        let mut b = appbar::encode(0, &cmd.data);
        b[..8].copy_from_slice(&data[..8]);
        assert_eq!(appbar::parse(&b).unwrap().data, cmd.data, "encode/parse round trip");
    }
    let mut bars = Bars::default();
    let taskbar = appbar::taskbar(1024, 768);
    let mut rest = data;
    while let Some((&op, tail)) = rest.split_first() {
        if op & 0xf == 0xf {
            let Some((&mask, tail)) = tail.split_first() else {
                break;
            };
            let before = bars.windows();
            let notify = bars.prune(|h| mask & (1 << (h % 8)) != 0);
            for (h, _, wp) in &notify {
                assert!(bars.windows().contains(h) && *wp == appbar::ABN_POSCHANGED);
            }
            assert!(bars.windows().iter().all(|h| before.contains(h)));
            rest = tail;
            continue;
        }
        if tail.len() < CMD_SIZE {
            break;
        }
        let (payload, tail) = tail.split_at(CMD_SIZE);
        rest = tail;
        let Some(cmd) = appbar::parse(payload) else {
            unreachable!("CMD_SIZE bytes always parse");
        };
        let mut d: Data = cmd.data;
        d.hwnd %= 16;
        let asked = d;
        let msg = (op & 0xf) as usize;
        let o = bars.handle(msg, &mut d, taskbar);
        assert!(bars.windows().len() <= MAX_BARS);
        assert!(o.result <= 3, "answers are 0, 1 or GETSTATE's flags");
        for (h, _, _) in &o.notify {
            assert_ne!(*h, d.hwnd, "a bar is never told about its own change");
        }
        if msg == appbar::ABM_QUERYPOS || msg == appbar::ABM_SETPOS {
            let (a, r): (Rect, Rect) = (asked.rc, d.rc);
            assert!(r.left >= a.left && r.top >= a.top && r.right <= a.right && r.bottom <= a.bottom);
        }
        if msg != appbar::ABM_GETTASKBARPOS {
            assert_eq!((d.hwnd, d.callback, d.lparam), (asked.hwnd, asked.callback, asked.lparam));
        }
    }
}
