//! The host font face cache (`VMMATE_FONT_FACES`, read by engine patch 0018): per host font file
//! the faces win32u's own OpenType reader would take, each as a small sfnt, so that GUI
//! processes do not parse the Mac's fonts themselves.
//!
//! The format, the face rules and the build are crate vmmate-fontidx, an
//! implementation of docs/specs/controller-font-index.md (sections 3 to 5); here only the host
//! font list (hostfonts.rs) and the folders the sandbox lets an environment read.

use std::path::{Path, PathBuf};

pub use vmmate_fontidx::faces::{MAGIC, MAX_CACHE, valid};

/// The variable that names the cache file to win32u.
pub const ENV: &str = "VMMATE_FONT_FACES";

/// Whether a host font file's canonical path lies under one of the folders every environment may
/// read (`policy::SYSTEM_READ`): any other file stays in-process, so that win32u fails to open it
/// as it would without the cache (FONT-1).
pub(crate) fn readable(canonical: &Path) -> bool {
    static ROOTS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
    ROOTS
        .get_or_init(|| {
            crate::policy::SYSTEM_READ
                .iter()
                .map(|s| crate::policy::real_path(Path::new(s)))
                .collect()
        })
        .iter()
        .any(|r| canonical.starts_with(r))
}

/// The face cache for a host font list (NUL-separated absolute paths); `None` when it would
/// exceed [`MAX_CACHE`].
pub fn build(list: &[u8]) -> Option<Vec<u8>> {
    vmmate_fontidx::build_face_cache(list, readable)
}

/// The face cache for the host's fonts, built when missing or stale and waited for until
/// `deadline`; `None`: no cache for this launch, win32u reads the font files itself
/// (docs/specs/controller-font-index.md sections 4.1 and 4.3).
pub fn current(home: &Path, deadline: std::time::Instant) -> Option<PathBuf> {
    vmmate_fontidx::current_faces(
        home,
        crate::hostfonts::fingerprint(),
        || crate::hostfonts::current(home),
        readable,
        deadline,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FT-E10 / FONT-INV-4: the Mac's fonts give a cache within its cap that passes the reader
    /// check, at least 80 % of the files get faces (measured under FONT-6), and the blobs average
    /// at most 768 bytes per face (FONT-INV-5 item 1).
    #[test]
    fn parses_the_hosts_fonts() {
        let Some(list) = crate::hostfonts::list() else {
            return;
        };
        let b = build(&list).expect("the host fonts' cache fits its cap");
        assert!(valid(&b));
        let files = vmmate_fontidx::host_paths(&list).len();
        let recs = vmmate_fontidx::synth::read_faces(&b);
        let with = recs.iter().filter(|r| r.kind == 1).count();
        let (faces, bytes) = recs
            .iter()
            .flat_map(|r| &r.entries)
            .fold((0usize, 0usize), |(n, s), e| (n + 1, s + e.payload.len()));
        eprintln!(
            "face cache: {with} of {files} host font files get faces, {faces} faces, {bytes} blob bytes, {} bytes",
            b.len()
        );
        assert!(with * 100 >= files * 80, "{with} of {files}");
        assert!(bytes <= 768 * faces, "{bytes} blob bytes for {faces} faces");
    }

    /// The sandbox's read folders decide, by canonical path (FT-N8).
    #[test]
    fn only_folders_the_sandbox_reads() {
        assert!(readable(&crate::policy::real_path(Path::new(
            "/System/Library/Fonts/Helvetica.ttc"
        ))));
        assert!(readable(Path::new("/Library/Fonts/x.ttf")));
        assert!(!readable(Path::new("/Users/someone/Library/Fonts/x.ttf")));
        assert!(!readable(Path::new("/Systemx/x.ttf")));
    }
}
