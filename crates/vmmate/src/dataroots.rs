//! Per-base data roots (switch VMMATE_DATA_ROOTS, docs/designs/data-roots.md): a base the
//! mapping lists lives at `<root>/bases/<name>` and every environment cloned from it at
//! `<root>/prefixes/<id>`, so the clone stays one clonefile on that volume. The mapping and every
//! controller record stay in the home. Unset, nothing changes and no path outside the home is
//! looked at (the packaged app and the status bar have no removable-volume grant).

use std::collections::BTreeMap;
use std::ffi::{CStr, OsStr};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

pub const SWITCH: &str = "VMMATE_DATA_ROOTS";
/// The mapping's default place, in the home (`VMMATE_DATA_ROOTS=1`).
pub const FILE: &str = "data-roots.json";
/// <sys/mount.h>: the volume reports every file as owned by whoever looks (`noowners`).
const MNT_IGNORE_OWNERSHIP: u32 = 0x0020_0000;
/// <sys/mount.h>: mounted removable media.
const MNT_REMOVABLE: u32 = 0x0000_0200;
/// Space a root must keep free for a new base or environment.
pub const MIN_FREE: u64 = 10 << 30;
/// Space the internal disk keeps free after a base-move home (CREW Storage: stop building under
/// 15 GB free).
pub const INTERNAL_FLOOR: u64 = 15 << 30;
const MAX_FILE: u64 = 64 << 10;
/// Words in a base's name that mark account or sign-in data.
const ACCOUNT_WORDS: [&str; 14] = [
    "steam", "gog", "battle", "epic", "login", "signin", "signedin", "account", "ubisoft", "uplay",
    "origin", "eaapp", "riot", "rockstar",
];
/// Store clients whose folders hold sign-in data.
const ACCOUNT_CLIENTS: [&str; 13] = [
    "drive_c/Program Files (x86)/Steam/steam.exe",
    "drive_c/Program Files/Steam/steam.exe",
    "drive_c/Program Files (x86)/GOG Galaxy",
    "drive_c/Program Files (x86)/Battle.net",
    "drive_c/Program Files (x86)/Epic Games/Launcher",
    "drive_c/Program Files/Epic Games/Launcher",
    "drive_c/Program Files/Electronic Arts/EA Desktop",
    "drive_c/Program Files (x86)/Origin",
    "drive_c/Program Files (x86)/Ubisoft/Ubisoft Game Launcher",
    "drive_c/Program Files/Ubisoft/Ubisoft Game Launcher",
    "drive_c/Riot Games/Riot Client",
    "drive_c/Program Files/Rockstar Games/Launcher",
    "drive_c/Program Files (x86)/Rockstar Games/Launcher",
];

/// The mapping file: `{"roots": {"x9": "/Volumes/X9/vmmate"}, "bases": {"gv2-games": "x9"}}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub roots: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub bases: BTreeMap<String, String>,
    /// Bases with account or sign-in data beyond those recognised by name, guard or client.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub account_bases: Vec<String>,
    /// Roots the person decided may hold account or sign-in bases although their volume is
    /// external or ignores ownership. Lead decision 18 Nov: it stays empty, so
    /// account and sign-in data stays on the internal disk; no code writes it, and only the
    /// person edits it by hand. A volume that is encrypted and honours ownership needs no entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub account_roots: Vec<String>,
    /// Each root's volume UUID, recorded by the first base-move onto it: another drive mounted
    /// at the same `/Volumes/<name>` is refused (ownership checks
    /// mean nothing on a volume that ignores it).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub volume_uuids: BTreeMap<String, String>,
}

/// What statfs says about the volume a path is on.
#[derive(Debug, Clone, PartialEq)]
pub struct Volume {
    pub fstype: String,
    pub ignore_ownership: bool,
    pub mounted_on: PathBuf,
    pub free: u64,
    /// Removable, ejectable or external media (or unknown): macOS's Removable Volumes class.
    /// Engine processes are their own TCC subject (spawned disclaimed), so no terminal app
    /// grant covers them there: they never start on such a root (`Root::refuse_engine`).
    pub removable: bool,
    /// The volume's UUID (DiskArbitration), when it has one.
    pub uuid: Option<String>,
    /// DiskArbitration says the media is encrypted (FileVault, an encrypted external APFS volume).
    pub encrypted: bool,
}

pub type Probe = fn(&Path) -> std::io::Result<Volume>;

/// A root that passed every check.
#[derive(Debug, Clone)]
pub struct Root {
    pub name: String,
    pub path: PathBuf,
    pub volume: Volume,
    /// The mapping lists this root in `account_roots`: the person accepted account bases here.
    pub account_ok: bool,
}

impl Root {
    /// Refuse anything that would start an engine process on this root: on removable media its
    /// first open of the prefix raises a Removable Volumes prompt and blocks. Such a
    /// root holds bases for storage and base-move only. Checked before anything spawns.
    pub fn refuse_engine(&self) -> Result<()> {
        self.refuse_engine_with(crate::xvol::enabled())
    }

    /// [`refuse_engine`](Self::refuse_engine) with the external-volume switch given: with
    /// `VMMATE_XVOL=1` (XV1, docs/designs/xvol.md) engines run on removable media too, their
    /// processes attributed to the vmmate-volumes helper (the spawner checks the rest).
    pub fn refuse_engine_with(&self, xvol: bool) -> Result<()> {
        if self.volume.removable && !xvol {
            return Err(Error::PolicyViolation(format!(
                "data root {} is on removable or external media ({}): Windows programs run there only with {}=1 (docs/designs/xvol.md: their processes need the Removable Volumes permission of the vmmate-volumes helper, else macOS would ask); without it the root holds bases for storage and vmmate base-move only",
                self.name,
                self.volume.mounted_on.display(),
                crate::xvol::SWITCH
            )));
        }
        Ok(())
    }

    pub fn bases(&self) -> Result<PathBuf> {
        sub_dir(&self.path, "bases")
    }

    pub fn prefixes(&self) -> Result<PathBuf> {
        sub_dir(&self.path, "prefixes")
    }

    /// The prefix of environment `env_id` on this root: `prefixes/<id>`, a real folder when it
    /// exists. A link there (anyone can plant one on a noowners volume) would hand the environment
    /// another prefix's wineserver directory, and with it that environment's egress proxy and
    /// allowlist, so it is refused before any server directory is computed.
    pub fn env_dir(&self, env_id: &str) -> Result<PathBuf> {
        let p = self.prefixes()?.join(env_id);
        if std::fs::symlink_metadata(&p).is_ok() {
            real_dir(&p)?;
        }
        Ok(p)
    }
}

/// The switch's mapping. Read again at every lookup, so a resident controller sees a base-move.
pub struct DataRoots {
    file: std::result::Result<PathBuf, String>,
    probe: Probe,
}

