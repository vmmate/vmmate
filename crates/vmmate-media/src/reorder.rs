//! Decode order -> display order. Decoders hand frames out in decoding order; Media
//! Foundation's decoders output them in display (picture order count) order. A frame leaves the
//! buffer once more than `depth` frames wait, or when a new epoch (IDR, mmco5, flush) begins:
//! no later frame can precede it then (H.264 §C.4.5.3 "bumping").

/// Frames waiting for their display turn.
pub struct Reorder<T> {
    depth: usize,
    seq: u64,
    items: Vec<((u64, i64, u64), T)>,
}

impl<T> Reorder<T> {
    pub fn new(depth: usize) -> Self {
        Reorder {
            depth,
            seq: 0,
            items: Vec::new(),
        }
    }

    /// Changes the depth (a new SPS, or low-latency mode); frames beyond it are returned.
    pub fn set_depth(&mut self, depth: usize) -> Vec<T> {
        self.depth = depth;
        self.bump(depth)
    }

    pub fn depth(&self) -> usize {
        self.depth
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Adds a decoded frame; returns the frames now due, in display order.
    pub fn push(&mut self, epoch: u64, poc: i64, item: T) -> Vec<T> {
        let mut out = Vec::new();
        if self.items.iter().any(|(k, _)| k.0 < epoch) {
            out = self.bump(0);
        }
        self.seq += 1;
        self.items.push(((epoch, poc, self.seq), item));
        out.extend(self.bump(self.depth));
        out
    }

    /// Every waiting frame, in display order (end of stream).
    pub fn drain(&mut self) -> Vec<T> {
        self.bump(0)
    }

    /// Drops every waiting frame (flush).
    pub fn clear(&mut self) {
        self.items.clear();
    }

    fn bump(&mut self, keep: usize) -> Vec<T> {
        let mut out = Vec::new();
        while self.items.len() > keep {
            let i = (0..self.items.len())
                .min_by_key(|&i| self.items[i].0)
                .unwrap();
            out.push(self.items.remove(i).1);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b_pyramid_order() {
        // Decode order I0 P8 B4 b2 b6 (POC 0 8 4 2 6), depth 2.
        let mut r = Reorder::new(2);
        let mut out = Vec::new();
        for poc in [0, 8, 4, 2, 6] {
            out.extend(r.push(1, poc, poc));
        }
        out.extend(r.drain());
        assert_eq!(out, vec![0, 2, 4, 6, 8]);
    }

    #[test]
    fn new_epoch_bumps_everything() {
        let mut r = Reorder::new(4);
        assert!(r.push(1, 4, 'a').is_empty());
        assert!(r.push(1, 2, 'b').is_empty());
        assert_eq!(r.push(2, 0, 'c'), vec!['b', 'a']);
        assert_eq!(r.drain(), vec!['c']);
    }

    #[test]
    fn depth_zero_is_passthrough() {
        let mut r = Reorder::new(0);
        assert_eq!(r.push(1, 5, 5), vec![5]);
        assert_eq!(r.push(1, 3, 3), vec![3]);
    }
}
