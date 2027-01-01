//! The platform-free part of the compositor (host-tested): how a surface brush places its
//! surface in a sprite visual, which swap chain shows where after a commit, and the checks on
//! app-controlled values.

use std::collections::HashMap;
use std::hash::Hash;

/// Coordinates beyond this are clamped (f32 is exact for integers up to 2^24).
pub const MAX_COORD: f32 = 16_777_216.0;
/// Children per container visual.
pub const MAX_CHILDREN: usize = 65_536;
/// Depth of a visual tree walked by a commit (deeper visuals are not shown).
pub const MAX_DEPTH: usize = 256;

/// An app-supplied coordinate made usable: NaN and infinities become 0, the rest is clamped.
pub fn sane(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-MAX_COORD, MAX_COORD)
    } else {
        0.0
    }
}

/// A size component: as [`sane`], negative = 0.
pub fn sane_len(v: f32) -> f32 {
    sane(v).max(0.0)
}

/// CompositionStretch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Stretch {
    None,
    Fill,
    #[default]
    Uniform,
    UniformToFill,
}

impl Stretch {
    pub fn from_raw(v: i32) -> Option<Self> {
        Some(match v {
            0 => Self::None,
            1 => Self::Fill,
            2 => Self::Uniform,
            3 => Self::UniformToFill,
            _ => return None,
        })
    }

    pub fn raw(self) -> i32 {
        match self {
            Self::None => 0,
            Self::Fill => 1,
            Self::Uniform => 2,
            Self::UniformToFill => 3,
        }
    }
}

/// A Win32 RECT (pixels).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Which part of the surface shows where in the target (pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub src: Rect,
    pub dst: Rect,
}