impl DataRoots {
    /// None while the switch is unset, empty or `0`; `1` is `<home>/data-roots.json`, anything
    /// else must be the mapping file's absolute path.
    pub fn from_env(home: &Path) -> Option<Self> {
        Self::from_value(home, &vmmate_brand::var_os(SWITCH)?)
    }

    fn from_value(home: &Path, v: &OsStr) -> Option<Self> {
        if v.is_empty() || v == "0" {
            return None;
        }
        let file = if v == "1" {
            Ok(home.join(FILE))
        } else if Path::new(v).is_absolute() {
            Ok(PathBuf::from(v))
        } else {
            Err(format!(
                "{SWITCH} must be 1 or the mapping file's absolute path, not {v:?}"
            ))
        };
        Some(Self {
            file,
            probe: probe_volume,
        })
    }

    pub fn with_probe(file: PathBuf, probe: Probe) -> Self {
        Self {
            file: Ok(file),
            probe,
        }
    }

    pub fn file(&self) -> Result<&Path> {
        self.file
            .as_deref()
            .map_err(|e| Error::InvalidArgument(e.clone()))
    }

    /// The mapping; a missing file is an empty one.
    pub fn config(&self) -> Result<Config> {
        let f = self.file()?;
        let md = match std::fs::symlink_metadata(f) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(Error::io_path("read", f, e)),
        };
        if !md.is_file() || md.len() > MAX_FILE {
            return Err(Error::InvalidArgument(format!(
                "{}: not a file of at most {MAX_FILE} bytes",
                f.display()
            )));
        }
        let bytes = std::fs::read(f).map_err(|e| Error::io_path("read", f, e))?;
        let c: Config = serde_json::from_slice(&bytes)
            .map_err(|e| Error::InvalidArgument(format!("{}: {e}", f.display())))?;
        for name in c.roots.keys() {
            valid_root_name(name)?;
        }
        for (base, root) in &c.bases {
            crate::engine::openwine::valid_base_name(base)?;
            if !c.roots.contains_key(root) {
                return Err(Error::InvalidArgument(format!(
                    "{}: base {base} names data root {root:?}, which is not in roots",
                    f.display()
                )));
            }
        }
        Ok(c)
    }

    /// The mapping's lock (`<file>.lock`, flock), held while the guard lives: a base-move holds it
    /// from its first read of the mapping to its write, so two moves never interleave. Not
    /// blocking: a second move is refused at once rather than waiting out an hours-long copy.
    /// Released by an explicit unlock ([`crate::lockfile`]): a child forked meanwhile must not
    /// refuse the next move.
    pub fn lock(&self) -> Result<crate::lockfile::LockFile> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let mut name = self.file()?.as_os_str().to_owned();
        name.push(".lock");
        let p = PathBuf::from(name);
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&p)
            .map_err(|e| Error::io_path("open", &p, e))?;
        // SAFETY: f is an open descriptor for the call's duration.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(Error::Busy(format!(
                "{} is held by another base-move",
                p.display()
            )));
        }
        Ok(crate::lockfile::LockFile::held(f))
    }

    pub fn write_config(&self, c: &Config) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(c)
            .map_err(|e| Error::io("serialize data roots", e.into()))?;
        crate::policy::write_durable(self.file()?, &bytes)
    }

    /// Root `name`, checked.
    pub fn root(&self, name: &str) -> Result<Root> {
        let c = self.config()?;
        let path = c.roots.get(name).ok_or_else(|| {
            Error::InvalidArgument(format!(
                "data root {name:?} is not in {}",
                self.file()
                    .map_or_else(|_| SWITCH.into(), |f| f.display().to_string())
            ))
        })?;
        let mut root = self.check(name, path, c.volume_uuids.get(name).map(String::as_str))?;
        root.account_ok = c.account_roots.iter().any(|r| r == name);
        Ok(root)
    }

    /// The checked root base `base` is mapped to (None: it lives in the home). An account or
    /// sign-in base (by name, the mapping's list, or `guarded`: it has an input-guard record) is
    /// refused on a volume that ignores ownership.
    pub fn root_for_base(&self, base: &str, guarded: bool) -> Result<Option<Root>> {
        let c = self.config()?;
        let Some(name) = c.bases.get(base) else {
            return Ok(None);
        };
        let mut root = self.check(
            name,
            &c.roots[name],
            c.volume_uuids.get(name).map(String::as_str),
        )?;
        root.account_ok = c.account_roots.iter().any(|r| r == name);
        refuse_account(
            &root,
            base,
            is_account_base(base, &c.account_bases, guarded, None),
        )?;
        Ok(Some(root))
    }

    /// The root whose `prefixes/<env_id>` is `dir` (an unfinished build's marker), if it is mounted.
    pub fn root_of_env_dir(&self, env_id: &str, dir: &Path) -> Option<String> {
        let c = self.config().ok()?;
        c.roots.iter().find_map(|(name, path)| {
            (path.join("prefixes").join(env_id) == dir
                && self
                    .check(name, path, c.volume_uuids.get(name).map(String::as_str))
                    .is_ok())
            .then(|| name.clone())
        })
    }

    /// Record root `name`'s volume UUID in `c` unless one is recorded (the first base-move onto
    /// it, under the mapping's lock): from then on only that drive serves the root.
    pub fn pin_volume(&self, c: &mut Config, name: &str) -> Result<()> {
        if c.volume_uuids.contains_key(name) {
            return Ok(());
        }
        let path = c.roots.get(name).ok_or_else(|| {
            Error::InvalidArgument(format!("data root {name:?} is not in the mapping"))
        })?;
        match self.check(name, path, None)?.volume.uuid {
            Some(u) => {
                c.volume_uuids.insert(name.to_string(), u);
            }
            None => eprintln!(
                "vmmate: warning: data root {name} ({}) has no volume UUID, so it is not pinned to its drive: another drive mounted at the same place would serve it",
                path.display()
            ),
        }
        Ok(())
    }

    fn check(&self, name: &str, path: &Path, pinned: Option<&str>) -> Result<Root> {
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return Err(Error::InvalidArgument(format!(
                "data root {name}: {} is not an absolute path without . or ..",
                path.display()
            )));
        }
        let not_mounted = |why: String| {
            Error::NotFound(format!(
                "data root {name} is not mounted: {why} (plug the drive in; nothing falls back to the internal disk)"
            ))
        };
        let md = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(not_mounted(format!("{} is missing", path.display())));
            }
            Err(e) => return Err(Error::io_path("read", path, e)),
        };
        // a drive yanked between the lstat and here: EIO, ENXIO or ENOENT, all "not mounted"
        let volume = (self.probe)(path).map_err(|e| match e.raw_os_error() {
            Some(libc::EIO | libc::ENXIO | libc::ENOENT | libc::ENODEV) => {
                not_mounted(format!("statfs {}: {e}", path.display()))
            }
            _ => Error::io_path("statfs", path, e),
        })?;
        if let Some(mp) = volumes_mount_point(path)
            && volume.mounted_on != mp
        {
            return Err(not_mounted(format!(
                "{} is on {}, not on the volume mounted at {}",
                path.display(),
                volume.mounted_on.display(),
                mp.display()
            )));
        }
        if let Some(want) = pinned
            && volume.uuid.as_deref() != Some(want)
        {
            return Err(Error::PolicyViolation(format!(
                "data root {name}: the volume at {} is not the drive the root was set up on (volume UUID {}, recorded {want}); plug that drive in, or if it was reformatted remove {name} from volume_uuids in {}",
                volume.mounted_on.display(),
                volume.uuid.as_deref().unwrap_or("unknown"),
                self.file()
                    .map_or_else(|_| SWITCH.into(), |f| f.display().to_string())
            )));
        }
        if crate::policy::real_path(path) != path || !md.is_dir() {
            return Err(Error::PolicyViolation(format!(
                "data root {name}: {} is not a folder reached without symlinks",
                path.display()
            )));
        }
        // SAFETY: getuid has no preconditions.
        if md.uid() != unsafe { libc::getuid() } {
            return Err(Error::PolicyViolation(format!(
                "data root {name}: {} is not yours",
                path.display()
            )));
        }
        if volume.fstype != "apfs" {
            return Err(Error::InvalidArgument(format!(
                "data root {name}: {} is on {}, not APFS (environments are clonefile clones of their base)",
                path.display(),
                volume.fstype
            )));
        }
        if volume.free < MIN_FREE {
            return Err(Error::DiskQuota(format!(
                "data root {name}: {} bytes free, reserve is {MIN_FREE}",
                volume.free
            )));
        }
        Ok(Root {
            name: name.to_string(),
            path: path.to_path_buf(),
            volume,
            account_ok: false,
        })
    }
}

