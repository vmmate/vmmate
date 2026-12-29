//! Buffer view ranges. The executor reads raw and structured buffers as 32-bit words
//! (`texture_buffer<uint>` / `device uint *`), so both become raw views over words.

/// The (first word, words) of a raw (`stride` 0: 4-byte elements) or structured (`stride`
/// bytes, a multiple of 4) buffer view of `num` elements from `first`, inside a buffer of
/// `width` bytes. None: an unaligned stride, an empty or out-of-range view, or words past u32.
pub fn word_range(first: u64, num: u32, stride: u32, width: u64) -> Option<(u32, u32)> {
    let elem = if stride == 0 { 4 } else { stride };
    if num == 0 || !elem.is_multiple_of(4) {
        return None;
    }
    let start = first.checked_mul(u64::from(elem))?;
    let len = u64::from(num).checked_mul(u64::from(elem))?;
    if start.checked_add(len)? > width {
        return None;
    }
    Some((u32::try_from(start / 4).ok()?, u32::try_from(len / 4).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_and_structured_ranges() {
        assert_eq!(word_range(0, 16, 0, 64), Some((0, 16)));
        assert_eq!(word_range(2, 3, 16, 80), Some((8, 12)));
        // past the end, empty, unaligned stride, overflow
        assert_eq!(word_range(2, 3, 16, 79), None);
        assert_eq!(word_range(0, 0, 0, 64), None);
        assert_eq!(word_range(0, 1, 6, 64), None);
        assert_eq!(word_range(u64::MAX, 1, 4, u64::MAX), None);
        assert_eq!(word_range(0, u32::MAX, 2048, u64::MAX), None);
    }
}
