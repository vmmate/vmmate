//! The font index (`VMMATE_FONT_INDEX`, read by engine patch 0041): per data and host font file
//! the faces win32u adds, in order, and per face the metrics `EnumFontFamiliesExW` reports.
//!
//! The format, the face rules, the build and the client of the font metrics helper are crate
//! vmmate-fontidx, an implementation of docs/specs/controller-font-index.md (sections 3
//! to 6) and docs/specs/font-metrics-helper.md; the metrics come from that helper, a separate
//! program next to the controller (`vmmate-fontmetrics`, or `VMMATE_FONT_METRICS_HELPER`). Here
//! only the inputs and the log.

use std::path::{Path, PathBuf};

pub use vmmate_fontidx::index::{MAGIC, MAX_INDEX, METRICS_SIZE, VERSION, valid};

/// The variable that names the index file to win32u.
pub const ENV: &str = "VMMATE_FONT_INDEX";

/// Where the font metrics helper is: `VMMATE_FONT_METRICS_HELPER` (an absolute path), else
/// `vmmate-fontmetrics` beside this executable (font-metrics-helper.md section 2).
pub fn helper_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    vmmate_fontidx::helper::locate(
        std::env::var_os(vmmate_fontidx::helper::ENV).as_deref(),
        exe.as_deref().and_then(Path::parent),
    )
}

/// The index for the engine under `wine_root` and a host font list, with the helper when it
/// answers; `None` when it would exceed [`MAX_INDEX`] or the data font folder is too large.
pub fn build(wine_root: &Path, list: &[u8]) -> Option<Vec<u8>> {
    let data = vmmate_fontidx::data_files(wine_root).ok()?;
    vmmate_fontidx::build_index(
        data.as_ref(),
        list,
        crate::hostfaces::readable,
        helper_path().as_deref(),
    )
    .bytes
}

/// The font index for the engine under `wine_root` and the host's fonts, built when missing or
/// stale and waited for until `deadline`; `None`: no index for this launch, win32u lists the
/// fonts itself (docs/specs/controller-font-index.md sections 4.2 and 4.3). A build is logged
/// by [`log`], whether this launch waited for it or it finished in the background.
pub fn current(home: &Path, wine_root: &Path, deadline: std::time::Instant) -> Option<PathBuf> {
    let o = vmmate_fontidx::current_index(
        home,
        wine_root,
        crate::hostfonts::fingerprint(),
        || crate::hostfonts::current(home),
        crate::hostfaces::readable,
        helper_path().as_deref(),
        deadline,
        log,
    );
    if o.pending {
        eprintln!(
            "vmmate: font index not ready in time: this launch goes on without it, the build finishes in the background"
        );
    }
    o.path
}

/// A finished index build: its time, how the helper answered, the helper's version line and
/// what the helper wrote on stderr (the same lines for a build that finished in the
/// background, from its own thread).
fn log(o: &vmmate_fontidx::IndexOutcome) {
    if o.built {
        let helper = match (o.helper_ran, o.degraded) {
            (false, false) => "no helper",
            (true, false) => "helper answered",
            (_, true) => "degraded, retried next hour",
        };
        eprintln!(
            "vmmate: font index built in {} ms ({helper}{}){}",
            o.build_ms,
            o.version
                .as_deref()
                .map(|v| format!(", {}", v.escape_debug()))
                .unwrap_or_default(),
            if o.path.is_none() {
                ": not written"
            } else {
                ""
            }
        );
    }
    if !o.stderr.is_empty() {
        eprintln!(
            "vmmate: font metrics helper said: {}",
            o.stderr.trim_end().escape_debug()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FT-E10 for the index: the Mac's fonts and the reference engine's data fonts (when both are
    /// there) give an index within its cap that passes the reader check; the counts are printed
    /// (font-metrics-helper.md section 9.3 compares them with build A's), and the type 1 payloads
    /// average at most 768 bytes per face (FONT-INV-5 item 1; items 2 and 3 are section 9 step 4).
    #[test]
    fn indexes_the_hosts_fonts() {
        let Some(list) = crate::hostfonts::list() else {
            return;
        };
        let root = std::env::var_os("HOME")
            .map(|h| Path::new(&h).join(".vmmate/engines/wine-arm64x-wow-ref1"))
            .unwrap_or_default();
        let b = build(&root, &list).expect("the index fits its cap");
        assert!(valid(&b));
        let (_, data, host) = vmmate_fontidx::synth::read_index(&b);
        let kind1 = data.iter().chain(&host).filter(|r| r.kind == 1).count();
        let metrics = data
            .iter()
            .chain(&host)
            .flat_map(|r| &r.entries)
            .filter(|e| e.metrics.is_some())
            .count();
        let (faces, bytes) = data
            .iter()
            .chain(&host)
            .flat_map(|r| &r.entries)
            .filter(|e| e.face_type == 1)
            .fold((0usize, 0usize), |(n, s), e| (n + 1, s + e.payload.len()));
        eprintln!(
            "font index: {} data and {} host files, {kind1} kind 1, {metrics} faces with metrics, {faces} type 1 faces, {bytes} payload bytes, {} bytes",
            data.len(),
            host.len(),
            b.len()
        );
        assert!(
            bytes <= 768 * faces,
            "{bytes} payload bytes for {faces} type 1 faces"
        );
    }
}