/// `/Volumes/<v>` for a path under it: the folder of an unplugged drive may be left behind as a
/// plain folder on the internal disk, and must never be used then.
fn volumes_mount_point(p: &Path) -> Option<PathBuf> {
    let mut c = p.components();
    match (c.next(), c.next(), c.next()) {
        (Some(Component::RootDir), Some(Component::Normal(v)), Some(Component::Normal(name)))
            if v == "Volumes" =>
        {
            Some(Path::new("/Volumes").join(name))
        }
        _ => None,
    }
}

fn valid_root_name(n: &str) -> Result<()> {
    if n.is_empty()
        || n.len() > 32
        || !n
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(Error::InvalidArgument(format!(
            "data root name {n:?}: 1-32 letters, digits, - or _"
        )));
    }
    Ok(())
}

/// `<root>/<name>` as a real folder, made 0700 if missing.
fn sub_dir(root: &Path, name: &str) -> Result<PathBuf> {
    let p = root.join(name);
    match std::fs::symlink_metadata(&p) {
        Ok(m) if m.is_dir() => Ok(p),
        Ok(_) => Err(Error::PolicyViolation(format!(
            "{} is not a folder",
            p.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            make_private_dir(&p)?;
            Ok(p)
        }
        Err(e) => Err(Error::io_path("read", &p, e)),
    }
}

/// Whether base `base` holds account or sign-in data: its name, the mapping's list, an input
/// guard, or (with `dir`) a store client inside it.
pub fn is_account_base(base: &str, listed: &[String], guarded: bool, dir: Option<&Path>) -> bool {
    let n = base.to_ascii_lowercase();
    ACCOUNT_WORDS.iter().any(|w| n.contains(w))
        || listed.iter().any(|b| b.eq_ignore_ascii_case(base))
        || guarded
        || dir.is_some_and(|d| {
            ACCOUNT_CLIENTS
                .iter()
                .any(|c| std::fs::symlink_metadata(d.join(c)).is_ok())
        })
}

/// Kill switch of account bases on a data root (default on): `0` refuses them
/// on any volume that ignores ownership or is external, as before.
pub const ACCOUNTS_SWITCH: &str = "VMMATE_XVOL_ACCOUNTS";

/// An account base lives on a volume that ignores ownership, or on removable or external media,
/// only where its tokens are protected: the volume is encrypted and honours ownership (another
/// Mac account sees nothing, an unplugged drive is unreadable), or the person listed the root in
/// `account_roots`. `VMMATE_XVOL_ACCOUNTS=0` keeps the outright refusal.
pub fn refuse_account(root: &Root, base: &str, account: bool) -> Result<()> {
    let on = vmmate_brand::var_os(ACCOUNTS_SWITCH).is_none_or(|v| v != "0");
    refuse_account_with(root, base, account, on)
}

/// [`refuse_account`] with the kill switch's state given.
pub fn refuse_account_with(root: &Root, base: &str, account: bool, on: bool) -> Result<()> {
    if !account || !(root.volume.ignore_ownership || root.volume.removable) {
        return Ok(());
    }
    if on && (root.account_ok || (root.volume.encrypted && !root.volume.ignore_ownership)) {
        return Ok(());
    }
    Err(Error::PolicyViolation(format!(
        "base {base} holds account or sign-in data: refused on data root {} ({} is removable or external media, or mounted with ownership ignored, and is neither encrypted with ownership honoured nor listed in account_roots of the mapping; {ACCOUNTS_SWITCH}=0 refuses always)",
        root.name,
        root.volume.mounted_on.display()
    )))
}

/// Make folder `p` with mode 0700: on a volume that honours ownership another Mac account sees
/// nothing below it.
pub fn make_private_dir(p: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(p)
        .map_err(|e| Error::io_path("create", p, e))
}

/// Set folder `p` (a base or a prefix just placed on a root) to mode 0700.
pub fn make_private(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| Error::io_path("chmod 0700", p, e))
}

/// `p` is a real folder, not a link (a noowners volume lets anyone plant one).
pub fn real_dir(p: &Path) -> Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(Error::PolicyViolation(format!(
            "{} is not a folder (a link or a file)",
            p.display()
        ))),
        Err(e) => Err(Error::io_path("read", p, e)),
    }
}

/// Room for a copy of `size` bytes on `place` with `free` bytes free, keeping `reserve` free.
pub fn need_space(place: &str, free: u64, size: u64, reserve: u64) -> Result<()> {
    if free < size.saturating_add(reserve) {
        return Err(Error::DiskQuota(format!(
            "{place}: {free} bytes free; the base needs {size} plus the {reserve} reserve"
        )));
    }
    Ok(())
}

