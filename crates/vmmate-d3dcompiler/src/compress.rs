//! D3DCompressShaders / D3DDecompressShaders. Microsoft does not document the compressed format
//! and Wine has only stubs (which raise), so this is vmmate's own container, readable only by
//! this module: data compressed by Windows' d3dcompiler at an app's build time is refused with
//! E_FAIL (docs/designs/d3dcompiler-rust.md, open gap).
//!
//! Layout: "VMSC", u32 format (1), u32 shader count, u32 uncompressed size, then one u32 length
//! per shader, then the shaders' bytes back to back as one LZ block (LZ4-style sequences: a token
//! with 4-bit literal and match lengths, extension bytes of 255, a 16-bit offset; the last
//! sequence is literals only). One block across all shaders lets their common chunks (input
//! signatures, RDEF types, creator strings) compress against each other.

use crate::com::{D3DERR_INVALIDCALL, E_FAIL, E_INVALIDARG, S_OK};
use core::ffi::c_void;

const MAGIC: &[u8; 4] = b"VMSC";
const FORMAT: u32 = 1;
/// D3D_COMPRESS_SHADER_KEEP_ALL_PARTS: otherwise debug information is dropped.
pub const KEEP_ALL_PARTS: u32 = 1;
const MIN_MATCH: usize = 4;
const WINDOW: usize = 0xffff;
const HASH_BITS: u32 = 14;
/// Bound on a decompressed set (a corrupt header must not allocate gigabytes).
const MAX_TOTAL: usize = 1 << 30;

fn hash(b: &[u8]) -> usize {
    let v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    (v.wrapping_mul(0x9e37_79b1) >> (32 - HASH_BITS)) as usize
}

fn put_len(out: &mut Vec<u8>, mut n: usize) {
    while n >= 255 {
        out.push(255);
        n -= 255;
    }
    out.push(n as u8);
}

/// LZ-compresses `src` (greedy, one hash probe per position).
#[must_use]
pub fn lz_compress(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() / 2 + 16);
    let mut table = vec![usize::MAX; 1 << HASH_BITS];
    let (mut i, mut anchor) = (0, 0);
    let emit = |out: &mut Vec<u8>, lit: &[u8], m: Option<(usize, usize)>| {
        let ml = m.map_or(0, |(_, l)| l - MIN_MATCH);
        out.push(((lit.len().min(15) as u8) << 4) | ml.min(15) as u8);
        if lit.len() >= 15 {
            put_len(out, lit.len() - 15);
        }
        out.extend_from_slice(lit);
        if let Some((off, _)) = m {
            out.extend_from_slice(&(off as u16).to_le_bytes());
            if ml >= 15 {
                put_len(out, ml - 15);
            }
        }
    };
    while i + MIN_MATCH <= src.len() {
        let h = hash(&src[i..]);
        let cand = table[h];
        table[h] = i;
        if cand != usize::MAX
            && i - cand <= WINDOW
            && src[cand..cand + MIN_MATCH] == src[i..i + MIN_MATCH]
        {
            let mut len = MIN_MATCH;
            while i + len < src.len() && src[cand + len] == src[i + len] {
                len += 1;
            }
            emit(&mut out, &src[anchor..i], Some((i - cand, len)));
            i += len;
            anchor = i;
        } else {
            i += 1;
        }
    }
    emit(&mut out, &src[anchor..], None);
    out
}

fn get_len(src: &[u8], pos: &mut usize, mut n: usize) -> Option<usize> {
    loop {
        let b = *src.get(*pos)?;
        *pos += 1;
        n = n.checked_add(usize::from(b))?;
        if b != 255 {
            return Some(n);
        }
    }
}

/// Inverts [`lz_compress`]; None for corrupt input or output other than `expected` bytes.
#[must_use]
pub fn lz_decompress(src: &[u8], expected: usize) -> Option<Vec<u8>> {
    // reserve as the data proves itself, not what a header claims
    let mut out = Vec::new();
    out.try_reserve_exact(expected.min(src.len().saturating_mul(4).saturating_add(64)))
        .ok()?;
    let mut pos = 0;
    // the block ends with a literals-only sequence (an empty one at least)
    let mut ended = false;
    while pos < src.len() {
        let token = src[pos];
        pos += 1;
        let mut lit = usize::from(token >> 4);
        if lit == 15 {
            lit = get_len(src, &mut pos, 15)?;
        }
        let end = pos.checked_add(lit)?;
        let bytes = src.get(pos..end)?;
        out.try_reserve(bytes.len()).ok()?;
        out.extend_from_slice(bytes);
        pos = end;
        if out.len() > expected {
            return None;
        }
        if pos == src.len() {
            ended = true;
            break;
        }
        let off = usize::from(u16::from_le_bytes([*src.get(pos)?, *src.get(pos + 1)?]));
        pos += 2;
        let mut ml = usize::from(token & 15);
        if ml == 15 {
            ml = get_len(src, &mut pos, 15)?;
        }
        let ml = ml.checked_add(MIN_MATCH)?;
        if off == 0 || off > out.len() || out.len().checked_add(ml)? > expected {
            return None;
        }
        out.try_reserve(ml).ok()?;
        let start = out.len() - off;
        for k in 0..ml {
            out.push(out[start + k]);
        }
    }
    (ended && out.len() == expected).then_some(out)
}

