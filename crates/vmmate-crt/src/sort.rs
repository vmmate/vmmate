// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! `qsort` / `qsort_s`: Wine's algorithm (dlls/msvcrt/misc.c `quick_sort`,
//! `small_sort`: median-of-three quicksort with an explicit stack, selection sort below 8
//! elements), the same comparator calls in the same order, so an app with equal keys or an
//! inconsistent comparator sees Wine's permutation. Swaps move 8 bytes at a time (Wine: one).

/// Swaps two elements (`l == r` is a no-op, as Wine's byte loop).
///
/// # Safety
/// Both are `size`-byte elements of one table.
#[inline]
unsafe fn swap(l: *mut u8, r: *mut u8, size: usize) {
    if l == r {
        return;
    }
    let mut i = 0;
    // SAFETY: distinct elements of the caller's table (they never overlap partially).
    unsafe {
        while i + 8 <= size {
            let a = l.add(i).cast::<u64>().read_unaligned();
            let b = r.add(i).cast::<u64>().read_unaligned();
            l.add(i).cast::<u64>().write_unaligned(b);
            r.add(i).cast::<u64>().write_unaligned(a);
            i += 8;
        }
        while i < size {
            let a = *l.add(i);
            *l.add(i) = *r.add(i);
            *r.add(i) = a;
            i += 1;
        }
    }
}

unsafe fn small_sort(
    base: *mut u8,
    nmemb: usize,
    size: usize,
    cmp: &mut impl FnMut(*mut u8, *mut u8) -> i32,
) {
    let mut e = nmemb;
    while e > 1 {
        let mut max = base;
        let mut p = base;
        for i in 1..e {
            p = base.wrapping_add(i * size);
            if cmp(p, max) > 0 {
                max = p;
            }
        }
        // SAFETY: elements of the caller's table.
        unsafe { swap(p, max, size) };
        e -= 1;
    }
}

/// Wine's `quick_sort` over `nmemb >= 2` elements; `cmp(a, b)` is the C comparator.
///
/// # Safety
/// `base` holds `nmemb` elements of `size` bytes, `size > 0`; `cmp` may only read them.
pub unsafe fn sort(
    base: *mut u8,
    nmemb: usize,
    size: usize,
    mut cmp: impl FnMut(*mut u8, *mut u8) -> i32,
) {
    if nmemb < 2 {
        return;
    }
    let mut stack_lo = [0usize; 64];
    let mut stack_hi = [0usize; 64];
    let mut pos: isize = 0;
    stack_lo[0] = 0;
    stack_hi[0] = nmemb - 1;
    let x = |i: usize| base.wrapping_add(size * i);
    // SAFETY: (whole loop) indexes inside [0, nmemb) of the caller's table.
    unsafe {
        while pos >= 0 {
            let beg = stack_lo[pos as usize];
            let end = stack_hi[pos as usize];
            pos -= 1;
            if end - beg < 8 {
                small_sort(x(beg), end - beg + 1, size, &mut cmp);
                continue;
            }
            let mut lo = beg;
            let mut hi = end;
            let mut med = lo + (hi - lo).div_ceil(2);
            if cmp(x(lo), x(med)) > 0 {
                swap(x(lo), x(med), size);
            }
            if cmp(x(lo), x(hi)) > 0 {
                swap(x(lo), x(hi), size);
            }
            if cmp(x(med), x(hi)) > 0 {
                swap(x(med), x(hi), size);
            }
            lo += 1;
            hi -= 1;
            loop {
                while lo <= hi {
                    if lo != med && cmp(x(lo), x(med)) > 0 {
                        break;
                    }
                    lo += 1;
                }
                while med != hi {
                    if cmp(x(hi), x(med)) <= 0 {
                        break;
                    }
                    hi -= 1;
                }
                if hi < lo {
                    break;
                }
                swap(x(lo), x(hi), size);
                if hi == med {
                    med = lo;
                }
                lo += 1;
                hi -= 1;
            }
            while hi > beg {
                if hi != med && cmp(x(hi), x(med)) != 0 {
                    break;
                }
                hi -= 1;
            }
            // Wine's stack holds 8*sizeof(size_t) entries; the smaller side is pushed last and
            // popped first, so the depth stays below 2*log2(nmemb)
            if hi - beg >= end - lo {
                pos += 1;
                stack_lo[pos as usize] = beg;
                stack_hi[pos as usize] = hi;
                pos += 1;
                stack_lo[pos as usize] = lo;
                stack_hi[pos as usize] = end;
            } else {
                pos += 1;
                stack_lo[pos as usize] = lo;
                stack_hi[pos as usize] = end;
                pos += 1;
                stack_lo[pos as usize] = beg;
                stack_hi[pos as usize] = hi;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sorts_like_a_sort() {
        let mut seed = 7u64;
        for n in [0usize, 1, 2, 3, 7, 8, 9, 31, 100, 1000] {
            for size in [1usize, 3, 4, 8, 12, 24] {
                let mut v: Vec<u8> = (0..n * size)
                    .map(|_| {
                        seed = seed
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        (seed >> 59) as u8
                    })
                    .collect();
                let mut want: Vec<Vec<u8>> = v.chunks(size).map(|c| c.to_vec()).collect();
                want.sort();
                // SAFETY: n elements of size bytes.
                unsafe {
                    super::sort(v.as_mut_ptr(), n, size, |a, b| {
                        let (a, b) = (
                            core::slice::from_raw_parts(a, size),
                            core::slice::from_raw_parts(b, size),
                        );
                        a.cmp(b) as i32
                    })
                };
                let got: Vec<Vec<u8>> = v.chunks(size).map(|c| c.to_vec()).collect();
                assert_eq!(got, want, "n={n} size={size}");
            }
        }
    }
}
