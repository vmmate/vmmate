// The update_zip fuzz entry point, shared by fuzz/fuzz_targets/update_zip.rs (libFuzzer) and
// fuzz/tests/update_zip_seeds.rs (every seed on stable), so both run the same code.
//
// The strict extractor (src/zip.rs) on any bytes, into a fresh empty directory (tmpfs when there
// is one). Whatever it accepts stays inside it: every path is below the destination and under the
// one top-level directory, there are only files, directories and links, every link is relative and
// resolves (lexically, from its own directory) to a path inside the top-level directory, and the
// summary agrees with what is on disk. On macOS this is the crate's own module (libcompression and
// libz); elsewhere src/zip.rs is compiled here against the stand-in `sys` below.
use std::path::{Component, Path, PathBuf};

#[cfg(target_os = "macos")]
use vmmate_update::zip;

#[cfg(not(target_os = "macos"))]
#[path = "../../src/zip.rs"]
mod zip;

/// libcompression's stream API and libz's crc32 as src/zip.rs calls them, on miniz_oxide (raw
/// DEFLATE, RFC 1951, which is what COMPRESSION_ZLIB decodes) and a table CRC-32.
#[cfg(not(target_os = "macos"))]
#[allow(non_camel_case_types, reason = "libcompression's names, as src/sys/macos.rs declares them")]
mod sys {
    use miniz_oxide::inflate::stream::{InflateState, inflate};
    use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

    pub struct compression_stream {
        pub dst_ptr: *mut u8,
        pub dst_size: usize,
        pub src_ptr: *const u8,
        pub src_size: usize,
        pub state: *mut core::ffi::c_void,
    }

    pub const COMPRESSION_STREAM_DECODE: i32 = 1;
    pub const COMPRESSION_STREAM_FINALIZE: i32 = 1;
    pub const COMPRESSION_ZLIB: i32 = 0x205;
    pub const COMPRESSION_STATUS_OK: i32 = 0;
    pub const COMPRESSION_STATUS_END: i32 = 1;
    pub const COMPRESSION_STATUS_ERROR: i32 = -1;

    /// # Safety
    /// `s` points to a stream struct; destroy it with [`compression_stream_destroy`].
    pub unsafe fn compression_stream_init(s: *mut compression_stream, op: i32, alg: i32) -> i32 {
        if op != COMPRESSION_STREAM_DECODE || alg != COMPRESSION_ZLIB {
            return COMPRESSION_STATUS_ERROR;
        }
        let st = Box::into_raw(InflateState::new_boxed(DataFormat::Raw));
        // SAFETY: the caller's stream struct.
        unsafe { (*s).state = st.cast() };
        COMPRESSION_STATUS_OK
    }

    /// # Safety
    /// `s` was initialised; its src and dst point into live buffers of the sizes given.
    pub unsafe fn compression_stream_process(s: *mut compression_stream, flags: i32) -> i32 {
        // SAFETY: the caller's initialised stream struct.
        let s = unsafe { &mut *s };
        // SAFETY: init stored a boxed InflateState here.
        let st = unsafe { &mut *s.state.cast::<InflateState>() };
        let src: &[u8] = if s.src_size == 0 {
            &[]
        } else {
            // SAFETY: the caller's input buffer.
            unsafe { std::slice::from_raw_parts(s.src_ptr, s.src_size) }
        };
        let dst: &mut [u8] = if s.dst_size == 0 {
            &mut []
        } else {
            // SAFETY: the caller's output buffer.
            unsafe { std::slice::from_raw_parts_mut(s.dst_ptr, s.dst_size) }
        };
        let flush = if flags & COMPRESSION_STREAM_FINALIZE != 0 {
            MZFlush::Finish
        } else {
            MZFlush::None
        };
        let r = inflate(st, src, dst, flush);
        assert!(r.bytes_consumed <= s.src_size && r.bytes_written <= s.dst_size);
        // SAFETY: both advance within their buffers (checked above).
        unsafe {
            s.src_ptr = s.src_ptr.add(r.bytes_consumed);
            s.dst_ptr = s.dst_ptr.add(r.bytes_written);
        }
        s.src_size -= r.bytes_consumed;
        s.dst_size -= r.bytes_written;
        match r.status {
            Ok(MZStatus::StreamEnd) => COMPRESSION_STATUS_END,
            Ok(_) => COMPRESSION_STATUS_OK,
            // no progress possible: more input needed (the caller decides whether it ended early)
            Err(MZError::Buf) if r.bytes_consumed > 0 || r.bytes_written > 0 || s.src_size == 0 => {
                COMPRESSION_STATUS_OK
            }
            Err(_) => COMPRESSION_STATUS_ERROR,
        }
    }