/// Compresses `shaders` into one set; None when it would exceed what [`decompress`] accepts
/// (every size is a u32 in the header and the set is capped at 1 GB).
#[must_use]
pub fn compress(shaders: &[&[u8]], flags: u32) -> Option<Vec<u8>> {
    let kept: Vec<Vec<u8>> = shaders
        .iter()
        .map(|s| {
            if flags & KEEP_ALL_PARTS == 0
                && let Ok(stripped) =
                    crate::parts::strip(47, Some(s), crate::parts::STRIP_DEBUG_INFO)
            {
                return stripped;
            }
            s.to_vec()
        })
        .collect();
    let total = kept
        .iter()
        .try_fold(0usize, |a, k| a.checked_add(k.len()))?;
    if total > MAX_TOTAL || u32::try_from(kept.len()).is_err() {
        return None;
    }
    let all: Vec<u8> = kept.concat();
    let mut out = Vec::with_capacity(16 + 4 * kept.len() + all.len() / 2);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT.to_le_bytes());
    out.extend_from_slice(&(kept.len() as u32).to_le_bytes());
    out.extend_from_slice(&(all.len() as u32).to_le_bytes());
    for k in &kept {
        out.extend_from_slice(&(k.len() as u32).to_le_bytes());
    }
    out.extend_from_slice(&lz_compress(&all));
    Some(out)
}

/// The shaders of a set made by [`compress`], or None when `data` is not one.
#[must_use]
pub fn decompress(data: &[u8]) -> Option<Vec<Vec<u8>>> {
    let w = |i: usize| crate::container::u32_at(data, i * 4).map(|v| v as usize);
    if data.get(..4)? != MAGIC || w(1)? != FORMAT as usize {
        return None;
    }
    let (count, total) = (w(2)?, w(3)?);
    // every shader has its length word in the header (empty shaders included)
    if total > MAX_TOTAL || count > data.len().saturating_sub(16) / 4 {
        return None;
    }
    let lens: Vec<usize> = (0..count).map(|i| w(4 + i)).collect::<Option<_>>()?;
    if lens.iter().try_fold(0usize, |a, l| a.checked_add(*l))? != total {
        return None;
    }
    let all = lz_decompress(data.get(16 + 4 * count..)?, total)?;
    let mut out = Vec::with_capacity(count);
    let mut pos = 0;
    for l in lens {
        out.push(all[pos..pos + l].to_vec());
        pos += l;
    }
    Some(out)
}

/// D3D_SHADER_DATA.
#[repr(C)]
struct ShaderData {
    bytecode: *const c_void,
    length: usize,
}

/// D3DCompressShaders' glue.
///
/// # Safety
/// `shaders` points to `count` D3D_SHADER_DATA whose bytecode pointers cover their lengths;
/// `out` is null or writable.
pub unsafe fn export_compress(
    count: u32,
    shaders: *const c_void,
    flags: u32,
    out: *mut *mut c_void,
) -> Option<i32> {
    if out.is_null() || (shaders.is_null() && count != 0) {
        return Some(E_INVALIDARG);
    }
    let mut list = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        // SAFETY: by contract, `count` entries.
        let d = unsafe { &*shaders.cast::<ShaderData>().add(i) };
        if d.bytecode.is_null() && d.length != 0 {
            return Some(E_INVALIDARG);
        }
        list.push(if d.length == 0 {
            &[][..]
        } else {
            // SAFETY: by contract the bytecode covers its length.
            unsafe { core::slice::from_raw_parts(d.bytecode.cast::<u8>(), d.length) }
        });
    }
    let Some(set) = compress(&list, flags) else {
        return Some(E_INVALIDARG);
    };
    Some(match crate::api::blob(&set) {
        Ok(b) => {
            // SAFETY: out checked.
            unsafe { *out = b.cast() };
            S_OK
        }
        Err(hr) => hr,
    })
}

