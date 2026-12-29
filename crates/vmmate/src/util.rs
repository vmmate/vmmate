//! Small helpers backed by libraries macOS already ships (libz, CommonCrypto), so the
//! controller needs no image, hash or encoding crates.

use std::io::Read;
use std::path::Path;

use crate::error::{Error, Result};

#[link(name = "z")]
unsafe extern "C" {
    fn compressBound(source_len: libc::c_ulong) -> libc::c_ulong;
    fn compress2(
        dest: *mut u8,
        dest_len: *mut libc::c_ulong,
        source: *const u8,
        source_len: libc::c_ulong,
        level: libc::c_int,
    ) -> libc::c_int;
    fn crc32(crc: libc::c_ulong, buf: *const u8, len: libc::c_uint) -> libc::c_ulong;
}

unsafe extern "C" {
    // CommonCrypto (libSystem). CC_SHA256_CTX is 104 bytes; an aligned u32 array covers it.
    fn CC_SHA256_Init(ctx: *mut [u32; 26]) -> libc::c_int;
    fn CC_SHA256_Update(ctx: *mut [u32; 26], data: *const u8, len: u32) -> libc::c_int;
    fn CC_SHA256_Final(md: *mut u8, ctx: *mut [u32; 26]) -> libc::c_int;
    // libmalloc: give the free pages of a zone (NULL: every zone) back to the system.
    fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: libc::size_t) -> libc::size_t;
}

/// Hand the memory malloc keeps after frees back to the system: freed blocks stay dirty in
/// the process's footprint until reused (v1-perf2: the controller held ~50 MB of freed
/// heap during a recipe run, ~1 MB of it live). For after a phase that allocated and
/// freed a lot, before a memory peak.
pub fn release_freed_memory() {
    // SAFETY: a NULL zone means every zone; goal 0 means release as much as possible.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

/// Streaming SHA-256.
pub struct Sha256 {
    ctx: [u32; 26],
}

impl Default for Sha256 {
    fn default() -> Self {
        let mut ctx = [0u32; 26];
        // SAFETY: ctx is a writable buffer at least as large as CC_SHA256_CTX.
        unsafe { CC_SHA256_Init(&mut ctx) };
        Self { ctx }
    }
}

impl Sha256 {
    pub fn update(&mut self, data: &[u8]) {
        for c in data.chunks(1 << 30) {
            // SAFETY: c is initialized; its length fits u32.
            unsafe { CC_SHA256_Update(&mut self.ctx, c.as_ptr(), c.len() as u32) };
        }
    }

    /// The 32 digest bytes.
    pub fn finish_bytes(mut self) -> [u8; 32] {
        let mut md = [0u8; 32];
        // SAFETY: md has the 32 bytes CC_SHA256_Final writes.
        unsafe { CC_SHA256_Final(md.as_mut_ptr(), &mut self.ctx) };
        md
    }

    /// Lowercase hex.
    pub fn finish(mut self) -> String {
        let mut md = [0u8; 32];
        // SAFETY: md has the 32 bytes CC_SHA256_Final writes.
        unsafe { CC_SHA256_Final(md.as_mut_ptr(), &mut self.ctx) };
        md.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// SHA-256 of a file, streamed in 1 MiB chunks, as lowercase hex.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path).map_err(|e| Error::io_path("open", path, e))?;
    let mut ctx = [0u32; 26];
    // SAFETY: ctx is a writable buffer at least as large as CC_SHA256_CTX.
    unsafe { CC_SHA256_Init(&mut ctx) };
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| Error::io_path("read", path, e))?;
        if n == 0 {
            break;
        }
        // SAFETY: buf[..n] is initialized; n <= 1 MiB fits u32.
        unsafe { CC_SHA256_Update(&mut ctx, buf.as_ptr(), n as u32) };
    }
    let mut md = [0u8; 32];
    // SAFETY: md has the 32 bytes CC_SHA256_Final writes.
    unsafe { CC_SHA256_Final(md.as_mut_ptr(), &mut ctx) };
    Ok(md.iter().map(|b| format!("{b:02x}")).collect())
}

/// SHA-256 of a file a guest can write: opened without following a final link and without
/// blocking (a FIFO), and only a regular file is hashed.
pub fn sha256_guest_file(path: &Path) -> Result<String> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| Error::io_path("open", path, e))?;
    if !f
        .metadata()
        .map_err(|e| Error::io_path("stat", path, e))?
        .file_type()
        .is_file()
    {
        return Err(Error::PolicyViolation(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut h = Sha256::default();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| Error::io_path("read", path, e))?;
        if n == 0 {
            return Ok(h.finish());
        }
        h.update(&buf[..n]);
    }
}