    /// # Safety
    /// `s` was initialised by [`compression_stream_init`] and is not used again.
    pub unsafe fn compression_stream_destroy(s: *mut compression_stream) -> i32 {
        // SAFETY: init's Box, released once.
        unsafe {
            if !(*s).state.is_null() {
                drop(Box::from_raw((*s).state.cast::<InflateState>()));
                (*s).state = std::ptr::null_mut();
            }
        }
        COMPRESSION_STATUS_OK
    }

    const fn crc_table() -> [u32; 256] {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    }
    static CRC: [u32; 256] = crc_table();

    /// zlib's crc32(crc, buf, len).
    pub fn crc32_update(crc: u32, data: &[u8]) -> u32 {
        let mut c = !crc;
        for &b in data {
            c = CRC[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
        }
        !c
    }
}

const TOP: &str = "vmmate.app";

fn scratch() -> PathBuf {
    let base = if Path::new("/dev/shm").is_dir() {
        PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    base.join(format!("vmmate-update-zipfuzz-{}", std::process::id()))
}

#[derive(Default, Debug)]
struct Seen {
    dirs: usize,
    files: usize,
    links: usize,
    bytes: u64,
}

/// `target` as a path relative to `dest` when resolved lexically from `from` (relative to
/// `dest`); None when it climbs out of `dest`.
fn resolve(from: &Path, target: &Path) -> Option<PathBuf> {
    let mut p: Vec<_> = from.components().collect();
    for c in target.components() {
        match c {
            Component::Normal(_) => p.push(c),
            Component::CurDir => {}
            Component::ParentDir => {
                p.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(p.iter().collect())
}

fn inside(dest: &Path, rel: &Path, seen: &mut Seen, depth: usize) {
    assert!(depth < 64);
    for e in std::fs::read_dir(dest.join(rel)).unwrap() {
        let name = e.unwrap().file_name();
        let r = rel.join(&name);
        assert!(r.starts_with(TOP), "{} is outside {TOP}", r.display());
        let m = std::fs::symlink_metadata(dest.join(&r)).unwrap();
        if m.file_type().is_symlink() {
            seen.links += 1;
            let t = std::fs::read_link(dest.join(&r)).unwrap();
            assert!(t.is_relative(), "absolute link {}", r.display());
            let to = resolve(rel, &t).unwrap_or_else(|| panic!("{} climbs out", r.display()));
            assert!(to.starts_with(TOP) && to != Path::new(TOP), "{} -> {}", r.display(), to.display());
        } else if m.is_dir() {
            seen.dirs += 1;
            inside(dest, &r, seen, depth + 1);
        } else {
            assert!(m.is_file(), "{} is neither a file, a directory nor a link", r.display());
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(m.permissions().mode() & 0o7000, 0, "{} has set-id or sticky bits", r.display());
            seen.files += 1;
            seen.bytes += m.len();
        }
    }
}

/// Extract `data`; Some(summary) when the extractor accepted it (after the containment checks).
fn extract(data: &[u8]) -> Option<zip::Summary> {
    let s = scratch();
    let _ = std::fs::remove_dir_all(&s);
    let dest = s.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    let z = s.join("a.zip");
    std::fs::write(&z, data).unwrap();
    let f = std::fs::File::open(&z).unwrap();
    let lim = zip::Limits {
        top: TOP.into(),
        max_entries: 64,
        max_total: 1 << 20,
    };
    let r = zip::extract(&f, data.len() as u64, &dest, &lim).ok();
    if let Some(sum) = &r {
        assert!(sum.bytes <= lim.max_total);
        assert!(sum.dirs + sum.files + sum.links + sum.skipped <= lim.max_entries);
        let mut seen = Seen::default();
        inside(&dest, Path::new(""), &mut seen, 0);
        assert_eq!((seen.files, seen.links, seen.bytes), (sum.files, sum.links, sum.bytes), "{sum:?}");
        assert!(seen.dirs >= sum.dirs.min(1), "{sum:?} {seen:?}");
    }
    if std::fs::remove_dir_all(&s).is_err() {
        let _ = std::process::Command::new("chmod").args(["-R", "u+w"]).arg(&s).status();
        std::fs::remove_dir_all(&s).unwrap();
    }
    r
}

pub fn run(data: &[u8]) {
    let _ = extract(data);
}