/// D3DDecompressShaders' glue: `count` shaders from `start` (or the listed `indices`) into
/// `shaders`, the set's size into `total`.
///
/// # Safety
/// `indices` is null or holds `count` entries; `shaders` is null or has room for `count` blob
/// pointers; `total` is null or writable.
pub unsafe fn export_decompress(
    data: Option<&[u8]>,
    count: u32,
    start: u32,
    indices: *const u32,
    flags: u32,
    shaders: *mut *mut c_void,
    total: *mut u32,
) -> Option<i32> {
    let Some(data) = data else {
        return Some(D3DERR_INVALIDCALL);
    };
    if flags != 0 {
        return Some(E_INVALIDARG);
    }
    let Some(set) = decompress(data) else {
        return Some(E_FAIL);
    };
    if !total.is_null() {
        // SAFETY: by contract.
        unsafe { *total = set.len() as u32 };
    }
    if count == 0 {
        return Some(S_OK);
    }
    if shaders.is_null() {
        return Some(E_INVALIDARG);
    }
    let pick = |k: u32| -> u32 {
        if indices.is_null() {
            start.wrapping_add(k)
        } else {
            // SAFETY: by contract `indices` holds `count` entries.
            unsafe { *indices.add(k as usize) }
        }
    };
    if (0..count).any(|k| pick(k) as usize >= set.len()) {
        return Some(E_INVALIDARG);
    }
    let mut made = Vec::with_capacity(count as usize);
    for k in 0..count {
        match crate::api::blob(&set[pick(k) as usize]) {
            Ok(b) => made.push(b),
            Err(hr) => {
                for b in made {
                    // SAFETY: blobs just made, not handed out.
                    unsafe { crate::blob::release_ours(b) };
                }
                return Some(hr);
            }
        }
    }
    for (k, b) in made.into_iter().enumerate() {
        // SAFETY: by contract `shaders` has `count` slots.
        unsafe { *shaders.add(k) = b.cast() };
    }
    Some(S_OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_shaders_round_trip() {
        // fuzz find: more shaders than bytes (empty ones) was refused
        let set: [&[u8]; 3] = [&[0x0a, 0xe2], &[], &[]];
        assert_eq!(
            decompress(&compress(&set, 0).unwrap()).unwrap(),
            [vec![0x0a, 0xe2], vec![], vec![]]
        );
        let mut big = compress(&set, 0).unwrap();
        big[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decompress(&big).is_none());
    }

    #[test]
    fn lz_round_trips() {
        let mut rng = 0x1234_5678u32;
        let mut noise = || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng as u8
        };
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            b"a".to_vec(),
            b"abcabcabcabcabcabcabcabcabcabcabcabc".to_vec(),
            vec![0; 70_000],
            (0..5000).map(|_| noise()).collect(),
            (0..300)
                .flat_map(|i| [b'x'; 20].into_iter().chain([i as u8]))
                .collect(),
        ];
        for c in cases {
            let z = lz_compress(&c);
            assert_eq!(lz_decompress(&z, c.len()).as_deref(), Some(&c[..]));
        }
        assert!(lz_compress(&[0; 70_000]).len() < 400);
    }

    #[test]
    fn sets_round_trip_and_share() {
        let a: &[u8] =
            include_bytes!("../tests/wine/reflection_002_test_reflection_desc_vs_blob.dxbc");
        let b: &[u8] =
            include_bytes!("../tests/wine/reflection_003_test_reflection_desc_ps_blob.dxbc");
        let z = compress(&[a, b, a], KEEP_ALL_PARTS).unwrap();
        assert!(
            z.len() < a.len() + b.len(),
            "{} >= {}",
            z.len(),
            a.len() + b.len()
        );
        assert_eq!(
            decompress(&z).unwrap(),
            vec![a.to_vec(), b.to_vec(), a.to_vec()]
        );
        let dbg: &[u8] = include_bytes!("../tests/wine/blob_001_test_blob_part2.dxbc");
        let s = decompress(&compress(&[dbg], 0).unwrap()).unwrap();
        assert_eq!(
            crate::parts::get_part(47, Some(&s[0]), crate::parts::DEBUG_INFO, 0),
            Err(E_FAIL)
        );
    }

    #[test]
    fn rejects_corrupt_sets() {
        let a: &[u8] =
            include_bytes!("../tests/wine/reflection_002_test_reflection_desc_vs_blob.dxbc");
        let z = compress(&[a], KEEP_ALL_PARTS).unwrap();
        for cut in [0, 4, 15, 20, z.len() - 1] {
            assert!(decompress(&z[..cut]).is_none(), "cut {cut}");
        }
        for i in 0..z.len() {
            let mut bad = z.clone();
            bad[i] ^= 0xa5;
            let _ = decompress(&bad);
        }
        assert!(decompress(a).is_none());
    }
}