fn px(v: f64) -> i32 {
    v.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

/// Where a `surface` (w, h pixels) shows through a surface brush (`stretch`, alignment ratios
/// `h`/`v`) painting a visual of `size` at `origin` (target pixels): the content is scaled as
/// the stretch mode says, aligned in the visual by the ratios (0 = left/top, 1 = right/bottom)
/// and clipped to the visual's bounds. None when nothing shows.
pub fn place(
    origin: (f32, f32),
    size: (f32, f32),
    surface: (u32, u32),
    stretch: Stretch,
    h: f32,
    v: f32,
) -> Option<Placement> {
    let (vw, vh) = (sane_len(size.0) as f64, sane_len(size.1) as f64);
    let (sw, sh) = (surface.0 as f64, surface.1 as f64);
    if vw <= 0.0 || vh <= 0.0 || sw <= 0.0 || sh <= 0.0 {
        return None;
    }
    let (cw, ch) = match stretch {
        Stretch::None => (sw, sh),
        Stretch::Fill => (vw, vh),
        Stretch::Uniform | Stretch::UniformToFill => {
            let (a, b) = (vw / sw, vh / sh);
            let k = if stretch == Stretch::Uniform {
                a.min(b)
            } else {
                a.max(b)
            };
            (sw * k, sh * k)
        }
    };
    let ratio = |r: f32| sane(r).clamp(0.0, 1.0) as f64;
    let (cx, cy) = ((vw - cw) * ratio(h), (vh - ch) * ratio(v));
    let (x0, x1) = (cx.max(0.0), (cx + cw).min(vw));
    let (y0, y1) = (cy.max(0.0), (cy + ch).min(vh));
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    let (kx, ky) = (sw / cw, sh / ch);
    let src = Rect {
        left: px((x0 - cx) * kx),
        top: px((y0 - cy) * ky),
        right: px((x1 - cx) * kx),
        bottom: px((y1 - cy) * ky),
    };
    let (ox, oy) = (sane(origin.0) as f64, sane(origin.1) as f64);
    let dst = Rect {
        left: px(ox + x0),
        top: px(oy + y0),
        right: px(ox + x1),
        bottom: px(oy + y1),
    };
    (src.left < src.right && src.top < src.bottom && dst.left < dst.right && dst.top < dst.bottom)
        .then_some(Placement { src, dst })
}

/// Natural-size placement of a visual's content at `origin` (DirectComposition v1: no scaling,
/// no clip). The rectangles are open-ended to the right and bottom: the swap chain clamps them
/// to its buffer and the window, so a ResizeBuffers without another Commit shows whole, as on
/// Windows. Content left of or above the window is cropped, not moved.
pub fn place_natural(origin: (f32, f32)) -> Placement {
    let end = MAX_COORD as i32;
    let (x, y) = (px(sane(origin.0) as f64), px(sane(origin.1) as f64));
    Placement {
        src: Rect {
            left: (-x).max(0),
            top: (-y).max(0),
            right: end,
            bottom: end,
        },
        dst: Rect {
            left: x.max(0),
            top: y.max(0),
            right: end,
            bottom: end,
        },
    }
}

/// Whether `VMMATE_DCOMP_DEVICE` enables `DCompositionCreateDevice` (on unless exactly `"0"`).
pub fn dcomp_device_on(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Whether a 3x2 matrix `[m11, m12, m21, m22, dx, dy]` is the identity or a pure 2D
/// translation; returns its sanitised `(dx, dy)` offset if so.
pub fn pure_translation(m: [f32; 6]) -> Option<(f32, f32)> {
    if m[0] == 1.0 && m[1] == 0.0 && m[2] == 0.0 && m[3] == 1.0 {
        Some((sane(m[4]), sane(m[5])))
    } else {
        None
    }
}

/// Z-order insertion position for `IDCompositionVisual::AddVisual(visual, insertAbove,
/// referenceVisual)`.
///
/// With a reference: right above or right below it. Without one, `insertAbove == FALSE` means
/// "below no other visual", so on top of all children (Chromium's `DCLayerTree` relies on it),
/// and TRUE at the bottom:
/// - `reference == Some(r), insert_above == true`  -> immediately above `r` (`Insert::Above(r)`)
/// - `reference == Some(r), insert_above == false` -> immediately below `r` (`Insert::Below(r)`)
/// - `reference == None,    insert_above == true`  -> below all existing children (`Insert::Bottom`)
/// - `reference == None,    insert_above == false` -> above all existing children (`Insert::Top`)
pub fn add_visual_insert<K>(insert_above: bool, reference: Option<K>) -> Insert<K> {
    match (reference, insert_above) {
        (Some(r), true) => Insert::Above(r),
        (Some(r), false) => Insert::Below(r),
        (None, true) => Insert::Bottom,
        (None, false) => Insert::Top,
    }
}

/// One swap chain shown in one target after a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub hwnd: isize,
    pub at: Placement,
}

/// The order a commit applies its changes in: what shows now first, then what goes. A window
/// whose picture moves to another swap chain (Paint.NET, every picture) is then never without
/// one, which would make win32u repaint it (docs/designs/composition.md section 10).
pub fn apply_order<K>(
    set: Vec<(K, Shown)>,
    detach: Vec<K>,
) -> impl Iterator<Item = (K, Option<Shown>)> {
    set.into_iter()
        .map(|(k, s)| (k, Some(s)))
        .chain(detach.into_iter().map(|k| (k, None)))
}

/// A commit's result: (shown now, to set, to detach).
pub type Diff<K> = (HashMap<K, Shown>, Vec<(K, Shown)>, Vec<K>);

/// The calls a commit makes: (swap chain, where it shows now) for every swap chain that is new
/// or moved, and the swap chains to detach (shown before, not now). `now` is in tree order;
/// a swap chain painted twice shows where it was painted last.
pub fn diff<K: Eq + Hash + Copy>(before: &HashMap<K, Shown>, now: &[(K, Shown)]) -> Diff<K> {
    let mut next: HashMap<K, Shown> = HashMap::with_capacity(now.len());
    let mut order = Vec::with_capacity(now.len());
    for &(k, s) in now {
        if next.insert(k, s).is_none() {
            order.push(k);
        }
    }
    let set = order
        .into_iter()
        .filter_map(|k| {
            let s = next[&k];
            (before.get(&k) != Some(&s)).then_some((k, s))
        })
        .collect();
    let detach = before
        .keys()
        .filter(|k| !next.contains_key(k))
        .copied()
        .collect();
    (next, set, detach)
}

/// The swap chains shown in window `hwnd`.
pub fn shown_in<K: Eq + Hash + Copy>(shown: &HashMap<K, Shown>, hwnd: isize) -> Vec<K> {
    shown
        .iter()
        .filter(|(_, s)| s.hwnd == hwnd)
        .map(|(&k, _)| k)
        .collect()
}

/// Whether making `child` a child of `container` would make a visual its own ancestor:
/// `parent_of` walks up from `container` (bounded: a chain longer than [`MAX_DEPTH`] counts
/// as a cycle).
pub fn would_cycle<K: Eq + Copy>(
    child: K,
    container: K,
    parent_of: impl Fn(K) -> Option<K>,
) -> bool {
    let mut at = Some(container);
    for _ in 0..=MAX_DEPTH {
        match at {
            None => return false,
            Some(v) if v == child => return true,
            Some(v) => at = parent_of(v),
        }
    }
    true
}

/// Where to insert into a child list (VisualCollection).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Insert<K> {
    Top,
    Bottom,
    Above(K),
    Below(K),
}

