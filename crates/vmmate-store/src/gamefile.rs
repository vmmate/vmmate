//! What the per-game answer files in the data folder share: a game's key and the durable write.

use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Stable map key for `(env, exe)`: `<env>|<exe lowercase ASCII with '/' as '\\'>`.
pub fn key(env: &str, exe: &str) -> String {
    let mut out = String::with_capacity(env.len() + 1 + exe.len());
    out.push_str(env);
    out.push('|');
    for c in exe.chars() {
        if c == '/' {
            out.push('\\');
        } else {
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// Keep a damaged `home/file` under another name in `home`, so a new one can be started. A
/// symlink is moved itself; what it names is untouched.
pub(crate) fn set_aside(home: &Path, file: &str, why: &str) -> io::Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let kept = format!("{file}.damaged-{nanos}-{seq}");
    std::fs::rename(home.join(file), home.join(&kept))?;
    eprintln!("vmmate: {file} was damaged ({why}); it is kept as {kept}");
    Ok(())
}

/// Write `bytes` as `home/file` (mode 0600): a new file, synced, renamed over the old one.
pub(crate) fn write_durable(home: &Path, file: &str, bytes: &[u8]) -> io::Result<()> {
    std::fs::create_dir_all(home)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = home.join(format!(".{file}.{}.{nanos}.{seq}.tmp", std::process::id()));
    let dest = home.join(file);
    let r = (|| -> io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}
