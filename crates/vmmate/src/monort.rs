//! Packed Wine Mono (.NET Framework runtime) for VMMate's own Windows bases and environments.
//!
//! VMMate ships the official, unchanged `wine-mono-10.4.1-x86.msi` inside its app bundle
//! (`Contents/Resources/mono`) and installs it offline into VMMate's own Windows bases
//! and into existing environments when a .NET Framework program is opened. Nothing is downloaded.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// Official Wine Mono MSI shipped with VMMate.
pub const FILE: &str = "wine-mono-10.4.1-x86.msi";
/// SHA-256 of [`FILE`] (matches Wine's `dlls/appwiz.cpl/addons.c` and `scripts/base-full.sh`).
pub const SHA256: &str = "071f4b2887e1c97a11d791ff3d65be9429eed6dec4c2708888bfd546ba358e23";
/// Exact size of [`FILE`] in bytes.
pub const BYTES: u64 = 85_504_000;
/// Kill switch: `"0"` turns all automatic Wine Mono setup off; unset or anything else is on.
pub const SWITCH: &str = "VMMATE_SETUP_MONO";
/// Mono's 64-bit stand-in DLL installer inside a prefix (`scripts/base-full.sh`).
pub const FAKES_INSTALLER: &str = "C:\\windows\\mono\\mono-2.0\\support\\installinf-x86_64.exe";
/// INF passed to [`FAKES_INSTALLER`].
pub const FAKES_INF: &str = "C:\\windows\\mono\\mono-2.0\\support\\dotnetfakedlls.inf";

const DIR_ENV: &str = "VMMATE_MONO_DIR";

fn packed_in(
    dir_override: Option<&Path>,
    bundled_dir: Option<&Path>,
    switch: Option<&str>,
) -> Option<PathBuf> {
    if switch == Some("0") {
        return None;
    }
    let dir = dir_override.or(bundled_dir)?;
    let file = dir.join(FILE);
    std::fs::symlink_metadata(&file)
        .is_ok_and(|m| m.file_type().is_file())
        .then_some(file)
}

/// Path to the packed Wine Mono installer file, if enabled and present as a regular file.
/// If `VMMATE_MONO_DIR` is set, only that folder counts; else `<canonical exe dir>/../Resources/mono`.
pub fn packed() -> Option<PathBuf> {
    let switch = std::env::var(SWITCH).ok();
    let dir_override = std::env::var_os(DIR_ENV).map(PathBuf::from);
    let bundled_dir = if dir_override.is_none() {
        std::env::current_exe()
            .ok()
            .and_then(|e| std::fs::canonicalize(e).ok())
            .and_then(|e| e.parent().map(|d| d.join("../Resources/mono")))
    } else {
        None
    };
    packed_in(
        dir_override.as_deref(),
        bundled_dir.as_deref(),
        switch.as_deref(),
    )
}

fn packed_file_at(path: Option<PathBuf>, expected_sha256: &str) -> Result<crate::fetch::Fetched> {
    let path = path.ok_or_else(|| {
        Error::NotFound(format!("packed Wine Mono installer ({FILE}) is missing"))
    })?;
    let meta = std::fs::symlink_metadata(&path).map_err(|e| Error::io_path("stat", &path, e))?;
    if !meta.file_type().is_file() {
        return Err(Error::NotFound(format!(
            "packed Wine Mono installer {} is not a regular file",
            path.display()
        )));
    }
    let got = crate::util::sha256_file(&path)?;
    if got != expected_sha256 {
        return Err(Error::HashMismatch(format!(
            "packed Wine Mono installer {} has sha256 {got}, expected {expected_sha256}; nothing was run",
            path.display()
        )));
    }
    Ok(crate::fetch::Fetched {
        path,
        sha256: got,
        bytes: meta.len(),
        cached: true,
        resumed_from: 0,
        download_ms: 0,
        signature: None,
    })
}