/// The index `child` goes to in `list` (bottom = index 0, drawn first), None when the sibling
/// is not in the list or the list is full.
pub fn insert_index<K: Eq + Copy>(list: &[K], at: Insert<K>) -> Option<usize> {
    if list.len() >= MAX_CHILDREN {
        return None;
    }
    let pos = |s: K| list.iter().position(|&x| x == s);
    Some(match at {
        Insert::Top => list.len(),
        Insert::Bottom => 0,
        Insert::Above(s) => pos(s)? + 1,
        Insert::Below(s) => pos(s)?,
    })
}

/// Recognised class names (DllGetActivationFactory).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Factory {
    Controller,
    Compositor,
}

pub fn factory_for(name: &[u16]) -> Option<Factory> {
    let s = String::from_utf16(name).ok()?;
    match s.as_str() {
        "Windows.UI.Composition.Core.CompositorController" => Some(Factory::Controller),
        "Windows.UI.Composition.Compositor" => Some(Factory::Compositor),
        _ => None,
    }
}

/// Drops `items` without recursion: an item whose own drop releases more items (a visual's
/// children) hands them to [`drop_flat`] again, which, while an outer call on this thread is
/// draining `queue`, only queues them. So tearing down a tree of any depth (an app can nest
/// visuals as deep as it likes: insert only bounds the depth a commit walks) uses a constant
/// amount of stack, not one frame chain per level.
pub fn drop_flat<T: 'static>(
    items: Vec<T>,
    queue: &'static std::thread::LocalKey<std::cell::RefCell<Option<Vec<T>>>>,
) {
    // `try_with`: an item released while this thread's locals are torn down (no queue
    // any more) is dropped plainly, recursing, instead of panicking (panic = abort).
    let mut items = Some(items);
    let outer = queue.try_with(|q| {
        let items = items.take().unwrap_or_default();
        let mut q = q.borrow_mut();
        match q.as_mut() {
            Some(pending) => {
                pending.extend(items);
                None
            }
            None => {
                *q = Some(Vec::new());
                Some(items)
            }
        }
    });
    let Ok(Some(mut batch)) = outer else {
        drop(items);
        return;
    };
    loop {
        // dropped outside the borrow: an item's drop calls back in
        drop(std::mem::take(&mut batch));
        batch = queue
            .try_with(|q| {
                let mut q = q.borrow_mut();
                match q.as_mut().map(std::mem::take) {
                    Some(next) if !next.is_empty() => next,
                    _ => {
                        *q = None;
                        Vec::new()
                    }
                }
            })
            .unwrap_or_default();
        if batch.is_empty() {
            return;
        }
    }
}

