//! The Steam pin: Valve's own steam.cfg next to steam.exe. With `BootStrapperInhibitAll=enable`
//! Steam's bootstrapper starts the client it has and does not update it (Valve documents the file
//! for managed installs; nothing in the client is patched or re-signed). Written only when no
//! steam.cfg is there, removed only when it is still the one vmmate wrote: a person's own file
//! is never touched.

use crate::fingerprint::open_nofollow;
use std::io::{Read as _, Write as _};
use std::path::Path;

pub const STEAM_CFG: &str = "steam.cfg";
/// What vmmate writes (CRLF, as Windows tools write it): the published steam.cfg recipe pairs
/// the inhibit line with the self-update switch.
pub const STEAM_CFG_BODY: &str =
    "BootStrapperInhibitAll=enable\r\nBootStrapperForceSelfUpdate=disable\r\n";
/// What older versions of vmmate wrote: still removed as vmmate's own.
const STEAM_CFG_BODY_V1: &str = "BootStrapperInhibitAll=enable\r\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pinned {
    Written,
    /// vmmate's file was already there.
    Already,
    /// A steam.cfg of the person's own is there: left as it is, so no pin.
    TheirOwn,
}

fn ours(p: &Path) -> std::io::Result<bool> {
    let f = open_nofollow(p)?;
    if !f.metadata()?.is_file() {
        return Ok(false);
    }
    let mut b = Vec::new();
    f.take(4096).read_to_end(&mut b)?;
    Ok(b == STEAM_CFG_BODY.as_bytes() || b == STEAM_CFG_BODY_V1.as_bytes())
}

/// Pins Steam in its root folder (the folder of steam.exe).
pub fn pin_steam(root: &Path) -> std::io::Result<Pinned> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let p = root.join(STEAM_CFG);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o644)
        .open(&p)
    {
        Ok(mut f) => {
            f.write_all(STEAM_CFG_BODY.as_bytes())?;
            f.sync_all()?;
            Ok(Pinned::Written)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(if ours(&p).unwrap_or(false) {
                Pinned::Already
            } else {
                Pinned::TheirOwn
            })
        }
        Err(e) => Err(e),
    }
}

/// Removes vmmate's pin; true when it was there.
pub fn unpin_steam(root: &Path) -> std::io::Result<bool> {
    let p = root.join(STEAM_CFG);
    match ours(&p) {
        Ok(true) => std::fs::remove_file(&p).map(|()| true),
        Ok(false) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        // a link (ELOOP) or anything unreadable: not ours
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::tests::tmp;

    #[test]
    fn pin_and_unpin_touch_only_vmmates_file() {
        let d = tmp("pin");
        assert_eq!(pin_steam(&d).unwrap(), Pinned::Written);
        assert_eq!(
            std::fs::read_to_string(d.join(STEAM_CFG)).unwrap(),
            STEAM_CFG_BODY
        );
        assert_eq!(pin_steam(&d).unwrap(), Pinned::Already);
        assert!(unpin_steam(&d).unwrap());
        assert!(!d.join(STEAM_CFG).exists());
        assert!(!unpin_steam(&d).unwrap());
        assert!(STEAM_CFG_BODY.contains("BootStrapperForceSelfUpdate=disable"));
        // vmmate's earlier pin is still vmmate's
        std::fs::write(d.join(STEAM_CFG), STEAM_CFG_BODY_V1).unwrap();
        assert_eq!(pin_steam(&d).unwrap(), Pinned::Already);
        assert!(unpin_steam(&d).unwrap());
        // the person's own file
        std::fs::write(d.join(STEAM_CFG), "BootStrapperInhibitAll=Enable\nmine\n").unwrap();
        assert_eq!(pin_steam(&d).unwrap(), Pinned::TheirOwn);
        assert!(!unpin_steam(&d).unwrap());
        assert!(d.join(STEAM_CFG).exists());
        // a link to a host file is neither written through nor removed
        std::fs::remove_file(d.join(STEAM_CFG)).unwrap();
        let host = tmp("pin-host");
        std::fs::write(host.join("f"), STEAM_CFG_BODY).unwrap();
        std::os::unix::fs::symlink(host.join("f"), d.join(STEAM_CFG)).unwrap();
        assert_eq!(pin_steam(&d).unwrap(), Pinned::TheirOwn);
        assert!(!unpin_steam(&d).unwrap());
        assert!(host.join("f").exists());
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&host);
    }
}