/// Size cap of [`sha256_guest_file_in`]: the guest files it checks (installed module DLLs,
/// rustmods' stamp) are a few MB; a guest-planted multi-GB file must not stall a start.
pub const GUEST_HASH_CAP: u64 = 256 << 20;

/// SHA-256 of `path` below the environment `root`, every directory on the way opened without
/// following a link (`guestfs::open_file`). A file over [`GUEST_HASH_CAP`] is refused
/// (`DiskQuota`) before any read.
pub fn sha256_guest_file_in(root: &Path, path: &Path) -> Result<String> {
    sha256_guest_file_in_capped(root, path, GUEST_HASH_CAP)
}

/// [`sha256_guest_file_in`] with its own size cap: refused when the opened file's st_size is
/// over `cap`, and when it grows past `cap` while being read.
pub fn sha256_guest_file_in_capped(root: &Path, path: &Path, cap: u64) -> Result<String> {
    let f = crate::guestfs::open_file(root, path)?;
    let len = f
        .metadata()
        .map_err(|e| Error::io_path("stat", path, e))?
        .len();
    if len > cap {
        return Err(Error::DiskQuota(format!(
            "{} is {len} bytes (hash cap {cap})",
            path.display()
        )));
    }
    let mut f = f.take(cap.saturating_add(1));
    let mut h = Sha256::default();
    let mut buf = vec![0u8; 1 << 20];
    let mut read = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| Error::io_path("read", path, e))?;
        if n == 0 {
            return Ok(h.finish());
        }
        read += n as u64;
        if read > cap {
            return Err(Error::DiskQuota(format!(
                "{} grew past the hash cap {cap}",
                path.display()
            )));
        }
        h.update(&buf[..n]);
    }
}