/// Owners of reusable handles (a compositor's notification window, keyed by its HWND value):
/// a handle value can be reused once its window is gone, so an entry is only removed by the
/// owner that put it there.
#[derive(Debug, Default)]
pub struct Owners {
    map: HashMap<isize, usize>,
}

impl Owners {
    /// `owner` owns `handle` now (a reused value replaces a stale entry).
    pub fn insert(&mut self, handle: isize, owner: usize) {
        self.map.insert(handle, owner);
    }
    pub fn get(&self, handle: isize) -> Option<usize> {
        self.map.get(&handle).copied()
    }
    /// Removes `handle` only if `owner` owns it; true if it did.
    pub fn remove_if(&mut self, handle: isize, owner: usize) -> bool {
        if self.map.get(&handle) == Some(&owner) {
            self.map.remove(&handle);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain node whose drop releases its child through [`drop_flat`].
    struct Node(Option<Box<Node>>);
    thread_local! {
        // drop_flat's queue holds the boxes it detached (moving the nodes out would recurse)
        #[allow(clippy::vec_box)]
        static NODES: std::cell::RefCell<Option<Vec<Box<Node>>>> = const { std::cell::RefCell::new(None) };
    }
    impl Drop for Node {
        fn drop(&mut self) {
            if let Some(c) = self.0.take() {
                drop_flat(vec![c], &NODES);
            }
        }
    }

    #[test]
    fn deep_trees_are_dropped_without_recursion() {
        // a million levels: recursive drops overflow any thread's stack long before that
        let mut n = Node(None);
        for _ in 0..1_000_000 {
            n = Node(Some(Box::new(n)));
        }
        // run on a small stack: a recursive teardown (one frame per level) cannot fit
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || drop(n))
            .unwrap()
            .join()
            .unwrap();
        NODES.with(|q| assert!(q.borrow().is_none(), "the queue is reset after the drain"));
    }

    #[test]
    fn owners_remove_only_their_own_entry() {
        let mut o = Owners::default();
        o.insert(0x1234, 1);
        // the handle value is reused by another owner's new window
        o.insert(0x1234, 2);
        assert!(
            !o.remove_if(0x1234, 1),
            "the old owner cannot remove the new owner's entry"
        );
        assert_eq!(o.get(0x1234), Some(2));
        assert!(o.remove_if(0x1234, 2));
        assert_eq!(o.get(0x1234), None);
    }

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn none_stretch_oversized_pool_chain_shows_its_top_left() {
        // A pooled 2048x1024 swap chain in an 800x600 control, Stretch None, 0/0
        let p = place(
            (0.0, 0.0),
            (800.0, 600.0),
            (2048, 1024),
            Stretch::None,
            0.0,
            0.0,
        )
        .unwrap();
        assert_eq!(p.src, r(0, 0, 800, 600));
        assert_eq!(p.dst, r(0, 0, 800, 600));
        // undersized: only the surface's own area is painted
        let p = place(
            (10.0, 20.0),
            (800.0, 600.0),
            (300, 200),
            Stretch::None,
            0.0,
            0.0,
        )
        .unwrap();
        assert_eq!(p.src, r(0, 0, 300, 200));
        assert_eq!(p.dst, r(10, 20, 310, 220));
        // centred and right/bottom aligned
        let p = place(
            (0.0, 0.0),
            (800.0, 600.0),
            (300, 200),
            Stretch::None,
            0.5,
            1.0,
        )
        .unwrap();
        assert_eq!(p.dst, r(250, 400, 550, 600));
        let p = place(
            (0.0, 0.0),
            (100.0, 100.0),
            (300, 200),
            Stretch::None,
            1.0,
            0.5,
        )
        .unwrap();
        assert_eq!(p.src, r(200, 50, 300, 150));
        assert_eq!(p.dst, r(0, 0, 100, 100));
    }

    #[test]
    fn fill_uniform_and_uniform_to_fill() {
        let p = place(
            (0.0, 0.0),
            (400.0, 100.0),
            (200, 200),
            Stretch::Fill,
            0.0,
            0.0,
        )
        .unwrap();
        assert_eq!((p.src, p.dst), (r(0, 0, 200, 200), r(0, 0, 400, 100)));
        // uniform: 100x100 letterboxed, centred
        let p = place(
            (0.0, 0.0),
            (400.0, 100.0),
            (200, 200),
            Stretch::Uniform,
            0.5,
            0.5,
        )
        .unwrap();
        assert_eq!((p.src, p.dst), (r(0, 0, 200, 200), r(150, 0, 250, 100)));
        // uniform to fill: 400x400, cropped to the middle 200x50 of the surface
        let p = place(
            (0.0, 0.0),
            (400.0, 100.0),
            (200, 200),
            Stretch::UniformToFill,
            0.5,
            0.5,
        )
        .unwrap();
        assert_eq!((p.src, p.dst), (r(0, 75, 200, 125), r(0, 0, 400, 100)));
    }

    #[test]
    fn hostile_values_show_nothing_or_clamp() {
        let none = |o: (f32, f32), s: (f32, f32), sur: (u32, u32)| {
            place(o, s, sur, Stretch::None, 0.0, 0.0)
        };
        assert_eq!(none((0.0, 0.0), (0.0, 10.0), (10, 10)), None);
        assert_eq!(none((0.0, 0.0), (f32::NAN, 10.0), (10, 10)), None);
        assert_eq!(none((0.0, 0.0), (-5.0, 10.0), (10, 10)), None);
        assert_eq!(none((0.0, 0.0), (10.0, 10.0), (0, 10)), None);
        let p = none((f32::INFINITY, f32::NAN), (10.0, 10.0), (10, 10)).unwrap();
        assert_eq!(p.dst, r(0, 0, 10, 10), "non-finite offsets are 0");
        let p = none((1e30, -1e30), (f32::MAX, f32::MAX), (u32::MAX, u32::MAX)).unwrap();
        assert!(p.dst.left < p.dst.right && p.src.right > 0, "{p:?}");
        // NaN / out-of-range ratios are 0 / clamped
        let a = place(
            (0.0, 0.0),
            (100.0, 100.0),
            (50, 50),
            Stretch::None,
            f32::NAN,
            7.0,
        )
        .unwrap();
        assert_eq!(a.dst, r(0, 50, 50, 100));
        assert_eq!(Stretch::from_raw(4), None);
        assert_eq!(Stretch::from_raw(3), Some(Stretch::UniformToFill));
    }

    #[test]
    fn diff_sets_moved_and_detaches_gone() {
        let at = |x: i32| Placement {
            src: r(0, 0, 10, 10),
            dst: r(x, 0, x + 10, 10),
        };
        let s = |h: isize, x: i32| Shown { hwnd: h, at: at(x) };
        let (m1, set, det) = diff(&HashMap::new(), &[(1u32, s(5, 0)), (2, s(5, 20))]);
        assert_eq!(set.len(), 2);
        assert!(det.is_empty());
        // same again: nothing to call
        let (m2, set, det) = diff(&m1, &[(1, s(5, 0)), (2, s(5, 20))]);
        assert!(set.is_empty() && det.is_empty());
        // Brush swap: chain 3 replaces chain 1, chain 2 moved
        let (m3, set, mut det) = diff(&m2, &[(3, s(5, 0)), (2, s(5, 30))]);
        det.sort();
        assert_eq!(set, vec![(3, s(5, 0)), (2, s(5, 30))]);
        assert_eq!(det, vec![1]);
        // the window's new picture is attached before the one it replaces goes
        assert_eq!(
            apply_order(set, det).collect::<Vec<_>>(),
            vec![(3, Some(s(5, 0))), (2, Some(s(5, 30))), (1, None)]
        );
        // painted twice: the last wins, once
        let (_, set, _) = diff(&m3, &[(3, s(5, 0)), (3, s(6, 40))]);
        assert_eq!(set, vec![(3, s(6, 40))]);
    }

    #[test]
    fn cycles_and_insert_positions() {
        // 1 <- 2 <- 3 (parent links)
        let parent = |v: u32| match v {
            3 => Some(2),
            2 => Some(1),
            _ => None,
        };
        assert!(
            would_cycle(1, 3, parent),
            "an ancestor under its descendant"
        );
        assert!(would_cycle(3, 3, parent), "itself");
        assert!(!would_cycle(4, 3, parent));
        assert!(
            would_cycle(9, 1, |v| Some(v + 1)),
            "an endless chain counts as a cycle"
        );
        let l = [10u32, 20, 30];
        assert_eq!(insert_index(&l, Insert::Top), Some(3));
        assert_eq!(insert_index(&l, Insert::Bottom), Some(0));
        assert_eq!(insert_index(&l, Insert::Above(20)), Some(2));
        assert_eq!(insert_index(&l, Insert::Below(20)), Some(1));
        assert_eq!(insert_index(&l, Insert::Below(99)), None);
        let full = vec![0u32; MAX_CHILDREN];
        assert_eq!(insert_index(&full, Insert::Top), None);
    }

    #[test]
    fn factories() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(
            factory_for(&w("Windows.UI.Composition.Core.CompositorController")),
            Some(Factory::Controller)
        );
        assert_eq!(
            factory_for(&w("Windows.UI.Composition.Compositor")),
            Some(Factory::Compositor)
        );
        assert_eq!(factory_for(&w("Windows.UI.Composition.SpriteVisual")), None);
        assert_eq!(factory_for(&[0xd800]), None);
    }

