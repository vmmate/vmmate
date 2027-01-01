//! Where a composition swap chain's Present lands (platform-free, host-tested; used by
//! `com/composition.rs`): the compositor's source rectangle (buffer pixels) and destination
//! rectangle (target client pixels), clamped, Stretch None.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

/// left, top, right, bottom.
pub type Rect = (i32, i32, i32, i32);

/// What a Present shows: `src` (x, y, w, h) of the buffer at client position (`dx`, `dy`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub sx: u32,
    pub sy: u32,
    pub w: u32,
    pub h: u32,
    pub dx: u32,
    pub dy: u32,
}

impl Place {
    /// The buffer itself can be presented (it is exactly the visible part, at the origin).
    pub fn whole(&self, bw: u32, bh: u32) -> bool {
        (self.sx, self.sy, self.dx, self.dy, self.w, self.h) == (0, 0, 0, 0, bw, bh)
    }

    /// The placement covers the whole `cw` x `ch` client area with no offset or uncovered strip.
    pub fn covers(&self, cw: u32, ch: u32) -> bool {
        cw > 0 && ch > 0 && self.dx == 0 && self.dy == 0 && self.w >= cw && self.h >= ch
    }
}

/// Per-window use count of composition swap chains directly covering a window's client area.
/// Prevents an old swap chain's unmark from clearing a replacement chain's mark on the same HWND.
#[derive(Default)]
pub struct Marks {
    counts: BTreeMap<isize, u32>,
}

impl Marks {
    pub const fn new() -> Self {
        Self {
            counts: BTreeMap::new(),
        }
    }

    /// Count one marking swap chain on `h`; returns true when the count goes 0 -> 1.
    pub fn add(&mut self, h: isize) -> bool {
        let n = self.counts.entry(h).or_insert(0);
        let first = *n == 0;
        *n = n.saturating_add(1);
        first
    }

    /// Drop one marking swap chain on `h`; returns true when the count goes 1 -> 0.
    pub fn remove(&mut self, h: isize) -> bool {
        let Entry::Occupied(mut e) = self.counts.entry(h) else {
            return false;
        };
        if *e.get() <= 1 {
            e.remove();
            true
        } else {
            *e.get_mut() -= 1;
            false
        }
    }
}

/// Whether `src` and `dst` present the whole `bw` x `bh` buffer unoffset at the client
/// origin: both start at `(0, 0)` and cover the buffer (they may be larger: the compositor's
/// natural-size placement is open-ended).
/// Such a Present goes out as the whole buffer with `SCALE_NONE` (0), cropped by the client.
pub fn direct(bw: u32, bh: u32, src: Rect, dst: Rect) -> bool {
    let (Ok(w), Ok(h)) = (i32::try_from(bw), i32::try_from(bh)) else {
        return false;
    };
    let covers = |r: Rect| (r.0, r.1) == (0, 0) && r.2 >= w && r.3 >= h;
    w > 0 && h > 0 && covers(src) && covers(dst)
}