/// Refuse a base tree holding a link that leaves it, outside `dosdevices` (whose drive links
/// point out on purpose) and the host font links under [`crate::winfonts::HOST_DIR`] that lead to
/// a Mac system font ([`crate::winfonts::host_target_ok`]; every base built from an environment
/// has them: bn-games held 262 into /System/Library/Fonts): a tampered root could plant one, and a
/// move home would import it.
pub fn refuse_escaping_links(root: &Path) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).map_err(|e| Error::io_path("read", &dir, e))? {
            let e = e.map_err(|e| Error::io_path("read", &dir, e))?;
            let p = e.path();
            let t = e.file_type().map_err(|e| Error::io_path("read", &p, e))?;
            if t.is_dir() {
                if dir != root || e.file_name() != "dosdevices" {
                    stack.push(p);
                }
            } else if t.is_symlink() {
                let target =
                    std::fs::read_link(&p).map_err(|e| Error::io_path("readlink", &p, e))?;
                let host_font = p
                    .strip_prefix(root)
                    .is_ok_and(|r| r.starts_with(crate::winfonts::HOST_DIR))
                    && crate::winfonts::host_target_ok(&target);
                if !host_font && !crate::env::link_stays_inside(root, &dir, &target) {
                    return Err(Error::PolicyViolation(format!(
                        "{} links out of the base (to {})",
                        p.display(),
                        target.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// statfs of `p`.
pub fn probe_volume(p: &Path) -> std::io::Result<Volume> {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: statfs is plain C data; all-zero is a valid value
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid C string and s a writable statfs.
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the kernel NUL-terminates both name fields inside their arrays.
    let (fstype, on) = unsafe {
        (
            CStr::from_ptr(s.f_fstypename.as_ptr()),
            CStr::from_ptr(s.f_mntonname.as_ptr()),
        )
    };
    let mounted_on = PathBuf::from(OsStr::new(&*on.to_string_lossy()));
    let disk = disk_info(&mounted_on);
    Ok(Volume {
        fstype: fstype.to_string_lossy().into_owned(),
        ignore_ownership: s.f_flags & MNT_IGNORE_OWNERSHIP != 0,
        removable: s.f_flags & MNT_REMOVABLE != 0 || !disk.internal,
        uuid: disk.uuid,
        encrypted: disk.encrypted,
        mounted_on,
        free: s.f_bavail * s.f_bsize as u64,
    })
}

/// What DiskArbitration says about the volume mounted at a path.
struct DiskInfo {
    /// Internal, fixed, non-ejectable media (`DeviceInternal`, `MediaRemovable`,
    /// `MediaEjectable`). A USB SSD is "fixed" media but external, and macOS puts it in the
    /// Removable Volumes class. Anything it cannot tell is not internal (fail closed).
    internal: bool,
    /// `VolumeUUID`, upper-case hex with dashes.
    uuid: Option<String>,
    /// `MediaEncrypted`.
    encrypted: bool,
}

fn disk_info(mount_point: &Path) -> DiskInfo {
    use std::ffi::c_void;
    #[link(name = "DiskArbitration", kind = "framework")]
    unsafe extern "C" {
        static kDADiskDescriptionDeviceInternalKey: *const c_void;
        static kDADiskDescriptionMediaRemovableKey: *const c_void;
        static kDADiskDescriptionMediaEjectableKey: *const c_void;
        static kDADiskDescriptionVolumeUUIDKey: *const c_void;
        static kDADiskDescriptionMediaEncryptedKey: *const c_void;
        fn DASessionCreate(alloc: *const c_void) -> *const c_void;
        fn DADiskCreateFromVolumePath(
            alloc: *const c_void,
            session: *const c_void,
            path: *const c_void,
        ) -> *const c_void;
        fn DADiskCopyDescription(disk: *const c_void) -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFURLCreateFromFileSystemRepresentation(
            alloc: *const c_void,
            buf: *const u8,
            len: isize,
            is_dir: bool,
        ) -> *const c_void;
        fn CFDictionaryGetValue(d: *const c_void, key: *const c_void) -> *const c_void;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(b: *const c_void) -> bool;
        fn CFRelease(cf: *const c_void);
        fn CFUUIDGetTypeID() -> usize;
        fn CFUUIDCreateString(alloc: *const c_void, uuid: *const c_void) -> *const c_void;
        fn CFStringGetCString(
            s: *const c_void,
            buf: *mut std::ffi::c_char,
            len: isize,
            encoding: u32,
        ) -> bool;
    }
    /// kCFStringEncodingUTF8
    const UTF8: u32 = 0x0800_0100;
    let none = DiskInfo {
        internal: false,
        uuid: None,
        encrypted: false,
    };
    let bytes = mount_point.as_os_str().as_encoded_bytes();
    // SAFETY: plain CoreFoundation/DiskArbitration calls; every object created here is checked
    // for null and released once; dictionary values are borrowed from `desc` while it lives.
    unsafe {
        let session = DASessionCreate(std::ptr::null());
        if session.is_null() {
            return none;
        }
        let url = CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            bytes.as_ptr(),
            bytes.len() as isize,
            true,
        );
        let disk = if url.is_null() {
            std::ptr::null()
        } else {
            DADiskCreateFromVolumePath(std::ptr::null(), session, url)
        };
        let desc = if disk.is_null() {
            std::ptr::null()
        } else {
            DADiskCopyDescription(disk)
        };
        let flag = |key: *const c_void| -> Option<bool> {
            let v = CFDictionaryGetValue(desc, key);
            (!v.is_null() && CFGetTypeID(v) == CFBooleanGetTypeID()).then(|| CFBooleanGetValue(v))
        };
        let internal = !desc.is_null()
            && flag(kDADiskDescriptionDeviceInternalKey) == Some(true)
            && flag(kDADiskDescriptionMediaRemovableKey) != Some(true)
            && flag(kDADiskDescriptionMediaEjectableKey) != Some(true);
        let uuid = if desc.is_null() {
            None
        } else {
            let v = CFDictionaryGetValue(desc, kDADiskDescriptionVolumeUUIDKey);
            let s = if !v.is_null() && CFGetTypeID(v) == CFUUIDGetTypeID() {
                CFUUIDCreateString(std::ptr::null(), v)
            } else {
                std::ptr::null()
            };
            let mut buf = [0 as std::ffi::c_char; 64];
            let text = (!s.is_null()
                && CFStringGetCString(s, buf.as_mut_ptr(), buf.len() as isize, UTF8))
            .then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned());
            if !s.is_null() {
                CFRelease(s);
            }
            text
        };
        let encrypted = !desc.is_null() && flag(kDADiskDescriptionMediaEncryptedKey) == Some(true);
        for o in [desc, disk, url, session] {
            if !o.is_null() {
                CFRelease(o);
            }
        }
        DiskInfo {
            internal,
            uuid,
            encrypted,
        }
    }
}

/// What a verified copy holds.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize)]
pub struct Verified {
    pub entries: u64,
    pub files: u64,
    pub bytes: u64,
}

/// Copy the folder `src` to `dst` (which must not exist) with `ditto` (modes, extended attributes
/// such as Wine's `user.DOSATTRIB`, ACLs and hard links survive), then compare the two trees entry
/// by entry: types, modes, sizes, link targets, extended attributes, hard-link groups and the
/// sha256 of every file. On any error `dst` is removed; `src` is never changed.
pub fn copy_verified(src: &Path, dst: &Path) -> Result<Verified> {
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(Error::CloneFailed(format!(
            "{} already exists",
            dst.display()
        )));
    }
    let r = ditto(src, dst).and_then(|()| verify_same(src, dst));
    if r.is_err() {
        let _ = std::fs::remove_dir_all(dst);
    }
    r
}

#[allow(
    clippy::disallowed_methods,
    reason = "Apple's ditto on the host copies a quiesced base between the controller's own folders; never an engine process"
)]
fn ditto(src: &Path, dst: &Path) -> Result<()> {
    let out = crate::policy::clean_signal_mask(&mut std::process::Command::new("/usr/bin/ditto"))
        .arg(src)
        .arg(dst)
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| Error::io("run /usr/bin/ditto", e))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: String = err.lines().rev().take(3).collect::<Vec<_>>().join(" | ");
        return Err(Error::CloneFailed(format!(
            "ditto {} -> {}: {} {tail}",
            src.display(),
            dst.display(),
            out.status
        )));
    }
    Ok(())
}

