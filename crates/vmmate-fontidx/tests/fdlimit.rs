//! Descriptors: an index build never holds all font files open at once, and running
//! out of descriptors makes the build degraded instead of a kept index. A test binary of its own,
//! because it lowers this process's descriptor limit.

use std::path::{Path, PathBuf};

use vmmate_fontidx::synth::*;
use vmmate_fontidx::*;

fn all(_: &Path) -> bool {
    true
}

fn set_limit(n: u64) {
    // SAFETY: rlimit is a plain struct, read then written for this process.
    unsafe {
        let mut lim: libc::rlimit = std::mem::zeroed();
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim), 0);
        lim.rlim_cur = n as libc::rlim_t;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &lim), 0);
    }
}

#[test]
fn a_build_under_a_low_descriptor_limit() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("vmmate-fontidx-fds-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let fonts = root.join("share/wine/fonts");
    std::fs::create_dir_all(&fonts).unwrap();
    let font = sfnt(&ft_e1_tables(false));
    for i in 0..300 {
        std::fs::write(fonts.join(format!("f{i:03}.ttf")), &font).unwrap();
    }
    let data = data_files(&root).unwrap();
    // 300 files under a limit of 64: every file still gets its faces
    set_limit(64);
    let b = build_index(data.as_ref(), b"", all, None);
    assert!(!b.degraded);
    let (_, recs, _) = read_index(&b.bytes.unwrap());
    assert_eq!(recs.len(), 300);
    assert!(recs.iter().all(|r| r.kind == 1));
    // no descriptor left: degraded, and the face cache is not built at all
    let mut held = Vec::new();
    while let Ok(f) = std::fs::File::open("/dev/null") {
        held.push(f);
    }
    let b = build_index(data.as_ref(), b"", all, None);
    assert!(b.degraded);
    let mut list = fonts.join("f000.ttf").into_os_string().into_encoded_bytes();
    list.push(0);
    assert!(build_face_cache(&list, all).is_none());
    drop(held);
    set_limit(1024);
    let _ = std::fs::remove_dir_all(&root);
}