/// The visible part of a `bw` x `bh` buffer shown with `src` / `dst` in a `cw` x `ch`
/// client area: both rectangles clamped (src to the buffer, dst to the client) and the
/// copy sized to the smaller of the two (Stretch None: no scaling). None: nothing visible.
pub fn place(bw: u32, bh: u32, cw: u32, ch: u32, src: Rect, dst: Rect) -> Option<Place> {
    let clamp =
        |(left, top, right, bottom): Rect, w: u32, h: u32| -> Option<(u32, u32, u32, u32)> {
            let (w, h) = (w.min(i32::MAX as u32) as i32, h.min(i32::MAX as u32) as i32);
            let l = left.clamp(0, w);
            let t = top.clamp(0, h);
            let rr = right.clamp(l, w);
            let b = bottom.clamp(t, h);
            (rr > l && b > t).then(|| (l as u32, t as u32, (rr - l) as u32, (b - t) as u32))
        };
    let (sx, sy, sw, sh) = clamp(src, bw, bh)?;
    let (dx, dy, dw, dh) = clamp(dst, cw, ch)?;
    Some(Place {
        sx,
        sy,
        w: sw.min(dw),
        h: sh.min(dh),
        dx,
        dy,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(l: i32, t: i32, rr: i32, b: i32) -> Rect {
        (l, t, rr, b)
    }

    #[test]
    fn whole_buffer_at_the_origin_is_presented_itself() {
        let p = place(200, 100, 200, 100, r(0, 0, 200, 100), r(0, 0, 200, 100)).unwrap();
        assert!(p.whole(200, 100));
    }

    #[test]
    fn a_pooled_buffer_larger_than_the_control_shows_its_top_left_corner() {
        // A 1024x1024 pooled swap chain in a 640x480 control, Stretch None, 0/0
        let p = place(1024, 1024, 640, 480, r(0, 0, 640, 480), r(0, 0, 640, 480)).unwrap();
        assert_eq!(
            p,
            Place {
                sx: 0,
                sy: 0,
                w: 640,
                h: 480,
                dx: 0,
                dy: 0
            }
        );
        assert!(!p.whole(1024, 1024));
    }

    #[test]
    fn rectangles_are_clamped_to_the_buffer_and_the_client() {
        // src past the buffer, dst past the client and offset
        let p = place(100, 50, 80, 40, r(-5, -5, 500, 500), r(10, 5, 900, 900)).unwrap();
        assert_eq!((p.sx, p.sy, p.dx, p.dy), (0, 0, 10, 5));
        assert_eq!(
            (p.w, p.h),
            (70, 35),
            "the smaller of src (100x50) and dst (70x35)"
        );
    }

    #[test]
    fn nothing_visible_is_none() {
        assert!(place(100, 100, 0, 0, r(0, 0, 100, 100), r(0, 0, 100, 100)).is_none());
        assert!(place(100, 100, 50, 50, r(0, 0, 0, 0), r(0, 0, 50, 50)).is_none());
        assert!(place(100, 100, 50, 50, r(0, 0, 10, 10), r(60, 60, 70, 70)).is_none());
    }

    #[test]
    fn direct_requires_whole_buffer_at_origin() {
        assert!(direct(640, 480, r(0, 0, 640, 480), r(0, 0, 640, 480)));
        let open = r(0, 0, 1 << 24, 1 << 24);
        assert!(direct(640, 480, open, open), "natural size, any buffer");
        assert!(!direct(640, 480, open, r(9, 0, 1 << 24, 1 << 24)));
        assert!(!direct(0, 480, r(0, 0, 0, 480), r(0, 0, 0, 480)));
        assert!(!direct(640, 0, r(0, 0, 640, 0), r(0, 0, 640, 0)));
        assert!(!direct(640, 480, r(0, 0, 640, 480), r(1, 0, 641, 480)));
        assert!(!direct(640, 480, r(0, 0, 640, 480), r(0, 1, 640, 481)));
        assert!(!direct(640, 480, r(1, 0, 640, 480), r(0, 0, 640, 480)));
        assert!(!direct(1024, 1024, r(0, 0, 640, 480), r(0, 0, 640, 480)));
        assert!(!direct(640, 480, r(0, 0, 640, 480), r(0, 0, 320, 240)));
        assert!(!direct(u32::MAX, 480, r(0, 0, -1, 480), r(0, 0, -1, 480)));
    }

    #[test]
    fn covers_requires_origin_and_full_client() {
        let p = place(1024, 1024, 640, 480, r(0, 0, 640, 480), r(0, 0, 640, 480)).unwrap();
        assert!(p.covers(640, 480));
        assert!(p.covers(320, 240));
        assert!(!p.covers(641, 480));
        assert!(!p.covers(640, 481));
        assert!(!p.covers(0, 480));
        assert!(!p.covers(640, 0));

        // Offset placement does not cover even when dst extends past the client.
        let off_x = place(640, 480, 640, 480, r(0, 0, 640, 480), r(1, 0, 641, 480)).unwrap();
        assert!(!off_x.covers(640, 480));
        let off_y = place(640, 480, 640, 480, r(0, 0, 640, 480), r(0, 1, 640, 481)).unwrap();
        assert!(!off_y.covers(640, 480));
        let off_raw = Place {
            sx: 0,
            sy: 0,
            w: 640,
            h: 480,
            dx: 1,
            dy: 0,
        };
        assert!(!off_raw.covers(640, 480));

        // Smaller buffer than the client does not cover.
        let small = place(320, 480, 640, 480, r(0, 0, 320, 480), r(0, 0, 640, 480)).unwrap();
        assert!(!small.covers(640, 480));
    }

    #[test]
    fn marks_counts_overlapping_swap_chains() {
        let mut m = Marks::default();
        assert!(!m.remove(0x100), "removing an unknown handle is a no-op");

        // Old chain and new chain on the same window: removing the old keeps it marked.
        assert!(m.add(0x100));
        assert!(!m.add(0x100));
        assert!(!m.remove(0x100));
        assert!(m.remove(0x100));
        assert!(!m.remove(0x100), "entry was dropped at zero");

        // Re-marking after zero transitions 0 -> 1 again; separate windows are independent.
        assert!(m.add(0x100));
        assert!(m.add(0x200));
        assert!(m.remove(0x100));
        assert!(m.remove(0x200));
    }
}