/// Whether `b` holds exactly what `a` holds: the same entries, types, sizes, link targets
/// and file contents (sha256).
pub fn verify_same(a: &Path, b: &Path) -> Result<Verified> {
    let mut v = Verified::default();
    let mut links = std::collections::HashMap::new();
    walk_same(a, b, Path::new(""), &mut v, &mut links)?;
    let in_copy = count_entries(b)?;
    if in_copy != v.entries {
        return Err(Error::HashMismatch(format!(
            "{} holds {in_copy} entries, {} holds {}",
            b.display(),
            a.display(),
            v.entries
        )));
    }
    Ok(v)
}

/// (source inode -> copy inode) of the hard-linked files seen so far.
type LinkMap = std::collections::HashMap<(u64, u64), (u64, u64)>;

fn walk_same(a: &Path, b: &Path, rel: &Path, v: &mut Verified, links: &mut LinkMap) -> Result<()> {
    let dir = a.join(rel);
    let rd = std::fs::read_dir(&dir).map_err(|e| Error::io_path("read", &dir, e))?;
    for e in rd {
        let e = e.map_err(|e| Error::io_path("read", &dir, e))?;
        let r = rel.join(e.file_name());
        let (pa, pb) = (a.join(&r), b.join(&r));
        let differs =
            |what: &str| Error::HashMismatch(format!("{}: {what} in the copy", r.display()));
        let ma = std::fs::symlink_metadata(&pa).map_err(|e| Error::io_path("read", &pa, e))?;
        let mb = std::fs::symlink_metadata(&pb).map_err(|_| differs("missing"))?;
        v.entries += 1;
        if ma.file_type() != mb.file_type() {
            return Err(differs("another type"));
        }
        if !ma.file_type().is_symlink() && ma.mode() & 0o7777 != mb.mode() & 0o7777 {
            return Err(differs("another mode"));
        }
        if xattrs(&pa)? != xattrs(&pb)? {
            return Err(differs("other extended attributes"));
        }
        if ma.file_type().is_symlink() {
            if std::fs::read_link(&pa).ok() != std::fs::read_link(&pb).ok() {
                return Err(differs("another link target"));
            }
        } else if ma.is_dir() {
            walk_same(a, b, &r, v, links)?;
        } else if ma.is_file() {
            if ma.nlink() > 1 || mb.nlink() > 1 {
                let (ia, ib) = ((ma.dev(), ma.ino()), (mb.dev(), mb.ino()));
                if *links.entry(ia).or_insert(ib) != ib {
                    return Err(differs("a hard link split"));
                }
            }
            if ma.len() != mb.len()
                || crate::util::sha256_file(&pa)? != crate::util::sha256_file(&pb)?
            {
                return Err(differs("other contents"));
            }
            v.files += 1;
            v.bytes += ma.len();
        }
    }
    Ok(())
}