/// Verified packed Wine Mono installer as a [`crate::fetch::Fetched`] (never downloads).
pub fn packed_file() -> Result<crate::fetch::Fetched> {
    packed_file_at(packed(), SHA256)
}

/// True only for VMMate's default Windows base and its stacked runtime-layer bases (never recipe
/// app bases or custom bases).
pub fn ours(name: &str) -> bool {
    crate::recipebase::is_reserved_default_base(name)
        && !crate::setup::apps().any(|a| name.eq_ignore_ascii_case(a.base))
}

/// Whether Wine Mono is installed in `prefix`.
pub fn installed(prefix: &Path) -> bool {
    crate::fetch::WINE_MONO
        .installed_at(&prefix.join("drive_c"))
        .is_some()
}

/// Whether `prefix` has Microsoft's own .NET Framework 4 (a program's setup installed it): its
/// runtime, or an `mscoree.dll` that is not Wine's. Wine Mono is never put on top of it.
pub fn microsofts_own(prefix: &Path) -> bool {
    let windows = prefix.join("drive_c/windows");
    let runtime = ["Framework", "Framework64"].iter().any(|f| {
        std::fs::symlink_metadata(
            windows
                .join("Microsoft.NET")
                .join(f)
                .join("v4.0.30319/clr.dll"),
        )
        .is_ok()
    });
    let mscoree = windows.join("system32/mscoree.dll");
    runtime
        || crate::guestfs::read_capped(prefix, &mscoree, 64 << 20)
            .is_ok_and(|b| !b.is_empty() && !crate::pecopies::is_wine_builtin(&b))
}

/// The failure counter's key for environment `id` ([`crate::baserefresh::gave_up`]).
pub fn env_key(id: &str) -> String {
    format!("mono-env-{id}")
}

/// Count how an install into environment `id` ended: a failure adds one (the person's Cancel
/// does not), a success starts afresh.
pub fn count_env<T>(home: &Path, id: &str, r: &Result<T>) {
    match r {
        Ok(_) => crate::baserefresh::clear_failures(home, &env_key(id)),
        Err(e) => note_env(home, id, e),
    }
}