/// SHA-256 of a byte string, as lowercase hex.
pub fn sha256_hex(data: &[u8]) -> String {
    sha256(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 of a byte string.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut ctx = [0u32; 26];
    // SAFETY: ctx is a writable buffer at least as large as CC_SHA256_CTX.
    unsafe { CC_SHA256_Init(&mut ctx) };
    for chunk in data.chunks(1 << 20) {
        // SAFETY: chunk is initialized; its length (<= 1 MiB) fits u32.
        unsafe { CC_SHA256_Update(&mut ctx, chunk.as_ptr(), chunk.len() as u32) };
    }
    let mut md = [0u8; 32];
    // SAFETY: md has the 32 bytes CC_SHA256_Final writes.
    unsafe { CC_SHA256_Final(md.as_mut_ptr(), &mut ctx) };
    md
}

/// Convert a 32-bit top-down BMP (as written by vmmate-helper) to an RGB PNG.
pub fn bmp32_to_png(bmp: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    let (rgb, w, h) = bmp32_to_rgb(bmp)?;
    Ok((rgb_to_png(&rgb, w, h)?, w, h))
}

/// Pixels of a 32-bit BMP as tightly packed RGB rows, top row first.
pub fn bmp32_to_rgb(bmp: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    let bad = |m: &str| Error::HelperFailed(format!("screenshot: {m}"));
    if bmp.len() < 54 || &bmp[0..2] != b"BM" {
        return Err(bad("not a BMP"));
    }
    let rd32 = |o: usize| u32::from_le_bytes(bmp[o..o + 4].try_into().unwrap_or([0; 4]));
    let off = rd32(10) as usize;
    let w = rd32(18) as i32;
    let h = rd32(22) as i32;
    let bpp = u16::from_le_bytes([bmp[28], bmp[29]]);
    if bpp != 32 || w <= 0 || h == 0 {
        return Err(bad("unsupported BMP layout"));
    }
    let (hh, top_down) = if h < 0 { (-h, true) } else { (h, false) };
    let (w, hh) = (w as usize, hh as usize);
    if bmp.len() < off + w * hh * 4 {
        return Err(bad("truncated pixel data"));
    }
    let mut rgb = Vec::with_capacity(hh * w * 3);
    for y in 0..hh {
        let row = if top_down { y } else { hh - 1 - y };
        let start = off + row * w * 4;
        for px in bmp[start..start + w * 4].as_chunks::<4>().0 {
            rgb.extend_from_slice(&[px[2], px[1], px[0]]);
        }
    }
    Ok((rgb, w as u32, hh as u32))
}

/// Encode tightly packed RGB rows as a PNG (8-bit RGB, filter none).
pub fn rgb_to_png(rgb: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    let (wu, hu) = (w as usize, h as usize);
    if rgb.len() < wu * hu * 3 {
        return Err(Error::HelperFailed("screenshot: short RGB buffer".into()));
    }
    let mut raw = Vec::with_capacity(hu * (1 + wu * 3));
    for row in rgb[..wu * hu * 3].chunks(wu * 3) {
        raw.push(0u8); // filter: none
        raw.extend_from_slice(row);
    }
    let mut out = Vec::with_capacity(raw.len() / 4 + 64);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit, RGB, deflate, no filter, no interlace
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &zlib(&raw)?);
    chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Share of pixels (every 2nd row) that differ from their right neighbour. Real UIs
/// (text, borders, controls) score >= 0.0064 and empty surfaces <= 0.0011, whatever
/// their colour (calibrated on the compat suite, 2026-10-13).
pub fn rgb_detail(rgb: &[u8], w: u32, h: u32) -> f64 {
    let (w, h) = (w as usize, h as usize);
    if w < 2 || rgb.len() < w * h * 3 {
        return 0.0;
    }
    let (mut edges, mut total) = (0usize, 0usize);
    for y in (0..h).step_by(2) {
        let row = &rgb[y * w * 3..(y + 1) * w * 3];
        let px = row.as_chunks::<3>().0;
        edges += px.windows(2).filter(|p| p[0] != p[1]).count();
        total += w - 1;
    }
    edges as f64 / total.max(1) as f64
}

/// Share of pixels (sampled on a grid) equal to the most common colour. An empty surface
/// is 1.0; any drawn content, however simple (a GL clear plus one shape), is lower.
pub fn rgb_dominant_share(rgb: &[u8], w: u32, h: u32) -> f64 {
    let n = (w as usize) * (h as usize);
    if n == 0 || rgb.len() < n * 3 {
        return 1.0;
    }
    let step = (n / 16384).max(1);
    let mut counts: std::collections::HashMap<[u8; 3], usize> = std::collections::HashMap::new();
    let mut total = 0usize;
    for i in (0..n).step_by(step) {
        let p = [rgb[i * 3], rgb[i * 3 + 1], rgb[i * 3 + 2]];
        *counts.entry(p).or_default() += 1;
        total += 1;
    }
    counts.values().copied().max().unwrap_or(0) as f64 / total.max(1) as f64
}

/// Below this `rgb_detail`, a capture shows an empty surface, not the app's UI.
pub const BLANK_DETAIL: f64 = 0.003;

pub(crate) fn zlib(data: &[u8]) -> Result<Vec<u8>> {
    // SAFETY: compressBound is a pure function.
    let bound = unsafe { compressBound(data.len() as libc::c_ulong) };
    let mut out = vec![0u8; bound as usize];
    let mut len = bound;
    // SAFETY: out has `bound` writable bytes; data is valid for its length.
    let rc = unsafe {
        compress2(
            out.as_mut_ptr(),
            &mut len,
            data.as_ptr(),
            data.len() as libc::c_ulong,
            6,
        )
    };
    if rc != 0 {
        return Err(Error::HelperFailed(format!("zlib compress2 returned {rc}")));
    }
    out.truncate(len as usize);
    Ok(out)
}

/// One PNG chunk (length, type, data, CRC).
pub(crate) fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    chunk(out, kind, data)
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    // SAFETY: the slice is valid; PNG chunks are far below u32::MAX.
    let c = unsafe {
        crc32(
            0,
            out[start..].as_ptr(),
            (out.len() - start) as libc::c_uint,
        )
    };
    out.extend_from_slice(&(c as u32).to_be_bytes());
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        s.push(B64[(n >> 18) as usize & 63] as char);
        s.push(B64[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    s
}

/// Wall-clock phases of one controller call (`timings_ms` in launch/run/stop results), so
/// an agent or a benchmark sees where its wait went without tracing the engine.
pub struct Phases {
    last: std::time::Instant,
    v: serde_json::Map<String, serde_json::Value>,
}

impl Default for Phases {
    fn default() -> Self {
        Self::new()
    }
}

impl Phases {
    pub fn new() -> Self {
        Self {
            last: std::time::Instant::now(),
            v: serde_json::Map::new(),
        }
    }

    /// Close the phase that ran since the previous mark (or `new`) under `name`
    /// (repeated names add up).
    pub fn mark(&mut self, name: &str) {
        let now = std::time::Instant::now();
        let ms = (now - self.last).as_secs_f64() * 1000.0;
        self.last = now;
        let prev = self
            .v
            .get(name)
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        self.v.insert(
            name.to_string(),
            serde_json::json!(((prev + ms) * 10.0).round() / 10.0),
        );
    }

    /// Record `ms` under `name` as detail of the phase that is running (not a mark: the next
    /// mark still closes the whole phase).
    pub fn add(&mut self, name: &str, ms: f64) {
        self.v.insert(
            name.to_string(),
            serde_json::json!((ms * 10.0).round() / 10.0),
        );
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::Value::Object(self.v.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dominant_share_tells_empty_from_simple_content() {
        let flat = [255u8, 0, 255].repeat(100 * 100);
        assert_eq!(rgb_dominant_share(&flat, 100, 100), 1.0);
        let mut shape = flat.clone();
        for y in 25..75 {
            for x in 25..75 {
                shape[(y * 100 + x) * 3..(y * 100 + x) * 3 + 3].copy_from_slice(&[0, 255, 0]);
            }
        }
        assert!(rgb_dominant_share(&shape, 100, 100) < 0.8);
    }

    #[test]
    fn sha256_matches_known_vector() {
        let p = std::env::temp_dir().join(format!("vmm-sha-{}", std::process::id()));
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha256_file(&p).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        std::fs::remove_file(&p).unwrap();
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// A guest file over the hash cap is refused by its st_size, before
    /// any read (a sparse file: no disk used); under the cap it hashes as before.
    #[test]
    fn guest_hash_is_capped_by_size() {
        let d = std::env::temp_dir().join(format!("vmm-gsha-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let small = d.join("sub/a.dll");
        std::fs::write(&small, b"abc").unwrap();
        assert_eq!(
            sha256_guest_file_in(&d, &small).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(matches!(
            sha256_guest_file_in_capped(&d, &small, 2),
            Err(Error::DiskQuota(_))
        ));
        assert!(sha256_guest_file_in_capped(&d, &small, 3).is_ok());
        let big = d.join("sub/big.dll");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(GUEST_HASH_CAP + 1)
            .unwrap();
        // refused by st_size, before any read (not by the read-time "grew past" check)
        match sha256_guest_file_in(&d, &big) {
            Err(Error::DiskQuota(m)) => assert!(m.contains("(hash cap"), "{m}"),
            r => panic!("{r:?}"),
        }
        // a link at the end is still refused (not followed)
        std::os::unix::fs::symlink(&small, d.join("sub/l.dll")).unwrap();
        assert!(sha256_guest_file_in(&d, &d.join("sub/l.dll")).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(i.as_bytes()), o);
        }
    }

    fn bmp(w: i32, h: i32, px: &[u8]) -> Vec<u8> {
        let mut v = b"BM".to_vec();
        v.extend_from_slice(&((54 + px.len()) as u32).to_le_bytes());
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(&54u32.to_le_bytes());
        v.extend_from_slice(&40u32.to_le_bytes());
        v.extend_from_slice(&w.to_le_bytes());
        v.extend_from_slice(&h.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&32u16.to_le_bytes());
        v.extend_from_slice(&[0; 24]);
        v.extend_from_slice(px);
        v
    }

    #[test]
    fn png_from_top_down_bmp_has_valid_structure() {
        // 2x1: blue, red in BGRA.
        let (png, w, h) = bmp32_to_png(&bmp(2, -1, &[255, 0, 0, 255, 0, 0, 255, 255])).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }

    #[test]
    fn bad_bmp_is_helper_failed() {
        assert!(matches!(bmp32_to_png(b"nope"), Err(Error::HelperFailed(_))));
        assert!(
            bmp32_to_png(&bmp(4, -4, &[0; 8])).is_err(),
            "truncated pixels"
        );
    }
}

/// A copy of one of vmmate's own executables (the running controller) outside the app bundle:
/// a new file (never replacing one: `create_new`), the bytes only, mode 0755. Extended attributes
/// are deliberately not carried: from a downloaded app every file has `com.apple.quarantine`, and
/// a quarantined program outside its notarized bundle makes Gatekeeper show the person a "… is an
/// app downloaded from the internet" dialog for an internal helper (release v1, 2026-10-19).
/// Nothing is stripped from any existing file; callers pass only their own executable.
pub fn copy_program(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut from = std::fs::File::open(src)?;
    let mut to = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dst)?;
    std::io::copy(&mut from, &mut to)?;
    to.sync_all()
}

#[cfg(test)]
mod copy_program_tests {
    #[test]
    fn copies_bytes_without_the_quarantine_attribute_and_never_replaces() {
        let d = std::env::temp_dir().join(format!("vmmate-copyprog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (src, dst) = (d.join("src"), d.join("dst"));
        std::fs::write(&src, b"#!/bin/sh\n").unwrap();
        let c =
            |p: &std::path::Path| std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        let (name, val) = (c"com.apple.quarantine", b"0083;0;Safari;x");
        // SAFETY: valid C strings and buffer.
        let rc = unsafe {
            libc::setxattr(
                c(&src).as_ptr(),
                name.as_ptr(),
                val.as_ptr().cast(),
                val.len(),
                0,
                0,
            )
        };
        assert_eq!(rc, 0);
        super::copy_program(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"#!/bin/sh\n");
        // SAFETY: size query only.
        let n = unsafe {
            libc::getxattr(
                c(&dst).as_ptr(),
                name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                0,
            )
        };
        assert!(n < 0, "the copy has no quarantine attribute");
        assert!(
            super::copy_program(&src, &dst).is_err(),
            "never replaces a file"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