/// The extended attributes of `p` (not following a link), sorted, without the ones macOS itself
/// stamps on a copy (`com.apple.provenance`).
fn xattrs(p: &Path) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    let io = |what| Error::io_path(what, p, std::io::Error::last_os_error());
    // SAFETY: c is a valid C string; a null buffer asks for the size only.
    let n = unsafe { libc::listxattr(c.as_ptr(), std::ptr::null_mut(), 0, libc::XATTR_NOFOLLOW) };
    if n < 0 {
        return Err(io("list the extended attributes of"));
    }
    let mut names = vec![0u8; n as usize];
    // SAFETY: names is writable for its length.
    let n = unsafe {
        libc::listxattr(
            c.as_ptr(),
            names.as_mut_ptr().cast(),
            names.len(),
            libc::XATTR_NOFOLLOW,
        )
    };
    if n < 0 {
        return Err(io("list the extended attributes of"));
    }
    names.truncate(n as usize);
    let mut out = Vec::new();
    for name in names.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        if name == b"com.apple.provenance" {
            continue;
        }
        let cn = std::ffi::CString::new(name).map_err(|_| io("read"))?;
        // SAFETY: valid C strings; a null buffer asks for the size only.
        let len = unsafe {
            libc::getxattr(
                c.as_ptr(),
                cn.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if len < 0 {
            return Err(io("read an extended attribute of"));
        }
        let mut val = vec![0u8; len as usize];
        // SAFETY: val is writable for its length.
        let len = unsafe {
            libc::getxattr(
                c.as_ptr(),
                cn.as_ptr(),
                val.as_mut_ptr().cast(),
                val.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if len < 0 {
            return Err(io("read an extended attribute of"));
        }
        val.truncate(len as usize);
        out.push((name.to_vec(), val));
    }
    out.sort();
    Ok(out)
}

/// The total size of the regular files under `d` (links not followed).
pub fn tree_bytes(d: &Path) -> Result<u64> {
    let mut n = 0;
    for e in std::fs::read_dir(d).map_err(|e| Error::io_path("read", d, e))? {
        let e = e.map_err(|e| Error::io_path("read", d, e))?;
        let p = e.path();
        let m = std::fs::symlink_metadata(&p).map_err(|err| Error::io_path("read", &p, err))?;
        if m.is_dir() {
            n += tree_bytes(&p)?;
        } else if m.is_file() {
            n += m.len();
        }
    }
    Ok(n)
}

fn count_entries(d: &Path) -> Result<u64> {
    let mut n = 0;
    for e in std::fs::read_dir(d).map_err(|e| Error::io_path("read", d, e))? {
        let e = e.map_err(|e| Error::io_path("read", d, e))?;
        n += 1;
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            n += count_entries(&e.path())?;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Host font links under drive_c/windows/Fonts/host into /System/Library/Fonts pass; the same
    /// target anywhere else in the base, or an escaping link under host, is refused.
    #[test]
    fn escaping_links_spare_host_font_links_only() {
        let Some(font) = std::fs::read_dir("/System/Library/Fonts")
            .ok()
            .and_then(|d| {
                d.filter_map(|e| e.ok().map(|e| e.path()))
                    .find(|p| crate::winfonts::host_target_ok(p))
            })
        else {
            return; // no system font this test may link to (not a Mac)
        };
        let root = std::env::temp_dir().join(format!("vmm-escape-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let host = root
            .join(crate::winfonts::HOST_DIR)
            .join("System/Library/Fonts");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::create_dir_all(root.join("dosdevices")).unwrap();
        std::os::unix::fs::symlink("/", root.join("dosdevices/z:")).unwrap();
        let name = font.file_name().unwrap();
        std::os::unix::fs::symlink(&font, host.join(name)).unwrap();
        refuse_escaping_links(&root).unwrap();
        // under host, but out of the system fonts
        let bad = host.join("passwd");
        std::os::unix::fs::symlink("/etc/passwd", &bad).unwrap();
        assert!(refuse_escaping_links(&root).is_err());
        std::fs::remove_file(&bad).unwrap();
        // a system font link outside host
        let elsewhere = root.join("drive_c/windows/Fonts").join(name);
        std::os::unix::fs::symlink(&font, &elsewhere).unwrap();
        assert!(refuse_escaping_links(&root).is_err());
        std::fs::remove_file(&elsewhere).unwrap();
        refuse_escaping_links(&root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    pub(crate) fn apfs(p: &Path) -> std::io::Result<Volume> {
        let mut v = probe_volume(p)?;
        v.ignore_ownership = false;
        Ok(v)
    }

    fn noowners(p: &Path) -> std::io::Result<Volume> {
        let mut v = probe_volume(p)?;
        v.ignore_ownership = true;
        Ok(v)
    }

    fn exfat(p: &Path) -> std::io::Result<Volume> {
        let mut v = probe_volume(p)?;
        v.fstype = "exfat".into();
        Ok(v)
    }

    fn full(p: &Path) -> std::io::Result<Volume> {
        let mut v = probe_volume(p)?;
        v.free = 1 << 20;
        Ok(v)
    }

    fn unplugged(p: &Path) -> std::io::Result<Volume> {
        let mut v = probe_volume(p)?;
        v.mounted_on = "/".into();
        Ok(v)
    }

    fn yanked(_: &Path) -> std::io::Result<Volume> {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    }

    /// statfs failing with EIO (the drive pulled mid-check) is the same NotFound as unmounted.
    #[test]
    fn a_yanked_drive_is_not_mounted() {
        let d = tmp("yank");
        let root = d.join("vmmate");
        std::fs::create_dir(&root).unwrap();
        let e = mapping(&d, &root, yanked).root("x9").unwrap_err();
        assert!(
            matches!(&e, Error::NotFound(m) if m.contains("not mounted")),
            "{e}"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A temp folder (real path) with a space in its name, as on "/Volumes/External SSD".
    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dr1 {tag} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn mapping(dir: &Path, root: &Path, probe: Probe) -> DataRoots {
        let f = dir.join(FILE);
        let c = Config {
            roots: [("x9".to_string(), root.to_path_buf())].into(),
            bases: [
                ("games".to_string(), "x9".to_string()),
                ("bn-steam3".to_string(), "x9".to_string()),
                ("quiet".to_string(), "x9".to_string()),
            ]
            .into(),
            account_bases: vec!["quiet".into()],
            volume_uuids: Default::default(),
            ..Default::default()
        };
        let d = DataRoots::with_probe(f, probe);
        d.write_config(&c).unwrap();
        d
    }

    #[test]
    fn switch_values() {
        let h = Path::new("/h");
        assert!(DataRoots::from_value(h, OsStr::new("")).is_none());
        assert!(DataRoots::from_value(h, OsStr::new("0")).is_none());
        let one = DataRoots::from_value(h, OsStr::new("1")).unwrap();
        assert_eq!(one.file().unwrap(), Path::new("/h/data-roots.json"));
        let abs = DataRoots::from_value(h, OsStr::new("/a b/m.json")).unwrap();
        assert_eq!(abs.file().unwrap(), Path::new("/a b/m.json"));
        let rel = DataRoots::from_value(h, OsStr::new("m.json")).unwrap();
        assert!(matches!(rel.config(), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn mapping_parses_and_rejects_dangling_bases() {
        let d = tmp("parse");
        let dr = DataRoots::with_probe(d.join(FILE), apfs);
        assert_eq!(dr.config().unwrap(), Config::default());
        std::fs::write(
            d.join(FILE),
            r#"{"roots":{"x9":"/Volumes/External SSD/vmmate"},"bases":{"gv2-games":"x9"}}"#,
        )
        .unwrap();
        let c = dr.config().unwrap();
        assert_eq!(c.roots["x9"], Path::new("/Volumes/External SSD/vmmate"));
        std::fs::write(d.join(FILE), r#"{"roots":{},"bases":{"gv2-games":"x9"}}"#).unwrap();
        assert!(matches!(dr.config(), Err(Error::InvalidArgument(_))));
        std::fs::write(d.join(FILE), r#"{"roots":{"a/b":"/x"}}"#).unwrap();
        assert!(dr.config().is_err());
        std::fs::write(d.join(FILE), r#"{"root":{}}"#).unwrap();
        assert!(
            dr.config().is_err(),
            "a misspelt key is not an empty mapping"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn checked_root_and_subfolders() {
        let d = tmp("ok");
        let root = d.join("vmmate");
        std::fs::create_dir(&root).unwrap();
        let dr = mapping(&d, &root, apfs);
        let r = dr.root_for_base("games", false).unwrap().unwrap();
        assert_eq!(r.path, root);
        assert_eq!(r.bases().unwrap(), root.join("bases"));
        assert!(root.join("bases").is_dir());
        assert_eq!(r.prefixes().unwrap(), root.join("prefixes"));
        assert!(dr.root_for_base("other", false).unwrap().is_none());
        assert_eq!(
            dr.root_of_env_dir("00000000000000aa", &root.join("prefixes/00000000000000aa")),
            Some("x9".into())
        );
        assert_eq!(
            dr.root_of_env_dir("00000000000000aa", &root.join("x")),
            None
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn missing_root_is_not_mounted_and_nothing_is_made() {
        let d = tmp("gone");
        let root = d.join("vmmate");
        let dr = mapping(&d, &root, apfs);
        let e = dr.root_for_base("games", false).unwrap_err();
        assert!(
            matches!(&e, Error::NotFound(m) if m.contains("data root x9 is not mounted")),
            "{e}"
        );
        assert!(!root.exists());
        // a left-behind mount point: on another volume than /Volumes/<name>
        assert!(
            volumes_mount_point(Path::new("/Volumes/External SSD/vmmate"))
                == Some(PathBuf::from("/Volumes/External SSD"))
        );
        assert!(volumes_mount_point(Path::new("/Users/x")).is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn symlinked_or_unsafe_roots_are_refused() {
        let d = tmp("link");
        let real = d.join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, d.join("link")).unwrap();
        let dr = mapping(&d, &d.join("link"), apfs);
        assert!(matches!(dr.root("x9"), Err(Error::PolicyViolation(_))));
        let dr = mapping(&d, &d.join("link/sub"), apfs);
        std::fs::create_dir(real.join("sub")).unwrap();
        assert!(matches!(dr.root("x9"), Err(Error::PolicyViolation(_))));
        let dr = mapping(&d, &real.join("../real"), apfs);
        assert!(matches!(dr.root("x9"), Err(Error::InvalidArgument(_))));
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn uuid_a(p: &Path) -> std::io::Result<Volume> {
        let mut v = apfs(p)?;
        v.uuid = Some("AAAAAAAA-0000-0000-0000-000000000001".into());
        Ok(v)
    }

    fn uuid_b(p: &Path) -> std::io::Result<Volume> {
        let mut v = apfs(p)?;
        v.uuid = Some("BBBBBBBB-0000-0000-0000-000000000002".into());
        Ok(v)
    }

    fn uuid_none(p: &Path) -> std::io::Result<Volume> {
        let mut v = apfs(p)?;
        v.uuid = None;
        Ok(v)
    }

    /// The first base-move pins the root's volume UUID; another drive at the same
    /// place (or one without a UUID) is refused from then on, and the pin survives a rewrite.
    #[test]
    fn a_pinned_root_refuses_another_drive() {
        let d = tmp("uuid");
        let root = d.join("vmmate");
        std::fs::create_dir(&root).unwrap();
        let dr = mapping(&d, &root, uuid_a);
        let mut c = dr.config().unwrap();
        assert!(c.volume_uuids.is_empty(), "nothing pinned before a move");
        dr.pin_volume(&mut c, "x9").unwrap();
        assert_eq!(c.volume_uuids["x9"], "AAAAAAAA-0000-0000-0000-000000000001");
        dr.write_config(&c).unwrap();
        assert_eq!(dr.config().unwrap().volume_uuids, c.volume_uuids);
        assert!(dr.root("x9").is_ok());
        assert!(dr.root_for_base("games", false).unwrap().is_some());
        for other in [uuid_b as Probe, uuid_none] {
            let dr = DataRoots::with_probe(d.join(FILE), other);
            let e = dr.root("x9").unwrap_err();
            assert!(
                matches!(&e, Error::PolicyViolation(m) if m.contains("not the drive")),
                "{e}"
            );
            assert!(dr.root_for_base("games", false).is_err());
            assert_eq!(
                dr.root_of_env_dir("00000000000000aa", &root.join("prefixes/00000000000000aa")),
                None
            );
            // pinning again never moves the pin to the other drive
            let mut c2 = dr.config().unwrap();
            dr.pin_volume(&mut c2, "x9").unwrap();
            assert_eq!(c2.volume_uuids, c.volume_uuids);
        }
        // a volume without a UUID is not pinned (nothing to compare later)
        let d2 = tmp("uuid-none");
        let root2 = d2.join("vmmate");
        std::fs::create_dir(&root2).unwrap();
        let dr = mapping(&d2, &root2, uuid_none);
        let mut c = dr.config().unwrap();
        dr.pin_volume(&mut c, "x9").unwrap();
        assert!(c.volume_uuids.is_empty());
        std::fs::remove_dir_all(&d).unwrap();
        std::fs::remove_dir_all(&d2).unwrap();
    }

    #[test]
    fn volume_checks() {
        let d = tmp("vol");
        let root = d.join("vmmate");
        std::fs::create_dir(&root).unwrap();
        assert!(
            matches!(mapping(&d, &root, exfat).root("x9"), Err(Error::InvalidArgument(m)) if m.contains("not APFS"))
        );
        assert!(matches!(
            mapping(&d, &root, full).root("x9"),
            Err(Error::DiskQuota(_))
        ));
        // the mount check applies to /Volumes paths only; check it directly
        let v = unplugged(&root).unwrap();
        assert_eq!(v.mounted_on, Path::new("/"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn account_bases_are_refused_where_ownership_is_ignored() {
        let d = tmp("acct");
        let root = d.join("vmmate");
        std::fs::create_dir(&root).unwrap();
        let dr = mapping(&d, &root, noowners);
        assert!(dr.root_for_base("games", false).unwrap().is_some());
        for (base, guarded) in [("bn-steam3", false), ("quiet", false), ("games", true)] {
            let e = dr.root_for_base(base, guarded).unwrap_err();
            assert!(
                matches!(&e, Error::PolicyViolation(m) if m.contains("account")),
                "{base}: {e}"
            );
        }
        // where ownership holds, the same bases may live there
        let dr = mapping(&d, &root, apfs);
        assert!(dr.root_for_base("bn-steam3", true).unwrap().is_some());
        // a client inside the base marks it too
        let base = d.join("b");
        std::fs::create_dir_all(base.join("drive_c/Program Files (x86)/GOG Galaxy")).unwrap();
        assert!(is_account_base("plain", &[], false, Some(&base)));
        assert!(!is_account_base("plain", &[], false, Some(&d)));
        for c in [
            "drive_c/Program Files/Steam/steam.exe",
            "drive_c/Riot Games/Riot Client",
        ] {
            let b = d.join(format!("c{}", c.len()));
            std::fs::create_dir_all(b.join(c)).unwrap();
            assert!(is_account_base("plain", &[], false, Some(&b)), "{c}");
        }
        assert!(is_account_base("ubisoft-connect", &[], false, None));
        // never on removable or external media, even where ownership holds
        let r = mapping(&d, &root, usb).root("x9").unwrap();
        let e = refuse_account(&r, "bn-steam3", true).unwrap_err();
        assert!(
            matches!(&e, Error::PolicyViolation(m) if m.contains("removable")),
            "{e}"
        );
        assert!(refuse_account(&r, "plain", false).is_ok());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// An account base may live on an external or noowners volume where its
    /// tokens stay protected (encrypted and honouring ownership) or where the person listed the
    /// root; the kill switch refuses it again.
    #[test]
    fn account_bases_on_a_protected_or_listed_root() {
        let d = tmp("acct-ok");
        let root = d.join("vmmate");
        std::fs::create_dir(&root).unwrap();
        let mut r = mapping(&d, &root, usb).root("x9").unwrap();
        assert!(!r.account_ok && !r.volume.encrypted);
        assert!(refuse_account_with(&r, "bn-steam3", true, true).is_err());
        // an encrypted external volume that honours ownership holds them
        r.volume.encrypted = true;
        assert!(refuse_account_with(&r, "bn-steam3", true, true).is_ok());
        // ... unless it ignores ownership: any other Mac account would read them
        r.volume.ignore_ownership = true;
        assert!(refuse_account_with(&r, "bn-steam3", true, true).is_err());
        // the person's listing of the root decides for a volume that cannot show protection
        r.account_ok = true;
        assert!(refuse_account_with(&r, "bn-steam3", true, true).is_ok());
        // the kill switch refuses all of it
        assert!(refuse_account_with(&r, "bn-steam3", true, false).is_err());
        // the listing comes from the mapping
        let mut c = Config::default();
        c.roots.insert("x9".into(), root.clone());
        c.bases.insert("bn-steam3".into(), "x9".into());
        c.account_roots.push("x9".into());
        let dr = mapping(&d, &root, usb);
        dr.write_config(&c).unwrap();
        assert!(dr.root("x9").unwrap().account_ok);
        assert!(dr.root_for_base("bn-steam3", false).unwrap().is_some());
        c.account_roots.clear();
        dr.write_config(&c).unwrap();
        assert!(dr.root_for_base("bn-steam3", false).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A USB drive like the X9: external and not encrypted (the temp folder's own volume is
    /// FileVault-encrypted on a developer Mac).
    fn usb(p: &Path) -> std::io::Result<Volume> {
        let mut v = probe_volume(p)?;
        v.removable = true;
        v.encrypted = false;
        Ok(v)
    }

    /// No engine process ever starts on removable or external media (its open of the
    /// prefix raises a Removable Volumes prompt); the root still serves its bases.
    #[test]
    fn removable_roots_refuse_engines_but_hold_bases() {
        let d = tmp("usb");
        let root = d.join("vmmate");
        std::fs::create_dir(&root).unwrap();
        let r = mapping(&d, &root, usb)
            .root_for_base("games", false)
            .unwrap()
            .unwrap();
        let e = r.refuse_engine_with(false).unwrap_err();
        assert!(
            matches!(&e, Error::PolicyViolation(m) if m.contains("removable") && m.contains("VMMATE_XVOL")),
            "{e}"
        );
        // XV1: with the switch the root runs engines (attributed to the helper); an account
        // base stays refused there either way (refuse_account)
        assert!(r.refuse_engine_with(true).is_ok());
        assert!(refuse_account(&r, "steam-games", true).is_err());
        assert_eq!(r.bases().unwrap(), root.join("bases"));
        let r = mapping(&d, &root, apfs).root("x9").unwrap();
        assert!(r.refuse_engine_with(false).is_ok());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The real probe: the temp folder is on the internal disk (DiskArbitration answers), so it
    /// is not removable; `DR1_PROBE=<path> cargo test -- --ignored` prints another volume's answer.
    #[test]
    fn the_internal_disk_is_not_removable() {
        let v = probe_volume(&std::env::temp_dir()).unwrap();
        assert!(!v.removable, "{v:?}");
    }

    #[test]
    #[ignore = "host-specific: DR1_PROBE names a path on the volume to look at"]
    fn probe_a_named_volume() {
        let p = std::env::var_os("DR1_PROBE").expect("DR1_PROBE");
        println!("{:?}", probe_volume(Path::new(&p)).unwrap());
    }

    #[test]
    fn copy_is_verified_and_a_changed_byte_is_caught() {
        let d = tmp("copy");
        let src = d.join("src base");
        std::fs::create_dir_all(src.join("drive_c/Program Files/App")).unwrap();
        std::fs::write(src.join("system.reg"), b"WINE REGISTRY").unwrap();
        std::fs::write(
            src.join("drive_c/Program Files/App/a b.exe"),
            vec![7u8; 70_000],
        )
        .unwrap();
        std::os::unix::fs::symlink("../drive_c", src.join("link")).unwrap();
        let dst = d.join("dst base");
        let v = copy_verified(&src, &dst).unwrap();
        assert_eq!((v.files, v.bytes), (2, 70_013));
        assert_eq!(v.entries, 6);
        assert!(
            copy_verified(&src, &dst).is_err(),
            "never over an existing folder"
        );
        std::fs::write(dst.join("system.reg"), b"WINE REGISTRX").unwrap();
        assert!(matches!(
            verify_same(&src, &dst),
            Err(Error::HashMismatch(_))
        ));
        std::fs::write(dst.join("system.reg"), b"WINE REGISTRY").unwrap();
        std::fs::write(dst.join("extra"), b"").unwrap();
        assert!(matches!(
            verify_same(&src, &dst),
            Err(Error::HashMismatch(_))
        ));
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn set_xattr(p: &Path, name: &str, val: &[u8]) {
        let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        let n = std::ffi::CString::new(name).unwrap();
        // SAFETY: valid C strings and a buffer of val.len() bytes.
        let r =
            unsafe { libc::setxattr(c.as_ptr(), n.as_ptr(), val.as_ptr().cast(), val.len(), 0, 0) };
        assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
    }

    /// Wine's DOS attributes (the `user.DOSATTRIB` xattr), modes and hard links survive the
    /// copy, and the verify catches a copy that lost any of them.
    #[test]
    fn copy_keeps_xattrs_modes_and_hard_links() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("xattr");
        let src = d.join("src");
        std::fs::create_dir_all(src.join("drive_c")).unwrap();
        let f = src.join("drive_c/hidden.ini");
        std::fs::write(&f, b"x").unwrap();
        set_xattr(&f, "user.DOSATTRIB", b"0x2");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::hard_link(&f, src.join("drive_c/twin.ini")).unwrap();
        let dst = d.join("dst");
        copy_verified(&src, &dst).unwrap();
        assert_eq!(
            xattrs(&f).unwrap(),
            xattrs(&dst.join("drive_c/hidden.ini")).unwrap()
        );
        let (a, b) = (
            std::fs::metadata(dst.join("drive_c/hidden.ini")).unwrap(),
            std::fs::metadata(dst.join("drive_c/twin.ini")).unwrap(),
        );
        assert_eq!(a.ino(), b.ino());
        assert_eq!(a.mode() & 0o777, 0o600);
        // a lost attribute, a changed mode, a split hard link: each is caught
        set_xattr(&dst.join("drive_c/hidden.ini"), "user.DOSATTRIB", b"0x0");
        assert!(verify_same(&src, &dst).is_err());
        set_xattr(&dst.join("drive_c/hidden.ini"), "user.DOSATTRIB", b"0x2");
        verify_same(&src, &dst).unwrap();
        std::fs::set_permissions(
            dst.join("drive_c/hidden.ini"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(verify_same(&src, &dst).is_err());
        std::fs::set_permissions(
            dst.join("drive_c/hidden.ini"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let twin = dst.join("drive_c/twin.ini");
        std::fs::remove_file(&twin).unwrap();
        std::fs::copy(dst.join("drive_c/hidden.ini"), &twin).unwrap();
        std::fs::set_permissions(&twin, std::fs::Permissions::from_mode(0o600)).unwrap();
        set_xattr(&twin, "user.DOSATTRIB", b"0x2");
        assert!(verify_same(&src, &dst).is_err());
        assert_eq!(tree_bytes(&src).unwrap(), 2);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
