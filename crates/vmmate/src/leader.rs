//! The freeze leader's controller side (containment Phase 2, docs/designs/containment.md 4.2):
//! installing the `vmmate-leader` binary next to the host copy, and finding and freezing the
//! leaders of an environment at a stop. The leader process itself is `leader_proc.rs`.

use std::path::{Path, PathBuf};

pub use crate::leader_proc::leader_main;

/// The leader binary's name next to the controller's (cargo's bin target, the app bundle).
pub const LEADER_BIN: &str = "vmmate-leader";

/// The leader copy that belongs to a host copy (`envhost::install_copy`): `<host copy>.leader`
/// in `<home>/libexec`, so a profile that names the host copy can name it too, and the age
/// pruning of `envhost-*` copies takes it with its host copy.
pub fn leader_exe(host_copy: &Path) -> PathBuf {
    let mut s = host_copy.as_os_str().to_os_string();
    s.push(".leader");
    PathBuf::from(s)
}

/// The fixed identifier a development build's leader copy is signed with (`devsign`).
pub const LEADER_IDENTIFIER: &str = "ai.vmmate.dev.envhost-leader";

/// Install `src` (the leader binary) as `host_copy`'s leader copy unless the copy there was
/// made from it (bytes only, as `install_copy`: no quarantine attribute; in a development
/// build signed under [`LEADER_IDENTIFIER`], TP1), and mark it in use. None without a source.
pub fn install(host_copy: &Path, src: &Path) -> Option<PathBuf> {
    let _lock = crate::envhost::CopyLock::take(host_copy.parent()?).ok()?;
    install_locked(host_copy, src)
}

/// [`install`] with `envhost`'s copy lock held. A leader copy made from another build of the
/// leader (another controller sharing the path) is replaced, never reused.
pub(crate) fn install_locked(host_copy: &Path, src: &Path) -> Option<PathBuf> {
    let dst = leader_exe(host_copy);
    if !src.is_file() {
        return None;
    }
    let key = crate::envhost::source_key(src).ok()?;
    // a bundled controller starts only its own signed leader (helpersig; checked in place:
    // the copy is a standalone program)
    if crate::envhost::copy_matches(&dst, &key) {
        crate::helpersig::verify(&dst, crate::helpersig::Helper::Leader).ok()?;
        crate::helpersig::touch(&dst);
        return Some(dst);
    }
    let dir = dst.parent()?;
    let tmp = dir.join(format!(".leader-{}", crate::env::new_id()));
    if crate::util::copy_program(src, &tmp).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    crate::devsign::sign(&tmp, LEADER_IDENTIFIER);
    // (a rename over an older copy: leaders running it keep their image)
    if std::fs::rename(&tmp, &dst).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    crate::envhost::write_stamp(&dst, &key).ok()?;
    crate::helpersig::verify(&dst, crate::helpersig::Helper::Leader).ok()?;
    Some(dst)
}

/// Whether `pid` is a freeze leader installed in `libexec` (`<home>/libexec`): its image is a
/// leader copy there (`leader_exe`), and it is an orphan (P, which runs the same image until its
/// exec, is the controller's child, never launchd's).
pub fn is_leader(pid: i32, libexec: &Path) -> bool {
    crate::run::process_exe(pid).is_some_and(|e| {
        e.parent() == Some(libexec)
            && e.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n == "envhost.leader" || (n.starts_with("envhost-") && n.ends_with(".leader"))
            })
    }) && crate::run::parent_pid(pid) == Some(1)
}

/// The leaders of this user confined to the environment at `root` (see `run::sandboxed_pids_in`
/// for the arguments), found from `libexec`'s copies.
pub fn leaders_in(
    root: &Path,
    engine_root: &Path,
    server_dir: Option<&Path>,
    libexec: &Path,
) -> Vec<i32> {
    let libexec: PathBuf = crate::policy::real_path(libexec);
    crate::run::sandboxed_pids_matching(root, engine_root, server_dir, |p| is_leader(p, &libexec))
}

/// Ask each leader to freeze its instance (SIGUSR1). Returns those signalled.
pub fn request_freeze(pids: &[i32]) -> Vec<i32> {
    pids.iter()
        .copied()
        // SAFETY: a leader of this environment, checked by the caller (`leaders_in`) just now;
        // SIGUSR1 is ignored by it (it only makes it stat the trigger).
        .filter(|&p| unsafe { libc::kill(p, libc::SIGUSR1) } == 0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review of contain2 (LOW): a leader copy kept from another build of the leader is
    /// replaced, not reused (its name follows the host copy, which is keyed on the controller).
    #[test]
    fn a_stale_leader_copy_is_replaced() {
        let root = std::env::temp_dir().join(format!("vmm-leadcopy-{}", crate::env::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let host = root.join("envhost-0123");
        let (old, new) = (root.join("old"), root.join("new"));
        std::fs::write(&old, b"old leader").unwrap();
        std::fs::write(&new, b"new leader, other build").unwrap();
        std::fs::copy(&old, leader_exe(&host)).unwrap();
        let got = install(&host, &new).unwrap();
        assert_eq!(got, leader_exe(&host));
        assert_eq!(std::fs::read(&got).unwrap(), b"new leader, other build");
        // the same bytes are kept as they are; no source, no leader
        assert_eq!(install(&host, &new), Some(got));
        assert_eq!(
            install(&root.join("envhost-4567"), &root.join("missing")),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