    #[test]
    fn dcomp_device_helpers() {
        assert!(dcomp_device_on(None));
        assert!(dcomp_device_on(Some("1")));
        assert!(dcomp_device_on(Some("")));
        assert!(!dcomp_device_on(Some("0")));

        assert_eq!(
            pure_translation([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
            Some((0.0, 0.0))
        );
        assert_eq!(
            pure_translation([1.0, 0.0, 0.0, 1.0, 12.5, -4.0]),
            Some((12.5, -4.0))
        );
        assert_eq!(
            pure_translation([1.0, -0.0, -0.0, 1.0, f32::NAN, f32::INFINITY]),
            Some((0.0, 0.0))
        );
        assert_eq!(pure_translation([2.0, 0.0, 0.0, 1.0, 0.0, 0.0]), None);
        assert_eq!(pure_translation([1.0, 0.5, 0.0, 1.0, 0.0, 0.0]), None);
        assert_eq!(pure_translation([f32::NAN, 0.0, 0.0, 1.0, 0.0, 0.0]), None);

        let list = [10u32, 20, 30];
        assert_eq!(add_visual_insert::<u32>(true, None), Insert::Bottom);
        assert_eq!(add_visual_insert::<u32>(false, None), Insert::Top);
        assert_eq!(add_visual_insert(true, Some(20u32)), Insert::Above(20));
        assert_eq!(add_visual_insert(false, Some(20u32)), Insert::Below(20));
        assert_eq!(insert_index(&list, add_visual_insert(true, None)), Some(0));
        assert_eq!(insert_index(&list, add_visual_insert(false, None)), Some(3));
        assert_eq!(
            insert_index(&list, add_visual_insert(true, Some(20))),
            Some(2)
        );
        assert_eq!(
            insert_index(&list, add_visual_insert(false, Some(20))),
            Some(1)
        );

        let end = MAX_COORD as i32;
        let p = place_natural((10.0, 20.0));
        assert_eq!(p.src, r(0, 0, end, end));
        assert_eq!(p.dst, r(10, 20, end, end));
        let shown = HashMap::from([
            (1u32, Shown { hwnd: 7, at: p }),
            (2, Shown { hwnd: 8, at: p }),
        ]);
        assert_eq!(shown_in(&shown, 7), [1]);
        assert!(shown_in(&shown, 9).is_empty());
        let p = place_natural((-30.0, 5.0));
        assert_eq!(p.src, r(30, 0, end, end));
        assert_eq!(p.dst, r(0, 5, end, end));
    }
}