/// [`count_env`]'s failure side.
pub fn note_env(home: &Path, id: &str, e: &Error) {
    if !matches!(e, Error::Cancelled(_)) {
        crate::baserefresh::note_failure(home, &env_key(id), SHA256, &e.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-monort-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn packed_checks_override_bundle_link_missing_and_switch() {
        let root = tmp("packed");
        let override_dir = root.join("override");
        let bundle_dir = root.join("bundle");
        let link_dir = root.join("link");
        let empty_dir = root.join("empty");
        for d in [&override_dir, &bundle_dir, &link_dir, &empty_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let override_file = override_dir.join(FILE);
        let bundle_file = bundle_dir.join(FILE);
        std::fs::write(&override_file, b"override").unwrap();
        std::fs::write(&bundle_file, b"bundle").unwrap();
        std::os::unix::fs::symlink(&bundle_file, link_dir.join(FILE)).unwrap();

        // Explicit folder given: uses only that folder.
        assert_eq!(
            packed_in(Some(&override_dir), Some(&bundle_dir), None),
            Some(override_file.clone())
        );
        assert_eq!(
            packed_in(Some(&empty_dir), Some(&bundle_dir), None),
            None,
            "override dir missing file must not fall back to bundle"
        );

        // App bundle folder when no override is given.
        assert_eq!(
            packed_in(None, Some(&bundle_dir), None),
            Some(bundle_file.clone())
        );
        assert_eq!(packed_in(None, Some(&empty_dir), None), None);
        assert_eq!(packed_in(None, None, None), None);

        // Symlink is refused.
        assert_eq!(packed_in(Some(&link_dir), None, None), None);
        assert_eq!(packed_in(None, Some(&link_dir), None), None);

        // Switch "0" turns it off; anything else leaves it on.
        assert_eq!(packed_in(Some(&override_dir), None, Some("0")), None);
        assert_eq!(packed_in(None, Some(&bundle_dir), Some("0")), None);
        assert_eq!(
            packed_in(Some(&override_dir), None, Some("1")),
            Some(override_file.clone())
        );
        assert_eq!(
            packed_in(Some(&override_dir), None, Some("")),
            Some(override_file)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn packed_file_verifies_hash_and_reports_not_found() {
        let root = tmp("hash");
        let file = root.join(FILE);
        std::fs::write(&file, b"not-the-real-msi").unwrap();

        let err = packed_file_at(Some(file.clone()), SHA256).unwrap_err();
        assert!(matches!(err, Error::HashMismatch(_)), "{err:?}");

        let err = packed_file_at(None, SHA256).unwrap_err();
        assert!(matches!(err, Error::NotFound(_)), "{err:?}");

        let want = crate::util::sha256_hex(b"not-the-real-msi");
        let fetched = packed_file_at(Some(file.clone()), &want).unwrap();
        assert_eq!(fetched.path, file);
        assert_eq!(fetched.sha256, want);
        assert_eq!(fetched.bytes, b"not-the-real-msi".len() as u64);
        assert!(fetched.cached);
        assert_eq!(fetched.resumed_from, 0);
        assert_eq!(fetched.download_ms, 0);
        assert!(fetched.signature.is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn microsofts_own_framework_is_told_from_wines() {
        let root = tmp("own");
        let w = root.join("drive_c/windows");
        std::fs::create_dir_all(w.join("system32")).unwrap();
        assert!(!microsofts_own(&root), "nothing there");

        let mscoree = w.join("system32/mscoree.dll");
        let mut wine = vec![0u8; 0x40];
        wine.extend_from_slice(b"Wine builtin DLL\0\0\0\0");
        std::fs::write(&mscoree, &wine).unwrap();
        assert!(!microsofts_own(&root), "Wine's mscoree.dll");
        std::fs::write(&mscoree, [0u8; 0x80]).unwrap();
        assert!(microsofts_own(&root), "another mscoree.dll");
        std::fs::write(&mscoree, &wine).unwrap();

        let clr = w.join("Microsoft.NET/Framework/v4.0.30319/clr.dll");
        std::fs::create_dir_all(clr.parent().unwrap()).unwrap();
        std::fs::write(&clr, b"MZ").unwrap();
        assert!(microsofts_own(&root), "its runtime");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_environment_counts_failures_but_not_a_cancel() {
        let home = tmp("count");
        let gave_up = || crate::baserefresh::gave_up(&home, &env_key("e1"), SHA256);
        let failed = || Err::<(), _>(Error::NotFound("x".into()));
        for _ in 0..crate::baserefresh::MAX_TRIES + 1 {
            count_env::<()>(&home, "e1", &Err(Error::Cancelled("by the person".into())));
        }
        assert!(!gave_up(), "a Cancel never counts");
        for i in 0..crate::baserefresh::MAX_TRIES {
            assert!(!gave_up(), "after {i}");
            count_env(&home, "e1", &failed());
        }
        assert!(gave_up());
        assert!(!crate::baserefresh::gave_up(&home, &env_key("e2"), SHA256));
        count_env(&home, "e1", &Ok(()));
        assert!(!gave_up(), "a success starts afresh");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn ours_matches_only_default_windows_base_and_its_layers() {
        let default_base = crate::setup::DEFAULT_WINDOWS_BASE;
        let vcrun_layer = crate::layers::layered_name(default_base, &[crate::layers::VCRUN.id]);
        assert!(ours(default_base));
        assert!(ours(&default_base.to_ascii_uppercase()));
        assert!(ours(&vcrun_layer));
        assert!(!ours("custom-base"));
        assert!(!ours("win64"));
        assert!(!ours(crate::setup::SAMPLE.base));
        assert!(!ours(&crate::setup::SAMPLE.base.to_ascii_uppercase()));
        for app in crate::setup::apps() {
            assert!(!ours(app.base), "{}", app.base);
        }
    }
}
