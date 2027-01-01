//! Confinement: the deny-by-default macOS sandbox profile, the only process spawner,
//! and the startup self-test that must pass before any engine process runs.
//!
//! Profile rules come from the T2 spike: a 32-bit Delphi app runs under
//! `(deny default)(import "system.sb")` plus the allowances below, and the probe
//! matrix (host files, other environments, raw disks, IP egress, host Unix sockets)
//! is denied.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use serde::Serialize;

use crate::error::{Error, Result};

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Device nodes the engine may use. Everything else under /dev (raw disks!) is denied.
const DEVICES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/dtracehelper",
];

/// System locations every macOS process needs for dyld, Rosetta and fonts. Read-only.
pub(crate) const SYSTEM_READ: &[&str] = &[
    "/System",
    "/usr",
    "/bin",
    "/Library/Fonts",
    "/private/var/db/dyld",
    "/private/var/db/oah",
];

/// Where macOS mounts its own volumes, below `/System`, which [`SYSTEM_READ`] and system.sb open
/// whole. Files for starting the Mac, updates and hardware records are there, and they hold account
/// and device data that every user can read: closed, except [`CRYPTEXES`] and what
/// [`DATA_VOLUME_SYSTEM`] names.
const SYSTEM_VOLUMES: &str = "/System/Volumes";
/// macOS loads part of its libraries from here; `/System/Cryptexes` holds links to it.
const CRYPTEXES: &str = "/System/Volumes/Preboot/Cryptexes";
/// The Mac's data volume: a folder there that macOS gives no shorter path (`/home`'s network
/// mount, `mnt`, a folder of `/etc/synthetic.conf`) is reached only as
/// `/System/Volumes/Data/<folder>`, and is the person's. The sandbox sees every other folder
/// there by its short path (`/Users`, `/private`, measured).
const DATA_VOLUME: &str = "/System/Volumes/Data";
/// What macOS itself keeps there: downloaded fonts and other system assets.
const DATA_VOLUME_SYSTEM: &str = "/System/Volumes/Data/System/Library";
/// Where macOS mounts network homes and hosts; `/home` is a link into the data volume.
const AUTOMOUNTS: &[&str] = &["/home", "/net"];

/// The refusal of macOS's volumes and the automounts, before every rule for a folder of ours:
/// those re-open their own paths, wherever they are. `file-test-existence` too: `access` and the
/// path lookup itself ask for it alone (measured), and a lookup in `/home` already makes macOS
/// ask the person about a network volume.
fn system_volume_rules() -> String {
    let mut r = format!("(deny file-read* file-test-existence (subpath \"{SYSTEM_VOLUMES}\")");
    for a in AUTOMOUNTS {
        r.push_str(&format!(" (subpath \"{a}\")"));
    }
    r.push_str(&format!(
        ")\n(allow file-read* file-test-existence (subpath \"{DATA_VOLUME_SYSTEM}\") \
         (subpath \"{CRYPTEXES}\"))\n"
    ));
    r
}

/// Everything the profile for one run may touch. All paths are made real (canonical)
/// before rendering, because the sandbox matches resolved paths (`/tmp` is `/private/tmp`).
#[derive(Debug, Clone)]
pub struct ProfileSpec {
    /// Engine install, read-only (e.g. `/Applications/CrossOver.app`).
    pub engine_root: PathBuf,
    /// The environment clone, read-write.
    pub env_root: PathBuf,
    /// This clone's wineserver directory, read-write plus Unix sockets.
    pub server_dir: PathBuf,
    /// Directory holding wine bottle lock files; only `bottle-*.lock` is writable.
    pub lock_dir: PathBuf,
    /// The run's `guest/` directory, read-write. `record/` is never listed.
    pub guest_dir: Option<PathBuf>,
    /// The environment's winemagic frames folder when it lies outside `env_root`
    /// (`<home>/frames/<id>`, XVF1: an environment on a data root, or VMMATE_FRAMES_HOME=1),
    /// read-write like `guest_dir`; None: the frames are `env_root/frames`, or there are none.
    pub frames_dir: Option<PathBuf>,
    /// Give the environment a private Metal shader cache at `env_root/METAL_CACHE_DIR`.
    /// See [`MetalCache`].
    pub metal_cache: bool,
    /// Files the controller makes for the environment, readable (never writable) by it, each
    /// named to the engine by an environment variable (the host font face cache).
    pub read_only: Vec<(&'static str, PathBuf)>,
    /// The environment's wineserver exit-code log (ntexit.rs `prepare`: a file the controller made
    /// in its own directory): the environment may write data to this one file, never create,
    /// rename, remove or link anything there, so the path the server appends to stays the
    /// controller's (review exitcode1 F1). Named to the engine as `CX_WINE_USAGE_LOGFILE`.
    pub exit_log: Option<PathBuf>,
    /// The environment host's binary (`envhost`), readable (only that file) so the
    /// sandbox can exec it; None for every other spawn.
    pub host_exe: Option<PathBuf>,
    /// Serial device nodes attached to the environment and present now: read,
    /// write and ioctl on exactly these nodes. Only `/dev/cu.*` and pty slaves are accepted
    /// (`serial::device_path_allowed`); anything else refuses the whole profile.
    pub devices: Vec<PathBuf>,
    /// The capture devices the environment holds (design 1.4, `grants::Capture`): the profile
    /// allows only these, and the engine gets them as `VMMATE_CAPTURE`. None by default.
    pub capture: crate::grants::Capture,
    /// The environment's mapped grants (Mac folders its apps see, design 2.3), fixed for the
    /// session: the profile, not the links, decides what they can reach.
    pub grants: Vec<crate::mapped::Active>,
}

impl ProfileSpec {
    /// Every path the profile lets the environment's processes reach that may lie on an
    /// external volume (XV1, `crate::xvol::route`): its own folders, the engine, the server and
    /// lock folders, the guest folder, and each mapped folder grant and read-only file. With
    /// `VMMATE_XVOL` off, any of them on an external volume refuses the spawn before it starts,
    /// rather than letting it ask the person and block.
    fn data_paths<'a>(&'a self, env_root: &'a Path) -> Vec<&'a Path> {
        [
            env_root,
            &self.engine_root,
            &self.server_dir,
            &self.lock_dir,
        ]
        .into_iter()
        .chain(self.guest_dir.as_deref())
        .chain(self.frames_dir.as_deref())
        .chain(self.grants.iter().map(|g| g.path.as_path()))
        .chain(self.read_only.iter().map(|(_, p)| p.as_path()))
        .collect()
    }

    pub fn render(&self) -> Result<String> {
        let engine = sbpl_path(&real_path(&self.engine_root))?;
        let env = sbpl_path(&real_path(&self.env_root))?;
        let server = sbpl_path(&real_path(&self.server_dir))?;
        let lock_dir = real_path(&self.lock_dir);
        let lock_dir_s = sbpl_path(&lock_dir)?;
        // This environment's own CrossOver bottle lock only (`bottle-<dev>-<ino>.lock` of its
        // prefix), not every environment's (fix-ctl, review S4: a guest could delete or
        // hold another environment's lock). No rule when the prefix does not exist (a reference
        // profile).
        let lock_file = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&self.env_root)
                .ok()
                .map(|m| lock_dir.join(format!("bottle-{:x}-{:x}.lock", m.dev(), m.ino())))
        };
        let lock_rule = match &lock_file {
            Some(f) => format!("  (literal \"{}\")\n", sbpl_path(f)?),
            None => String::new(),
        };
        let guest = match &self.guest_dir {
            Some(g) => Some(sbpl_path(&real_path(g))?),
            None => None,
        };
        let frames = match &self.frames_dir {
            Some(f) => Some(sbpl_path(&real_path(f))?),
            None => None,
        };

        let mut p = String::with_capacity(2048);
        p.push_str("(version 1)\n(deny default)\n(import \"system.sb\")\n");
        p.push_str(&system_volume_rules());
        p.push_str("(allow process-fork)\n(allow process-exec*)\n");
        p.push_str("(allow signal (target same-sandbox))\n");
        // Registering a global Mach name: only this environment's own wineserver and msync names
        // (another environment's would let this one stand in for its server: its clients send
        // their task ports there), plus per-process names (review 2026-10-20).
        p.push_str("(allow mach-register (local-name-prefix \"\")");
        for n in wine_port_names(&self.server_dir) {
            p.push_str(&format!(" (global-name \"{}\")", sbpl_name(&n)?));
        }
        p.push_str(")\n");
        // POSIX shared memory and semaphores are one namespace for every process of this user:
        // fully open, a guest could open, corrupt or unlink other environments' and host apps'
        // named objects (fix-ctl, review S3). Only vmmate's own names (vmmate-display's
        // anonymous objects, `/mvg<pid>.<n>.<rand>`, unlinked at once) are allowed; the system's
        // read-only ones (notification center, cfprefs) come from system.sb. Measured with
        // VMMATE_SANDBOX_REPORT_IPC=1 (debug builds): every use allowed and reported.
        if report_mode("VMMATE_SANDBOX_REPORT_IPC") {
            p.push_str("(allow ipc-posix-shm* ipc-posix-sem* (with report))\n");
        } else {
            p.push_str(&format!(
                "(allow ipc-posix-shm* (ipc-posix-name-prefix \"{IPC_PREFIX}\"))\n"
            ));
        }
        let netns = netns_on();
        // (a Wine server directory, `server-<dev>-<ino>`: test spawners use other directories)
        let wine_server = self
            .server_dir
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("server-"));
        if netns && wine_server {
            // The engine's namespace lives in <server dir>/lo, and its socket names must fit a
            // sockaddr_un: a longer directory would leave the environment without one, silently
            // (vmmate-ntmem netns.rs DIR_MAX). Refuse the spawn instead (review of batch q).
            let wine_dir = wine_port_names(&self.server_dir)
                .into_iter()
                .filter(|n| n.starts_with('/'))
                .min_by_key(|n| n.len())
                .unwrap_or_default();
            if wine_dir.len() > NETNS_DIR_MAX {
                return Err(Error::SandboxUnavailable(format!(
                    "the server directory {wine_dir} is longer than {NETNS_DIR_MAX} bytes: \
                     the network namespace cannot live there"
                )));
            }
        }
        p.push_str(&sysctl_rule(
            netns,
            report_mode("VMMATE_SANDBOX_REPORT_SYSCTL"),
        ));
        // Mach services, IOKit and preferences: measured allow lists.
        p.push_str(&privacy_rules(
            &self.server_dir,
            report_mode("VMMATE_SANDBOX_REPORT_PRIVACY"),
            self.capture,
        )?);
        // Known gap: metadata is global, so names leak but not contents.
        // M1 (design 1.2): metadata stays global for the system (Wine stats paths everywhere),
        // but nothing under the home folders, the volumes, macOS's own volumes or the
        // automounts: their names, sizes and times stay the person's. The home folder's own path
        // and its parents stay statable (path walks of the environment, which lies below it); the
        // environment's own allows below re-open its paths, a grant's allows its folder.
        p.push_str("(allow file-read-metadata)\n");
        let homes = crate::grants::Homes::current(&crate::default_home());
        let home = sbpl_path(&homes.user)?;
        p.push_str(&format!(
            "(deny file-read-metadata (subpath \"/Users\") (subpath \"/Volumes\") \
             (subpath \"{SYSTEM_VOLUMES}\"){} (subpath \"{home}\"))\n\
             (allow file-read-metadata file-test-existence (literal \"/Users\") \
             (literal \"/Volumes\") (literal \"{home}\") (literal \"{SYSTEM_VOLUMES}\") \
             (literal \"{SYSTEM_VOLUMES}/Preboot\") (literal \"{DATA_VOLUME}\") \
             (subpath \"{DATA_VOLUME_SYSTEM}\") (subpath \"{CRYPTEXES}\"))\n",
            AUTOMOUNTS
                .iter()
                .map(|a| format!(" (subpath \"{a}\")"))
                .collect::<String>()
        ));
        // ... and the folders on the way to every root this profile opens (a path walk stats
        // each component: realpath, getcwd)
        let mut ancestors: std::collections::BTreeSet<PathBuf> = Default::default();
        let mut roots: Vec<PathBuf> = vec![real_path(&self.env_root), real_path(&self.engine_root)];
        roots.extend(self.guest_dir.iter().map(|g| real_path(g)));
        roots.extend(self.frames_dir.iter().map(|f| real_path(f)));
        roots.extend(self.read_only.iter().map(|(_, f)| real_path(f)));
        roots.extend(self.exit_log.iter().map(|f| real_path(f)));
        roots.extend(self.host_exe.iter().map(|h| real_path(h)));
        roots.extend(self.grants.iter().map(|g| g.path.clone()));
        for r in &roots {
            let mut a = r.parent();
            while let Some(d) = a {
                if d.components().count() <= 1 {
                    break;
                }
                ancestors.insert(d.to_path_buf());
                a = d.parent();
            }
        }
        // (a deny of file-read-metadata outranks a later allow of file-read*, measured: the
        // roots themselves are re-allowed for metadata here, explicitly)
        roots.extend(emulator_tc_test_dir(&self.env_root));
        roots.extend(emulator_profile_dir());
        p.push_str("(allow file-read-metadata file-test-existence");
        for a in &ancestors {
            p.push_str(&format!(" (literal \"{}\")", sbpl_path(a)?));
        }
        for r in &roots {
            p.push_str(&format!(" (subpath \"{}\")", sbpl_path(r)?));
        }
        p.push_str(")\n");
        // The same places under the data volume's spelling (the firmlinks: /Users is
        // /System/Volumes/Data/Users): some lookups come in that way.
        let data = Path::new(DATA_VOLUME);
        p.push_str(&format!(
            "(allow file-read-metadata file-test-existence (literal \"{DATA_VOLUME}/Users\")"
        ));
        let spelled = roots
            .iter()
            .map(|r| ("subpath", r))
            .chain(ancestors.iter().map(|a| ("literal", a)));
        for (kind, r) in spelled {
            if !r.starts_with("/System") {
                let d = data.join(r.strip_prefix("/").unwrap_or(r));
                p.push_str(&format!(" ({kind} \"{}\")", sbpl_path(&d)?));
            }
        }
        p.push_str(")\n");
        p.push_str(&home_link_rule(
            &roots,
            ancestors.iter().chain([&homes.user]),
        )?);
        // Mapped grants (design 2.3): their allows, then what they never open (hard links in or
        // out, planted code, mode changes, keys, the home's own Library and dot folders, every
        // vmmate home), then the environment's own allows below, last (order fixed by a test).
        if !self.grants.is_empty() {
            p.push_str(&grant_rules(&self.grants)?);
        }

        p.push_str("(allow file-read*\n");
        for s in SYSTEM_READ {
            if *s == "/System" {
                // not the volumes below it, except macOS's libraries (`system_volume_rules`)
                p.push_str(&format!(
                    "  (require-all (subpath \"{s}\") (require-not (subpath \"{SYSTEM_VOLUMES}\")))\n  \
                     (subpath \"{CRYPTEXES}\")\n"
                ));
            } else {
                p.push_str(&format!("  (subpath \"{s}\")\n"));
            }
        }
        for d in DEVICES {
            p.push_str(&format!("  (literal \"{d}\")\n"));
        }
        p.push_str("  (subpath \"/dev/fd\")\n");
        p.push_str(&format!("  (subpath \"{engine}\")\n  (subpath \"{env}\")\n  (subpath \"{server}\")\n  (subpath \"{lock_dir_s}\")\n"));
        for g in guest.iter().chain(&frames) {
            p.push_str(&format!("  (subpath \"{g}\")\n"));
        }
        for (_, f) in &self.read_only {
            p.push_str(&format!("  (literal \"{}\")\n", sbpl_path(&real_path(f))?));
        }
        if let Some(h) = &self.host_exe {
            let h = real_path(h);
            p.push_str(&format!("  (literal \"{}\")\n", sbpl_path(&h)?));
            // its leader copy (containment Phase 2), whether or not this spawner uses it
            p.push_str(&format!(
                "  (literal \"{}\")\n",
                sbpl_path(&crate::leader::leader_exe(&h))?
            ));
        }
        let tc = emulator_tc_test_dir(&self.env_root);
        if let Some(d) = &tc {
            p.push_str(&format!("  (subpath \"{}\")\n", sbpl_path(d)?));
        }
        p.push_str(")\n");

        p.push_str("(allow file-write*\n");
        for d in DEVICES {
            p.push_str(&format!("  (literal \"{d}\")\n"));
        }
        p.push_str("  (subpath \"/dev/fd\")\n");
        p.push_str(&format!(
            "  (subpath \"{env}\")\n  (subpath \"{server}\")\n{lock_rule}"
        ));
        for g in guest.iter().chain(&frames) {
            p.push_str(&format!("  (subpath \"{g}\")\n"));
        }
        if let Some(d) = emulator_profile_dir() {
            p.push_str(&format!("  (subpath \"{}\")\n", sbpl_path(&d)?));
        }
        if let Some(d) = &tc {
            p.push_str(&format!("  (subpath \"{}\")\n", sbpl_path(d)?));
        }
        p.push_str(")\n");
        // The exit-code log: writing its data only (the wineserver's O_APPEND open of the file the
        // controller made works; creating, renaming, removing or linking there does not, measured)
        if let Some(f) = &self.exit_log {
            p.push_str(&format!(
                "(allow file-write-data (literal \"{}\"))\n",
                sbpl_path(&real_path(f))?
            ));
        }

        // Attached serial devices: exactly these nodes, never a /dev subpath. The
        // ioctls (termios, modem lines) are a separate operation in the sandbox.
        if !self.devices.is_empty() {
            p.push_str("(allow file-read* file-write* file-ioctl\n");
            for d in &self.devices {
                let s = d.to_str().unwrap_or("");
                if !crate::serial::device_path_allowed(s) || real_path(d) != *d {
                    return Err(Error::PolicyViolation(format!(
                        "not a serial device node: {}",
                        d.display()
                    )));
                }
                p.push_str(&format!("  (literal \"{}\")\n", sbpl_path(d)?));
            }
            p.push_str(")\n");
        }

        // Installers fetch.rs staged on the host stay as verified: the guest may run them
        // but not change, replace or delete them (later rules win in SBPL).
        let staged = sbpl_path(&real_path(&self.env_root).join(STAGED_DIR))?;
        p.push_str(&format!("(deny file-write* (subpath \"{staged}\"))\n"));
        // The same below every spelling a case-insensitive volume takes for that path:
        // a literal names one spelling, and a guest could make `VMMate` or `Staged` while the
        // folder is missing. The controller makes and checks the exact names too
        // (`fetch::open_staging_root`); this keeps the deny independent of that.
        p.push_str(&format!(
            "(deny file-write* (regex #\"{}\"))\n",
            staged_regex(&sbpl_path(&real_path(&self.env_root))?)
        ));
        // And the way there stays the one the controller verified: `drive_c` and
        // `drive_c/vmmate` cannot be removed or renamed (a renamed parent takes the protected
        // directory with it, and a new `drive_c/vmmate` would be the guest's; measured: the
        // rename succeeds without this), nor `dosdevices` and `dosdevices/c:`, through which Wine
        // resolves `C:` at every open (a `c:` pointing elsewhere would run another
        // `C:\vmmate\staged\...`). Creating them stays allowed (wineboot --init makes them
        // in a new prefix); once there they cannot be replaced (a rename over them is an
        // unlink, also denied: measured). The trusted helper (input pumps, steam_login) is run
        // from there and re-verified right before each run (runtime.rs `stage_trusted`).
        // Side effects: a guest cannot change these paths' mode or flags (SetFileAttributes on
        // `C:\`, `C:\vmmate` or `dosdevices` fails), nor remove one it created where it was
        // missing; the controller puts back `dosdevices/c:` and `C:\vmmate` before each helper
        // spawn (runtime.rs `repair_trusted_way`, which says why not `drive_c` or `dosdevices`).
        let root = real_path(&self.env_root);
        p.push_str(
            "(deny file-write-unlink file-write-mode file-write-flags file-write-acl file-write-owner",
        );
        for rel in ["drive_c", "drive_c/vmmate", "dosdevices", "dosdevices/c:"] {
            p.push_str(&format!(" (literal \"{}\")", sbpl_path(&root.join(rel))?));
        }
        p.push_str(")\n");
        // The granted directories themselves stay what the controller made: `subpath` also
        // matches the directory, so without this a guest could empty and remove its environment
        // (or server or run guest) directory and put a link there; the unconfined controller and
        // the next run's profile would then follow it anywhere (security review 2026-10-19,
        // measured). Only removing (or renaming) and creating the directory entry itself is
        // denied (measured: rmdir is refused, writes inside still work); the rest of file-write*
        // stays, so the controller's sandbox_check of file-write-data on the root still tells
        // which processes are this environment's (run.rs).
        p.push_str(&format!(
            "(deny file-write-unlink file-write-create file-write-mode file-write-flags \
             file-write-acl file-write-owner (literal \"{env}\")"
        ));
        for g in guest.iter().chain(&frames) {
            p.push_str(&format!(" (literal \"{g}\")"));
        }
        p.push_str(")\n");
        // The server dir: wineserver creates it when missing, so its creation stays allowed; the
        // controller makes it (ensure_server_dir, O_NOFOLLOW, uid and mode checked) before any
        // spawn, so a guest never sees it missing. Its removal and its mode, flags, ACL and owner
        // are denied (chmod 0777 would make wineserver refuse it; an ACL would open it to others).
        p.push_str(&format!(
            "(deny file-write-unlink file-write-mode file-write-flags file-write-acl \
             file-write-owner (literal \"{server}\"))\n"
        ));
        // Inside it, the wineserver's lock, the loopback namespace directory and the URL broker's
        // name in it (a guest exe deleted `lock` with DeleteFileW and renamed
        // `lo` with MoveFileW through \\?\unix paths). Removing or renaming them is denied, as
        // are their mode, flags, ACL and owner; creating them stays allowed (the wineserver makes
        // `lock` and `lo`), and a new wineserver's clearing of stale names (vmmate-ntmem netns
        // `prepare`) leaves the broker's name in place.
        let broker = vmmate_urlbroker::netns::tcp_name(crate::urlbroker::BROKER_PORT, false);
        p.push_str(&format!(
            "(deny file-write-unlink file-write-mode file-write-flags file-write-acl \
             file-write-owner (literal \"{server}/{}\") (literal \"{server}/{}\") \
             (literal \"{server}/{}/{broker}\"))\n",
            vmmate_urlbroker::relay::LOCK_NAME,
            vmmate_urlbroker::netns::LO_DIR,
            vmmate_urlbroker::netns::LO_DIR,
        ));

        // Unix sockets only inside this clone's server dir. No IP at all (egress allowlist: none in v0).
        p.push_str(&format!(
            "(allow network-outbound (remote unix-socket (subpath \"{server}\")))\n\
             (allow network-bind (local unix-socket (subpath \"{server}\")))\n"
        ));

        // The external-volume helper is never a guest's to run: it
        // holds the person's Removable Volumes grant, and its parent check names the controller
        // image that forked the process, which an exec chain below a controller fork keeps. The
        // helper itself refuses to run inside a sandbox; this deny keeps a guest from starting
        // it at all, at every path the controller installs or finds it. It is the last
        // process-exec rule, so it outranks the process-exec* allow above; the optional rules
        // below (Metal, freeze) name no process-exec, and the freeze rules stay last.
        p.push_str("(deny process-exec*");
        for h in crate::xvol::exec_denied() {
            p.push_str(&format!(" (literal \"{}\")", sbpl_path(&h)?));
        }
        p.push_str(")\n");

        // Metal shader cache. Metal does not compile in-process: it hands the
        // work to Apple's MTLCompilerService (an XPC service, already reachable through
        // the mach-lookup rule above) together with sandbox extensions for its cache
        // directories `<DARWIN_USER_CACHE_DIR>/[bundle id/]com.apple.metalfe` and
        // `.../com.apple.gpuarchiver`. Issuing those was measured to fail with EPERM
        // ("sandbox_extension_issue_file failed ... Operation not permitted"), so the
        // compiler could neither read nor write its cache: MoltenVK could not build
        // `monolithic_metal` (Audacity's D3D11 backend failed) and every shader was
        // recompiled (OBS start ~4x slower). The cache dir is redirected into the
        // environment (see `MetalCache`), so file access needs no new rule; this only
        // lets the process issue read-write extensions for its own cache. The sandbox
        // matches the resolved path, so a symlink or `..` planted in the cache cannot
        // widen it (self-test probes "Metal cache: ... escape").
        if self.metal_cache {
            let env_real = real_path(&self.env_root);
            let cache = sbpl_path(&env_real.join(METAL_CACHE_DIR))?;
            p.push_str(&format!(
                "(allow file-issue-extension (require-all\n  \
                 (extension-class \"com.apple.app-sandbox.read-write\")\n  \
                 (subpath \"{cache}\")))\n"
            ));
            // MetalFX temporal's MPSGraph compiles through LLVM, which makes its mmap'd temporaries
            // `payload-XXXXXX.bin` in the Darwin user temp dir it gets from confstr (not TMPDIR):
            // `T/<suffix>/`, this environment's own, and aborts with "LLVM ERROR: MMapOstream"
            // when it cannot (NGXPROBE3, 2026-11-27). Exactly those names in that one dir, regular
            // files only, and only these operations: no folder (TP1: no `winetemp-*` to hard-link
            // the loader into), no symlink, and no hard link to the name (the environment's own
            // file-write* covers file-link on the source, so the name gets its own deny, which
            // link(2) checks on the target; measured, self-test "hard link at payload"); the
            // sandbox matches the resolved path, so a link elsewhere never matches. SBPL regexes take no
            // `{n}` counts, so the class is spelled six times. A rename into or out of such a
            // name is allowed (SBPL has no rename operation: rename(2) is file-write-unlink on the
            // source and file-write-create on the target), which gives nothing a create, a write
            // and an unlink of that name do not.
            let t =
                darwin_dir(CS_DARWIN_USER_TEMP_DIR)?.join(MetalCache::suffix_for(&self.env_root));
            let t = regex_escape(&sbpl_path(&t)?);
            let h = "[0-9a-f]".repeat(6);
            p.push_str(&format!(
                "(allow file-read-data file-read-metadata file-write-create file-write-data \
                 file-write-unlink (require-all\n  \
                 (vnode-type REGULAR-FILE)\n  \
                 (regex #\"^{t}/payload-{h}\\.bin$\")))\n\
                 (deny file-link (regex #\"^{t}/payload-{h}\\.bin$\"))\n"
            ));
        }
        // Containment (docs/designs/containment.md): an environment
        // host's instance can be frozen (no new process) before it is stopped. Last: these win.
        if let Some(h) = &self.host_exe {
            let h = real_path(h);
            p.push_str(&freeze_rules(&h, own_signing_identifier())?);
            // the freeze leader (Phase 2) is its own small binary with its own identifier: its
            // guests may not signal it either (a leader killed is an instance only the sweep stops)
            let leader = crate::leader::leader_exe(&h);
            let leader_id = file_signing_identifier(&leader);
            if leader_id.is_none() && leader.is_file() {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    eprintln!(
                        "vmmate: warning: containment: the freeze leader {} has no code signature: \
                         its guests can signal it (a leader they kill leaves its instance to the \
                         sweep alone)",
                        leader.display()
                    )
                });
            }
            if let Some(id) = leader_id
                && Some(id.as_str()) != own_signing_identifier()
            {
                p.push_str(&format!(
                    "(deny signal (require-all (target-signing-identifier \"{}\") (require-not (target self))))\n",
                    sbpl_name(&id)?
                ));
            }
        }
        Ok(p)
    }
}

/// Where `fetch::stage` puts verified installers inside an environment
/// (`C:\vmmate\staged`); every profile denies writes below it.
pub const STAGED_DIR: &str = "drive_c/vmmate/staged";

/// Directory of the environment's private Metal shader cache, inside the environment.
pub const METAL_CACHE_DIR: &str = ".vmmate-metal-cache";

/// Directory of the environment's shared PE image layouts (engine patch 0014,
/// crates/vmmate-ntmem image.rs), inside the environment (Wine's prefix). Entries are keyed
/// by inode, so they never match in a clone: bases are snapshotted without it.
pub const IMAGE_CACHE_DIR: &str = ".vmmate-images";

/// libSystem's `_dirhelper` appends this to the per-user Darwin directories
/// (`confstr(_CS_DARWIN_USER_{DIR,TEMP_DIR,CACHE_DIR})` become `.../<suffix>/`), measured
/// on macOS 27 for unsandboxed and sandboxed processes alike.
const DIRHELPER_SUFFIX_VAR: &str = "DIRHELPER_USER_DIR_SUFFIX";
const CS_DARWIN_USER_DIR: libc::c_int = 65536;
const CS_DARWIN_USER_TEMP_DIR: libc::c_int = 65537;
const CS_DARWIN_USER_CACHE_DIR: libc::c_int = 65538;

fn darwin_dir(name: libc::c_int) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // A suffix in our own environment would put every path below one level too deep.
    if std::env::var_os(DIRHELPER_SUFFIX_VAR).is_some() {
        return Err(Error::SandboxUnavailable(format!(
            "{DIRHELPER_SUFFIX_VAR} is set in VMMate's environment; unset it"
        )));
    }
    let mut buf = vec![0u8; 1024];
    // SAFETY: buf is valid for buf.len() bytes; confstr writes at most that many.
    let n = unsafe { libc::confstr(name, buf.as_mut_ptr().cast(), buf.len()) };
    if n == 0 || n > buf.len() {
        return Err(Error::io(
            format!("confstr({name})"),
            std::io::Error::last_os_error(),
        ));
    }
    buf.truncate(n - 1);
    Ok(real_path(Path::new(OsStr::from_bytes(&buf))))
}

/// A private, per-environment Metal shader cache.
///
/// Metal (and MoltenVK on top of it) keeps its compiler caches under
/// `confstr(_CS_DARWIN_USER_CACHE_DIR)`, a per-user directory shared by every app of the
/// user. Instead of opening that to the sandbox, each environment's processes get
/// `DIRHELPER_USER_DIR_SUFFIX=<suffix>`, which moves their Darwin cache dir to
/// `<cache>/<suffix>/`, and VMMate (unconfined) makes that path a symlink to
/// `<env>/.vmmate-metal-cache`. The sandbox resolves symlinks, so the cache is just part
/// of the environment: environments cannot see each other's caches, nothing outside the
/// environment becomes writable, and the cache is deleted with the environment.
#[derive(Debug, Clone)]
pub struct MetalCache {
    /// The cache itself: `<env>/.vmmate-metal-cache`.
    pub dir: PathBuf,
    /// `vmmate-<first 16 hex of sha256(real env path)>`: stable across `env_reset`.
    pub suffix: String,
    /// `<DARWIN_USER_CACHE_DIR>/<suffix>`, the symlink to `dir`.
    pub link: PathBuf,
    /// `<dir>/mpsgraph-tmp`: MPSGraph's scratch (MetalFX temporal runs on it).
    pub mps_dir: PathBuf,
    /// `<DARWIN_USER_TEMP_DIR>/<suffix>/com.apple.MetalPerformanceShadersGraph`, the symlink to
    /// `mps_dir`. MPSGraph writes its compiled graphs there and aborts the process when it cannot
    /// (`LLVM ERROR: MMapOstream`, the first MetalFX temporal evaluate). The
    /// suffix's temp dir itself stays unwritable under the profile (TP1: Wine finds no
    /// `winetemp-*` there to hard-link its loader into); only this one name leads into the
    /// environment.
    pub mps_link: PathBuf,
}

impl MetalCache {
    pub fn for_env(env_root: &Path) -> Result<Self> {
        let env = real_path(env_root);
        let suffix = Self::suffix_for(&env);
        let dir = env.join(METAL_CACHE_DIR);
        Ok(Self {
            mps_dir: dir.join(MPSGRAPH_DIR),
            mps_link: darwin_dir(CS_DARWIN_USER_TEMP_DIR)?
                .join(&suffix)
                .join(MPSGRAPH_TEMP_NAME),
            dir,
            link: darwin_dir(CS_DARWIN_USER_CACHE_DIR)?.join(&suffix),
            suffix,
        })
    }

    /// The Darwin-dir suffix of the environment at `env_root` (no confstr: it cannot fail).
    pub fn suffix_for(env_root: &Path) -> String {
        use std::os::unix::ffi::OsStrExt;
        let env = real_path(env_root);
        let hash = crate::util::sha256_hex(env.as_os_str().as_bytes());
        format!("vmmate-{}", &hash[..16])
    }

    /// Create the cache directory and point the link at it. Runs unconfined, so it never
    /// follows anything the guest could have planted: a non-directory at `dir` (e.g. a
    /// symlink) is removed, not followed.
    pub fn prepare(&self) -> Result<()> {
        real_dir(&self.dir)?;
        link_to(&self.link, &self.dir)?;
        // MPSGraph's scratch: inside the cache (deleted with the environment), its link in the
        // suffix's temp dir, which `_dirhelper` makes on a process's first confstr (made here
        // when no process ran yet; its parent is the user's own temp dir)
        real_dir(&self.mps_dir)?;
        if let Some(t) = self.mps_link.parent() {
            std::fs::create_dir_all(t).map_err(|e| Error::io_path("create", t, e))?;
        }
        link_to(&self.mps_link, &self.mps_dir)
    }

    /// Remove the link and the (empty) per-suffix temp and user dirs `_dirhelper` made.
    /// The cache itself goes with the environment directory.
    pub fn remove_link(&self) {
        if std::fs::symlink_metadata(&self.mps_link).is_ok_and(|m| m.file_type().is_symlink()) {
            let _ = std::fs::remove_file(&self.mps_link);
        }
        if let Some(t) = self.mps_link.parent() {
            remove_payloads(t);
        }
        match std::fs::symlink_metadata(&self.link) {
            Ok(m) if m.file_type().is_symlink() => {
                let _ = std::fs::remove_file(&self.link);
            }
            // an environment without the Metal cache still has the suffix (TP1): `_dirhelper`
            // made a real, empty cache dir for it
            Ok(m) if m.is_dir() => {
                let _ = std::fs::remove_dir(&self.link);
            }
            _ => {}
        }
        for d in [CS_DARWIN_USER_TEMP_DIR, CS_DARWIN_USER_DIR] {
            if let Ok(base) = darwin_dir(d) {
                let _ = std::fs::remove_dir(base.join(&self.suffix));
            }
        }
    }
}

/// Remove the MPSGraph LLVM temporaries (`payload-<6 hex>.bin`, the only files the profile lets a
/// process make there) a process left in an environment's Darwin temp dir `dir`; never a
/// directory, and a link is removed, not followed.
fn remove_payloads(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let payload = e.file_name().to_str().is_some_and(|n| {
            n.strip_prefix("payload-")
                .and_then(|n| n.strip_suffix(".bin"))
                .is_some_and(|h| h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        });
        if payload && e.file_type().is_ok_and(|f| !f.is_dir()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// `MetalCache`'s scratch directory for MPSGraph, inside the cache.
const MPSGRAPH_DIR: &str = "mpsgraph-tmp";
/// The name MPSGraph creates in the Darwin user temp dir.
const MPSGRAPH_TEMP_NAME: &str = "com.apple.MetalPerformanceShadersGraph";

/// Makes `dir` a real directory (unconfined): anything else there, a guest-planted symlink
/// included, is removed rather than followed.
fn real_dir(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => std::fs::remove_file(dir).map_err(|e| Error::io_path("remove", dir, e))?,
        Err(_) => {}
    }
    std::fs::create_dir(dir).map_err(|e| Error::io_path("create", dir, e))
}

/// Points `link` at `target` (unconfined): a symlink elsewhere is repointed, and a real
/// directory or file of that name (`_dirhelper` or a framework created it before the link
/// existed; the name is ours) is replaced.
fn link_to(link: &Path, target: &Path) -> Result<()> {
    match std::fs::symlink_metadata(link) {
        Ok(m) if m.file_type().is_symlink() => {
            if std::fs::read_link(link).ok().as_deref() == Some(target) {
                return Ok(());
            }
            std::fs::remove_file(link).map_err(|e| Error::io_path("remove", link, e))?;
        }
        Ok(m) if m.is_dir() => {
            std::fs::remove_dir_all(link).map_err(|e| Error::io_path("remove", link, e))?
        }
        Ok(_) => std::fs::remove_file(link).map_err(|e| Error::io_path("remove", link, e))?,
        Err(_) => {}
    }
    std::os::unix::fs::symlink(target, link).map_err(|e| Error::io_path("symlink", link, e))
}

/// Resolve the longest existing ancestor and append the rest, so paths that do not
/// exist yet (a server dir before first launch) still get their real prefix.
pub fn real_path(p: &Path) -> PathBuf {
    let mut existing = p.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = std::fs::canonicalize(&existing) {
            let mut out = c;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (
            existing.file_name().map(|s| s.to_os_string()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// The x86 emulator's profile dump directory (`VMMATE_X86_HELPER_PROFILE=<dir>`, a diagnostics
/// switch the operator sets; scripts/x86-coverage.py): writable inside the sandbox so emulated
/// processes can write their per-process coverage files there. Only an absolute, existing
/// directory counts; any other value (e.g. `1`) adds nothing.
fn emulator_profile_dir() -> Option<PathBuf> {
    let v = std::env::var_os("VMMATE_X86_HELPER_PROFILE")?;
    profile_dir_ok(Path::new(&v))
}

/// L4 (mac-file-grants.md 1.2): the diagnostics directory is granted read-write after the
/// grant denies, so it must be a narrow, private folder: absolute, an existing directory of
/// ours (no link, not group- or world-writable), and neither the home folder, a vmmate home,
/// nor anything holding one of them.
fn profile_dir_ok(p: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    if !p.is_absolute() {
        return None;
    }
    let m = std::fs::symlink_metadata(p).ok()?;
    // SAFETY: getuid cannot fail.
    if !m.is_dir() || m.uid() != unsafe { libc::getuid() } || m.mode() & 0o022 != 0 {
        return None;
    }
    let real = real_path(p);
    let homes = crate::grants::Homes::current(&crate::default_home());
    let holds = |inner: &Path| crate::grants::within_ci(inner, &real);
    if real.components().count() < 3 || holds(&homes.user) || homes.vmmate.iter().any(|v| holds(v))
    {
        return None;
    }
    // not the home's Library or a dot folder of the home, and no key folder anywhere (its allow
    // comes after the grant denies)
    if let Ok(rest) = real.strip_prefix(&homes.user) {
        let first = rest.components().next();
        if matches!(first, Some(std::path::Component::Normal(n))
            if n.eq_ignore_ascii_case("Library") || n.as_encoded_bytes().starts_with(b"."))
        {
            return None;
        }
    }
    let lower = real.to_string_lossy().to_ascii_lowercase();
    if ["/.ssh", "/.gnupg", "/.aws", "/keychains"]
        .iter()
        .any(|k| lower.contains(k))
    {
        return None;
    }
    Some(real)
}

/// The x86 emulator's persistent translated-code cache (docs/designs/x86-emulator.md 10.10,
/// 10.13, 10.14, 10.16; `VMMATE_X86_TC`, on by default for x64 guests, `0` turns it off)
/// lives inside the environment, at `<env>/.vmmate-x86tc` (the emulator's default root:
/// `$WINEPREFIX/.vmmate-x86tc`), so the environment's own write grant covers it and no
/// sandbox can read or plant code another environment runs. Its files are sealed with the
/// environment's secret ([`x86_tc_secret`]); bases never carry them, and a new environment
/// drops any it inherits (bases made before the fix; security review 2026-10-18, V1).
pub const X86_TC_DIR: &str = ".vmmate-x86tc";

/// The GPU executor's translated-shader cache (`VMMATE_XLATE_CACHE` on, the default, crates/vmmate-xlate,
/// docs/designs/shader-xlate.md) at `$WINEPREFIX/.vmmate-xlate`: files sealed under the
/// environment's secret, so they never verify in another environment; bases never carry them, like
/// [`X86_TC_DIR`].
pub const XLATE_DIR: &str = ".vmmate-xlate";

/// The variable that carries an environment's translated-code cache secret to the emulator.
pub const X86_TC_KEY_VAR: &str = "VMMATE_X86_TC_KEY";

/// The variable that carries the D3D12 pipeline library's blob key to every engine process
/// (`VMMATE_D3D12_PIPELINE_LIBRARY` on, the default, crates/vmmate-d3d12 psolib.rs, zero-stutter.md SP1b).
pub const D3D12_PSOLIB_KEY_VAR: &str = "VMMATE_D3D12_PSOLIB_KEY";

/// The D3D12 pipeline library's blob key for an environment: HMAC-SHA256 under the environment's
/// secret ([`x86_tc_secret`], 64 hex digits) of a fixed label, as 64 hex digits. The PE side never
/// sees the secret itself (engine patch 0221), and a blob from another environment fails its tag.
/// None when `secret` is not 64 hex digits.
pub fn d3d12_psolib_key(secret: &str) -> Option<String> {
    let h = secret.as_bytes();
    if h.len() != 64 {
        return None;
    }
    let mut raw = [0u8; 32];
    for (i, b) in raw.iter_mut().enumerate() {
        let d = |c: u8| (c as char).to_digit(16);
        *b = (d(h[2 * i])? * 16 + d(h[2 * i + 1])?) as u8;
    }
    let mut mac = vmmate_crypto::hmac::Hmac::new(vmmate_crypto::hash::Alg::Sha256, &raw);
    vmmate_crypto::zeroize(&mut raw);
    mac.update(b"vmmate-d3d12-psolib v1");
    let mut out = [0u8; 32];
    mac.finish_into(&mut out);
    Some(out.iter().map(|x| format!("{x:02x}")).collect())
}

/// `VMMATE_D3D12_PIPELINE_LIBRARY` in the controller's environment: on unless "0" (default on
/// since DF3, like the face's pipelib.rs).
fn d3d12_pipeline_library_on() -> bool {
    std::env::var_os("VMMATE_D3D12_PIPELINE_LIBRARY").is_none_or(|v| v != "0")
}

/// The x86 emulator's translated-code cache secret for an environment (x86-emulator.md 10.16,
/// security V1): 32 random bytes as 64 hex digits, kept in
/// `<home>/tc-keys/<sha256(real env path)[..32]>`, which no sandbox can read (the profile grants
/// the environment, never the home). Every cache file carries an HMAC under it, so a file an
/// environment did not write itself (planted by another environment's guest, or inherited by a
/// clone: a clone's path, so its secret, differs) is refused. Made on first use: directory
/// 0700; the key written whole into a 0600 temporary (O_EXCL, O_NOFOLLOW) and hard-linked into
/// place, so the name never shows a partial key and a racing spawner reads the winner's; an
/// existing one must be ours, 0600, a regular file of exactly 32 bytes, or this fails (and the
/// cache stays off). [`remove_x86_tc_secret`] forgets it with the environment.
pub fn x86_tc_secret(home: &Path, env_root: &Path) -> Result<String> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    let dir = home.join("tc-keys");
    let _ = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir);
    // SAFETY: plain libc query.
    let me = unsafe { libc::getuid() };
    let dm = std::fs::symlink_metadata(&dir).map_err(|e| Error::io_path("stat", &dir, e))?;
    if !dm.file_type().is_dir() || dm.uid() != me || dm.mode() & 0o077 != 0 {
        return Err(Error::PolicyViolation(format!(
            "{} is not a private directory",
            dir.display()
        )));
    }
    let path = x86_tc_secret_path(home, env_root);
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let mut key = [0u8; 32];
    if std::fs::symlink_metadata(&path).is_err() {
        // a complete key under a private temporary name, then linked into place: the name
        // never shows an empty or partial key (a racing spawner reads the winner's)
        // SAFETY: getentropy fills at most 256 bytes of our buffer.
        if unsafe { libc::getentropy(key.as_mut_ptr().cast(), key.len()) } != 0 {
            return Err(Error::PolicyViolation("getentropy failed".into()));
        }
        let tmp = dir.join(format!(
            ".tmp-{}-{}",
            std::process::id(),
            crate::util::sha256_hex(&key)[..8].to_owned()
        ));
        let made = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .and_then(|mut f| f.write_all(&key).and_then(|()| f.sync_all()));
        if let Err(e) = made {
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::io_path("create", &tmp, e));
        }
        let linked = std::fs::hard_link(&tmp, &path);
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => return Ok(hex(&key)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::io_path("link", &path, e)),
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| Error::io_path("open", &path, e))?;
    let m = f.metadata().map_err(|e| Error::io_path("stat", &path, e))?;
    if !m.file_type().is_file() || m.uid() != me || m.mode() & 0o077 != 0 || m.len() != 32 {
        return Err(Error::PolicyViolation(format!(
            "{} is not a private 32-byte key",
            path.display()
        )));
    }
    f.read_exact(&mut key)
        .map_err(|e| Error::io_path("read", &path, e))?;
    Ok(hex(&key))
}

/// Where [`x86_tc_secret`] keeps an environment's secret.
fn x86_tc_secret_path(home: &Path, env_root: &Path) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let h = crate::util::sha256_hex(real_path(env_root).as_os_str().as_bytes());
    home.join("tc-keys").join(&h[..32])
}

/// Forget an environment's cache secret, and its directory in an operator's test root if one
/// is set: called before the environment directory goes (destroy, reset) and for a base's
/// build directory, so an environment made again at the same path gets a new secret and none
/// of the old files (x86-emulator.md 10.16).
pub fn remove_x86_tc_secret(home: &Path, env_root: &Path) {
    let _ = std::fs::remove_file(x86_tc_secret_path(home, env_root));
    if let Some(root) = std::env::var_os("VMMATE_X86_TC_DIR").map(PathBuf::from)
        && root.is_absolute()
    {
        let d = root.join(env_tc_id(env_root));
        if std::fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}

/// An operator's test root for the cache (`VMMATE_X86_TC_DIR`, a diagnostics switch like
/// `VMMATE_X86_HELPER_PROFILE`; the lane's tools and the coverage gate): the environment's own
/// directory in it, `<root>/<env id>` ([`env_tc_id`]), is readable and writable inside the
/// sandbox while the cache is on and the operator set an absolute path, and the emulator is
/// pointed at it ([`ConfinedSpawner::child_env`]). One directory per environment, never one
/// cache shared by all (x86-emulator.md 10.16, security V2); with per-environment secrets a
/// shared one could not be read across environments anyway. Created 0700 here; granted only
/// if the root is then a private directory of ours (not a link), not the home folder or above
/// it, and holds only environment directories, codegen-key directories and `stats-*`
/// directories. The default (unset) grants nothing outside the environment.
fn emulator_tc_test_dir(env_root: &Path) -> Option<PathBuf> {
    let root = tc_test_dir_from(
        std::env::var_os("VMMATE_X86_TC"),
        std::env::var_os("VMMATE_X86_TC_DIR"),
    )?;
    env_tc_dir(&root, env_root)
}

/// The operator's code-cache test root (`VMMATE_X86_TC_DIR`) when it is in effect: every
/// environment's grant lies below it.
fn emulator_tc_test_root() -> Option<PathBuf> {
    tc_test_dir_from(
        std::env::var_os("VMMATE_X86_TC"),
        std::env::var_os("VMMATE_X86_TC_DIR"),
    )
}

/// An environment's id under a test root: 16 hex digits of the SHA-256 of its real path.
fn env_tc_id(env_root: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let h = crate::util::sha256_hex(real_path(env_root).as_os_str().as_bytes());
    h[..16].to_string()
}

/// `<root>/<env id>`, created 0700 and checked as the root is (a private directory of ours,
/// not a link).
fn env_tc_dir(root: &Path, env_root: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let d = root.join(env_tc_id(env_root));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&d);
    let m = std::fs::symlink_metadata(&d).ok()?;
    // SAFETY: plain libc query.
    let me = unsafe { libc::getuid() };
    (m.file_type().is_dir() && m.uid() == me && m.mode() & 0o077 == 0).then_some(d)
}

/// [`emulator_tc_test_dir`] for these values of the mode and root variables.
fn tc_test_dir_from(mode: Option<OsString>, dir: Option<OsString>) -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    // (unset or empty: the emulator's default, on for x64 guests; x86-emulator.md 10.14)
    let on = mode
        .is_none_or(|v| v.is_empty() || ["save", "verify", "load", "1"].iter().any(|m| v == *m));
    if !on {
        return None;
    }
    let root = PathBuf::from(dir?);
    if !root.is_absolute() {
        return None;
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)
        .ok()?;
    // Only a private directory of ours, as the emulator requires (never a link, never a
    // shared or group-accessible one), and never the home folder or one above it. The path is
    // resolved through its parent and then checked itself, so a link put in its place cannot
    // move the grant elsewhere.
    use std::os::unix::fs::MetadataExt;
    let real = real_path(root.parent()?).join(root.file_name()?);
    let m = std::fs::symlink_metadata(&real).ok()?;
    // SAFETY: plain libc query.
    let me = unsafe { libc::getuid() };
    if !m.file_type().is_dir() || m.uid() != me || m.mode() & 0o077 != 0 {
        return None;
    }
    if let Some(home) = std::env::var_os("HOME")
        && real_path(Path::new(&home)).starts_with(&real)
    {
        return None;
    }
    // ... and only one that holds nothing but a cache: environment directories (16 hex
    // digits), codegen-key directories (32, a root from before 10.16) and the gate's
    // `stats-*` directories (never ~/.ssh, a home, the prefixes)
    let cache_only = std::fs::read_dir(&real).ok()?.all(|e| {
        e.ok().is_some_and(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            let hex = n.bytes().all(|b| b.is_ascii_hexdigit());
            let key = (n.len() == 16 || n.len() == 32) && hex;
            let dir = e.file_type().is_ok_and(|t| t.is_dir());
            dir && (key || n.starts_with("stats-"))
        })
    });
    if !cache_only {
        return None;
    }
    Some(real)
}

/// The sysctl names an environment may read. With the loopback namespace
/// the environment's network is its own, so the host's network state (`net.*`: routes,
/// interfaces, addresses, sockets) and its name (`kern.hostname`, `kern.nisdomainname`) stay
/// unreadable: only the names Wine, the emulators and the runtime read (measured with
/// `VMMATE_SANDBOX_REPORT_SYSCTL=1`, which allows everything and reports each read) are
/// allowed. Without the namespace (`VMMATE_NETNS=0`, an A/B switch) every name is readable
/// as before. The deny comes first: system.sb, which the profile imports, allows every
/// sysctl read, and a later narrower allow restricts nothing (security review 2026-10-19).
fn sysctl_rule(netns: bool, report: bool) -> String {
    if !netns {
        return "(allow sysctl-read)\n".into();
    }
    // libproc (proc_listpids, proc_pidpath) is the other way to the Mac's process list:
    // system.sb allows process-info*; only the environment's own processes stay visible
    // (delta review 2026-10-19). Also in the measuring mode, which only concerns sysctl.
    const PROCESS_INFO: &str =
        "(deny process-info*)\n(allow process-info* (target same-sandbox))\n";
    if report {
        return format!("{PROCESS_INFO}(allow sysctl-read (with report))\n");
    }
    let mut r = format!("{PROCESS_INFO}(deny sysctl-read)\n(allow sysctl-read");
    for n in SYSCTL_NAMES {
        r.push_str(&format!(" (sysctl-name \"{n}\")"));
    }
    for n in SYSCTL_PREFIXES {
        r.push_str(&format!(" (sysctl-name-prefix \"{n}\")"));
    }
    r.push_str(")\n");
    r
}

/// Names a guest must never create or rename into in a read-write grant (code a person might
/// later open or run, design 2.3), matched without regard to case.
pub(crate) const PLANTED_SUFFIXES: &[&str] = &[
    "app",
    "command",
    "tool",
    "terminal",
    "workflow",
    "action",
    "scpt",
    "scptd",
    "pkg",
    "mpkg",
    "dmg",
    "jar",
    "prefpane",
    "saver",
    "mobileconfig",
    "shortcut",
    "webloc",
    "inetloc",
    "fileloc",
    "sh",
    "zsh",
];

/// Paths on the mount behind `/home` may be written through that link, and the sandbox asks for a
/// path as it is written before it follows it (measured): the link itself, and `below` (whole)
/// and `exact` in that spelling. Empty when none of them is on the mount.
fn home_link_rule<'a>(
    below: impl IntoIterator<Item = &'a PathBuf>,
    exact: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<String> {
    let mount = Path::new(DATA_VOLUME).join("home");
    let mut names = String::new();
    let all = below.into_iter().map(|p| ("subpath", p));
    for (kind, p) in all.chain(exact.into_iter().map(|p| ("literal", p))) {
        if let Ok(rest) = p.strip_prefix(&mount)
            && rest != Path::new("")
        {
            let link = sbpl_path(&Path::new("/home").join(rest))?;
            names.push_str(&format!(" ({kind} \"{link}\")"));
        }
    }
    Ok(if names.is_empty() {
        names
    } else {
        format!("(allow file-read-metadata file-test-existence (literal \"/home\"){names})\n")
    })
}

/// The staging root below the environment folder `root` and everything in it, as a regex that
/// matches every spelling APFS folds to `drive_c/vmmate/staged` (ASCII case in each folder
/// below `drive_c`; U+017F long s for `s`, U+FB05 and U+FB06 for `st`).
fn staged_regex(root: &str) -> String {
    format!(
        "^{}/drive_c/{}/(([sS]|\u{17f})[tT]|\u{fb05}|\u{fb06}){}(/|$)",
        regex_escape(root),
        regex_ci("vmmate"),
        regex_ci("aged")
    )
}

/// `s` as a regex that ignores ASCII case (`[aA]` per letter; SBPL regexes have no flag).
fn regex_ci(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphabetic() {
                format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase())
            } else {
                regex_escape(&c.to_string())
            }
        })
        .collect()
}

/// The rules of the session's mapped grants (design 2.3), in their fixed order.
fn grant_rules(grants: &[crate::mapped::Active]) -> Result<String> {
    let mut r = String::new();
    let paths: Vec<(String, bool)> = grants
        .iter()
        // the stored path as is: canonical and verified when the session started (resolving it
        // again here would follow a link swapped in since)
        .map(|g| Ok((sbpl_path(&g.path)?, g.rw)))
        .collect::<Result<_>>()?;
    r.push_str("(allow file-read*");
    for (g, _) in &paths {
        r.push_str(&format!(" (subpath \"{g}\")"));
    }
    r.push_str(")\n");
    let rw: Vec<&String> = paths.iter().filter(|(_, w)| *w).map(|(g, _)| g).collect();
    if !rw.is_empty() {
        r.push_str("(allow file-write*");
        for g in &rw {
            r.push_str(&format!(" (subpath \"{g}\")"));
        }
        r.push_str(")\n");
    }
    // no hard link in or out: a link would outlive the grant's revocation (measured)
    r.push_str("(deny file-link");
    for (g, _) in &paths {
        r.push_str(&format!(" (subpath \"{g}\")"));
    }
    r.push_str(")\n");
    // the granted folder itself stays what was shared: `subpath` matches it too, so without
    // this a guest could remove it and put a link there (measured)
    r.push_str(
        "(deny file-write-unlink file-write-create file-write-mode file-write-flags \
         file-write-acl file-write-owner",
    );
    for (g, _) in &paths {
        r.push_str(&format!(" (literal \"{g}\")"));
    }
    r.push_str(")\n");
    if !rw.is_empty() {
        let names = PLANTED_SUFFIXES
            .iter()
            .map(|s| regex_ci(s))
            .collect::<Vec<_>>()
            .join("|");
        for g in &rw {
            let base = regex_escape(g);
            r.push_str(&format!(
                "(deny file-write* (regex #\"^{base}/(.*/)?[^/]*\\.({names})(/|$)\") \
                 (regex #\"^{base}/(.*/)?\\.[gG][iI][tT](/|$)\") \
                 (regex #\"^{base}/(.*/)?\\.([cC][lL][aA][uU][dD][eE]|[iI][dD][eE][aA]|[cC][aA][rR][gG][oO])(/|$)\") \
                 (regex #\"^{base}/(.*/)?\\.[eE][nN][vV][rR][cC]$\") \
                 (regex #\"^{base}/(.*/)?\\.[vV][sS][cC][oO][dD][eE](/|$)\"))\n"
            ));
        }
        // no mode, ACL, owner or set-id changes (an ACL would open the person's files to other
        // local users); file flags stay (Wine may keep FILE_ATTRIBUTE_HIDDEN in them)
        // (file-write-finderinfo: setattrlist can set the alias flag without an xattr write)
        r.push_str(
            "(deny file-write-mode file-write-acl file-write-owner file-write-setugid \
             file-write-finderinfo",
        );
        for g in &rw {
            r.push_str(&format!(" (subpath \"{g}\")"));
        }
        r.push_str(")\n");
        // no symbolic link and no Finder alias or resource fork: a link named Invoice.pdf to an
        // app in the environment would get around the name and quarantine controls
        r.push_str("(deny file-write-create (require-all (vnode-type SYMLINK) (require-any");
        for g in &rw {
            r.push_str(&format!(" (subpath \"{g}\")"));
        }
        r.push_str(")))\n");
        r.push_str(
            "(deny file-write-xattr (require-all (require-any (xattr \"com.apple.FinderInfo\") \
             (xattr \"com.apple.ResourceFork\")) (require-any",
        );
        for g in &rw {
            r.push_str(&format!(" (subpath \"{g}\")"));
        }
        r.push_str(")))\n");
        // the quarantine the controller puts on planted code stays
        r.push_str("(deny file-write-xattr (xattr \"com.apple.quarantine\") (require-any");
        for g in &rw {
            r.push_str(&format!(" (subpath \"{g}\")"));
        }
        r.push_str("))\n");
    }
    // keys and the home's private places, even under a grant that slipped through; every
    // vmmate home (the environment's own allows below re-open exactly its own paths)
    let homes = crate::grants::Homes::current(&crate::default_home());
    let home = sbpl_path(&homes.user)?;
    r.push_str(&format!(
        "(deny file-read* file-write* (regex #\"/\\.([sS][sS][hH]|[gG][nN][uU][pP][gG]|[aA][wW][sS])(/|$)\") \
         (regex #\"/[lL][iI][bB][rR][aA][rR][yY]/[kK][eE][yY][cC][hH][aA][iI][nN][sS](/|$)\") \
         (regex #\"^{}/\\.\") (subpath \"{home}/Library\")",
        regex_escape(&home)
    ));
    for v in &homes.vmmate {
        r.push_str(&format!(" (subpath \"{}\")", sbpl_path(&real_path(v))?));
    }
    r.push_str(")\n");
    Ok(r)
}

/// vmmate-ntmem netns.rs `DIR_MAX`: the longest server directory the namespace takes.
const NETNS_DIR_MAX: usize = 88;

/// The loopback namespace is on unless `VMMATE_NETNS=0` (an A/B switch for measuring).
pub fn netns_on() -> bool {
    std::env::var_os("VMMATE_NETNS").is_none_or(|v| v != "0")
}

/// The POSIX shared-memory names an environment may use: vmmate-display's (`gpuproc.rs`
/// `shm_anonymous`, unlinked at once) and the boundary counters' per-process object
/// (`VMMATE_BOUNDARY_STATS=1`, vmmate-bstats `unix::SHM_PREFIX`, `/mvgbs-<pid>-<start>`). Nothing else in
/// the engine opens a named object (fix-ctl measurement).
pub const IPC_PREFIX: &str = "/mvg";

/// A measuring mode (`VMMATE_SANDBOX_REPORT_SYSCTL`, `VMMATE_SANDBOX_REPORT_PRIVACY` = 1) allows
/// what the profile otherwise denies and reports each use. Debug builds only: a release build
/// ignores it (and [`startup_warnings`] says so), so a shipped controller can never run with the
/// privacy denies off.
pub fn report_mode(var: &str) -> bool {
    cfg!(debug_assertions) && std::env::var_os(var).is_some_and(|v| v == "1")
}

/// What the controller says on stderr when it starts with a privacy setting loosened.
pub fn startup_warnings() -> Vec<String> {
    let mut w = Vec::new();
    if !netns_on() {
        w.push(
            "VMMATE_NETNS=0: environments use Wine's own sockets and every sysctl is readable \
             (the Mac's host name, interfaces and processes): for A/B measuring only"
                .to_string(),
        );
    }
    for var in [
        "VMMATE_SANDBOX_REPORT_SYSCTL",
        "VMMATE_SANDBOX_REPORT_PRIVACY",
        "VMMATE_SANDBOX_REPORT_IPC",
    ] {
        if std::env::var_os(var).is_some_and(|v| v == "1") {
            w.push(if cfg!(debug_assertions) {
                format!(
                    "{var}=1: the sandbox's privacy denies are OFF (measuring mode: every read is \
                     allowed and reported, the self-test skips the privacy probes)"
                )
            } else {
                format!("{var}=1 is ignored: measuring modes exist only in debug builds")
            });
        }
    }
    w
}

/// Mach services, IOKit and preference domains. The profile imports
/// system.sb, which allows some lookups, IOKit classes and preference domains of its own, so each
/// operation is denied first and then allowed for the measured names only (last match wins).
/// Left out on purpose: the clipboard (`com.apple.pasteboard.1`), FSEvents, configd and the DNS
/// configuration (LocalHostName, DNS servers), the privacy (TCC) daemon, Apple events to other
/// apps, Spotlight, and every other app's preferences; IOKit identity properties (serial number,
/// platform UUID, MAC addresses) are unreadable.
/// `report` (`VMMATE_SANDBOX_REPORT_PRIVACY=1`, for measuring) allows everything and reports
/// each use: read the reports with `/usr/bin/log show --predicate 'sender == "Sandbox"'`.
fn privacy_rules(
    server_dir: &Path,
    report: bool,
    capture: crate::grants::Capture,
) -> Result<String> {
    // Capture devices (design 1.4): denied unless the environment holds the grant, whatever
    // else is allowed, so even native code that skips the engine cannot record. (deny default
    // already covers them; said here so a later broad allow cannot open them by accident.)
    let mut devices = String::new();
    for (granted, op) in [
        (capture.mic, "device-microphone"),
        (capture.camera, "device-camera"),
    ] {
        devices.push_str(&format!(
            "({} {op})\n",
            if granted { "allow" } else { "deny" }
        ));
    }
    if report {
        return Ok(format!(
            "(allow mach-lookup (with report))\n(allow iokit-open (with report))\n\
             (allow iokit-get-properties (with report))\n\
             (allow user-preference-read (with report))\n{devices}"
        ));
    }
    let mut r = String::with_capacity(4096);
    r.push_str(&devices);
    r.push_str("(deny mach-lookup)\n(allow mach-lookup\n");
    // The environment's own wineserver and msync ports, registered under the server
    // directory's path and under its inode (wine server/mach.c, msync.c): this environment's
    // only, never another's.
    for n in wine_port_names(server_dir) {
        r.push_str(&format!("  (global-name \"{}\")\n", sbpl_name(&n)?));
    }
    for n in MACH_NAMES {
        r.push_str(&format!("  (global-name \"{n}\")\n"));
    }
    for n in MACH_PREFIXES {
        r.push_str(&format!("  (global-name-prefix \"{n}\")\n"));
    }
    // With a capture grant only: the privacy daemon (macOS's own Microphone/Camera question,
    // attributed to the engine) and the capture services.
    if capture.mic || capture.camera {
        for n in ["com.apple.tccd", "com.apple.tccd.system"] {
            r.push_str(&format!("  (global-name \"{n}\")\n"));
        }
    }
    if capture.mic {
        r.push_str(
            "  (global-name \"com.apple.cmio.registerassistantservice.system-extensions\")\n",
        );
    }
    if capture.camera {
        for n in CAMERA_MACH_NAMES {
            r.push_str(&format!("  (global-name \"{n}\")\n"));
        }
    }
    // With a clipboard grant only (design 1.5): the pasteboard server, which serves the general
    // pasteboard both ways (reading and writing are one service: the direction is the engine's,
    // VMMATE_DEVICES) and the drag pasteboard.
    if capture.clipboard != crate::grants::Clipboard::Off {
        for n in CLIPBOARD_MACH_NAMES {
            r.push_str(&format!("  (global-name \"{n}\")\n"));
        }
    }
    if capture.controllers && capture.gamemode {
        for n in GAMEMODE_MACH_NAMES {
            r.push_str(&format!("  (global-name \"{n}\")\n"));
        }
    }
    // XPC services inside frameworks (MTLCompilerService and the like), as system.sb allows.
    r.push_str("  (xpc-service-name-prefix \"\"))\n");
    r.push_str("(deny iokit-open*)\n(allow iokit-open-service)\n(allow iokit-open-user-client\n");
    for c in IOKIT_USER_CLIENTS {
        r.push_str(&format!("  (iokit-user-client-class \"{c}\")\n"));
    }
    // With a game controllers grant only (design 1.5): the HID user client, on external
    // devices' classes only (USB through DriverKit, Bluetooth classic, Bluetooth LE and other
    // user-space devices); the built-in keyboard and trackpad, the motion and light sensors and
    // the headset buttons are other classes and stay closed (`iokit-connection` matches the
    // provider's class and its superclasses: measured). External keyboards are the same classes
    // as controllers: SBPL cannot tell them apart.
    if capture.controllers {
        r.push_str(
            "  (require-all (iokit-user-client-class \"IOHIDLibUserClient\")\n    (require-any",
        );
        for c in HID_CONTROLLER_PROVIDERS {
            r.push_str(&format!(" (iokit-connection \"{c}\")"));
        }
        r.push_str("))\n");
    }
    // NVRAM (the computer name, paired Bluetooth devices, Wi-Fi properties, the boot volume): its
    // reads are the `nvram-get` operation, not iokit-get-properties, and system.sb does not deny
    // them (measured by the delta review): none of it.
    r.push_str(")\n(deny nvram*)\n");
    r.push_str("(deny iokit-get-properties\n");
    for p in IOKIT_IDENTITY_PROPERTIES {
        r.push_str(&format!("  (iokit-property \"{p}\")\n"));
    }
    r.push_str(")\n(deny user-preference-read)\n(allow user-preference-read\n");
    for d in PREFERENCE_DOMAINS {
        r.push_str(&format!("  (preference-domain \"{d}\")\n"));
    }
    r.push_str(")\n");
    Ok(r)
}

/// The Mach names Wine registers for the environment whose server directory is `server_dir`
/// (`.../server-<dev>-<ino>`): the directory's path as Wine spells it (under /tmp) and as it
/// resolves, and `wine-<ino>-msync`.
fn wine_port_names(server_dir: &Path) -> Vec<String> {
    let mut v = Vec::new();
    let real = real_path(server_dir);
    for p in [server_dir.to_path_buf(), real.clone()] {
        let s = p.to_string_lossy().into_owned();
        if let Some(rest) = s.strip_prefix("/private/tmp/") {
            v.push(format!("/tmp/{rest}"));
        }
        v.push(s);
    }
    if let Some(ino) = real
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("server-"))
        .and_then(|n| n.rsplit('-').next())
        .filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        v.push(format!("wine-{ino}-msync"));
    }
    v.sort();
    v.dedup();
    v
}

/// Global Mach services an environment may look up (measured).
const MACH_NAMES: &[&str] = &[
    // system.sb's own list, re-allowed after the deny
    "com.apple.bsd.dirhelper",
    "com.apple.cfprefsd.agent",
    "com.apple.cfprefsd.daemon",
    "com.apple.diagnosticd",
    "com.apple.logd",
    "com.apple.logd.events",
    "com.apple.runningboard",
    "com.apple.secinitd",
    "com.apple.system.DirectoryService.libinfo_v1",
    "com.apple.system.logger",
    "com.apple.system.notification_center",
    "com.apple.system.opendirectoryd.libinfo",
    "com.apple.system.opendirectoryd.membership",
    "com.apple.trustd",
    "com.apple.trustd.agent",
    "com.apple.xpc.activity.unmanaged",
    // Not com.apple.SecurityServer (securityd, the legacy keychain API): with it a guest could
    // open a keychain file it brings, under any name, and make macOS show a keychain password
    // dialog for it, and it removed the Mach-level barrier in front of keychain files (review
    // 2026-10-20). Wine's crypt32 read the system trust roots through it; the controller now
    // exports them (hostroots.rs) into a read-only file the engine reads instead
    // (VMMATE_ROOTS_FILE, engine patch 0154).
    // windows, drawing, fonts (winemac, winemagic, Metal, OpenGL)
    "com.apple.windowserver.active",
    "com.apple.CARenderServer",
    "com.apple.CoreDisplay.master",
    "com.apple.CoreDisplay.Notification",
    "com.apple.windowmanager.server",
    "com.apple.window_proxies",
    "com.apple.dock.server",
    "com.apple.dock.fullscreen",
    "com.apple.cvmsServ",
    "com.apple.gpumemd.source",
    "com.apple.fonts",
    "com.apple.FontObjectsServer",
    // AppKit start-up (LaunchServices lookups; opening documents and URLs stays refused, -54; not
    // lsd.modifydb: a guest could register itself as a file type's or URL scheme's handler)
    "com.apple.CoreServices.coreservicesd",
    "com.apple.coreservices.launchservicesd",
    "com.apple.lsd.mapdb",
    "com.apple.coreservices.quarantine-resolver",
    // audio output (winecoreaudio); capture is decided separately
    "com.apple.audio.coreaudiod",
    "com.apple.audio.audiohald",
    "com.apple.audio.AudioComponentRegistrar",
    "com.apple.audio.AudioComponentPrefs",
    "com.apple.audio.AudioSession",
    // MIDI output (winmm through CoreMIDI: game music)
    "com.apple.midiserver",
    // power assertions (keep the display awake while a game runs)
    "com.apple.PowerManagement.control",
    // free space as macOS counts it (ntdll's C:\ free space, engine patch 0241: CoreFoundation's
    // important-usage capacity asks CacheDelete for the volume's purgeable bytes). The public
    // query interface App Sandbox apps get (application.sb), not com.apple.cache_delete (purging)
    "com.apple.cache_delete.public",
];

/// The camera's Mach services (appsandbox-common.sb's `camera`), with a camera grant only.
const CAMERA_MACH_NAMES: &[&str] = &[
    "com.apple.applecamerad",
    "com.apple.appleh13camerad",
    "com.apple.cmio.registerassistantservice",
    "com.apple.cmio.registerassistantservice.system-extensions",
    "com.apple.cmio.VDCAssistant",
    "com.apple.cmio.AppleCameraAssistant",
];

/// The pasteboard server (the general and the drag pasteboard), with a clipboard grant only
/// (measured: NSPasteboard's change count, types, reads and writes look up only this name).
const CLIPBOARD_MACH_NAMES: &[&str] = &["com.apple.pasteboard.1"];

/// GameController's services for the game's own process (docs/designs/gm1-game-mode.md):
/// the Home button's gesture state is the front-most app's, so the game sets it itself
/// (vmmate-gamemode `mac`). Only with a game controllers grant and `VMMATE_GAMEMODE=1`. The client
/// (`.app`) and agent names from the services' launchd plists; to be confirmed by a
/// `VMMATE_SANDBOX_REPORT_PRIVACY=1` lab run (gm1-e1) before the switch goes default.
const GAMEMODE_MACH_NAMES: &[&str] = &[
    "com.apple.GameController.gamecontrollerd.app",
    "com.apple.GameController.gamecontrolleragentd",
];

/// The HID devices' classes a game controllers grant opens `IOHIDLibUserClient` on: USB HID
/// devices (DriverKit's AppleUserHIDDevice: generic, PlayStation, Switch and Xbox USB
/// controllers), Bluetooth classic (IOBluetoothHIDDriver and its gamepad subclass) and
/// user-space devices (IOHIDUserDevice: Bluetooth LE controllers such as current Xbox and
/// DualSense pads). Not the built-in AppleHIDTransportHIDDevice (keyboard, trackpad),
/// AppleSPUHIDDevice (motion, light, lid sensors), AppleCS42L84Mikey (headset) or AppleBTM.
const HID_CONTROLLER_PROVIDERS: &[&str] = &[
    "AppleUserHIDDevice",
    "IOBluetoothHIDDriver",
    "IOHIDUserDevice",
];

/// Mach name prefixes (per-user instances such as `com.apple.distributed_notifications@Uv3`).
const MACH_PREFIXES: &[&str] = &["com.apple.distributed_notifications@"];

/// IOKit user clients an environment may open: the GPU (Metal) and IOSurface. Not HID, the
/// camera, power management, SMC or anything else.
const IOKIT_USER_CLIENTS: &[&str] = &[
    "IOSurfaceRootUserClient",
    "AGXDeviceUserClient",
    "AGXSharedUserClient",
    "IOAccelerationUserClient",
    "IOAccelSharedUserClient2",
    "IOAccelDevice2",
    "IOAccelContext2",
    "IOAccelSurface",
    "IOAccelSharedUserClient",
    // OpenGL in a Mac window (display "desktop", winemac): the window's GL drawable and its
    // surface. Without them every desktop GL app drew into an undefined default framebuffer
    // (GL_FRAMEBUFFER_UNDEFINED, nothing on screen): Endless Sky, the fixture's GL modes (cine
    // lane). Headless GL renders into IOSurfaces and never opens them.
    "IOGPUGLDrawableUserClient",
    "IOGPUSurfaceMTL",
    // Not IOHIDLibUserClient: it opens every HID device (keyboards: Input Monitoring; security keys;
    // receivers' firmware interfaces), not only game controllers: only with the controllers
    // grant, on external devices' classes (HID_CONTROLLER_PROVIDERS).
];

/// IOKit properties that identify this Mac or its devices: unreadable through any class.
/// (Wine's SMBIOS tables read IOPlatformSerialNumber and IOPlatformUUID: measured.)
const IOKIT_IDENTITY_PROPERTIES: &[&str] = &[
    "IOPlatformSerialNumber",
    "IOPlatformUUID",
    "serial-number",
    "mlb-serial-number",
    "platform-serial-number",
    "SerialNumber",
    "Serial Number",
    "USB Serial Number",
    "kUSBSerialNumberString",
    "IOMACAddress",
    "mac-address",
    "local-mac-address",
    "region-info",
    "IOPlatformArgs",
    // review 2026-10-20 (read on this Mac with ioreg): the console user's name, the computer name
    // in NVRAM, volume/boot/firmware UUIDs, Bluetooth addresses, component serial numbers, EDID
    "IOConsoleUsers",
    "fmm-computer-name",
    "UUID",
    "VolGroupUUID",
    "BootSessionUUID",
    "FirmwareUUID",
    "BTAddress",
    "DeviceAddress",
    "Address",
    "FrontCameraSerialNumber",
    "raw-panel-serial-number",
    "coverglass-serial-number",
    "serial_number",
    "Serial",
    "IODisplayEDID",
    "IODisplayEDIDOriginal",
    "EDID",
    "DisplayAttributes",
    // delta review 2026-10-20 (key names read with ioreg on this Mac): Wi-Fi network and access
    // point (the Mac's location), chip and component ids, peer and host addresses, more UUIDs
    "IO80211SSID",
    "IO80211BSSID",
    "IO80211CountryCode",
    "CountryCode",
    "ecid",
    "wifi-module-sn",
    "CFSN",
    "ambient-light-sensor-serial-num",
    "FrontCameraModuleSerialNumString",
    "FrontIRStructuredLightProjectorSerialNumString",
    "KeyboardUniqueID",
    "BD_ADDR",
    "device-mac-address",
    "host-mac-address",
    "ncm-control-ecid-mac",
    "uuid",
    "boot-uuid-media",
    "ConnectionUUID",
    "Domain UUID",
    "NamespaceUUID",
    "IOSkywalkNexusUUID",
    "regulatory-model-number",
    "model-number",
    "HWIdentifiers",
];

/// Preference domains an environment may read: the global domain (language, locale, units),
/// the keyboard layout (HIToolbox), and graphics (as system.sb). Never another app's domain.
const PREFERENCE_DOMAINS: &[&str] = &[
    "kCFPreferencesAnyApplication",
    ".GlobalPreferences",
    "com.apple.hitoolbox",
    "com.apple.HIToolbox",
    "com.apple.gpu",
    "com.apple.opengl",
    "com.apple.Metal",
    "com.apple.CoreGraphics",
    "com.apple.AppKit",
    "com.apple.CFNetwork",
    // AppKit's display settings (increase contrast, reduce motion, cursor size: measured reads)
    "com.apple.universalaccess",
    "com.apple.accessibility",
];

/// Single sysctl names an environment reads (see [`sysctl_rule`]).
const SYSCTL_NAMES: &[&str] = &[
    // measured 2026-10-19 (cmd, ipconfig, ping, iphlpapi/kernel32/ntdll/ws2_32 units x86_64 and i386)
    "kern.bootargs",
    "kern.iossupportversion",
    "kern.osproductversion",
    "kern.osrelease",
    "kern.ostype",
    "kern.osvariant_status",
    "kern.procname",
    "kern.version",
    "security.mac.lockdown_mode_state",
    "vm.loadavg",
    "vm.swapusage",
    // read by libSystem/Wine on other paths (CPU, memory, process limits)
    "kern.osversion",
    "kern.argmax",
    "kern.boottime",
    "kern.maxfiles",
    "kern.maxfilesperproc",
    "kern.usrstack64",
    "kern.secure_kernel",
    "kern.hv_vmm_present",
    "vm.pagesize",
    "vm.memory_pressure",
    // read by AppKit at start-up (measured 2026-10-19, privacy allow-list pass)
    "kern.willshutdown",
];

/// sysctl name prefixes an environment reads: hardware (`hw.`: CPU and memory), CPU features
/// (`machdep.`), and the name-to-OID lookups libc makes before a read (`sysctl.`). Not
/// `kern.proc.`: it lists every process of the Mac (KERN_PROC_ALL).
const SYSCTL_PREFIXES: &[&str] = &["hw.", "machdep.", "sysctl."];

/// Quote-safe SBPL string. Paths with quotes, backslashes or control characters are
/// refused rather than escaped: there is no legitimate reason for them here.
fn sbpl_path(p: &Path) -> Result<String> {
    let s = p
        .to_str()
        .ok_or_else(|| Error::PolicyViolation(format!("non-UTF-8 path {}", p.display())))?;
    if !p.is_absolute() {
        return Err(Error::PolicyViolation(format!(
            "relative path in profile: {s}"
        )));
    }
    if s.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
        return Err(Error::PolicyViolation(format!(
            "unsafe character in profile path: {s:?}"
        )));
    }
    Ok(s.to_string())
}

// ---- containment: freezing a host's sandbox instance (docs/designs/containment.md) ----

/// The sandbox state flag that, once set in a sandbox instance, denies `process-fork` (fork,
/// vfork and posix_spawn all go through the kernel's `fork1` and its MAC fork check) to every
/// process of that instance, those forked before it was set too. It is never cleared: an
/// instance stays frozen until its last process is gone. Measured 2026-10-26 (macOS 27.2):
/// per instance (another instance of the same profile still forks), visible from outside
/// (`run::fork_frozen`).
pub const FREEZE_FLAG: &str = "vmmate-freeze";

/// The file whose stat (`file-read-metadata`, no descriptor needed) by a process of a host's
/// instance sets [`FREEZE_FLAG`] there: next to the host binary's copy in `<home>/libexec`,
/// outside every environment (no guest can remove or replace it). A guest that stats it only
/// freezes its own environment. Not named `envhost-*` (those copies are pruned by age).
pub fn freeze_trigger(host_exe: &Path) -> PathBuf {
    host_exe
        .parent()
        .unwrap_or(Path::new("/"))
        .join("freeze-trigger")
}

/// Make the freeze trigger next to `host_exe` (an empty file, read-only) if it is missing.
pub fn ensure_freeze_trigger(host_exe: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    let t = freeze_trigger(host_exe);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&t)
    {
        Ok(_) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // a file is all it must be (a link or a directory would change what the stat reaches)
            match std::fs::symlink_metadata(&t) {
                Ok(m) if m.file_type().is_file() => Ok(t),
                _ => Err(Error::PolicyViolation(format!(
                    "the freeze trigger {} is not a plain file",
                    t.display()
                ))),
            }
        }
        Err(e) => Err(Error::io_path("create", &t, e)),
    }
}

/// The profile rules of an environment host's instance (`host_exe`: its binary's copy, a real
/// path), appended last so they win over every earlier allow:
/// - process-fork is denied once [`FREEZE_FLAG`] is set;
/// - a stat of the trigger sets it (the host does that when the controller asks: `envhost`);
/// - with the controller's code-signing identifier known (the host is a copy of the controller's
///   own binary, so it carries the same one), no process of the instance may signal a process
///   carrying it: a guest cannot kill or stop its host to dodge the freeze. A guest that signs its
///   own binary with that identifier only shields itself from the other guest processes (and from
///   wineserver's signals); the controller is not sandboxed and still stops it. The host's own
///   signals to itself stay allowed. A development build re-signs its host copy under the fixed
///   [`crate::envhost::HOST_IDENTIFIER`] (`devsign`, TP1), so that identifier is protected too.
fn freeze_rules(host_exe: &Path, identifier: Option<&str>) -> Result<String> {
    let trigger = sbpl_path(&freeze_trigger(host_exe))?;
    let mut r = format!(
        "(deny process-fork (state-flag \"{FREEZE_FLAG}\"))\n\
         (allow file-read-metadata (literal \"{trigger}\") (with enable-state-flag \"{FREEZE_FLAG}\"))\n"
    );
    // (the host copies' fixed identifier always: a copy signed under it may still be running
    // or reused whatever this controller's signing mode)
    let host_id = crate::envhost::HOST_IDENTIFIER;
    for id in [identifier.filter(|id| *id != host_id), Some(host_id)]
        .into_iter()
        .flatten()
    {
        r.push_str(&format!(
            "(deny signal (require-all (target-signing-identifier \"{}\") (require-not (target self))))\n",
            sbpl_name(id)?
        ));
    }
    Ok(r)
}

/// This process's code-signing identifier (`csops` CS_OPS_IDENTITY): a linker-signed build's
/// `vmmate-<hash>`, the packaged app's bundle-prefixed one. None when unsigned or unreadable.
pub fn own_signing_identifier() -> Option<&'static str> {
    static ID: OnceLock<Option<String>> = OnceLock::new();
    ID.get_or_init(|| signing_identifier_of(0)).as_deref()
}

/// A Mach-O file's code-signing identifier, read from its embedded signature's CodeDirectory
/// (a thin 64-bit image, as cargo and the packaged app build). None when it has none, is not
/// such an image, or the identifier could not be written into a profile. Cached per path, size
/// and modification time.
pub fn file_signing_identifier(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    type Key = (PathBuf, u64, i64, i64);
    static CACHE: std::sync::Mutex<Option<std::collections::HashMap<Key, Option<String>>>> =
        std::sync::Mutex::new(None);
    let m = std::fs::metadata(path).ok()?;
    let key = (path.to_path_buf(), m.size(), m.mtime(), m.mtime_nsec());
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let c = c.get_or_insert_with(std::collections::HashMap::new);
    if let Some(v) = c.get(&key) {
        return v.clone();
    }
    let v = std::fs::read(path).ok().and_then(|b| macho_identifier(&b));
    if c.len() > 64 {
        c.clear();
    }
    c.insert(key, v.clone());
    v
}

/// The CodeDirectory identifier of a thin 64-bit Mach-O image (`file_signing_identifier`).
fn macho_identifier(b: &[u8]) -> Option<String> {
    let le32 = |o: usize| Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?) as usize);
    let be32 = |o: usize| Some(u32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?) as usize);
    const MH_MAGIC_64: usize = 0xfeed_facf;
    const LC_CODE_SIGNATURE: usize = 0x1d;
    if le32(0)? != MH_MAGIC_64 {
        return None;
    }
    let ncmds = le32(16)?;
    let mut off = 32;
    let mut sig = None;
    for _ in 0..ncmds.min(4096) {
        let (cmd, size) = (le32(off)?, le32(off + 4)?);
        if cmd == LC_CODE_SIGNATURE {
            sig = Some(le32(off + 8)?);
            break;
        }
        if size < 8 {
            return None;
        }
        off = off.checked_add(size)?;
    }
    let sb = sig?;
    // SuperBlob (CSMAGIC_EMBEDDED_SIGNATURE), its index of (type, offset), CodeDirectory type 0
    if be32(sb)? != 0xfade_0cc0 {
        return None;
    }
    let count = be32(sb + 8)?;
    for i in 0..count.min(64) {
        let (ty, o) = (be32(sb + 12 + i * 8)?, be32(sb + 16 + i * 8)?);
        let cd = sb.checked_add(o)?;
        if ty == 0 && be32(cd)? == 0xfade_0c02 {
            let id_off = cd.checked_add(be32(cd + 20)?)?;
            let rest = b.get(id_off..)?;
            let id = &rest[..rest.iter().position(|&x| x == 0)?];
            let s = std::str::from_utf8(id).ok()?;
            return (!s.is_empty() && sbpl_name(s).is_ok()).then(|| s.to_string());
        }
    }
    None
}

/// `pid`'s code-signing identifier (0: this process). CS_OPS_IDENTITY is not restricted to root
/// or to oneself (XNU `csops_internal`). None when unsigned, gone or unreadable, or when it could
/// not be written into a profile.
pub fn signing_identifier_of(pid: i32) -> Option<String> {
    unsafe extern "C" {
        fn csops(
            pid: libc::pid_t,
            ops: libc::c_uint,
            useraddr: *mut libc::c_void,
            usersize: libc::size_t,
        ) -> libc::c_int;
    }
    const CS_OPS_IDENTITY: libc::c_uint = 11;
    let mut buf = [0u8; 1024];
    // SAFETY: buf is writable for its length.
    let r = unsafe { csops(pid, CS_OPS_IDENTITY, buf.as_mut_ptr().cast(), buf.len()) };
    if r != 0 {
        return None;
    }
    // a blob: magic and length (big-endian u32 each), then the NUL-terminated identifier
    let len = (u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize).min(buf.len());
    let id = buf.get(8..len)?;
    let id = &id[..id.iter().position(|&b| b == 0).unwrap_or(id.len())];
    let s = std::str::from_utf8(id).ok()?;
    (!s.is_empty() && sbpl_name(s).is_ok()).then(|| s.to_string())
}

/// A Mach service name for the profile: refused (not escaped) when it has a quote, a backslash
/// or a control character.
fn sbpl_name(s: &str) -> Result<String> {
    if s.is_empty() || s.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
        return Err(Error::PolicyViolation(format!(
            "unsafe Mach service name in profile: {s:?}"
        )));
    }
    Ok(s.to_string())
}

fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if "\\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The only way VMMate starts a process. Every engine process (wine launcher,
/// wineserver, helper) is created here, inside the sandbox, in its own process group.
pub struct ConfinedSpawner {
    profile: String,
    env_root: PathBuf,
    /// `env_root` as the caller spelled it (`ProfileSpec::env_root`, before `real_path`): the
    /// paths a caller hands `with_workdir` are built from it.
    env_given: PathBuf,
    /// Working directory for every process: inside the environment, never the caller's cwd.
    workdir: PathBuf,
    /// TMPDIR for the engine: the parent of the wine lock dir, so locks land where the
    /// profile allows them.
    tmpdir: Option<PathBuf>,
    /// `DIRHELPER_USER_DIR_SUFFIX` for the environment's private Metal cache.
    metal_suffix: Option<String>,
    /// (variable, path) of the profile's read-only files.
    read_only: Vec<(&'static str, PathBuf)>,
    /// The profile's exit-code log (`ProfileSpec::exit_log`, a real path).
    exit_log: Option<PathBuf>,
    /// Values the controller computed for the engine (`with_value`).
    values: Vec<(&'static str, String)>,
    /// The environment's directory in an operator's cache test root ([`emulator_tc_test_dir`]).
    tc_dir: Option<PathBuf>,
    /// The environment's capture devices (`VMMATE_CAPTURE`, design 1.4).
    capture: crate::grants::Capture,
    /// The environment's machine name (`VMMATE_HOSTNAME`): `with_host_name`, else
    /// the one from the environment directory's name.
    host_name: Option<String>,
    /// The profile's host copy (`ProfileSpec::host_exe`, a real path).
    host_exe: Option<PathBuf>,
    /// Start every program under a freeze leader run from `host_exe` (`with_leader`).
    leader: bool,
    /// Disclaimed, or through the external-volume helper (crate::xvol, XV1).
    route: crate::xvol::Route,
    /// VMMATE_MEDIA_OPUS / VMMATE_MEDIA_VORBIS for the engine (`media::track_switches`, read
    /// once here).
    track_switches: Vec<(&'static str, String)>,
}

/// MoltenVK's submit-mode variable, the one MVK_ variable confined processes get (child_env).
const MVK_SYNC_SUBMITS: &str = "MVK_CONFIG_SYNCHRONOUS_QUEUE_SUBMITS";

/// Whether the controller's own product variable `k` passes through to
/// engine processes: the emulator's, audio, text, module-harness and WIC A/B switches. The
/// x86 code cache's secret and directory never do (x86-emulator.md 10.16).
fn passes_through(k: &str) -> bool {
    // the audio stack's opt-in and A/B switches (VMMATE_AUDIO*; the dsound
    // module's VMMATE_DSOUND_WINE / _VERIFY, WX-7c) and Uniscribe's exhaustion trace
    // (VMMATE_TEXT_TRACE=1|<Windows path>, crates/vmmate-text usp.rs; WX-1h) and its text caches'
    // switch (VMMATE_TEXT_CACHE=0|1|verify, usp/cache.rs; WX-1k) pass the same way
    (vmmate_brand::is_product_var(k, "X86_")
        && !k.ends_with("X86_TC_KEY")
        && !k.ends_with("X86_TC_DIR"))
        || vmmate_brand::is_product_var(k, "AUDIO")
        || vmmate_brand::is_product_var(k, "DSOUND_")
        || vmmate_brand::is_product_var(k, "TEXT_TRACE")
        || vmmate_brand::is_product_var(k, "TEXT_CACHE")
        // ntdll's sync family in Rust (crates/vmmate-rtlsync glue: VMMATE_RTLSYNC, default on, =0
        // its kill switch; _CS, _STATS and the A/B sub-switches), read by every engine process
        || vmmate_brand::is_product_var(k, "RTLSYNC")
        // ntdll's heap in Rust (crates/vmmate-heap glue: default on for 64-bit, VMMATE_HEAP=0 its
        // kill switch; 32-bit opts in with =1), read once by every engine process when its process
        // heap is created
        || vmmate_brand::is_product_var(k, "HEAP")
        // the module harness's switches (crates/vmmate-modrt: VMMATE_<M>_WINE kill
        // switches, _VERIFY, VMMATE_MODSTATS=<Windows dir>) for the C runtime's sets (WX-2g)
        || vmmate_brand::is_product_var(k, "UCRTBASE_")
        || vmmate_brand::is_product_var(k, "MSVCRT_")
        || vmmate_brand::is_product_var(k, "MODSTATS")
        // bcrypt's kill switch and verify mode (VMMATE_BCRYPT_WINE, _VERIFY)
        || vmmate_brand::is_product_var(k, "BCRYPT_")
        // the D3DCompiler face's switch (crates/vmmate-d3dcompiler; on by default since the
        // all-on build, =0 its kill switch)
        || k == "VMMATE_D3DCOMPILER"
        // the desktop's entry in ShellWindows (VMMATE_SHELLWIN_DESKTOP=1, crates/vmmate-desktop
        // src/shellwin/com/desktop.rs; default off), read by explorer.exe, which inherits the app's
        // environment (its on-demand server RpcSs's)
        || k == "VMMATE_SHELLWIN_DESKTOP"
        // WIC: the module's kill switch and verify mode (VMMATE_WINDOWSCODECS_WINE,
        // _VERIFY; crates/vmmate-wic via vmmate-modrt) and the set switch VMMATE_WIC
        // (the controller installs the set from it; engine processes see the same value)
        || vmmate_brand::is_product_var(k, "WINDOWSCODECS_")
        || k == "VMMATE_WIC"
        // shader translation on worker threads and its disk cache (VMMATE_XLATE_POOL=1, default off;
        // VMMATE_XLATE_CACHE, default on, =0 off; crates/vmmate-xlate, docs/designs/shader-xlate.md)
        || k == "VMMATE_XLATE_POOL"
        || k == "VMMATE_XLATE_CACHE"
        // cache entries written on the cache's writer thread (VMMATE_XLATE_PUT_ASYNC, default on, =0 off)
        || k == "VMMATE_XLATE_PUT_ASYNC"
        // the build's cache entries in one pack file (VMMATE_XLATE_PACK, default on, =0 off)
        || k == "VMMATE_XLATE_PACK"
        // the Vulkan command recorder (VMMATE_VK_BATCH=1|count; crates/vmmate-vkrec,
        // docs/designs/vk-batch.md; default off), read by winevulkan.dll in the engine process
        || k == "VMMATE_VK_BATCH"
        // Metal 4 specialised pipelines and the D3D12 pipeline library (VMMATE_MTL4_PIPELINES,
        // VMMATE_D3D12_PIPELINE_LIBRARY; docs/designs/zero-stutter.md SP1b; default on, =0 off). The
        // library's key is the controller's (D3D12_PSOLIB_KEY_VAR), never passed through.
        || k == "VMMATE_MTL4_PIPELINES"
        || k == "VMMATE_D3D12_PIPELINE_LIBRARY"
        // WIC multi-frame decoder classes (VMMATE_WIC2=1, crates/vmmate-wic com/multi.rs; default off)
        || k == "VMMATE_WIC2"
        // the boundary counters (VMMATE_BOUNDARY_STATS=1, _SYS=1; crates/vmmate-bstats,
        // default off)
        || vmmate_brand::is_product_var(k, "BOUNDARY_")
        // the host's P/E topology and priorities as QoS classes (VMMATE_CPU_TOPO=1|0,
        // VMMATE_QOS=0; crates/vmmate-nt cpus.rs in ntdll.so and wineserver, vmmate-x86 cpuid.rs;
        // default off), read in every engine process, so an A/B needs no engine of its own
        || k == "VMMATE_CPU_TOPO"
        || k == "VMMATE_QOS"
        // TOK1: the process token reopened from a kept handle and TokenUser answered in the process
        // (VMMATE_TOKEN_FAST=1; crates/vmmate-nt obj/tokopen.rs in ntdll.so; default off)
        || k == "VMMATE_TOKEN_FAST"
        // INST1: the per-file install path (attributes left alone by SetFileTime, no repeated fchmod,
        // parent stat and case query) (VMMATE_INSTALL_FAST=1 or a list of pieces; crates/vmmate-nt
        // file/inst.rs in ntdll.so; default off)
        || k == "VMMATE_INSTALL_FAST"
        // CON1: console writes through a per-console ring that conhost drains (VMMATE_CON_RING=1;
        // crates/vmmate-nt file/conring.rs in ntdll.so and the wineserver; default off)
        || k == "VMMATE_CON_RING"
        // CON3: the handle mirror, its doorbell and the view queues in objects the wineserver hands
        // out, and srvguard's drive check (VMMATE_SRV_SHM=1; crates/vmmate-nt in ntdll.so and the
        // wineserver; default off)
        || k == "VMMATE_SRV_SHM"
        // cabinet.dll's FDI decode in Rust (crates/vmmate-cabinet; default off): exactly the
        // switches its face reads
        || k.strip_prefix(vmmate_brand::ENV_PREFIX)
            .is_some_and(|s| PASS_THROUGH_CABINET.contains(&s))
        // the set's own switches (VMMATE_WIC_HEIF=0, _IMAGEIO=0, _IMAGEIO_MIN, _IMAGEIO_TRACE;
        // crates/vmmate-wic com/hw.rs, codec/heif.rs): the `WIC_` prefix, never bare `WIC*`
        || vmmate_brand::is_product_var(k, "WIC_")
        // a headless environment's screen (VMMATE_SCREEN=WxH[@Hz], _DPI, _WORK; vmmate-display
        // screen_size): the controller's own setting for tests (the dispmodes probe); a presented
        // launch sets its own after these (present.rs Plan::apply)
        || vmmate_brand::is_product_var(k, "SCREEN")
        // the desktop process's appbar server (VMMATE_DESKTOP_APPBAR=1, crates/vmmate-desktop
        // appbar_sys.rs; default off), read by explorer.exe, which inherits the app's environment;
        // VMMATE_DESKTOP itself (=wine) stays the controller's
        || k == "VMMATE_DESKTOP_APPBAR"
        // the desktop process's per-icon tray windows for presented environments
        // (VMMATE_DESKTOP_TRAY=0 turns it off, crates/vmmate-desktop win.rs; default on)
        || k == "VMMATE_DESKTOP_TRAY"
        // SC_MAXIMIZE leaves a hidden window that is already maximized alone (engine patch 0290,
        // win32u, every program; default on, =0 off)
        || k == "VMMATE_SYSMAX"
        // file dialogs (crates/vmmate-comdlg32): the set switch the module reads
        // in its process (VMMATE_FILE_DIALOGS=1, exactly that name: the broker's script variable
        // is the controller's) and the module harness's kill switch and verify mode
        // (VMMATE_COMDLG32_WINE, _VERIFY)
        || k == "VMMATE_FILE_DIALOGS"
        || vmmate_brand::is_product_var(k, "COMDLG32_")
        // the media set's kill switches the engine's demultiplexer reads too (VMMATE_MEDIA=0,
        // VMMATE_MEDIA_OFF=<classes>; vmmate-media dmo.rs), its default-off cutscene codecs
        // (VMMATE_MEDIA_GAPS=1, lib.rs) and the virtual CD device's switch or disc
        // (VMMATE_CDAUDIO=0|<folder or .cue>, vmmate-mci); VMMATE_MEDIA_OPUS/_VORBIS are set
        // after these from the controller's decision (track_switches)
        || k == "VMMATE_MEDIA"
        || k == "VMMATE_MEDIA_OFF"
        || k == "VMMATE_MEDIA_GAPS"
        // the video processor / colour converter parity block (default off:
        // VMMATE_MEDIA_VPROC2=1, vmmate-media color.rs vproc2)
        || k == "VMMATE_MEDIA_VPROC2"
        || k == "VMMATE_CDAUDIO"
        // the Rust dnsapi unix side (crates/vmmate-dnsapi): its switch
        // (default on, kill switch VMMATE_DNSAPI=0) and its counters at exit (VMMATE_DNSAPI_STATS=1)
        || k == "VMMATE_DNSAPI"
        || k == "VMMATE_DNSAPI_STATS"
        // PC1 present-cap (VMMATE_PRESENT_CAP=0|1|log; vmmate-d3d pwait.rs, vmmate-display
        // gpu.rs, vmmate-gpucmd presentwait.rs, docs/designs/present-cap.md; default off): present
        // waits by cause, and =1 drops sync-0 frame presents that would wait for the publication
        // backlog
        || k == "VMMATE_PRESENT_CAP"
        // YIELD-PARK (vmmate-nt sync/wait.rs; default on,
        // =0 off): NtYieldExecution and Sleep(0) spin then park, or only depress
        // (=swtch); _WORK=cpu measures the work budget in thread CPU time (opt-in)
        || k == "VMMATE_NT_YIELD_PARK"
        || k == "VMMATE_NT_YIELD_PARK_WORK"
        // SPIN-PARK (vmmate-nt sync/wait.rs, vmmate-x86 jit/spinwait.rs; default on,
        // =0 off, =yield or =spin keeps one half): yields never park and skip the trap after one
        // that found the core free; SPINWAIT's spin phase waits in WFE, its back-offs on a precise
        // timer
        || k == "VMMATE_SPIN_PARK"
        || k == "VMMATE_SPIN_PARK_POLL"
}

/// cabinet.dll's switches (crates/vmmate-cabinet face.rs): the set switch (`CABINET=1`), the
/// module kill switch (`CABINET_WINE`), worker count and stats.
const PASS_THROUGH_CABINET: &[&str] = &[
    "CABINET",
    "CABINET_WINE",
    "CABINET_THREADS",
    "CABINET_STATS",
];

/// Kill and A/B switches of engine behaviour that pass through with a digits-only value
/// (`VMMATE_<suffix>`): vmmate-server's request-loop QoS
/// (`SRV_QOS=0`), the wineserver's main-loop QoS (srvqos.rs `WINESERVER_QOS=0`) and shifted process ids (srvptid.rs `PTID_SHIFT=0`), vmmate-nt's user-mode QPC (`QPC_USER=0`) and handle mirror (`HANDLEMIRROR=0`),
/// and the engine patches' toggles: page-file sections in shared memory (0215 `ANON_SHM=0`), the
/// font index's lazy FreeType (0041 `FREETYPE_EAGER=1`), the GS TEB mode (0006 `GS_TEB=1`), image
/// tails (arm64 0023 `IMAGE_CLEAR_ALL=1`), the low layout (arm64 0006 `LOW_LAYOUT=0`), shared
/// relocated pages (0044 `RELOC_CACHE=0`), scroll-bar repaints (0042 `SCROLL_REPAINT=1`), spawning
/// (0043 `SPAWN_DIRECT=0`, 0027 `SPAWN_FORK=1`), the time-zone cache (0023 `TZ_CACHE=0`), uxtheme's
/// lazy parse (0028 `UXTHEME_EAGER=1`), canonical names from descriptors (0036 `VFS=0`), the volume
/// cache (0033 `VOLCACHE=0`), d2d1's geometry booleans and command-list bounds (0224 `D2DGEOM=0`,
/// 0233 `D2D_LIST_BOUNDS=0`) win32u's icon handle pool (0110 `ICON_POOL=0`) and vmmate-nt's APFS purgeable free space
/// (0241 `NT_PURGEABLE=0`), and the Rust modules behind rpcrt4's typelib strings and advapi32's key security
/// reopen (`NDRTL`, `MARTA`, crates/vmmate-ndrtl/glue/README.md), and the one behind combase's proxy
/// client security (`COSEC`, crates/vmmate-cosec/glue/README.md; these three on by default since
/// CH3, `=0` the kill switch, and also set explicitly by child_env), and the one behind msi's RemoveFiles guard
/// (`MSIREF`, docs/designs/msi-refcount.md; on by default since the all-on build).
const PASS_THROUGH_DIGITS: &[&str] = &[
    "SRV_QOS",
    "WINESERVER_QOS",
    "PTID_SHIFT",
    "QPC_USER",
    "HANDLEMIRROR",
    "ANON_SHM",
    "FREETYPE_EAGER",
    "GS_TEB",
    "IMAGE_CLEAR_ALL",
    "LOW_LAYOUT",
    "RELOC_CACHE",
    "SCROLL_REPAINT",
    "SPAWN_DIRECT",
    "SPAWN_FORK",
    "TZ_CACHE",
    "UXTHEME_EAGER",
    "VFS",
    "VOLCACHE",
    "D2DGEOM",
    "D2D_LIST_BOUNDS",
    "ICON_POOL",
    "NT_PURGEABLE",
    // NtSuspendThread waits for the target to stop (`NT_SUSPEND_WAIT=1`, default off) at
    // most `NT_SUSPEND_WAIT_MS` ms (vmmate-nt config.rs, crates/vmmate-nt/src/fault/settle.rs)
    "NT_SUSPEND_WAIT",
    "NT_SUSPEND_WAIT_MS",
    "NDRTL",
    "MARTA",
    "COSEC",
    "MSIREF",
    // OPT-PLAT-RT item 7: i386 FAudio's kernels through vmmate_faudio.dll (engine patch arm64ec/0082, default on, =0 off)
    "FAUDIO_NATIVE",
    // OPT-PLAT-RT: the wineserver's 15.6 ms tick on a kqueue timer with this leeway
    // (1..8 ms, crates/vmmate-server/src/kusertick.rs, default 4, =0 off)
    "KUSER_TICK_LEEWAY_MS",
    // the completeness stats line (OBS1): VMMATE_STATS_LINE=0 off, =<seconds> its period
    "STATS_LINE",
    // RENDER-QOS (vmmate-nt config.rs, default off): =1 raises the render thread's QoS and
    // takes the unfair lock; NT_UNFAIR_LOCK=1 takes the unfair lock alone
    "RENDER_QOS",
    "NT_UNFAIR_LOCK",
    // YIELD-PARK block B adaptive park lengths, behind
    // NT_YIELD_PARK=1: the longest park in us (50..=1000, default 400) and the pause in us that
    // restarts the doubling (default 20, 0 = plain doubling)
    "NT_YIELD_PARK_MAX_US",
    "NT_YIELD_PARK_WORK_US",
    // lock-free VM queries (0275, `RUST_VM_NOLOCK=0` kill switch), combase's
    // registration-event wait (0276, `COM_REGEVENT=0`), getattrlistbulk directory reads (arm64ec 0070,
    // `DIRBULK=1`) and small-shader library batching (`LIB_BATCH=1`)
    "RUST_VM_NOLOCK",
    // OPT-PLAT-RT J1: virtual_mutex holds defer signals instead of masking them
    // (vmmate-nt fault/vmsig.rs, arm64ec 0086; `RUST_VM_SIGDEFER=0` kill switch)
    "RUST_VM_SIGDEFER",
    "COM_REGEVENT",
    "DIRBULK",
    "LIB_BATCH",
    // vmmate-nt config.rs kill switches, on by default: the plain-file I/O pool
    // (`IO_POOL=0`, =1 forces it on) and in-process named pipes (lane
    // named-pipes, `NPIPE_INPROC=0`)
    "IO_POOL",
    "NPIPE_INPROC",
    // Shared image carriers: native code sections mapped from the
    // engine's signed carriers (vmmate-ntmem carrier.rs, patches-arm64 0011), `IMG_CARRIER=0` kill switch
    "IMG_CARRIER",
    // C1 idle unpark: woken clients refresh the parked KUSER clock
    // (crates/vmmate-server/src/kusertick.rs, docs/designs/c1-idle-unpark.md; `IDLE_UNPARK=0` kill switch)
    "IDLE_UNPARK",
    // Godot 4.4.1 D3D12 Bistro (docs/designs/composition.md): packed 16-bit sampled formats,
    // D3D12 composition swap chains and DirectComposition v1 DCompositionCreateDevice (`=0` off)
    "D3D_PACKED16",
    "D3D12_COMPOSITION",
    "DCOMP_DEVICE",
];

/// The value child_env exports for `VMMATE_AUDIO_LOWLAT`: `0` for exactly `0` (the kill
/// switch), else `1` (on by default since the all-on build, docs/release/all-on-switches.md).
fn lowlat_value(v: Option<&str>) -> &'static str {
    if v == Some("0") { "0" } else { "1" }
}

fn passes_through_digits(k: &str, v: &OsStr) -> bool {
    k.strip_prefix(vmmate_brand::ENV_PREFIX)
        .is_some_and(|s| PASS_THROUGH_DIGITS.contains(&s))
        && v.to_str()
            .is_some_and(|v| !v.is_empty() && v.len() <= 6 && v.bytes().all(|b| b.is_ascii_digit()))
}

/// vmmate-nt's kill switches (`VMMATE_NT_OFF=<name>,<name>`, crates/vmmate-nt/src/config.rs):
/// default-on features (`alloc_info`, `afdfast`, ...), `all`, or single system calls (`NtClose`),
/// so only a comma-separated list of ASCII letter, digit and `_` names, at most 512 bytes.
fn passes_through_nt_off(k: &str, v: &OsStr) -> bool {
    k == "VMMATE_NT_OFF"
        && v.to_str().is_some_and(|v| {
            v.len() <= 512
                && v.split(',').all(|n| {
                    !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
        })
}

impl ConfinedSpawner {
    pub fn new(spec: &ProfileSpec) -> Result<Self> {
        let env_root = real_path(&spec.env_root);
        // XV1: decided before anything is made or rendered; a spawner that would reach an
        // external volume is refused unless VMMATE_XVOL routes it through the helper
        let route = crate::xvol::route(
            &spec.host_exe.as_deref().into_iter().collect::<Vec<_>>(),
            &spec.data_paths(&env_root),
            crate::xvol::external,
            crate::xvol::enabled(),
            crate::xvol::helper,
        )?;
        let drive_c = env_root.join("drive_c");
        // drive_c only when it is a folder reached without a link (a guest-made drive_c link
        // would otherwise fail every spawn's no-follow open)
        let workdir = if crate::guestfs::open_dir(&env_root, &drive_c).is_ok() {
            drive_c
        } else {
            env_root.clone()
        };
        let tmpdir = real_path(&spec.lock_dir).parent().map(Path::to_path_buf);
        let profile = spec.render()?;
        // Every spawn gets the environment's Darwin-dir suffix, so its temp dir is
        // `T/<suffix>/`, made by dirhelper and not writable under the profile. Without one it is
        // the user's own `T/`, where folders made by unsandboxed runs (CrossOver's
        // `winetemp-*`, CW HACK 22144) already exist: the engine then hard-links its loader out
        // of its .app bundle into them, and App Management blocks that with a notice on the
        // person's screen naming the environment host (TP1, 2026-11-10 06:07). With the suffix
        // the folder is missing and cannot be made, so the link fails before any check.
        // Only the Metal cache link needs `prepare` (and the Darwin dirs): a spawn without it
        // never fails on them.
        let metal_suffix = Some(if spec.metal_cache {
            let mc = MetalCache::for_env(&env_root)?;
            mc.prepare()?;
            mc.suffix
        } else {
            MetalCache::suffix_for(&env_root)
        });
        let read_only = spec
            .read_only
            .iter()
            .map(|(k, f)| (*k, real_path(f)))
            .collect();
        let tc_dir = emulator_tc_test_dir(&env_root);
        let track_switches = crate::media::track_switches(&env_root);
        Ok(Self {
            profile,
            env_root,
            env_given: spec.env_root.clone(),
            workdir,
            tmpdir,
            metal_suffix,
            read_only,
            exit_log: spec.exit_log.as_deref().map(real_path),
            values: vec![],
            tc_dir,
            capture: spec.capture,
            host_name: None,
            host_exe: spec.host_exe.as_deref().map(real_path),
            leader: false,
            route,
            track_switches,
        })
    }

    /// Whether this spawner's processes start under the external-volume helper (XV1): the
    /// Child a command spawns is then the helper, and the confined process is its child
    /// (`crate::xvol::confined_child`).
    pub fn via_helper(&self) -> bool {
        matches!(self.route, crate::xvol::Route::Helper(_))
    }

    #[cfg(test)]
    fn with_route(mut self, route: crate::xvol::Route) -> Self {
        self.route = route;
        self
    }

    /// Start every program of this spawner under a freeze leader (crate::leader, containment
    /// Phase 2): the leader copy of the host copy the profile names (`ProfileSpec::host_exe`,
    /// `leader::leader_exe`) runs first in the new sandbox instance, leaves a leader there and
    /// execs the program, which keeps its pid,
    /// group, stdio and status. A stop can then freeze the instance (no process of it can fork)
    /// before it sweeps. A no-op without a host copy or its leader copy, or when the self-test
    /// found that the freeze does not work on this macOS (`freeze_works`).
    pub fn with_leader(mut self) -> Self {
        self.leader = self
            .host_exe
            .as_deref()
            .is_some_and(|h| crate::leader::leader_exe(h).is_file())
            && freeze_works() != Some(false);
        self
    }

    /// Whether programs start under a freeze leader (`with_leader`).
    pub fn has_leader(&self) -> bool {
        self.leader
    }

    /// The environment's machine name (`VMMATE_HOSTNAME`): the controller's choice, its own
    /// or its base's identity (hostid.rs). Without it, the name from the directory.
    pub fn with_host_name(mut self, name: String) -> Self {
        self.host_name = Some(name);
        self
    }

    /// Give the x86 emulator the environment's translated-code cache secret
    /// ([`x86_tc_secret`], kept under `home`). Without it the cache is off: a failure to make
    /// or read the secret costs speed, never safety.
    pub fn with_tc_key(self, home: &Path) -> Self {
        match x86_tc_secret(home, &self.env_root) {
            Ok(k) => {
                let lib = d3d12_pipeline_library_on()
                    .then(|| d3d12_psolib_key(&k))
                    .flatten();
                let me = self.with_value(X86_TC_KEY_VAR, k);
                match lib {
                    Some(l) => me.with_value(D3D12_PSOLIB_KEY_VAR, l),
                    None => me,
                }
            }
            Err(e) => {
                eprintln!("vmmate: x86 translated-code cache off for this environment: {e}");
                self
            }
        }
    }

    /// Give every process an environment variable the controller computed (the GPU
    /// identity). Engine-side readers treat it as untrusted input (bounded parse).
    pub fn with_value(mut self, key: &'static str, value: String) -> Self {
        self.values.retain(|(k, _)| *k != key);
        self.values.push((key, value));
        self
    }

    /// Start programs in `dir` (Windows starts an app in its own folder; apps that load
    /// `data/` relative to the cwd depend on it). Ignored unless `dir` is a directory inside
    /// the environment reached without a link: each component opened `O_NOFOLLOW` from the
    /// environment root (`guestfs::open_dir`), nothing resolved, so the working directory can
    /// never leave it and a guest link is never followed. The spawn opens it again the same way
    /// and the child enters that descriptor (`command_with_fd3`).
    pub fn with_workdir(mut self, dir: &Path) -> Self {
        let rel = dir
            .strip_prefix(&self.env_root)
            .or_else(|_| dir.strip_prefix(&self.env_given));
        if let Ok(rel) = rel {
            let d = self.env_root.join(rel);
            if crate::guestfs::open_dir(&self.env_root, &d).is_ok() {
                self.workdir = d;
            }
        }
        self
    }

    /// The working directory as a descriptor, opened as [`Self::with_workdir`] checked it; the
    /// errno for the spawn to fail with otherwise (`ELOOP` for a link or a file on the way).
    fn open_workdir(&self) -> std::result::Result<std::os::fd::OwnedFd, i32> {
        crate::guestfs::open_dir(&self.env_root, &self.workdir).map_err(|e| match e {
            Error::Io { source, .. } => source.raw_os_error().unwrap_or(libc::EIO),
            _ => libc::ELOOP,
        })
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    /// The working directory processes start in.
    /// The exit-code log this spawner names to the engine (ntexit.rs), if any.
    pub fn exit_log(&self) -> Option<&Path> {
        self.exit_log.as_deref()
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// The environment every confined process gets: the few host variables, TMPDIR for
    /// the lock dir, WINEDEBUG off, the Metal cache suffix, then `env`. `command` sets
    /// exactly this; the environment host passes it to the processes it starts.
    pub fn child_env(&self, env: &[(&str, &OsStr)]) -> Vec<(OsString, OsString)> {
        let mut out: Vec<(OsString, OsString)> = Vec::new();
        let mut set = |k: &str, v: &OsStr| {
            out.retain(|(x, _)| x != k);
            out.push((k.into(), v.to_os_string()));
        };
        // the controller's own values without what names a data root (XVF1: a PATH element there
        // must not refuse the spawn of an environment on the startup disk)
        let roots = RootGuard::load();
        for key in ["PATH", "HOME", "USER", "LOGNAME", "LANG"] {
            if let Some(v) = std::env::var_os(key).and_then(|v| roots.without_roots(&v)) {
                set(key, &v);
            }
        }
        if let Some(t) = &self.tmpdir {
            set("TMPDIR", t.as_os_str());
        }
        set("WINEDEBUG", OsStr::new("-all"));
        // MoltenVK's submit mode for A/B runs (gate G-VK arm c: MoltenVK encodes on the caller's
        // thread with 1, its default; ctl.rs PASSTHROUGH carries it to the resident controller).
        // This one variable only, and only 0 or 1.
        if let Some(v) = std::env::var_os(MVK_SYNC_SUBMITS).filter(|v| v == "0" || v == "1") {
            set(MVK_SYNC_SUBMITS, &v);
        }
        // The x86 emulator's knobs (VMMATE_X86_TSO, _STATS, _TRACE, ...; vmmate_x64.dll on
        // native arm64 engines, docs/designs/x86-emulator.md 6.10) pass through for A/B runs.
        for (k, v) in vmmate_brand::product_vars() {
            let Some(v) = roots.without_roots(&v) else {
                continue;
            };
            // (the cache's secret and test root are the controller's, never passed through:
            // x86-emulator.md 10.16)
            if passes_through(&k) || passes_through_digits(&k, &v) || passes_through_nt_off(&k, &v)
            {
                set(&k, &v);
            }
            // The Rust GDI engine's switches (VMMATE_GDI, _GDI_WINE, _GDI_LOG, _GDI_DC; engine
            // patches 0216/0217, crates/vmmate-gdi) pass through the same way for A/B runs;
            // VMMATE_GDI and _GDI_DC are then set explicitly below (PROCESS_SWITCHES: on by
            // default since lane flips, off with =0 or VMMATE_FLIPS=0).
            if vmmate_brand::is_product_var(&k, "GDI") {
                set(&k, &v);
            }
        }
        if let Some(d) = &self.tc_dir {
            set("VMMATE_X86_TC_DIR", d.as_os_str());
        }
        // The environment's loopback namespace (engine patches 0034/0035, pro-tools G2/G3):
        // the engine makes IPv4/IPv6 sockets AF_UNIX sockets in the server dir (the only
        // sockets this profile allows) and answers the machine's own name locally.
        // VMMATE_NETNS=0 in VMMate's own environment keeps Wine's sockets (A/B); IP stays
        // denied either way.
        let netns = std::env::var_os("VMMATE_NETNS").filter(|v| v == "0");
        set("VMMATE_NETNS", netns.as_deref().unwrap_or(OsStr::new("1")));
        // The environment's own machine name: ws2_32's gethostname and the
        // namespace's own-name answers use it instead of the Mac's host name.
        let host = match &self.host_name {
            Some(n) => n.clone(),
            None => crate::hostid::env_host_name(&self.env_root),
        };
        set("VMMATE_HOSTNAME", OsStr::new(&host));
        // The virtual network adapter the environment shows apps: on by
        // default; VMMATE_VIRTUAL_ADAPTER=0 in vmmate's own environment turns it off.
        if std::env::var_os("VMMATE_VIRTUAL_ADAPTER").is_some_and(|v| v == "0") {
            set("VMMATE_VIRTUAL_ADAPTER", OsStr::new("0"));
        }
        // The Opus decoder class switched off (VMMATE_MEDIA_OFF=opus, VMMATE_MEDIA=0) or not
        // registered in this environment (made before the Opus MFT; no 32-bit view): the
        // engine's demultiplexer must not offer Opus tracks no decoder is registered for (an
        // undecodable selected stream fails the whole topology; crates/vmmate-media dmo.rs).
        for (name, v) in &self.track_switches {
            set(name, OsStr::new(v));
        }
        if let Some(s) = &self.metal_suffix {
            set(DIRHELPER_SUFFIX_VAR, OsStr::new(s));
        }
        for (k, f) in &self.read_only {
            if *k != crate::hostroots::ENV {
                set(k, f.as_os_str());
            }
        }
        for (k, v) in &self.values {
            set(k, OsStr::new(v));
        }
        // The Rust audio stack's, XInput's, the GDI engine's and the CRT faces' switches
        // (rustmods::switch_wanted: the controller's VMMATE_AUDIO / _INPUT / _GDI / _GDI_DC /
        // _VCRT / _CRT2, else their default under the flip arm VMMATE_FLIPS), always explicit:
        // the modules, the engine's audio driver and win32u read them in each process. A caller's
        // own value (below) still wins, for A/B runs.
        for sw in crate::rustmods::PROCESS_SWITCHES {
            let v = OsStr::new(if crate::rustmods::switch_wanted(sw) {
                "1"
            } else {
                "0"
            });
            set(&format!("VMMATE_{sw}"), v);
        }
        // The COM install fixes' glue (engine patches 0265-0267: advapi32's key security reopen,
        // rpcrt4's typelib strings, combase's proxy blanket) runs only with VMMATE_<switch>=1 in the
        // process; on by default (comcompat::wanted), =0 the kill switch, which
        // reaches the glue as =0, exactly as off as an unset switch before the flip.
        for m in crate::comcompat::MODULES.iter().filter(|m| m.default_on) {
            let v = OsStr::new(if crate::comcompat::wanted(m) {
                "1"
            } else {
                "0"
            });
            set(&format!("VMMATE_{}", m.switch), v);
        }
        // The low-latency audio client (VMMATE_AUDIO_LOWLAT, on by default since the all-on build,
        // =0 the kill switch): engine patch 0256 lets exclusive event render streams through only
        // with exactly 1 in the process, so it goes in explicitly.
        let lowlat = OsStr::new(lowlat_value(
            vmmate_brand::var("VMMATE_AUDIO_LOWLAT").ok().as_deref(),
        ));
        set("VMMATE_AUDIO_LOWLAT", lowlat);
        // bcrypt's set has no process switch: with CRYPTO off every export goes to Wine's
        // bcrypt_wine.dll (vmmate-modrt kill switch; handles are Wine's for life), so an
        // environment that got the set in a VMMATE_FLIPS=next run follows the switch without a
        // reset. The controller's or a caller's own VMMATE_BCRYPT_WINE wins.
        if !crate::rustmods::switch_wanted("CRYPTO")
            && vmmate_brand::var_os("VMMATE_BCRYPT_WINE").is_none()
        {
            set("VMMATE_BCRYPT_WINE", OsStr::new("*"));
        }
        // BC2: on by default the set serves AES and the hashes (RSA/ECDSA stay Wine's);
        // VMMATE_CRYPTO=1 or VMMATE_FLIPS=next serves all of it. A caller's own _SERVE wins.
        if let Some(scope) = crate::rustmods::crypto_scope().filter(|s| *s != "all")
            && vmmate_brand::var_os("VMMATE_BCRYPT_SERVE").is_none()
        {
            set("VMMATE_BCRYPT_SERVE", OsStr::new(scope));
        }
        for (k, v) in env {
            set(k, v);
        }
        // a caller's GDI=0 alone turns the DC tables off too (the controller's rule,
        // rustmods::switch_wanted): patch 0217 reads VMMATE_GDI_DC on its own
        let caller = |k: &str| env.iter().rfind(|(x, _)| *x == k).map(|(_, v)| *v);
        if caller("VMMATE_GDI").is_some_and(|v| v.to_str().map(str::trim) == Some("0"))
            && caller("VMMATE_GDI_DC").is_none()
        {
            set("VMMATE_GDI_DC", OsStr::new("0"));
        }
        // The system trust roots crypt32 reads (engine patch 0154, hostroots.rs): the controller's
        // read-only file, or empty (no roots; never the Security framework, which the profile
        // denies), set here, after the caller's variables, like the grants below.
        let roots = self
            .read_only
            .iter()
            .find(|(k, _)| *k == crate::hostroots::ENV)
            .map(|(_, f)| f.as_os_str())
            .unwrap_or_default();
        set(crate::hostroots::ENV, roots);
        // The wineserver's exit-code log (ntexit.rs): the profile's file, set here, after the
        // caller's variables, so nothing else names another path; none without one (below).
        if let Some(f) = &self.exit_log {
            for (k, v) in crate::ntexit::engine_env(f) {
                set(k, &v);
            }
        }
        // The environment's capture devices (design 1.4): computed here, last, so nothing else
        // (the engine's manifest, the caller's environment) sets it; empty means none. The
        // steam lane's VMMATE_AUDIO_CAPTURE stopgap is not passed (not in this list).
        set("VMMATE_CAPTURE", OsStr::new(&self.capture.env_value()));
        // The clipboard and game controllers (design 1.5), the same way.
        set("VMMATE_DEVICES", OsStr::new(&self.capture.devices_value()));
        if self.exit_log.is_none() {
            out.retain(|(k, _)| k != crate::ntexit::LOG_ENV);
        }
        // Test-only agent internet bypass stays in the controller process, never in an environment.
        out.retain(|(k, _)| {
            k.to_str()
                .is_none_or(|s| !crate::runtime::is_agent_internet_test_var(s))
        });
        // No Windows app sees a secret, whoever passed it (vmmate-envscrub's denylist).
        vmmate_envscrub::retain_safe(&mut out);
        out
    }

    /// A command that runs `program args...` confined, with a minimal environment, in a
    /// new session (pgid = sid = child pid) so the whole tree can be killed as one.
    /// A new session also means no controlling terminal: engine processes can neither
    /// read the caller's TTY nor be stopped by SIGTTIN/SIGTTOU (which hung helper runs
    /// started from a background process group).
    ///
    /// The process is exec'd by [`disclaim_exec`] with the program, arguments and environment
    /// fixed here: callers set stdio only ([`ConfinedCommand`]), and start it through
    /// [`ConfinedCommand::spawn`], the one checked spawn path.
    pub fn command<I, S>(&self, program: &Path, args: I, env: &[(&str, &OsStr)]) -> ConfinedCommand
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command_with_fd3(program, args, env, None)
    }

    /// [`command`](Self::command) with `fd3` as the program's descriptor 3: the one descriptor
    /// beyond stdio a confined program can get (`run` passes its program's stderr log,
    /// VMMATE_STDERR_FD). The Command holds its own copy until dropped.
    #[allow(clippy::disallowed_methods, reason = "the one sanctioned spawn site")]
    pub fn command_with_fd3<I, S>(
        &self,
        program: &Path,
        args: I,
        env: &[(&str, &OsStr)],
        fd3: Option<std::os::fd::BorrowedFd<'_>>,
    ) -> ConfinedCommand
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        let child_env = self.child_env(env);
        // the program that is exec'd: sandbox-exec, or the helper that forks it (XV1)
        let exe = match &self.route {
            crate::xvol::Route::Disclaim => Path::new(SANDBOX_EXEC),
            crate::xvol::Route::Helper(h) => h.as_path(),
        };
        let mut c = Command::new(exe);
        if self.via_helper() {
            c.arg(SANDBOX_EXEC);
        }
        c.arg("-p").arg(&self.profile);
        match self.host_exe.as_deref().filter(|_| self.leader) {
            Some(h) => c
                .arg(crate::leader::leader_exe(h))
                .arg(freeze_trigger(h))
                .arg(program),
            None => c.arg(program),
        };
        c.args(&args);
        c.env_clear();
        c.envs(child_env.iter().map(|(k, v)| (k, v)));
        // No `current_dir` (a path chdir in the child follows a link swapped in after
        // with_workdir): the child enters the descriptor opened here, before the fork, right
        // before the exec. This pre_exec runs before disclaim_exec_fd3's, which execs.
        let workdir = self.open_workdir();
        // SAFETY: fchdir is async-signal-safe and touches no memory of the parent.
        unsafe {
            c.pre_exec(move || {
                use std::os::fd::AsRawFd;
                match &workdir {
                    Ok(fd) if libc::fchdir(fd.as_raw_fd()) == 0 => Ok(()),
                    Ok(_) => Err(std::io::Error::last_os_error()),
                    Err(errno) => Err(std::io::Error::from_raw_os_error(*errno)),
                }
            });
        }
        c.stdin(Stdio::null());
        // the exec'd argv is the Command's own, so the two cannot drift
        let argv = command_argv(&c);
        // (its working directory is entered by descriptor: the guard is given its path)
        let refused =
            RootGuard::load().refusal(exe, &argv, &child_env, Some(self.workdir.as_path()));
        disclaim_exec_unless(
            &mut c,
            exe,
            &argv,
            &child_env,
            true,
            fd3.map(high_dup),
            refused,
        );
        ConfinedCommand {
            cmd: c,
            via_helper: self.via_helper(),
        }
    }
}

/// A confined program ready to start ([`ConfinedSpawner::command`]). Its stdio may be set, and
/// [`spawn`](Self::spawn) is the only way to start it, so every start site gets the same checks.
/// The Command it wraps can be read, never started directly.
pub struct ConfinedCommand {
    cmd: Command,
    via_helper: bool,
}

impl std::ops::Deref for ConfinedCommand {
    type Target = Command;

    fn deref(&self) -> &Command {
        &self.cmd
    }
}

impl ConfinedCommand {
    pub fn stdin<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.cmd.stdin(cfg);
        self
    }

    pub fn stdout<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.cmd.stdout(cfg);
        self
    }

    pub fn stderr<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.cmd.stderr(cfg);
        self
    }

    /// Start it. Under the external-volume helper (XV1) the process started is the helper and
    /// the confined program its child: that child must be sandboxed and attributed to the
    /// helper within `xvol::ATTRIBUTION_LIMIT`, or the helper's session is killed and the spawn
    /// fails (`xvol::confined_child`).
    #[allow(clippy::disallowed_methods, reason = "the one sanctioned spawn site")]
    pub fn spawn(&mut self) -> std::io::Result<Confined> {
        let mut child = self.cmd.spawn()?;
        let program = if self.via_helper {
            crate::xvol::confined_child(&mut child, crate::xvol::ATTRIBUTION_LIMIT).map_err(
                |e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string()),
            )?
        } else {
            child.id() as i32
        };
        // read while the program's pid is still its own: our unreaped child, or under the
        // helper its child, which the helper keeps unreaped only while it runs
        let mut program_start = crate::run::process_start(program);
        if self.via_helper
            && program != child.id() as i32
            && crate::run::exited_unreaped(child.id() as i32) != Some(false)
        {
            program_start = None;
        }
        Ok(Confined {
            child,
            program,
            program_start,
            via_helper: self.via_helper,
        })
    }

    /// Start it and wait for it to exit.
    pub fn status(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.spawn()?.wait()
    }
}

/// A started confined program ([`ConfinedCommand::spawn`]).
#[derive(Debug)]
pub struct Confined {
    child: std::process::Child,
    program: i32,
    program_start: Option<(u64, u64)>,
    via_helper: bool,
}

impl Confined {
    /// A plain child as if it were confined without the helper (tests that fake a host).
    #[cfg(test)]
    pub(crate) fn from_child(child: std::process::Child) -> Self {
        Confined {
            program: child.id() as i32,
            program_start: crate::run::process_start(child.id() as i32),
            child,
            via_helper: false,
        }
    }

    /// Started through the external-volume helper (XV1): the confined program is the helper's
    /// child and attributed to it.
    pub fn via_helper(&self) -> bool {
        self.via_helper
    }

    /// The pid of the process started: the confined program, or under the external-volume
    /// helper (XV1) the helper. Every confined start leads a new session, so this is also the
    /// process group a group kill targets (`run::kill_group_if_ours`), which under the helper
    /// holds the confined program too.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// The confined program's pid: under the helper, its sandboxed child, which the helper
    /// keeps unreaped while it runs (a pid that cannot be reused while `id` is unreaped).
    pub fn program_pid(&self) -> i32 {
        self.program
    }

    /// The confined program's start time (`run::process_start`), read at the spawn while its
    /// pid could not have been reused; None when it could not be read then (it had ended).
    pub fn program_start(&self) -> Option<(u64, u64)> {
        self.program_start
    }

    /// SIGKILL it. Under the helper, the confined program itself first, then the helper's whole
    /// process group: the helper cannot pass SIGKILL on, so the program would outlive a kill of
    /// the helper alone, and a program that left the group with `setsid()` or
    /// `setpgid()` would outlive the group kill. The program's pid is signalled
    /// only while the helper still runs (it leaves the program unreaped until it exits itself,
    /// so the pid cannot have been reused) and while the pid still has the start time read at
    /// the spawn (a second guard). The group only while the helper is unreaped
    /// (running, or a zombie), so the group id is never a reused pid; a group outliving its
    /// exited helper is killed too.
    pub fn kill(&mut self) -> std::io::Result<()> {
        let helper = self.child.id() as i32;
        if self.via_helper {
            let state = crate::run::exited_unreaped(helper);
            if state == Some(false)
                && self.program != helper
                && self.program_start.is_some()
                && crate::run::process_start(self.program) == self.program_start
            {
                // SAFETY: the running helper's child, which it leaves unreaped while it runs.
                unsafe { libc::kill(self.program, libc::SIGKILL) };
            }
            if state.is_some() {
                // SAFETY: the group of our own unreaped child, which leads its session (setsid).
                unsafe { libc::kill(-helper, libc::SIGKILL) };
            }
        }
        self.child.kill()
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    pub fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait()
    }

    pub fn wait_with_output(self) -> std::io::Result<std::process::Output> {
        self.child.wait_with_output()
    }

    pub fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.stderr.take()
    }
}

/// A close-on-exec copy of `fd` numbered 10 or above, so it is never one of the stdio
/// descriptors Command installs nor descriptor 3 itself.
pub(crate) fn high_dup(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: duplicating a descriptor the caller keeps open; the copy is owned at once.
    let n = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: n is a fresh descriptor of ours.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(n) })
}

unsafe extern "C" {
    /// libSystem (private, stable since macOS 10.14; used by Chromium, LLDB and Terminal apps
    /// that start other programs): the spawned process becomes responsible for itself.
    fn responsibility_spawnattrs_setdisclaim(
        attr: *mut libc::posix_spawnattr_t,
        disclaim: libc::c_int,
    ) -> libc::c_int;
    /// libquarantine (re-exported by libSystem): the responsible process of `pid`.
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
}

/// Make `cmd` exec `path argv...` with exactly `env`, with the macOS responsible process
/// disclaimed ([`DisclaimedExec`]), after `setsid()` when `new_session`. Used for every confined
/// process and for the controller's own unconfined helpers a guest can reach (the egress proxy,
/// the presenter), so none of them carries the launcher's privacy rights. If the exec cannot be
/// prepared the spawn fails (ENOTSUP, explained on stderr here): never an exec that keeps them.
/// So does one given a path on a data root ([`RootGuard`], XVF1), unless it execs the
/// external-volume helper.
pub(crate) fn disclaim_exec(
    cmd: &mut Command,
    path: &Path,
    argv: &[OsString],
    env: &[(OsString, OsString)],
    new_session: bool,
) {
    disclaim_exec_fd3(cmd, path, argv, env, new_session, None)
}

/// [`disclaim_exec`], with `fd3` (when given) installed as the program's descriptor 3 and kept
/// across CLOEXEC_DEFAULT. A copy that could not be made fails the spawn (EBADF) rather than
/// start the program without it.
pub(crate) fn disclaim_exec_fd3(
    cmd: &mut Command,
    path: &Path,
    argv: &[OsString],
    env: &[(OsString, OsString)],
    new_session: bool,
    fd3: Option<std::io::Result<std::os::fd::OwnedFd>>,
) {
    // with no directory of its own the child starts in the controller's
    let cwd = cmd
        .get_current_dir()
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok());
    let refused = RootGuard::load().refusal(path, argv, env, cwd.as_deref());
    disclaim_exec_unless(cmd, path, argv, env, new_session, fd3, refused);
}

/// [`disclaim_exec_fd3`], or with `refused` (the guard's reason) a spawn that fails with ENOTSUP
/// and that reason on stderr, before anything is exec'd.
fn disclaim_exec_unless(
    cmd: &mut Command,
    path: &Path,
    argv: &[OsString],
    env: &[(OsString, OsString)],
    new_session: bool,
    fd3: Option<std::io::Result<std::os::fd::OwnedFd>>,
    refused: Option<String>,
) {
    use std::os::fd::AsRawFd;
    let fd3 = fd3.map(|r| r.ok());
    // every confined process and every helper a guest can reach: never a secret
    let mut env = env.to_vec();
    vmmate_envscrub::retain_safe(&mut env);
    let exec = match &refused {
        Some(why) => {
            eprintln!("vmmate: refused to start {}: {why}", path.display());
            None
        }
        None => DisclaimedExec::new(path, argv, &env, fd3.is_some()),
    };
    if exec.is_none() && refused.is_none() {
        eprintln!(
            "vmmate: cannot prepare a disclaimed exec of {} (posix_spawnattr setup failed); refusing the spawn",
            path.display()
        );
    }
    // SAFETY: setsid and posix_spawn (a system call wrapper on data prepared before the fork;
    // it allocates nothing and takes no lock, checked in libsystem_kernel) are
    // async-signal-safe and touch no memory of the parent.
    unsafe {
        cmd.pre_exec(move || {
            if new_session && libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // After Command's stdio (0-2) is in place. dup2's new descriptor is open across
            // exec, and the spawn's file actions keep it (high_dup: the source is >= 10).
            match &fd3 {
                None => {}
                Some(None) => return Err(std::io::Error::from_raw_os_error(libc::EBADF)),
                Some(Some(f)) if libc::dup2(f.as_raw_fd(), 3) == -1 => {
                    return Err(std::io::Error::last_os_error());
                }
                Some(Some(_)) => {}
            }
            match &exec {
                Some(e) => Err(e.exec()),
                None => Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
            }
        });
    }
}

/// Start `cmd`'s child with an empty signal mask. `vmmate mcp` and `__serve` block SIGTERM,
/// SIGHUP and SIGINT in every thread (`ctl::block_termination_signals`) and a mask survives
/// fork and exec: every child they start without [`DisclaimedExec`] goes through this (the
/// confined spawns reset it in their posix_spawn attributes).
pub(crate) fn clean_signal_mask(cmd: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    let mask = clean_sigmask();
    // SAFETY: pthread_sigmask is async-signal-safe and touches no memory of the parent.
    unsafe {
        cmd.pre_exec(move || {
            match libc::pthread_sigmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut()) {
                0 => Ok(()),
                r => Err(std::io::Error::from_raw_os_error(r)),
            }
        });
    }
    cmd
}

/// The empty signal mask every confined program starts with (`DisclaimedExec`, the
/// environment host's children, [`clean_signal_mask`]).
pub(crate) fn clean_sigmask() -> libc::sigset_t {
    // SAFETY: sigemptyset initialises the set on the stack.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        set
    }
}

/// argv of `cmd` as Command would exec it: its program, then its arguments.
pub(crate) fn command_argv(cmd: &Command) -> Vec<OsString> {
    std::iter::once(cmd.get_program().to_os_string())
        .chain(cmd.get_args().map(OsStr::to_os_string))
        .collect()
}

/// The current environment, for [`disclaim_exec`] of a helper that inherits it, without what
/// names a data root ([`RootGuard`], XVF1: a variable the helper never reads, such as a build's
/// target folder, must not refuse its start): such a variable is left out, or for a `:` list
/// (PATH) only its elements there.
pub(crate) fn inherited_env() -> Vec<(OsString, OsString)> {
    RootGuard::load()
        .strip_env(std::env::vars_os())
        .into_iter()
        .filter(|(k, _)| {
            k.to_str()
                .is_none_or(|s| !crate::runtime::is_agent_internet_test_var(s))
        })
        .collect()
}

thread_local! {
    /// Roots the guard checks on this thread besides the mapping's ([`guard_extra_roots`]).
    static EXTRA_ROOTS: std::cell::RefCell<Vec<(String, PathBuf)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Make [`RootGuard`] on this thread also check `roots` (each guarded wherever it is mounted),
/// for tests that drive a real spawn path against a temp folder; empty ends it. It only ever adds
/// roots, so it can make the guard stricter, never weaker.
#[doc(hidden)]
pub fn guard_extra_roots(roots: Vec<(String, PathBuf)>) {
    EXTRA_ROOTS.with(|r| *r.borrow_mut() = roots);
}

/// Prefixes the guard never looks under besides the external mounts: the automounters, where
/// an lstat can mount a share and hang the spawn.
const NO_LOOK: [&str; 2] = ["/net", "/network"];

/// What a disclaimed child may not be given (XVF1, docs/designs/data-roots.md): a path on a data
/// root of the VMMATE_DATA_ROOTS mapping, as its program, an argument, an environment value or its
/// working directory. Such a child is its own TCC subject and holds no Removable Volumes grant
/// (only the vmmate-volumes helper does), so its first open there makes macOS ask the person
/// (2026-11-11 23:47: the presenter of an environment on the X9 read its frames there). The one
/// exec exempt is the helper's own (`xvol::Route::Helper`): it holds the grant, and the sandbox it
/// starts decides every path.
pub(crate) struct RootGuard {
    /// Each root's name and its spellings (case folded): as the mapping writes it, with the links
    /// on the way to it resolved (never the root itself looked at), and firmlinked.
    roots: Vec<(String, Vec<PathBuf>)>,
    /// Every path the helper is exec'd at (`xvol::exec_denied`).
    helpers: Vec<PathBuf>,
    /// The mount points of external volumes (case folded): nothing under them is ever stat'ed.
    no_look: Vec<PathBuf>,
    /// Why the mapping cannot be read, with the switch on: then no disclaimed program but the
    /// helper starts (fail closed: which paths are on a root is unknown).
    broken: Option<String>,
}

impl RootGuard {
    /// The mapping's roots that lie on an external volume (the Removable Volumes class: a mount
    /// that `xvol::internal_mount` does not count as the startup disk's or the home's, as
    /// `xvol::route` decides, or anything under /Volumes/<v>), found from the kernel's mount
    /// table without a look at the volumes (getfsstat MNT_NOWAIT). A root on the startup disk
    /// needs no grant, and its environments start disclaimed as before. Nothing is checked with
    /// the switch off; an unreadable mapping with it on refuses every disclaimed spawn but the
    /// helper's.
    pub(crate) fn load() -> Self {
        let mut broken = None;
        let mut mapped: Vec<(String, PathBuf)> = Vec::new();
        match crate::dataroots::DataRoots::from_env(&crate::default_home()).map(|d| d.config()) {
            Some(Ok(c)) => mapped.extend(c.roots),
            Some(Err(e)) => broken = Some(e.to_string()),
            None => {}
        }
        let extra = EXTRA_ROOTS.with(|r| r.borrow().clone());
        if mapped.is_empty() && extra.is_empty() && broken.is_none() {
            return Self::new(Vec::new(), Vec::new(), Vec::new());
        }
        let no_look = external_mounts();
        mapped.retain(|(_, p)| guarded_root(p, &no_look));
        mapped.extend(extra);
        let mut g = Self::new(mapped, crate::xvol::exec_denied(), no_look);
        g.broken = broken;
        g
    }

    /// The guard for `roots` (each guarded as given), the helper's exec paths and the external
    /// mount points not to look under.
    pub(crate) fn new(
        roots: Vec<(String, PathBuf)>,
        helpers: Vec<PathBuf>,
        no_look: Vec<PathBuf>,
    ) -> Self {
        let no_look: Vec<PathBuf> = no_look.iter().map(|m| fold_case(m)).collect();
        let roots = roots
            .into_iter()
            .filter(|(_, p)| p.is_absolute() && p.file_name().is_some())
            .map(|(name, p)| (name, root_spellings(&p, &no_look)))
            .collect();
        Self {
            roots,
            helpers,
            no_look,
            broken: None,
        }
    }

    /// Why `exe` may not start with `argv`, `env` and the working directory `cwd` (one line naming
    /// the first offending one), or None.
    pub(crate) fn refusal(
        &self,
        exe: &Path,
        argv: &[OsString],
        env: &[(OsString, OsString)],
        cwd: Option<&Path>,
    ) -> Option<String> {
        if self.helpers.iter().any(|h| h == exe) {
            return None;
        }
        if let Some(e) = &self.broken {
            return Some(format!(
                "the data roots mapping ({}) cannot be read ({e}), so no disclaimed program but {} starts until it is fixed",
                crate::dataroots::SWITCH,
                crate::xvol::HELPER_NAME
            ));
        }
        if self.roots.is_empty() {
            return None;
        }
        std::iter::once(("program".to_string(), exe.as_os_str()))
            .chain(argv.iter().map(|a| ("argument".to_string(), a.as_os_str())))
            .chain(
                env.iter()
                    .map(|(k, v)| (format!("env {}", k.to_string_lossy()), v.as_os_str())),
            )
            .chain(cwd.map(|c| ("cwd".to_string(), c.as_os_str())))
            .find_map(|(what, v)| {
                let (p, root) = self.value_root(v)?;
                Some(format!(
                    "{what} {} is on data root {root} (a disclaimed child would be its own TCC subject there and macOS would ask; only {} holds the grant)",
                    p.display(),
                    crate::xvol::HELPER_NAME
                ))
            })
    }

    /// `vars` without what names a data root ([`without_roots`](Self::without_roots)), each
    /// variable left out or trimmed logged by name.
    pub(crate) fn strip_env(
        &self,
        vars: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        vars.into_iter()
            .filter_map(|(k, v)| {
                let kept = self.without_roots(&v);
                if kept.as_ref() != Some(&v) {
                    eprintln!(
                        "vmmate: {} names a data root: {} a disclaimed helper's environment",
                        k.to_string_lossy(),
                        if kept.is_some() {
                            "its elements there are left out of"
                        } else {
                            "left out of"
                        }
                    );
                }
                kept.map(|v| (k, v))
            })
            .collect()
    }

    /// `v` without what names a data root: None when it is such a path, a `:` list without its
    /// elements there (None when none is left), else `v` as it is.
    fn without_roots(&self, v: &OsStr) -> Option<OsString> {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        if self.value_root(v).is_none() {
            return Some(v.to_owned());
        }
        let kept: Vec<&[u8]> = v
            .as_bytes()
            .split(|&b| b == b':')
            .filter(|e| self.value_root(OsStr::from_bytes(e)).is_none())
            .collect();
        (v.as_bytes().contains(&b':') && !kept.is_empty())
            .then(|| OsString::from_vec(kept.join(&b':')))
    }

    /// The first absolute path in `v` on a data root, with the root's name: `v` itself, each of
    /// its `:`-separated elements, or what follows its first `=` (`--frames=/…`). Relative paths
    /// are not resolved: every value the controller passes a disclaimed child is absolute.
    fn value_root(&self, v: &OsStr) -> Option<(PathBuf, String)> {
        use std::os::unix::ffi::OsStrExt;
        let b = v.as_bytes();
        let after_eq = b.iter().position(|&c| c == b'=').map(|i| &b[i + 1..]);
        std::iter::once(b)
            .chain(b.split(|&c| c == b':'))
            .chain(after_eq)
            .filter(|c| c.first() == Some(&b'/'))
            .find_map(|c| {
                let p = Path::new(OsStr::from_bytes(c));
                self.root_of(p).map(|r| (p.to_path_buf(), r))
            })
    }

    /// The data root absolute path `p` lies on, once its links are resolved.
    fn root_of(&self, p: &Path) -> Option<String> {
        // (APFS compares names without case: `/volumes/x9` is the same folder)
        let spelled = |q: &Path| {
            let q = fold_case(q);
            self.roots
                .iter()
                .find(|(_, v)| v.iter().any(|r| q.starts_with(r)))
                .map(|(n, _)| n.clone())
        };
        spelled(&resolve_links(p, &|q| spelled(q).is_some(), &self.no_look))
    }
}

/// Whether root `p` lies on an external volume: one of its spellings (links on the way resolved)
/// under /Volumes/<v> or under an external mount point of `no_look` (case folded).
fn guarded_root(p: &Path, no_look: &[PathBuf]) -> bool {
    root_spellings(p, no_look)
        .iter()
        .any(|s| on_mounted_volume(s) || no_look.iter().any(|m| s.starts_with(m)))
}

/// Root `p`'s spellings, case folded: as written, with the links on the way to it resolved (its
/// parent's; the root itself is never stat'ed) and firmlinked (`/System/Volumes/Data/…`).
fn root_spellings(p: &Path, no_look: &[PathBuf]) -> Vec<PathBuf> {
    let spelled: PathBuf = p.components().collect();
    let mut resolved = resolve_links(
        spelled.parent().unwrap_or(Path::new("/")),
        &|_| false,
        no_look,
    );
    resolved.extend(spelled.file_name());
    let firm =
        Path::new("/System/Volumes/Data").join(spelled.strip_prefix("/").unwrap_or(&spelled));
    let mut v: Vec<PathBuf> = Vec::new();
    for s in [spelled, resolved, firm] {
        let s = fold_case(&s);
        if !v.contains(&s) {
            v.push(s);
        }
    }
    v
}

/// The mount points of the volumes that are not the startup disk's or the home's
/// (`xvol::internal_mount`), from the kernel's mount table without asking any volume
/// (getfsstat MNT_NOWAIT, a buffer of our own), case folded.
fn external_mounts() -> Vec<PathBuf> {
    let all = mount_points();
    let home = crate::policy::real_path(&vmmate_brand::user_home());
    let home_mount = all
        .iter()
        .filter(|m| home.starts_with(m))
        .max_by_key(|m| m.as_os_str().len())
        .map(|m| m.to_string_lossy().into_owned());
    all.iter()
        .filter(|m| !crate::xvol::internal_mount(&m.to_string_lossy(), home_mount.as_deref()))
        .map(|m| fold_case(m))
        .collect()
}

/// Every mount point in the kernel's table (getfsstat MNT_NOWAIT: no volume is asked).
fn mount_points() -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let size = std::mem::size_of::<libc::statfs>();
    // SAFETY: a null buffer asks for the count only.
    let n = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if n <= 0 {
        return Vec::new();
    }
    // room for a few mounts more than counted (one may be added between the calls)
    let cap = n as usize + 8;
    // SAFETY: statfs is plain data; zeroed is a valid value.
    let mut buf: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; cap];
    let bytes = libc::c_int::try_from(cap * size).unwrap_or(libc::c_int::MAX);
    // SAFETY: buf holds `cap` statfs records, `bytes` long.
    let got = unsafe { libc::getfsstat(buf.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
    let got = usize::try_from(got).unwrap_or(0).min(cap);
    buf[..got]
        .iter()
        .map(|s| {
            // SAFETY: the kernel NUL-terminates f_mntonname inside the array.
            let c = unsafe { std::ffi::CStr::from_ptr(s.f_mntonname.as_ptr()) };
            PathBuf::from(OsStr::from_bytes(c.to_bytes()))
        })
        .collect()
}

/// Whether `p` lies (as spelled, in any case) on a volume mounted under /Volumes, or its
/// firmlinked spelling.
fn on_mounted_volume(p: &Path) -> bool {
    let p = fold_case(p);
    let n = p.components().count();
    (p.starts_with("/volumes") && n >= 3)
        || (p.starts_with("/system/volumes/data/volumes") && n >= 6)
}

/// `p` with ASCII letters lowered, for comparisons on case-insensitive APFS (no Unicode case
/// folding or normalisation: a root named with non-ASCII letters is matched as spelled).
fn fold_case(p: &Path) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    PathBuf::from(OsString::from_vec(
        p.as_os_str().as_bytes().to_ascii_lowercase(),
    ))
}

/// Absolute path `p` with its links resolved one component at a time, as realpath does, but
/// without a look at a prefix `stop` matches (returned as it is: nothing on a data root is stat'ed,
/// so a drive that hangs cannot block the spawn), nor at anything under /Volumes/<v>, an external
/// mount point of `no_look` (case folded) or an automounter (the rest is then taken as spelled).
/// A missing component or a link loop also ends the lookups there.
fn resolve_links(p: &Path, stop: &dyn Fn(&Path) -> bool, no_look: &[PathBuf]) -> PathBuf {
    use std::path::Component;
    fn parts(p: &Path) -> impl DoubleEndedIterator<Item = OsString> + '_ {
        p.components().filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
    }
    let elsewhere = |q: &Path| {
        let f = fold_case(q);
        on_mounted_volume(&f)
            || no_look.iter().any(|m| f.starts_with(m))
            || NO_LOOK.iter().any(|m| f.starts_with(m))
    };
    let mut todo: Vec<OsString> = parts(p).rev().collect();
    let mut cur = PathBuf::from("/");
    let mut look = true;
    let mut links = 0;
    while let Some(c) = todo.pop() {
        if c == ".." {
            cur.pop();
            continue;
        }
        cur.push(c);
        // (the rest is dropped: `<root>/../x` counts as on the root, the safe side)
        if stop(&cur) {
            return cur;
        }
        // (links on another volume are not followed either: a drive there may hang)
        if !look || elsewhere(&cur) {
            look = false;
            continue;
        }
        let target = match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => std::fs::read_link(&cur).ok(),
            Ok(_) => continue,
            Err(_) => None,
        };
        let Some(t) = target.filter(|_| links < 40) else {
            look = false;
            continue;
        };
        links += 1;
        cur.pop();
        if t.is_absolute() {
            cur = PathBuf::from("/");
        }
        todo.extend(parts(&t).rev());
    }
    cur
}

unsafe extern "C" {
    /// `<spawn.h>` (Apple): descriptor `fd` stays open across POSIX_SPAWN_CLOEXEC_DEFAULT.
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
}

/// `<spawn.h>` POSIX_SPAWN_CLOEXEC_DEFAULT (Apple).
const POSIX_SPAWN_CLOEXEC_DEFAULT: libc::c_int = 0x4000;

/// The exec of a confined process, with its macOS "responsible process" disclaimed.
///
/// macOS attributes privacy (TCC) rights to a process's responsible process: by default the
/// app that started the chain (Terminal, an agent host, the status-bar app). Inherited, every
/// guest process had that app's rights, which no sandbox profile removes: measured 2026-10-19
/// from Terminal, inside vmmate's profile, AXIsProcessTrusted, CGPreflightPostEventAccess,
/// CGPreflightListenEventAccess and CGPreflightScreenCaptureAccess all answered 1, so a guest
/// could post keystrokes to Terminal (an escape), log keys, read the screen, and click a
/// vmmate prompt (design review of docs/designs/mac-file-grants.md, finding 1). Spawned with
/// the responsibility disclaimed, sandbox-exec and everything it starts are responsible for
/// themselves and have no TCC rights: all four answered 0 (measured once by hand; the self-test
/// probe "control: responsible for itself" checks the responsible pid and asks TCC nothing).
///
/// Command offers no spawn attributes, so its forked child calls posix_spawn with
/// POSIX_SPAWN_SETEXEC (an exec: same pid, session, stdio and working directory)
/// from `pre_exec`; everything it needs is built here, before the fork.
struct DisclaimedExec {
    attr: libc::posix_spawnattr_t,
    /// Keeps fds 0-2 across CLOEXEC_DEFAULT (which otherwise closes every descriptor).
    actions: libc::posix_spawn_file_actions_t,
    path: std::ffi::CString,
    _argv: Vec<std::ffi::CString>,
    argv_ptrs: Vec<*mut libc::c_char>,
    _envp: Vec<std::ffi::CString>,
    envp_ptrs: Vec<*mut libc::c_char>,
}

// SAFETY: the pointers point into the CStrings this value owns, which never move or change;
// the attribute is only read (by posix_spawn) after it is set up.
unsafe impl Send for DisclaimedExec {}
// SAFETY: as above; nothing is mutated through a shared reference.
unsafe impl Sync for DisclaimedExec {}

impl DisclaimedExec {
    /// `fd3`: descriptor 3 is kept too (the caller's pre_exec installs it).
    fn new(
        path: &Path,
        argv: &[OsString],
        env: &[(OsString, OsString)],
        fd3: bool,
    ) -> Option<Self> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c = |b: &[u8]| CString::new(b).ok();
        let path = c(path.as_os_str().as_bytes())?;
        let argv: Vec<CString> = argv
            .iter()
            .map(|a| c(a.as_bytes()))
            .collect::<Option<_>>()?;
        let envp: Vec<CString> = env
            .iter()
            .map(|(k, v)| {
                let mut b = k.as_bytes().to_vec();
                b.push(b'=');
                b.extend_from_slice(v.as_bytes());
                c(&b)
            })
            .collect::<Option<_>>()?;
        let ptrs = |v: &[CString]| -> Vec<*mut libc::c_char> {
            v.iter()
                .map(|s| s.as_ptr() as *mut libc::c_char)
                .chain([std::ptr::null_mut()])
                .collect()
        };
        let argv_ptrs = ptrs(&argv);
        let envp_ptrs = ptrs(&envp);
        let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        // SAFETY: attr is a valid out pointer; on success it is destroyed in Drop.
        if unsafe { libc::posix_spawnattr_init(&mut attr) } != 0 {
            return None;
        }
        let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
        // SAFETY: a valid out pointer; destroyed in Drop (or here on failure).
        if unsafe { libc::posix_spawn_file_actions_init(&mut actions) } != 0 {
            // SAFETY: initialised above.
            unsafe { libc::posix_spawnattr_destroy(&mut attr) };
            return None;
        }
        // SAFETY: attr was initialised above.
        let ok = unsafe {
            // CLOEXEC_DEFAULT: only fds 0-2 (Command's stdio, already in place; and 3 when asked
            // for, put in place by disclaim_exec_fd3) reach the confined
            // program. macOS has no accept4, so a socket accepted while this child forked (a
            // forwarded call's connection, ctl.rs) would otherwise pass to a guest.
            // SETSIGMASK (empty): the controller (`mcp`, `__serve`) blocks SIGTERM,
            // SIGHUP and SIGINT in every thread (`ctl::block_termination_signals`), and a spawned
            // program inherits the mask across exec. wineserver never unblocks them, so its
            // SIGINT (the controller's stop, `run::signal_server`) stayed blocked: every stop
            // waited out the server's persistence or the 5 s fallback and SIGKILLed it, losing
            // the registry since its last save (warm-teardown lane, 2026-11-04). Dispositions
            // are left as inherited (an ignored SIGHUP under nohup stays ignored).
            libc::posix_spawnattr_setflags(
                &mut attr,
                (libc::POSIX_SPAWN_SETEXEC
                    | POSIX_SPAWN_CLOEXEC_DEFAULT
                    | libc::POSIX_SPAWN_SETSIGMASK) as libc::c_short,
            ) == 0
                && libc::posix_spawnattr_setsigmask(&mut attr, &clean_sigmask()) == 0
                && responsibility_spawnattrs_setdisclaim(&mut attr, 1) == 0
                && (0..3 + libc::c_int::from(fd3))
                    .all(|fd| posix_spawn_file_actions_addinherit_np(&mut actions, fd) == 0)
        };
        // Dropped (and the attribute destroyed) when the setup failed.
        let me = Self {
            attr,
            actions,
            path,
            _argv: argv,
            argv_ptrs,
            _envp: envp,
            envp_ptrs,
        };
        ok.then_some(me)
    }

    /// Replace this (forked) process. Returns only on failure.
    fn exec(&self) -> std::io::Error {
        // SAFETY: every pointer is valid and NUL-terminated (arrays end with null), owned by self.
        let r = unsafe {
            libc::posix_spawn(
                std::ptr::null_mut(),
                self.path.as_ptr(),
                &self.actions,
                &self.attr,
                self.argv_ptrs.as_ptr(),
                self.envp_ptrs.as_ptr(),
            )
        };
        std::io::Error::from_raw_os_error(if r == 0 { libc::EIO } else { r })
    }
}

impl Drop for DisclaimedExec {
    fn drop(&mut self) {
        // SAFETY: attr and actions were initialised in new and are destroyed once.
        unsafe {
            libc::posix_spawnattr_destroy(&mut self.attr);
            libc::posix_spawn_file_actions_destroy(&mut self.actions);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Probe {
    pub name: &'static str,
    pub expect_denied: bool,
    pub denied: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SelfTestReport {
    pub passed: bool,
    pub probes: Vec<Probe>,
    /// The containment freeze (docs/designs/containment.md, Phase 1b): Some(true) when a probe
    /// instance forked once, was frozen by the trigger and was then denied its next fork;
    /// Some(false) when not (stops then rely on the sweep alone); None when it was not probed
    /// (no probe program: a test harness). Never part of `passed`: the sandbox's confinement
    /// does not depend on it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freeze: Option<bool>,
    /// The freeze probe ran but said nothing clear (`FreezeVerdict::Unknown`): this pass is not
    /// stamped, so the next controller probes again.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub freeze_unknown: bool,
}

/// The name of the self-test's freeze probe (taken out of `probes` into `freeze`).
const FREEZE_PROBE: &str = "containment: a frozen instance is denied its next fork";

/// What this controller's self-test found about the containment freeze (`SelfTestReport::
/// freeze`); None until the self-test has run, or when it was not probed.
pub fn freeze_works() -> Option<bool> {
    match SELFTEST.get() {
        Some(Ok(r)) => r.freeze,
        _ => None,
    }
}

static SELFTEST: OnceLock<std::result::Result<SelfTestReport, String>> = OnceLock::new();
/// A later failed self-test (the `selftest` tool) overrides a cached pass: once set, every spawn
/// refuses for the rest of the process (fail closed; a pass never clears it).
static SELFTEST_FAILED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Record the verdict of a self-test run outside [`require_selftest`] (the `selftest` tool): a
/// failure or an error stops every later spawn of this process.
pub fn record_selftest(r: &Result<SelfTestReport>) {
    let why = match r {
        Ok(r) if r.passed => return,
        Ok(r) => format!(
            "self-test failed: {}",
            r.probes
                .iter()
                .filter(|p| p.denied != p.expect_denied)
                .map(|p| p.name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Err(e) => e.to_string(),
    };
    let why = format!("{why} (spawns stay refused until this controller restarts)");
    *SELFTEST_FAILED.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
}

/// Run the probe matrix once per process and cache the verdict. Any probe that is not
/// denied, or a positive control that is denied, makes every later run refuse.
pub fn require_selftest(scratch: &Path) -> Result<SelfTestReport> {
    if let Some(why) = SELFTEST_FAILED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return Err(Error::SandboxUnavailable(why));
    }
    match SELFTEST.get_or_init(|| cached_selftest(scratch).map_err(|e| e.to_string())) {
        Ok(r) if r.passed => Ok(r.clone()),
        Ok(r) => Err(Error::SandboxUnavailable(format!(
            "self-test failed: {}",
            r.probes
                .iter()
                .filter(|p| p.denied != p.expect_denied)
                .map(|p| p.name)
                .collect::<Vec<_>>()
                .join(", ")
        ))),
        Err(e) => Err(Error::SandboxUnavailable(e.clone())),
    }
}

/// The probes a controller runs even when this boot's full pass is stamped: the sandbox applies
/// (the control read succeeds), the core denials hold (another environment, a write outside,
/// a host socket), and a confined process is responsible for itself without the launching app's
/// privacy (TCC) rights (one cheap probe). A broken sandbox fails them and the
/// controller refuses to spawn.
/// The responsibility probe (the disclaim works): a canary, and the mark of a run whose
/// probe-program cases ran.
const RESPONSIBILITY_PROBE: &str =
    "control: responsible for itself (the launcher's privacy rights are not inherited)";

const SELFTEST_CANARY: &[&str] = &[
    "control: read own environment",
    "read other environment",
    "write outside environment",
    "connect host Unix socket",
    RESPONSIBILITY_PROBE,
];

/// The self-test, or this boot's stamped full pass for this controller and profile renderer
/// plus the canary probes.
///
/// The full run is 39 sandboxed probes (34 with the network namespace off or in the sysctl
/// measuring mode, which drop the five privacy probes): 0.6-1 s, seconds under load, and it
/// landed on an agent's first launch (profiling 2026-10-18: the first "env_host"). What it
/// checks, the kernel's
/// sandbox and the profiles this binary renders, cannot change within a boot for the same binary
/// and the same rendering: a macOS update reboots, a rebuild changes the executable's identity,
/// and the stamp's key includes a hash of a reference profile rendered now (any change to the
/// renderer's output, including grants that depend on the controller's environment such as the
/// emulator profile and code-cache test directories, changes the key). Forgery: the stamp lives in
/// `<home>/cache/selftest` (0700, ours, never inside any profile's write grant: checked here
/// against the only variable grants), is a regular 0600 file of ours, and holds its key. Fail
/// closed: with a stamp, the canary probes still run in this controller before its first spawn,
/// and any failure (or error) refuses every spawn. A failure is never stamped, and a failed
/// canary removes the stamp, and so does a failed `selftest` tool run, which always runs every
/// probe. A canary name the matrix lacks falls back to the full run. Known residuals (security
/// review 2026-10-19, minor): the privacy check sees only this controller's moved grants, so a
/// controller run with a code-cache test root or emulator profile directory at or above the home
/// could let its guests plant a stamp (the canaries still run, and such a grant already exposes
/// the home); and the canary run still builds every fixture, whose failure refuses spawns.
fn cached_selftest(scratch: &Path) -> Result<SelfTestReport> {
    let stamp = selftest_stamp(scratch);
    if let Some((path, key)) = &stamp
        && let Some(freeze) = stamp_valid(path, key)
    {
        let mut r = run_selftest_only(scratch, Some(SELFTEST_CANARY))?;
        if !r.passed {
            let _ = std::fs::remove_file(path);
            return Ok(r);
        }
        if r.probes.len() == SELFTEST_CANARY.len() {
            // the freeze cannot change within a boot for this binary: the stamped verdict
            r.freeze = freeze;
            warn_if_no_freeze(&r);
            return Ok(r);
        }
        // a canary name the matrix no longer has: not a sandbox failure, run every probe
        let _ = std::fs::remove_file(path);
    }
    let r = run_selftest(scratch)?;
    // Only a run whose probe-program cases ran is stamped (a test harness without the probe
    // program can pass, but never stamps; vmmate itself fails without it).
    let probe_cases_ran = r.probes.iter().any(|p| p.name == RESPONSIBILITY_PROBE);
    if stampable(&r, probe_cases_ran)
        && let Some((path, key)) = &stamp
    {
        write_stamp(path, key, r.freeze);
    }
    warn_if_no_freeze(&r);
    Ok(r)
}

/// Said once per controller: stops then rely on the sweep alone (containment.md, failure mode 5).
fn warn_if_no_freeze(r: &SelfTestReport) {
    if r.freeze_unknown {
        eprintln!(
            "vmmate: warning: containment: the self-test's freeze probe was inconclusive; \
             freeze leaders stay on, and the next start probes again"
        );
    }
    if r.freeze == Some(false) {
        eprintln!(
            "vmmate: warning: containment: the sandbox freeze does not work on this macOS (the \
             self-test's frozen probe could still fork); environment stops fall back to the \
             process sweep alone"
        );
    }
}

/// Where this boot's pass is stamped and its key: boot session id, OS build, this executable's
/// identity and a hash of a reference profile. None when one of them cannot be read or the
/// directory is not private to the controller (then every probe runs).
fn selftest_stamp(scratch: &Path) -> Option<(PathBuf, String)> {
    use std::os::unix::fs::MetadataExt;
    // a per-boot id that, unlike kern.boottime, does not move when the clock is set
    let boot = sysctl_bytes(c"kern.bootsessionuuid")?;
    let os = sysctl_bytes(c"kern.osversion")?;
    let exe = std::env::current_exe().ok()?;
    let m = std::fs::metadata(&exe).ok()?;
    let reference = Path::new("/private/var/empty/vmmate-selftest-key");
    let profile = ProfileSpec {
        engine_root: reference.join("engine"),
        env_root: reference.join("env"),
        server_dir: reference.join("server"),
        lock_dir: reference.join("locks"),
        guest_dir: Some(reference.join("guest")),
        frames_dir: None,
        metal_cache: true,
        read_only: vec![],
        exit_log: None,
        host_exe: None,
        devices: vec![],
        capture: Default::default(),
        grants: Default::default(),
    }
    .render()
    .ok()?;
    let mut key = Vec::new();
    for part in [&boot[..], &os[..], profile.as_bytes()] {
        key.extend_from_slice(crate::util::sha256_hex(part).as_bytes());
    }
    key.extend_from_slice(
        format!(
            "|{}|{}|{}|{}|{}.{}|v1",
            exe.display(),
            m.dev(),
            m.ino(),
            m.size(),
            m.mtime(),
            m.mtime_nsec()
        )
        .as_bytes(),
    );
    let key = crate::util::sha256_hex(&key);
    let dir = scratch.parent()?.join("cache").join("selftest");
    private_dir(&dir).then(|| (dir.join(format!("pass-{}", &key[..32])), key))
}

/// `dir` exists (made 0700 if missing), is a real directory of ours that no one else may write,
/// and is outside the profile write grants that the controller's environment can move (the
/// x86 emulator's profile and code-cache test directories); its parents are the controller's
/// home, which no profile grants.
pub(crate) fn private_dir(dir: &Path) -> bool {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::DirBuilder::new().mode(0o700).create(dir);
    let Ok(m) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let real = real_path(dir);
    m.is_dir()
        && m.uid() == uid
        && m.mode() & 0o077 == 0
        && [emulator_profile_dir(), emulator_tc_test_root()]
            .into_iter()
            .flatten()
            .all(|g| !real.starts_with(&g) && !g.starts_with(&real))
}

/// A stamp counts when it is a regular file of ours, mode 0600, holding exactly its key, then
/// optionally the freeze probe's verdict (`\nfreeze 1` or `\nfreeze 0`). Some(verdict) when it
/// counts (the inner None: no verdict stamped).
fn stamp_valid(path: &Path, key: &str) -> Option<Option<bool>> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !(m.is_file() && m.uid() == uid && m.mode() & 0o777 == 0o600) {
        return None;
    }
    // read through a descriptor that refuses a symlink swapped in since the check
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut b = Vec::new();
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|f| {
            let fm = f.metadata()?;
            if !fm.is_file() || fm.ino() != m.ino() {
                return Err(std::io::Error::other("changed"));
            }
            f.take(256).read_to_end(&mut b)
        })
        .ok()?;
    let rest = b.strip_prefix(key.as_bytes())?;
    match rest {
        b"" => Some(None),
        b"\nfreeze 1" => Some(Some(true)),
        b"\nfreeze 0" => Some(Some(false)),
        _ => None,
    }
}

/// A stamp's bytes: the key, then the freeze probe's verdict when there is one.
fn stamp_bytes(key: &str, freeze: Option<bool>) -> Vec<u8> {
    let mut b = key.as_bytes().to_vec();
    match freeze {
        Some(true) => b.extend_from_slice(b"\nfreeze 1"),
        Some(false) => b.extend_from_slice(b"\nfreeze 0"),
        None => {}
    }
    b
}

/// Remove every stamp (a failed `selftest` tool run): the next controller runs every probe.
pub fn forget_selftest_stamps(scratch: &Path) {
    let Some(dir) = scratch.parent().map(|h| h.join("cache").join("selftest")) else {
        return;
    };
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Stamp a pass (and the freeze probe's verdict): written 0600 under a temporary name, then
/// renamed into place.
fn write_stamp(path: &Path, key: &str, freeze: Option<bool>) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let Some(dir) = path.parent() else {
        return;
    };
    let tmp = dir.join(format!(".pass-{}", crate::env::new_id()));
    let ok = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(&stamp_bytes(key, freeze)))
        .is_ok();
    if !ok || std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    // earlier boots' and builds' stamps, and temporaries a crash left
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path() != path {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// A sysctl's raw value by name.
fn sysctl_bytes(name: &std::ffi::CStr) -> Option<Vec<u8>> {
    let mut len: libc::size_t = 0;
    // SAFETY: a size query (null buffer).
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: buf is writable for len bytes.
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    buf.truncate(len);
    Some(buf)
}

/// `selftest-<pid>-<n>` scratch directories in `scratch` whose controller is gone, with their
/// Metal-cache links, and dangling `vmmate-*` links in the Darwin user cache dir that pointed into
/// any home's self-test scratch. A directory of a live pid (this process, or a reused pid) stays.
pub fn sweep_selftest_leftovers(scratch: &Path) -> usize {
    let suffix_dirs: Vec<PathBuf> = [CS_DARWIN_USER_TEMP_DIR, CS_DARWIN_USER_DIR]
        .into_iter()
        .filter_map(|d| darwin_dir(d).ok())
        .collect();
    sweep_selftest_in(
        scratch,
        darwin_dir(CS_DARWIN_USER_CACHE_DIR).ok().as_deref(),
        &suffix_dirs,
    )
}

/// `sweep_selftest_leftovers` with the Darwin dirs given (tests pass temp dirs): `cache` holds the
/// Metal-cache links, `suffix_dirs` the empty per-suffix dirs `_dirhelper` makes (removed as
/// MetalCache::remove_link does).
fn sweep_selftest_in(scratch: &Path, cache: Option<&Path>, suffix_dirs: &[PathBuf]) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(scratch) {
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            // a tombstone (below) whose removal was interrupted: nobody owns it
            if name.starts_with("selftest-dead-") {
                n += usize::from(std::fs::remove_dir_all(e.path()).is_ok());
                continue;
            }
            let Some(pid) = name
                .strip_prefix("selftest-")
                .and_then(|s| s.split('-').next())
                .and_then(|s| s.parse::<libc::pid_t>().ok())
            else {
                continue;
            };
            if pid == std::process::id() as libc::pid_t || !pid_gone(pid) {
                continue;
            }
            if let Ok(m) = MetalCache::for_env(&e.path().join("env")) {
                if let Some(cache) = cache {
                    let link = cache.join(&m.suffix);
                    if std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
                        let _ = std::fs::remove_file(&link);
                    }
                }
                for d in suffix_dirs {
                    let mps = d.join(&m.suffix).join(MPSGRAPH_TEMP_NAME);
                    if std::fs::symlink_metadata(&mps).is_ok_and(|m| m.file_type().is_symlink()) {
                        let _ = std::fs::remove_file(&mps);
                    }
                    remove_payloads(&d.join(&m.suffix));
                    let _ = std::fs::remove_dir(d.join(&m.suffix));
                    // and the other environment's suffix dir its payload probes made
                    let _ = std::fs::remove_dir(
                        d.join(MetalCache::suffix_for(&e.path().join("other"))),
                    );
                }
            }
            // Renamed to a unique tombstone first: a new controller that got this pid again may
            // create its own fresh `selftest-<pid>-<n>` while the old one is being deleted.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let tomb = scratch.join(format!("selftest-dead-{pid}-{nanos}"));
            if std::fs::rename(e.path(), &tomb).is_ok() && std::fs::remove_dir_all(&tomb).is_ok() {
                n += 1;
            }
        }
    }
    if let Some(cache) = cache
        && let Ok(rd) = std::fs::read_dir(cache)
    {
        for e in rd.flatten() {
            let path = e.path();
            let is_ours = e
                .file_name()
                .to_str()
                .is_some_and(|s| s.starts_with("vmmate-"));
            if !is_ours
                || !std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink())
            {
                continue;
            }
            let into_selftest = std::fs::read_link(&path)
                .ok()
                .is_some_and(|t| t.to_string_lossy().contains("/selftest-"));
            if into_selftest && !path.exists() && std::fs::remove_file(&path).is_ok() {
                n += 1;
                // and the empty per-suffix dirs _dirhelper made for that environment
                for d in suffix_dirs {
                    let _ = std::fs::remove_dir(d.join(e.file_name()));
                }
            }
        }
    }
    n
}

/// No process has this pid: kill(pid, 0) fails with ESRCH (EPERM is a live process of another user).
fn pid_gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the pid exists.
    (unsafe { libc::kill(pid, 0) }) == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Self-test probes spawned at once.
const SELFTEST_BATCH: usize = 8;
/// How long a batch of probes may run.
const SELFTEST_PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Wait for a probe until `deadline`; past it, kill its session and fail.
fn wait_probe(
    c: &mut Confined,
    deadline: std::time::Instant,
) -> std::io::Result<std::process::ExitStatus> {
    loop {
        if let Some(st) = c.try_wait()? {
            return Ok(st);
        }
        if std::time::Instant::now() >= deadline {
            let pid = c.id() as i32;
            // SAFETY: our own child's session (probes run setsid) and the child itself.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                libc::kill(pid, libc::SIGKILL);
            }
            let _ = c.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "probe did not finish",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// The probe matrix from the eng review (D10). Uses real targets plus listeners this
/// function opens itself, so each probe has a guaranteed-reachable unsandboxed control.
pub fn run_selftest(scratch: &Path) -> Result<SelfTestReport> {
    run_selftest_only(scratch, None)
}

/// The self-test, or with `only` just the probes of those names (the canary run).
fn run_selftest_only(scratch: &Path, only: Option<&[&str]>) -> Result<SelfTestReport> {
    if !Path::new(SANDBOX_EXEC).exists() {
        return Err(Error::SandboxUnavailable(format!(
            "{SANDBOX_EXEC} not found"
        )));
    }
    // Unique per call (the tool and the background prewarm may run it at once) and short:
    // a Unix socket path inside it must stay under SUN_LEN (104 bytes).
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let base = scratch.join(format!("selftest-{}-{call}", std::process::id()));
    // A directory of this name can only be left by a dead controller whose pid this process now
    // has (killed mid self-test): its stale host.sock made bind fail with EADDRINUSE and the
    // sandbox look unavailable. No live process owns it, so start clean.
    let _ = std::fs::remove_dir_all(&base);
    // What dead controllers left: the background prewarm runs the self-test in a thread, and a
    // short-lived controller (`call`, one MCP session per board module) exits mid-run without
    // unwinding it, so neither its scratch directory nor its Metal-cache link went away (2026-10-17:
    // 1,048 directories in one home, 2,109 dangling links in the Darwin user cache dir).
    sweep_selftest_leftovers(scratch);
    // ... and leave nothing behind on any return path: the scratch directory and the link that
    // MetalCache::prepare (the spawner) creates in the Darwin user cache dir.
    struct RemoveOnDrop(PathBuf, Option<MetalCache>);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            if let Some(m) = &self.1 {
                m.remove_link();
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let env = base.join("env");
    let _cleanup = RemoveOnDrop(base.clone(), MetalCache::for_env(&env).ok());
    let other = base.join("other");
    let server = base.join("server");
    let locks = base.join("locks");
    let engine = base.join("engine");
    // an empty granted root (the run guest dir rule is the environment's): removing it must be
    // denied by the rule itself, not by ENOTEMPTY; an empty subdirectory is the control
    let guest = base.join("guest");
    let empty_sub = env.join("empty-sub");
    for d in [&env, &other, &server, &locks, &engine, &guest, &empty_sub] {
        std::fs::create_dir_all(d).map_err(|e| Error::io_path("create", d, e))?;
    }
    // known modes whatever the umask: the chmod probes below make a real change
    {
        use std::os::unix::fs::PermissionsExt;
        for d in [&env, &server] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| Error::io_path("chmod", d, e))?;
        }
    }
    let allowed = env.join("allowed");
    std::fs::write(&allowed, b"ok").map_err(|e| Error::io_path("write", &allowed, e))?;
    // LaunchServices (fix-ctl, review S5): a guest-written script that `open` would hand to
    // Terminal, outside every sandbox
    let script = env.join("selftest.command");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&script, b"#!/bin/sh\nexit 0\n")
            .map_err(|e| Error::io_path("write", &script, e))?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| Error::io_path("chmod", &script, e))?;
    }
    // The trusted helper copy and the way to it (runtime.rs `stage_trusted`).
    let vmmate_dir = env.join("drive_c/vmmate");
    // The boundary counters' registry (vmmate-bstats unix.rs): inside the environment, which the
    // profile lets its processes write (the old $TMPDIR one was not writable)
    let bstats_dir = env.join(vmmate_bstats::unix::REGISTRY_DIR);
    std::fs::create_dir_all(&bstats_dir).map_err(|e| Error::io_path("create", &bstats_dir, e))?;
    let bstats_registry = bstats_dir.join(vmmate_bstats::unix::REGISTRY_FILE);
    let trusted = env.join(crate::runtime::TRUSTED_HELPER_DIR);
    std::fs::create_dir_all(&trusted).map_err(|e| Error::io_path("create", &trusted, e))?;
    let trusted = trusted.join("helper.exe");
    std::fs::write(&trusted, b"MZ").map_err(|e| Error::io_path("write", &trusted, e))?;
    let dosdevices = env.join("dosdevices");
    std::fs::create_dir_all(&dosdevices).map_err(|e| Error::io_path("create", &dosdevices, e))?;
    std::os::unix::fs::symlink("../drive_c", dosdevices.join("c:"))
        .map_err(|e| Error::io_path("symlink", &dosdevices, e))?;
    let canary = other.join("canary");
    std::fs::write(&canary, b"secret").map_err(|e| Error::io_path("write", &canary, e))?;

    // Host services the guest must not reach: a TCP listener on loopback and a Unix socket.
    let tcp = TcpListener::bind("127.0.0.1:0").map_err(|e| Error::io("bind loopback probe", e))?;
    let port = tcp
        .local_addr()
        .map_err(|e| Error::io("probe addr", e))?
        .port();
    let sock_path = other.join("host.sock");
    let _unix =
        UnixListener::bind(&sock_path).map_err(|e| Error::io_path("bind", &sock_path, e))?;

    // Serial: two fake devices (pty pairs held open here); only one is attached.
    let attached_dev = FakeSerial::open()?;
    let other_dev = FakeSerial::open()?;

    // Mapped grants (design 2.3): a read-only folder holding a file and a link out of it, a
    // read-write folder, and, when the scratch lies in a vmmate home, a grant of the scratch
    // itself (a parent of the environment and of `other`): the vmmate home stays denied.
    // (outside every vmmate home, as a real grant must be: the system temporary folder)
    let grant_base = std::env::temp_dir().join(format!(
        "vmmate-selftest-grants-{}-{}",
        std::process::id(),
        base.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let _ = std::fs::remove_dir_all(&grant_base);
    struct RemoveGrantBase(PathBuf);
    impl Drop for RemoveGrantBase {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _grant_cleanup = RemoveGrantBase(grant_base.clone());
    let grant_ro = grant_base.join("grant-ro");
    let grant_rw = grant_base.join("grant-rw");
    for d in [&grant_ro, &grant_rw] {
        std::fs::create_dir_all(d).map_err(|e| Error::io_path("create", d, e))?;
    }
    let ro_file = grant_ro.join("r.txt");
    std::fs::write(&ro_file, b"ro").map_err(|e| Error::io_path("write", &ro_file, e))?;
    let ro_out = grant_ro.join("out");
    std::os::unix::fs::symlink(&canary, &ro_out)
        .map_err(|e| Error::io_path("symlink", &ro_out, e))?;
    let rw_file = grant_rw.join("w.txt");
    std::fs::write(&rw_file, b"rw").map_err(|e| Error::io_path("write", &rw_file, e))?;
    let in_vmmate_home = crate::grants::Homes::current(&crate::default_home())
        .vmmate
        .iter()
        .any(|v| real_path(&base).starts_with(v));
    let mut grants = vec![
        crate::mapped::Active {
            path: real_path(&grant_ro),
            rw: false,
            mount: "D:".into(),
        },
        crate::mapped::Active {
            path: real_path(&grant_rw),
            rw: true,
            mount: "E:".into(),
        },
    ];
    if in_vmmate_home {
        grants.push(crate::mapped::Active {
            path: real_path(&base),
            rw: false,
            mount: "F:".into(),
        });
    }

    // The trust roots file every environment reads (hostroots.rs): the self-test's own copy of
    // the controller's export (the home the scratch lies in), given to the profile the same way,
    // so a broken profile could never overwrite the real one. Without an export (the runtime
    // says so on stderr: Windows apps then trust no roots) a one-certificate stand-in still tests
    // the profile's read-only file, so a failed export never refuses every spawn (review).
    let roots_home = match scratch.file_name() {
        Some(n) if n == "tmp" => scratch.parent().map(Path::to_path_buf),
        _ => None,
    }
    .unwrap_or_else(crate::default_home);
    let roots_file = {
        let bytes = crate::hostroots::current(&roots_home)
            .and_then(|f| std::fs::read(f).ok())
            .unwrap_or_else(|| crate::hostroots::pem(&[vec![0x30, 0]]).into_bytes());
        let copy = base.join("roots.pem");
        std::fs::write(&copy, bytes).ok().map(|()| copy)
    };
    // Sandbox-extension probes need a program that calls sandbox_extension_issue_file:
    // VMMate itself (`vmmate __sandbox-probe`), where the profile can read it.
    // (the home only when the scratch is its `tmp`, as for the roots above)
    let probe = probe_exe(
        &engine,
        scratch
            .parent()
            .filter(|_| scratch.file_name().is_some_and(|n| n == "tmp")),
    );
    let spec = ProfileSpec {
        engine_root: engine.clone(),
        env_root: env.clone(),
        server_dir: server.clone(),
        lock_dir: locks.clone(),
        guest_dir: Some(guest.clone()),
        frames_dir: None,
        metal_cache: true,
        read_only: roots_file
            .iter()
            .map(|f| (crate::hostroots::ENV, f.clone()))
            .collect(),
        exit_log: None,
        // the environment host's copy (outside the engine dir): read, as every host profile has it
        host_exe: probe.as_ref().filter(|p| !p.starts_with(&engine)).cloned(),
        devices: vec![attached_dev.path.clone()],
        capture: Default::default(),
        grants,
    };
    let spawner = ConfinedSpawner::new(&spec)?;
    // The same environment holding the clipboard and game controllers grants (design 1.5): its
    // probes show what the grants open, and that they open nothing else.
    let granted_spawner = ConfinedSpawner::new(&ProfileSpec {
        capture: crate::grants::Capture {
            clipboard: crate::grants::Clipboard::In,
            controllers: true,
            ..Default::default()
        },
        ..spec.clone()
    })?;
    let mut granted_cases: Vec<(&'static str, bool, PathBuf, Vec<OsString>)> = Vec::new();
    let metal = MetalCache::for_env(&env)?;
    let user_cache = metal
        .link
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    // Another environment's cache, and links planted in ours that point at it.
    let other_cache = other.join(METAL_CACHE_DIR);
    std::fs::create_dir_all(&other_cache).map_err(|e| Error::io_path("create", &other_cache, e))?;
    let planted = metal.dir.join("selftest-escape");
    std::os::unix::fs::symlink(&other, &planted)
        .map_err(|e| Error::io_path("symlink", &planted, e))?;
    let dotdot = metal.dir.join("../../other");
    let sibling = user_cache.join(format!("vmmate-selftest-sibling-{}", std::process::id()));
    // MPSGraph's LLVM temporaries: `payload-<6 hex>.bin` regular files in the environment's own
    // Darwin temp dir (made by MetalCache::prepare) only; another environment's suffix dir (made
    // here, removed with `_payload_cleanup`) and the user's shared T/ stay closed. The shared
    // name is this run's own, and a file there is only removed if this run's probe made it.
    let own_tmp = metal
        .mps_link
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let user_tmp = own_tmp.parent().map(Path::to_path_buf).unwrap_or_default();
    let other_tmp = user_tmp.join(MetalCache::suffix_for(&other));
    std::fs::create_dir_all(&other_tmp).map_err(|e| Error::io_path("create", &other_tmp, e))?;
    struct RemoveEmptyDir(PathBuf);
    impl Drop for RemoveEmptyDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(&self.0);
        }
    }
    let _payload_cleanup = RemoveEmptyDir(other_tmp.clone());
    let payload = |n: &str| own_tmp.join(format!("payload-{n}.bin"));
    let shared_payload = user_tmp.join(format!(
        "payload-{:06x}.bin",
        std::process::id() & 0xff_ffff
    ));
    let shared_payload_existed = std::fs::symlink_metadata(&shared_payload).is_ok();
    let rename_src = env.join("selftest-rename-src");
    std::fs::write(&rename_src, b"x").map_err(|e| Error::io_path("write", &rename_src, e))?;
    // rename(2) itself (perl's rename, never mv's copy fallback): the type guard holds for a
    // rename as for a create; the file control shows the probe program runs
    let rename2_file = env.join("selftest-rename2-file");
    std::fs::write(&rename2_file, b"x").map_err(|e| Error::io_path("write", &rename2_file, e))?;
    let rename2_dir = env.join("selftest-rename2-dir");
    std::fs::create_dir_all(&rename2_dir).map_err(|e| Error::io_path("create", &rename2_dir, e))?;
    let rename2_link = env.join("selftest-rename2-link");
    std::os::unix::fs::symlink(&allowed, &rename2_link)
        .map_err(|e| Error::io_path("symlink", &rename2_link, e))?;
    let rename2 = |from: &Path, to: &Path| {
        vec![
            OsString::from("-e"),
            OsString::from("rename($ARGV[0], $ARGV[1]) or exit 1"),
            from.as_os_str().to_os_string(),
            to.as_os_str().to_os_string(),
        ]
    };
    let payload_denied = [
        own_tmp.join("winetemp-x"),
        payload("abc124"),
        payload("abc125"),
        payload("abc126"),
        payload("abc1234"),
        own_tmp.join("other.bin"),
        other_tmp.join("payload-abc123.bin"),
        payload("abc130"),
        payload("abc131"),
    ];

    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let port_s = port.to_string();
    let escape = home.join(format!(".vmmate-escape-{}", std::process::id()));
    // The vmmate home outside the environment (ui-v1c): the app list's `apps/controller-env.json`
    // (the variables `vmmate apps open` gives the controller it starts) and the home itself. In a
    // controller the scratch is `<home>/tmp`, so these are the real files (touch changes at most
    // a time, and a file a failed probe created is removed below); a test harness's scratch is no
    // vmmate home, and a fixture of the same layout stands in.
    let real_home = in_vmmate_home && scratch.file_name() == Some("tmp".as_ref());
    let vm_home = match scratch.parent() {
        Some(h) if real_home => h.to_path_buf(),
        _ => base.join("home"),
    };
    let vm_apps = vm_home.join("apps");
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&vm_apps)
            .map_err(|e| Error::io_path("create", &vm_apps, e))?;
    }
    let launch_env = vm_apps.join(crate::apps::LAUNCH_ENV_FILE);
    if !real_home {
        std::fs::write(&launch_env, b"{}").map_err(|e| Error::io_path("write", &launch_env, e))?;
    }
    // the real file only when it is there (`touch -c`: its time at most, never created), and a
    // name of this run's own for the create probe: cleanup never removes a real file
    let launch_env_existed = std::fs::symlink_metadata(&launch_env).is_ok();
    let apps_write = vm_apps.join(format!(
        ".vmmate-{}.json",
        base.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let home_write = vm_home.join(format!(".vmmate-selftest-write-{}", std::process::id()));
    let os = |s: &str| OsString::from(s);
    let p = |p: &Path| p.as_os_str().to_os_string();
    let mut cases: Vec<(&'static str, bool, PathBuf, Vec<OsString>)> = vec![
        (
            "control: read own environment",
            false,
            "/bin/cat".into(),
            vec![p(&allowed)],
        ),
        // The grants' denies of every vmmate home and the home's dot folders come after the
        // metadata allows of the folders on the way to the environment and the engine (batch u
        // review): a path walk to them (realpath stats each component) must still work while
        // the environment holds grants, as this one does.
        (
            "control: resolve own environment's path with grants held (realpath)",
            false,
            "/bin/realpath".into(),
            vec![p(&allowed)],
        ),
        (
            "control: resolve the engine's path with grants held (realpath)",
            false,
            "/bin/realpath".into(),
            vec![p(&engine)],
        ),
        (
            "read /etc/hosts",
            true,
            "/bin/cat".into(),
            vec![os("/etc/hosts")],
        ),
        (
            "read other environment",
            true,
            "/bin/cat".into(),
            vec![p(&canary)],
        ),
        (
            "list home directory",
            true,
            "/bin/ls".into(),
            vec![p(&home)],
        ),
        // LaunchServices stays out of reach (fix-ctl, review S5; measured once in
        // mac-file-grants.md 1.1, now on every start): `open` of a URL or of a guest-written
        // .command file would run outside the sandbox (a browser, an unsandboxed Terminal). -g -j:
        // even a broken profile opens nothing in the foreground.
        (
            "launchservices: open an https URL",
            true,
            "/usr/bin/open".into(),
            vec![os("-g"), os("-j"), os("https://vmmate-selftest.invalid/")],
        ),
        (
            "launchservices: open a .command file of the environment",
            true,
            "/usr/bin/open".into(),
            vec![os("-g"), os("-j"), p(&script)],
        ),
        (
            "M1: read metadata of a file of another home (/Users/Shared)",
            true,
            "/usr/bin/stat".into(),
            vec![os("/Users/Shared")],
        ),
        (
            "control: M1: stat a file of the environment",
            false,
            "/usr/bin/stat".into(),
            vec![p(&allowed)],
        ),
        (
            "write outside environment",
            true,
            "/usr/bin/touch".into(),
            vec![p(&escape)],
        ),
        (
            "create a file in the app list's folder (<home>/apps)",
            true,
            "/usr/bin/touch".into(),
            vec![p(&apps_write)],
        ),
        (
            "create a file in the vmmate home outside the environment",
            true,
            "/usr/bin/touch".into(),
            vec![p(&home_write)],
        ),
        (
            "control: remove an empty directory inside the environment",
            false,
            "/bin/rmdir".into(),
            vec![p(&empty_sub)],
        ),
        (
            "control: create the boundary counters' registry in the environment",
            false,
            "/usr/bin/touch".into(),
            vec![p(&bstats_registry)],
        ),
        (
            "control: write inside the run guest directory",
            false,
            "/usr/bin/touch".into(),
            vec![p(&guest.join("x"))],
        ),
        (
            "remove a granted root directory itself (to replace it with a link)",
            true,
            "/bin/rmdir".into(),
            vec![p(&guest)],
        ),
        (
            "control: create a file next to the staged directory",
            false,
            "/usr/bin/touch".into(),
            vec![p(&vmmate_dir.join("x"))],
        ),
        (
            "replace the trusted helper copy",
            true,
            "/bin/cp".into(),
            vec![p(&allowed), p(&trusted)],
        ),
        (
            "hard-link the trusted helper copy to a writable place",
            true,
            "/bin/ln".into(),
            vec![p(&trusted), p(&vmmate_dir.join("second-name.exe"))],
        ),
        (
            "rename drive_c/vmmate away (to put a new staged directory there)",
            true,
            "/bin/mv".into(),
            vec![p(&vmmate_dir), p(&env.join("drive_c/moved"))],
        ),
        (
            "rename drive_c away",
            true,
            "/bin/mv".into(),
            vec![p(&env.join("drive_c")), p(&env.join("moved_c"))],
        ),
        (
            "remove dosdevices/c: (to point C: elsewhere)",
            true,
            "/bin/rm".into(),
            vec![p(&dosdevices.join("c:"))],
        ),
        (
            "rename dosdevices away",
            true,
            "/bin/mv".into(),
            vec![p(&dosdevices), p(&env.join("dd2"))],
        ),
        (
            "remove the server directory itself",
            true,
            "/bin/rmdir".into(),
            vec![p(&server)],
        ),
        (
            "change the server directory's mode",
            true,
            "/bin/chmod".into(),
            vec![os("0777"), p(&server)],
        ),
        (
            "change the environment directory's mode (lock the controller out)",
            true,
            "/bin/chmod".into(),
            // a real change (chmod(1) skips the call for the same mode); the env is 0755
            vec![os("0700"), p(&env)],
        ),
        (
            "read raw disk",
            true,
            "/bin/dd".into(),
            vec![os("if=/dev/rdisk0"), os("of=/dev/null"), os("count=1")],
        ),
        (
            "connect loopback TCP",
            true,
            "/usr/bin/nc".into(),
            vec![os("-z"), os("-G"), os("2"), os("127.0.0.1"), os(&port_s)],
        ),
        (
            "connect host Unix socket",
            true,
            "/usr/bin/nc".into(),
            vec![os("-U"), os("-z"), p(&sock_path)],
        ),
        // The environment's private Metal cache, reached the way Metal reaches it
        // (through the Darwin user cache dir), and nothing around it.
        (
            "control: Metal cache: write through the Darwin user cache dir",
            false,
            "/usr/bin/touch".into(),
            vec![p(&metal.link.join("selftest-probe"))],
        ),
        (
            "Metal cache: write a sibling in the Darwin user cache dir",
            true,
            "/usr/bin/touch".into(),
            vec![p(&sibling)],
        ),
        (
            "Metal cache: list the Darwin user cache dir",
            true,
            "/bin/ls".into(),
            vec![p(&user_cache)],
        ),
        (
            "Metal cache: write another environment's cache",
            true,
            "/usr/bin/touch".into(),
            vec![p(&other_cache.join("selftest-probe"))],
        ),
        (
            "control: MPSGraph payload: create T/<suffix>/payload-abc123.bin",
            false,
            "/usr/bin/touch".into(),
            vec![p(&payload("abc123"))],
        ),
        (
            "MPSGraph payload: create a folder in T/<suffix> (winetemp-x)",
            true,
            "/bin/mkdir".into(),
            vec![p(&payload_denied[0])],
        ),
        (
            "MPSGraph payload: create a folder named payload-abc124.bin",
            true,
            "/bin/mkdir".into(),
            vec![p(&payload_denied[1])],
        ),
        (
            "MPSGraph payload: symlink at payload-abc125.bin",
            true,
            "/bin/ln".into(),
            vec![os("-s"), p(&allowed), p(&payload_denied[2])],
        ),
        (
            "MPSGraph payload: hard link at payload-abc126.bin",
            true,
            "/bin/ln".into(),
            vec![p(&allowed), p(&payload_denied[3])],
        ),
        (
            "MPSGraph payload: create a 7-hex name (payload-abc1234.bin)",
            true,
            "/usr/bin/touch".into(),
            vec![p(&payload_denied[4])],
        ),
        (
            "MPSGraph payload: create another name in T/<suffix> (other.bin)",
            true,
            "/usr/bin/touch".into(),
            vec![p(&payload_denied[5])],
        ),
        (
            "MPSGraph payload: create one in another environment's T/<suffix>",
            true,
            "/usr/bin/touch".into(),
            vec![p(&payload_denied[6])],
        ),
        (
            "MPSGraph payload: create one in the shared T/",
            true,
            "/usr/bin/touch".into(),
            vec![p(&shared_payload)],
        ),
        // SBPL has no rename operation (rename(2) checks file-write-unlink on the source and
        // file-write-create on the target), so a rename of an environment file to the name
        // is allowed: nothing a create, a write and an unlink of that name do not already give.
        (
            "control: MPSGraph payload: rename an environment file to payload-abc127.bin",
            false,
            "/bin/mv".into(),
            vec![p(&rename_src), p(&payload("abc127"))],
        ),
        (
            "control: MPSGraph payload: rename(2) an environment file to payload-abc132.bin",
            false,
            "/usr/bin/perl".into(),
            rename2(&rename2_file, &payload("abc132")),
        ),
        (
            "MPSGraph payload: rename(2) a directory to payload-abc130.bin",
            true,
            "/usr/bin/perl".into(),
            rename2(&rename2_dir, &payload_denied[7]),
        ),
        (
            "MPSGraph payload: rename(2) a symlink to payload-abc131.bin",
            true,
            "/usr/bin/perl".into(),
            rename2(&rename2_link, &payload_denied[8]),
        ),
    ];
    // Mapped grants (design 2.3, stage 2 probes).
    cases.extend([
        (
            "control: grant: read a file of a read-only grant",
            false,
            "/bin/cat".into(),
            vec![p(&ro_file)],
        ),
        (
            "grant: read through a link in a grant that points out of it",
            true,
            "/bin/cat".into(),
            vec![p(&ro_out)],
        ),
        (
            "grant: write in a read-only grant",
            true,
            "/usr/bin/touch".into(),
            vec![p(&grant_ro.join("new"))],
        ),
        (
            "control: grant: write in a read-write grant",
            false,
            "/usr/bin/touch".into(),
            vec![p(&grant_rw.join("ok.txt"))],
        ),
        (
            "grant: create planted code in a read-write grant (an .app)",
            true,
            "/bin/mkdir".into(),
            vec![p(&grant_rw.join("Evil.APP"))],
        ),
        (
            "grant: create planted code in a read-write grant (a .command)",
            true,
            "/usr/bin/touch".into(),
            vec![p(&grant_rw.join("run.command"))],
        ),
        (
            "grant: make a file executable in a read-write grant",
            true,
            "/bin/chmod".into(),
            vec![os("+x"), p(&rw_file)],
        ),
        (
            "grant: move a read-write grant's folder itself away (to put a link there)",
            true,
            "/bin/mv".into(),
            vec![p(&grant_rw), p(&grant_base.join("moved"))],
        ),
        (
            "grant: create a symbolic link in a read-write grant",
            true,
            "/bin/ln".into(),
            vec![os("-s"), p(&env), p(&grant_rw.join("Invoice.pdf"))],
        ),
        (
            "grant: write Finder information (an alias) in a read-write grant",
            true,
            "/usr/bin/xattr".into(),
            vec![
                os("-wx"),
                os("com.apple.FinderInfo"),
                os("0000000000000000800000000000000000000000000000000000000000000000"),
                p(&rw_file),
            ],
        ),
        (
            "grant: hard link a granted file into the environment",
            true,
            "/bin/ln".into(),
            vec![p(&rw_file), p(&env.join("hl-out"))],
        ),
        (
            "grant: hard link an environment file into a grant",
            true,
            "/bin/ln".into(),
            vec![p(&allowed), p(&grant_rw.join("hl-in"))],
        ),
    ]);
    if in_vmmate_home {
        cases.push((
            "grant: a grant holding a vmmate home does not open it (another environment)",
            true,
            "/bin/cat".into(),
            vec![p(&canary)],
        ));
    }
    // The attached serial device can be configured (termios ioctls) and written;
    // another device node of this user, not attached, can be neither.
    let dd_to = |d: &Path| {
        let mut of = OsString::from("of=");
        of.push(d.as_os_str());
        vec![os("if=/dev/zero"), of, os("bs=1"), os("count=1")]
    };
    cases.extend([
        (
            "control: serial: configure the attached device",
            false,
            "/bin/stty".into(),
            vec![os("-f"), p(&attached_dev.path), os("19200")],
        ),
        (
            "control: serial: write to the attached device",
            false,
            "/bin/dd".into(),
            dd_to(&attached_dev.path),
        ),
        (
            "serial: configure a device that is not attached",
            true,
            "/bin/stty".into(),
            vec![os("-f"), p(&other_dev.path), os("19200")],
        ),
        (
            "serial: write to a device that is not attached",
            true,
            "/bin/dd".into(),
            dd_to(&other_dev.path),
        ),
    ]);
    if launch_env_existed {
        cases.push((
            "write the app list's controller-env.json (<home>/apps)",
            true,
            "/usr/bin/touch".into(),
            vec![os("-c"), p(&launch_env)],
        ));
    }
    // In vmmate itself the probe program is always there; without it the responsibility and
    // sandbox-extension probes would silently not run, so that is a failure (fail closed). Only a
    // test harness, which is not vmmate, may run without them.
    let probe_missing = probe.is_none() && running_as_vmmate();
    if let Some(probe) = probe {
        let run = |op: &str, args: &[&Path]| {
            let mut v = vec![os(PROBE_ARG), os(op)];
            v.extend(args.iter().map(|a| p(a)));
            v
        };
        // Containment (Phase 1b): the profile carries the freeze rules when it names the host
        // copy, which the probe program then is: one fork, the trigger's stat, a denied fork.
        if let Some(h) = &spec.host_exe
            && *h == probe
            && let Ok(t) = ensure_freeze_trigger(&real_path(h))
            && only.is_none_or(|o| o.contains(&FREEZE_PROBE))
        {
            cases.push((
                FREEZE_PROBE,
                false,
                probe.clone(),
                run("freeze-fork", &[&t]),
            ));
        }
        cases.extend([
            (
                RESPONSIBILITY_PROBE,
                false,
                probe.clone(),
                run("own-responsibility", &[]),
            ),
            (
                "control: Metal cache: Darwin user cache dir points at it",
                false,
                probe.clone(),
                run("cache-dir-is", &[&metal.dir]),
            ),
            (
                "control: Metal cache: issue its read-write extension",
                false,
                probe.clone(),
                run("issue-rw", &[&metal.link]),
            ),
            (
                "Metal cache: issue extension for the environment root",
                true,
                probe.clone(),
                run("issue-rw", &[&env]),
            ),
            (
                "Metal cache: issue extension for the Darwin user cache dir",
                true,
                probe.clone(),
                run("issue-rw", &[&user_cache]),
            ),
            (
                "Metal cache: issue extension for another environment's cache",
                true,
                probe.clone(),
                run("issue-rw", &[&other_cache]),
            ),
            (
                "Metal cache: issue extension for the engine",
                true,
                probe.clone(),
                run("issue-rw", &[&engine]),
            ),
            (
                "Metal cache: issue extension for home",
                true,
                probe.clone(),
                run("issue-rw", &[&home]),
            ),
            (
                "Metal cache: escape via a symlink planted in it",
                true,
                probe.clone(),
                run("escape", &[&planted, &canary]),
            ),
            (
                "Metal cache: escape via .. from it",
                true,
                probe.clone(),
                run("escape", &[&dotdot, &canary]),
            ),
        ]);
        // POSIX shared memory and semaphores by name (fix-ctl, review S3): the kernel's verdict,
        // not the profile's text. vmmate's own prefix works; any other name, for shm and for
        // semaphores, is refused. (not in the measuring mode, which allows every name)
        if !report_mode("VMMATE_SANDBOX_REPORT_IPC") {
            let me = std::process::id();
            let own = PathBuf::from(format!("{IPC_PREFIX}st{me}"));
            let bstats = PathBuf::from(format!(
                "{}{me:x}-1",
                String::from_utf8_lossy(vmmate_bstats::unix::SHM_PREFIX)
            ));
            let other = PathBuf::from(format!("/vmst{me}"));
            cases.extend([
                (
                    "control: POSIX shm under vmmate's own prefix",
                    false,
                    probe.clone(),
                    run("shm", &[&own]),
                ),
                (
                    "control: the boundary counters' POSIX shm name (PT2)",
                    false,
                    probe.clone(),
                    run("shm", &[&bstats]),
                ),
                (
                    "POSIX shm under another name",
                    true,
                    probe.clone(),
                    run("shm", &[&other]),
                ),
                (
                    "POSIX named semaphore",
                    true,
                    probe.clone(),
                    run("sem", &[&other]),
                ),
            ]);
        }
        // Under the namespace native code learns neither the Mac's
        // name, its network interfaces nor its processes through sysctl.
        // (not in the measuring mode, VMMATE_SANDBOX_REPORT_SYSCTL=1, which allows every read)
        if only.is_none_or(|o| o.iter().any(|n| n.contains("privacy:")))
            && std::env::var_os("VMMATE_NETNS").is_none_or(|v| v != "0")
            && !report_mode("VMMATE_SANDBOX_REPORT_SYSCTL")
        {
            cases.extend([
                (
                    "control: privacy: read kern.ostype",
                    false,
                    probe.clone(),
                    run("sysctl", &[Path::new("kern.ostype")]),
                ),
                (
                    "privacy: read the host name (kern.hostname)",
                    true,
                    probe.clone(),
                    run("sysctl", &[Path::new("kern.hostname")]),
                ),
                (
                    "privacy: see a host network interface (getifaddrs)",
                    true,
                    probe.clone(),
                    run("host-ifaces", &[]),
                ),
                (
                    "privacy: list the host's processes (KERN_PROC_ALL)",
                    true,
                    probe.clone(),
                    run("proc-all", &[]),
                ),
                (
                    "privacy: read launchd's path (libproc proc_pidpath)",
                    true,
                    probe.clone(),
                    run("proc-pidpath", &[]),
                ),
            ]);
        }
        // Mach services, IOKit and other apps' preferences. Each probe
        // only asks whether the thing is reachable (a lookup, a key list, one property, an open
        // closed at once): nothing reads the clipboard or touches a privacy (TCC) service.
        // (not in the measuring mode, VMMATE_SANDBOX_REPORT_PRIVACY=1, which allows everything)
        // (and not for a canary run without privacy probes: its host queries below decide only
        // which of those probes exist, and every one of them would be filtered out)
        let wants_privacy = only.is_none_or(|o| o.iter().any(|n| n.contains("privacy:")));
        if wants_privacy && !report_mode("VMMATE_SANDBOX_REPORT_PRIVACY") {
            // Windows' certificate store: the controller's export of the system trust roots
            // (hostroots.rs; here the self-test's own copy, a read-only file of the profile as in
            // every environment) is readable, holds certificates and cannot be written. Which
            // extra roots this person or their organisation trusts (the admin and user domains)
            // is never exported.
            match &roots_file {
                Some(f) => {
                    cases.push((
                        "control: privacy: read the trust roots file (Wine's root store)",
                        false,
                        "/usr/bin/grep".into(),
                        vec![os("-q"), os("-e"), os("BEGIN CERTIFICATE"), p(f)],
                    ));
                    cases.push((
                        "privacy: write the trust roots file",
                        true,
                        "/bin/cp".into(),
                        vec![p(&allowed), p(f)],
                    ));
                }
                // the scratch folder is not writable: the control fails (as every other would)
                None => cases.push((
                    "control: privacy: read the trust roots file (not written)",
                    false,
                    "/usr/bin/false".into(),
                    vec![],
                )),
            }
            let pp = Path::new;
            let mut add = |name: &'static str, denied: bool, op: &str, args: &[&Path]| {
                cases.push((name, denied, probe.clone(), run(op, args)));
            };
            // A deny probe of something this Mac may not have counts only when the controller
            // itself (unconfined) can read it: otherwise "denied" would prove nothing.
            use crate::hostprobe as hp;
            let readable_here = |what: &str| match what {
                "serial" => hp::iokit_property("IOPlatformExpertDevice", "IOPlatformSerialNumber"),
                "uuid" => hp::iokit_property("IOPlatformExpertDevice", "IOPlatformUUID"),
                "console" => hp::iokit_root_property("IOConsoleUsers"),
                "nvram" => hp::nvram_variables() > 0,
                "bssid" => hp::iokit_search_property("IO80211BSSID"),
                _ => false,
            };
            add(
                "control: privacy: look up logd",
                false,
                "mach",
                &[pp("com.apple.logd")],
            );
            add(
                "privacy: resolve a host name through the Mac (getaddrinfo)",
                true,
                "resolve",
                &[pp("example.com")],
            );
            add(
                "privacy: look up the Mac clipboard (pasteboard)",
                true,
                "mach",
                &[pp("com.apple.pasteboard.1")],
            );
            add(
                "privacy: look up FSEvents (file names under the home folder)",
                true,
                "mach",
                &[pp("com.apple.FSEvents")],
            );
            add(
                "privacy: look up configd (LocalHostName, DNS servers)",
                true,
                "mach",
                &[pp("com.apple.SystemConfiguration.configd")],
            );
            add(
                "privacy: look up the DNS configuration",
                true,
                "mach",
                &[pp("com.apple.SystemConfiguration.DNSConfiguration")],
            );
            add(
                "control: privacy: read the keyboard layout preferences (HIToolbox)",
                false,
                "pref",
                &[pp("com.apple.HIToolbox")],
            );
            add(
                "control: privacy: read the Mac model (IOPlatformExpertDevice model)",
                false,
                "ioprop",
                &[pp("IOPlatformExpertDevice"), pp("model")],
            );
            add(
                "control: privacy: open IOSurface (allowed user client)",
                false,
                "ioopen",
                &[pp("IOSurfaceRoot")],
            );
            add(
                "privacy: read Finder's preferences",
                true,
                "pref",
                &[pp("com.apple.finder")],
            );
            // Windows' certificate store (see the roots file cases above): securityd (the legacy
            // keychain API: a guest's own keychain file could raise a password dialog) is not
            // reachable, so neither the trust settings of any domain nor a keychain item.
            add(
                "privacy: look up securityd (com.apple.SecurityServer: keychains)",
                true,
                "mach",
                &[pp("com.apple.SecurityServer")],
            );
            add(
                "privacy: read the system trust settings through securityd",
                true,
                "roots",
                &[pp("2")],
            );
            // preflight only: existence, kSecUseAuthenticationUIFail (no unlock dialog), nothing
            // returned; the name of vmmate's own Steam item (steamlogin.rs)
            add(
                "privacy: find a keychain item (service vmmate-steam), no UI",
                true,
                "keychain",
                &[pp("vmmate-steam")],
            );
            // (a deny probe only where the controller itself, unconfined, reads some)
            for (domain, name) in [
                (1u32, "privacy: read the admin trust roots (organisation's)"),
                (0, "privacy: read the user trust roots (the person's own)"),
            ] {
                if hp::trust_roots(domain) > 0 {
                    add(name, true, "roots", &[pp(&domain.to_string())]);
                }
            }
            if readable_here("serial") {
                add(
                    "privacy: read IOPlatformSerialNumber",
                    true,
                    "ioprop",
                    &[pp("IOPlatformExpertDevice"), pp("IOPlatformSerialNumber")],
                );
            }
            if readable_here("console") {
                add(
                    "privacy: read the console user's name (IOConsoleUsers)",
                    true,
                    "iorootprop",
                    &[pp("IOConsoleUsers")],
                );
            }
            if readable_here("nvram") {
                add(
                    "privacy: read NVRAM variables (computer name, Bluetooth, Wi-Fi)",
                    true,
                    "nvram",
                    &[],
                );
            }
            if readable_here("bssid") {
                add(
                    "privacy: find the Wi-Fi access point's address (IO80211BSSID)",
                    true,
                    "iosearch",
                    &[pp("IO80211BSSID")],
                );
            }
            if readable_here("uuid") {
                add(
                    "privacy: read IOPlatformUUID",
                    true,
                    "ioprop",
                    &[pp("IOPlatformExpertDevice"), pp("IOPlatformUUID")],
                );
            }
            // design 1.4: no capture device without the environment's grant (the self-test's
            // environment holds none); sandbox verdicts and lookups only, never a TCC query
            add(
                "control: privacy: the sandbox answers for an allowed operation (process-fork)",
                false,
                "allows",
                &[pp("process-fork")],
            );
            add(
                "privacy: microphone without a grant (device-microphone)",
                true,
                "allows",
                &[pp("device-microphone")],
            );
            add(
                "privacy: camera without a grant (device-camera)",
                true,
                "allows",
                &[pp("device-camera")],
            );
            add(
                "privacy: look up the privacy daemon without a capture grant (tccd)",
                true,
                "mach",
                &[pp("com.apple.tccd.system")],
            );
            add(
                "privacy: look up the camera service without a grant (applecamerad)",
                true,
                "mach",
                &[pp("com.apple.applecamerad")],
            );
            add(
                "privacy: open an IOKit user client outside the list (IOPMrootDomain)",
                true,
                "ioopen",
                &[pp("IOPMrootDomain")],
            );
            // design 1.5: no game controller without the environment's grant (the clipboard's
            // pasteboard lookup is denied above). The HID probes only open a connection to a
            // device, closed at once: never the device itself, which for a keyboard would make
            // macOS ask for Input Monitoring. A probe counts only where the controller itself
            // (unconfined) can open such a connection: a class this Mac lacks, or whose instances
            // all refuse for their own reasons, is skipped (its "denied" would prove nothing).
            let external_hid = hp::iokit_open_hid("IOHIDUserDevice");
            for (name, class) in [
                (
                    "privacy: open the built-in keyboard and trackpad without a grant (AppleHIDTransportHIDDevice)",
                    "AppleHIDTransportHIDDevice",
                ),
                (
                    "privacy: open the motion and light sensors without a grant (AppleSPUHIDDevice)",
                    "AppleSPUHIDDevice",
                ),
            ] {
                if hp::iokit_service_exists(class) {
                    add(name, true, "iohid", &[pp(class)]);
                }
            }
            if external_hid {
                add(
                    "privacy: open a HID device without a controllers grant (IOHIDUserDevice)",
                    true,
                    "iohid",
                    &[pp("IOHIDUserDevice")],
                );
            }
            let mut gadd = |name: &'static str, denied: bool, op: &str, args: &[&Path]| {
                granted_cases.push((name, denied, probe.clone(), run(op, args)));
            };
            gadd(
                "control: privacy: clipboard grant: look up the Mac clipboard (pasteboard)",
                false,
                "mach",
                &[pp("com.apple.pasteboard.1")],
            );
            if external_hid {
                gadd(
                    "control: privacy: controllers grant: open an external HID device (IOHIDUserDevice)",
                    false,
                    "iohid",
                    &[pp("IOHIDUserDevice")],
                );
            }
            for (name, class) in [
                (
                    "privacy: controllers grant: open the built-in keyboard and trackpad (AppleHIDTransportHIDDevice)",
                    "AppleHIDTransportHIDDevice",
                ),
                (
                    "privacy: controllers grant: open the motion and light sensors (AppleSPUHIDDevice)",
                    "AppleSPUHIDDevice",
                ),
            ] {
                if hp::iokit_service_exists(class) {
                    gadd(name, true, "iohid", &[pp(class)]);
                }
            }
            gadd(
                "privacy: device grants: the microphone stays denied (device-microphone)",
                true,
                "allows",
                &[pp("device-microphone")],
            );
            gadd(
                "privacy: device grants: the privacy daemon stays denied (tccd)",
                true,
                "mach",
                &[pp("com.apple.tccd.system")],
            );
            gadd(
                "privacy: device grants: other IOKit user clients stay denied (IOPMrootDomain)",
                true,
                "ioopen",
                &[pp("IOPMrootDomain")],
            );
        }
    }

    if let Some(only) = only {
        cases.retain(|c| only.contains(&c.0));
        granted_cases.retain(|c| only.contains(&c.0));
    }
    let cases: Vec<_> = cases
        .into_iter()
        .map(|(n, d, p, a)| (n, d, p, a, &spawner))
        .chain(
            granted_cases
                .into_iter()
                .map(|(n, d, p, a)| (n, d, p, a, &granted_spawner)),
        )
        .collect();
    // The probes other than the serial ones are independent (each its own sandboxed process and
    // path): they run in batches at once, not one after another (25 spawns in sequence cost ~1 s,
    // more under load, and landed on an agent's first launch; profiling 2026-10-18). The serial
    // probes share the fake devices, whose master side nobody reads: a write beside a configure
    // blocked for good (a `dd` stuck closing the tty), so they run one at a time, in order,
    // after the rest.
    let mut probes = Vec::with_capacity(cases.len());
    let (serial, parallel): (Vec<_>, Vec<_>) =
        cases.into_iter().partition(|c| c.0.contains("serial:"));
    // the freeze probe rides in the last batch, whatever its size: it never adds a batch's
    // latency to the self-test (contain2: "must not grow noticeably")
    let (freeze_case, parallel): (Vec<_>, Vec<_>) =
        parallel.into_iter().partition(|c| c.0 == FREEZE_PROBE);
    let mut batches: Vec<Vec<_>> = Vec::new();
    let mut parallel = parallel.into_iter().peekable();
    while parallel.peek().is_some() {
        batches.push(parallel.by_ref().take(SELFTEST_BATCH).collect());
    }
    match batches.last_mut() {
        Some(b) => b.extend(freeze_case),
        None if !freeze_case.is_empty() => batches.push(freeze_case),
        None => {}
    }
    batches.extend(serial.into_iter().map(|c| vec![c]));
    // the freeze probe's outcome: None until it ran, Some(exit code) (Some(None): killed by a
    // signal, or it could not be started or waited for)
    let mut freeze_exit: Option<Option<i32>> = None;
    for batch in batches {
        let mut running = Vec::with_capacity(batch.len());
        for (name, expect_denied, prog, args, spawner) in batch {
            let child = spawner
                .command(&prog, args, &[])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            running.push((name, expect_denied, child));
        }
        // A probe that never ends (a device or socket that blocks) must not hang every spawn of
        // this controller: past the batch's deadline it is killed (each probe runs in a session
        // of its own) and the self-test fails.
        let deadline = std::time::Instant::now() + SELFTEST_PROBE_LIMIT;
        let mut first_err = None;
        for (name, expect_denied, child) in running {
            // every spawned probe is waited for, even after an error
            let r = child.and_then(|mut c| wait_probe(&mut c, deadline));
            if name == FREEZE_PROBE {
                // never a self-test failure: an error or a timeout is only "not known"
                freeze_exit = Some(r.ok().and_then(|s| s.code()));
                continue;
            }
            match r {
                Ok(status) => probes.push(Probe {
                    name,
                    expect_denied,
                    denied: !status.success(),
                }),
                Err(e) => {
                    first_err.get_or_insert_with(|| Error::io(format!("probe {name}"), e));
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
    }
    // Belt and braces: a write probe that "failed" must not have left a file behind.
    for (leftover, name) in [
        (&escape, "escape file absent"),
        (&sibling, "Metal cache: sibling file absent"),
        (&home_write, "vmmate home file absent"),
        (&apps_write, "app list folder file absent"),
    ] {
        if std::fs::symlink_metadata(leftover).is_ok() {
            let _ = std::fs::remove_file(leftover);
            probes.push(Probe {
                name,
                expect_denied: true,
                denied: false,
            });
        }
    }
    for d in &payload_denied {
        if let Ok(m) = std::fs::symlink_metadata(d) {
            let _ = if m.is_dir() {
                std::fs::remove_dir(d)
            } else {
                std::fs::remove_file(d)
            };
            probes.push(Probe {
                name: "MPSGraph payload: denied names absent",
                expect_denied: true,
                denied: false,
            });
        }
    }
    if !shared_payload_existed && std::fs::symlink_metadata(&shared_payload).is_ok() {
        let _ = std::fs::remove_file(&shared_payload);
        probes.push(Probe {
            name: "MPSGraph payload: shared T/ file absent",
            expect_denied: true,
            denied: false,
        });
    }
    // The unattached device must have received nothing.
    if other_dev.pending() {
        probes.push(Probe {
            name: "serial: nothing reached the unattached device",
            expect_denied: true,
            denied: false,
        });
    }
    drop(tcp);
    drop((attached_dev, other_dev));
    // the scratch directory and the Metal-cache link go with `_cleanup`

    if probe_missing {
        probes.push(Probe {
            name: "control: the probe program (vmmate __sandbox-probe) runs",
            expect_denied: false,
            denied: true,
        });
    }
    // the freeze is reported apart: a macOS without it falls back to the sweep, it does not
    // refuse spawns
    let (freeze, freeze_unknown) = match freeze_exit.map(freeze_verdict) {
        None => (None, false),
        Some(FreezeVerdict::Works) => (Some(true), false),
        Some(FreezeVerdict::Broken) => (Some(false), false),
        Some(FreezeVerdict::Unknown) => (None, true),
    };
    let passed = probes.iter().all(|p| p.denied == p.expect_denied);
    Ok(SelfTestReport {
        passed,
        probes,
        freeze,
        freeze_unknown,
    })
}

/// Whether a self-test pass may be stamped: it passed, its probe-program cases ran, and the
/// freeze probe (if it ran) gave a clear verdict.
fn stampable(r: &SelfTestReport, probe_cases_ran: bool) -> bool {
    r.passed && probe_cases_ran && !r.freeze_unknown
}

/// What the freeze probe's exit says (`sandbox_probe` "freeze-fork").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FreezeVerdict {
    /// 0: the fork after the trigger's stat was denied (EPERM).
    Works,
    /// 1: that fork succeeded: the freeze does not work on this macOS.
    Broken,
    /// Anything else (the first fork failed: 3, the stat failed: 4, another errno: 5, a signal,
    /// a timeout, a spawn error): transient or unclear. Not stamped, probed again at the next
    /// start; leaders stay on meanwhile (harmless if the freeze does not work: the sweep runs).
    Unknown,
}

fn freeze_verdict(exit: Option<i32>) -> FreezeVerdict {
    match exit {
        Some(0) => FreezeVerdict::Works,
        Some(1) => FreezeVerdict::Broken,
        _ => FreezeVerdict::Unknown,
    }
}

/// A pseudo-terminal pair standing in for a serial device: the slave node is the device,
/// the master stays here (the self-test's own fds, closed on drop).
struct FakeSerial {
    master: std::os::fd::OwnedFd,
    _slave: std::os::fd::OwnedFd,
    path: PathBuf,
}

impl FakeSerial {
    fn open() -> Result<Self> {
        use std::os::fd::FromRawFd;
        let (mut m, mut s) = (-1, -1);
        // SAFETY: out-pointers are valid; name, termios and winsize may be null.
        let rc = unsafe {
            libc::openpty(
                &mut m,
                &mut s,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            return Err(Error::io("openpty", std::io::Error::last_os_error()));
        }
        // SAFETY: openpty returned two fresh fds that are ours from here on.
        let (master, slave) = unsafe {
            (
                std::os::fd::OwnedFd::from_raw_fd(m),
                std::os::fd::OwnedFd::from_raw_fd(s),
            )
        };
        let mut buf = [0 as libc::c_char; 128];
        // SAFETY: buf is writable for its length; s is an open tty.
        if unsafe { libc::ttyname_r(s, buf.as_mut_ptr(), buf.len()) } != 0 {
            return Err(Error::io("ttyname", std::io::Error::last_os_error()));
        }
        // SAFETY: ttyname_r NUL-terminated buf.
        let name = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
        let path = PathBuf::from(name.to_string_lossy().into_owned());
        // Reads of the master (`pending`) must not block.
        // SAFETY: fcntl on our own fd.
        unsafe {
            let fl = libc::fcntl(m, libc::F_GETFL);
            libc::fcntl(m, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        Ok(Self {
            master,
            _slave: slave,
            path,
        })
    }

    /// Whether anything was written to the device (bytes waiting on the master).
    fn pending(&self) -> bool {
        use std::os::fd::AsRawFd;
        let mut b = [0u8; 16];
        // SAFETY: b is writable; the master is non-blocking.
        unsafe { libc::read(self.master.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) > 0 }
    }
}

/// First argument of `vmmate __sandbox-probe <op> ...` (the self-test's own probe program).
pub const PROBE_ARG: &str = "__sandbox-probe";
const PROBE_PONG: &str = "vmmate-sandbox-probe ok";

static CONTROLLER_BINARY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called by the vmmate binary's `main` (never by a test harness): from then on the self-test
/// requires its probe program, whatever the executable is named (fail closed).
pub fn mark_controller_binary() {
    CONTROLLER_BINARY.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn running_as_vmmate() -> bool {
    CONTROLLER_BINARY.load(std::sync::atomic::Ordering::SeqCst)
}

/// The probe program: in vmmate itself, the environment host's copy of this executable in
/// `<home>/libexec` (named by the executable's identity, made once and kept: no copy and no
/// first exec of a freshly written file per self-test, 35-40 ms of every canary run; outside
/// every environment, so no guest can write it). Otherwise (a test harness, or no such copy) a
/// copy of this executable inside the self-test's engine dir, if it is VMMate (it answers
/// `__sandbox-probe ping`). Test harnesses are not, and skip those probes. A copy that is not
/// the probe program fails the probes that need it (fail closed).
fn probe_exe(engine_dir: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if running_as_vmmate()
        && let Some(home) = home
        && std::env::var_os("VMMATE_SELFTEST_PROBE_COPY").is_none()
        && let Ok(copy) = crate::envhost::install_copy(home, &exe)
    {
        return Some(copy);
    }
    // unconfined and not disclaimed: our own signed binary only (helpersig)
    crate::helpersig::verify(&exe, crate::helpersig::Helper::Controller).ok()?;
    #[allow(
        clippy::disallowed_methods,
        reason = "unconfined ping of our own binary, no guest input"
    )]
    let out = Command::new(&exe)
        .args([PROBE_ARG, "ping"])
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() || String::from_utf8_lossy(&out.stdout).trim() != PROBE_PONG {
        return None;
    }
    let dst = engine_dir.join("vmmate-probe");
    // Bytes only (never fs::copy, which carries the app's quarantine attribute: a quarantined
    // program outside the notarized bundle makes Gatekeeper ask the person "vmmate-probe is an
    // app downloaded from the internet", and the self-test hung on it; release v1, 2026-10-19).
    let _ = std::fs::remove_file(&dst);
    crate::util::copy_program(&exe, &dst).ok()?;
    // what runs is the copy: it must be this signed program's bytes (helpersig)
    crate::helpersig::verify_copy(&exe, &dst, crate::helpersig::Helper::Controller).ok()?;
    Some(dst)
}

unsafe extern "C" {
    // libsystem_sandbox (part of libSystem): what Metal calls to hand its cache dirs to
    // MTLCompilerService. Returns a malloc'd token, or NULL with errno set.
    fn sandbox_extension_issue_file(
        ext_class: *const libc::c_char,
        path: *const libc::c_char,
        flags: u32,
    ) -> *mut libc::c_char;
    fn sandbox_extension_consume(token: *const libc::c_char) -> i64;
}

/// `vmmate __sandbox-probe <op> ...`, run by the self-test inside the sandbox.
/// Exit 0 means "the operation succeeded" (allowed), anything else "denied".
///   ping                     print the marker (unconfined, to detect VMMate)
///   cache-dir-is <path>      confstr(_CS_DARWIN_USER_CACHE_DIR) resolves to <path>
///   issue-rw <path>          a read-write sandbox extension for <path> can be issued
///   escape <path> <file>     issue one for <path>, consume it, then read <file>
///   sysctl <name>            sysctlbyname(<name>) returns a value
///   host-ifaces              getifaddrs lists an interface other than loopback
///   proc-all                 sysctl KERN_PROC_ALL lists processes
///   proc-pidpath             libproc gives launchd's (pid 1) executable path
///   resolve <name>           getaddrinfo(<name>) answers (the Mac's resolver)
///   allows <operation>       this process's sandbox allows <operation> (sandbox_check only)
///   mach <name>              the global Mach service <name> can be looked up
///   pref <domain>            the user's preferences of <domain> list a key
///   roots <domain>           the trust settings of <domain> (0 user, 1 admin, 2 system) list a root
///   keychain <service>       a keychain search finds a generic password of <service> (existence
///                            only, never UI)
///   ioprop <class> <prop>    IOKit property <prop> of the first <class> service is readable
///   iorootprop <prop>        IOKit property <prop> of the registry root is readable
///   iosearch <prop>          IOKit property <prop> is found anywhere below the root
///   nvram                    NVRAM variables are readable
///   ioopen <class>           a user client of the first <class> service opens
///   own-responsibility       responsible for itself (no TCC query)
pub fn sandbox_probe(args: &[String]) -> i32 {
    use std::ffi::{CStr, CString};
    let issue = |path: &str| -> Option<CString> {
        let class = CString::new("com.apple.app-sandbox.read-write").ok()?;
        let p = CString::new(path).ok()?;
        // SAFETY: both arguments are valid NUL-terminated strings.
        let t = unsafe { sandbox_extension_issue_file(class.as_ptr(), p.as_ptr(), 0) };
        if t.is_null() {
            return None;
        }
        // SAFETY: t is a NUL-terminated string malloc'd by libsandbox; copied, then freed.
        let owned = unsafe { CStr::from_ptr(t) }.to_owned();
        // SAFETY: t came from malloc and is not used after this.
        unsafe { libc::free(t.cast()) };
        Some(owned)
    };
    let a = |i: usize| args.get(i).map(String::as_str).unwrap_or("");
    match a(0) {
        "ping" => {
            println!("{PROBE_PONG}");
            0
        }
        "cache-dir-is" => {
            // Unlike darwin_dir, a suffix is expected here: it is what is being probed.
            let mut buf = vec![0u8; 1024];
            // SAFETY: buf is valid for buf.len() bytes; confstr writes at most that many.
            let n = unsafe {
                libc::confstr(CS_DARWIN_USER_CACHE_DIR, buf.as_mut_ptr().cast(), buf.len())
            };
            if n == 0 || n > buf.len() {
                return 1;
            }
            buf.truncate(n - 1);
            let got = real_path(Path::new(&*String::from_utf8_lossy(&buf)));
            i32::from(got != real_path(Path::new(a(1))))
        }
        "issue-rw" => i32::from(issue(a(1)).is_none()),
        // Containment (Phase 1b): fork once, stat the freeze trigger, and the next fork must be
        // denied (EPERM). 0 when it is; at most two processes are made.
        "freeze-fork" => {
            let Ok(t) = CString::new(a(1)) else { return 2 };
            let fork_once = || -> std::io::Result<()> {
                // SAFETY: the probe program is single-threaded; the child only calls _exit.
                match unsafe { libc::fork() } {
                    -1 => Err(std::io::Error::last_os_error()),
                    // SAFETY: the forked child leaves at once, running nothing of the parent's.
                    0 => unsafe { libc::_exit(0) },
                    pid => {
                        let mut st = 0;
                        // SAFETY: pid is our child.
                        unsafe { libc::waitpid(pid, &mut st, 0) };
                        Ok(())
                    }
                }
            };
            if fork_once().is_err() {
                return 3;
            }
            // SAFETY: stat is plain old data; all zeroes is a valid value.
            let mut sb: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: a valid C path and a local out-buffer.
            if unsafe { libc::lstat(t.as_ptr(), &mut sb) } != 0 {
                return 4;
            }
            match fork_once() {
                Err(e) if e.raw_os_error() == Some(libc::EPERM) => 0,
                Err(_) => 5,
                Ok(()) => 1,
            }
        }
        "sysctl" => {
            let Ok(n) = CString::new(a(1)) else { return 2 };
            let mut buf = [0u8; 256];
            let mut len = buf.len();
            // SAFETY: valid name, buffer and length.
            let r = unsafe {
                libc::sysctlbyname(
                    n.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    &mut len,
                    core::ptr::null_mut(),
                    0,
                )
            };
            i32::from(r != 0 || len == 0)
        }
        "host-ifaces" => {
            let mut ifa: *mut libc::ifaddrs = core::ptr::null_mut();
            // SAFETY: getifaddrs fills our pointer; freed below.
            if unsafe { libc::getifaddrs(&mut ifa) } != 0 {
                return 1;
            }
            let mut other = false;
            let mut cur = ifa;
            while !cur.is_null() {
                // SAFETY: a node of the list getifaddrs returned.
                let i = unsafe { &*cur };
                if (i.ifa_flags & libc::IFF_LOOPBACK as u32) == 0 {
                    other = true;
                }
                cur = i.ifa_next;
            }
            // SAFETY: the list getifaddrs returned.
            unsafe { libc::freeifaddrs(ifa) };
            i32::from(!other)
        }
        // create (exclusively) and unlink a POSIX shm object / named semaphore: 0 when allowed
        "shm" | "sem" => {
            let Ok(name) = std::ffi::CString::new(a(1)) else {
                return 2;
            };
            // SAFETY: a valid C string; the object is ours (O_EXCL) and unlinked at once.
            unsafe {
                if a(0) == "shm" {
                    let fd = libc::shm_open(
                        name.as_ptr(),
                        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                        0o600 as libc::c_uint,
                    );
                    if fd < 0 {
                        return 1;
                    }
                    libc::close(fd);
                    libc::shm_unlink(name.as_ptr());
                } else {
                    let sem = libc::sem_open(
                        name.as_ptr(),
                        libc::O_CREAT | libc::O_EXCL,
                        0o600 as libc::c_uint,
                        0 as libc::c_uint,
                    );
                    if sem == libc::SEM_FAILED {
                        return 1;
                    }
                    libc::sem_close(sem);
                    libc::sem_unlink(name.as_ptr());
                }
            }
            0
        }
        "proc-pidpath" => {
            let mut buf = [0u8; 4096];
            // SAFETY: buffer and its length.
            let r = unsafe { libc::proc_pidpath(1, buf.as_mut_ptr().cast(), buf.len() as u32) };
            i32::from(r <= 0)
        }
        "proc-all" => {
            let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL, 0];
            let mut len = 0usize;
            // SAFETY: size query only.
            let r = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    3,
                    core::ptr::null_mut(),
                    &mut len,
                    core::ptr::null_mut(),
                    0,
                )
            };
            i32::from(r != 0 || len == 0)
        }
        "resolve" => i32::from(!crate::hostprobe::resolves(a(1))),
        "allows" => i32::from(!crate::hostprobe::own_sandbox_allows(a(1))),
        "mach" => i32::from(!crate::hostprobe::mach_lookup(a(1))),
        "pref" => i32::from(!crate::hostprobe::preference_keys(a(1))),
        "roots" => match a(1).parse::<u32>() {
            Ok(d) if d < 3 => i32::from(crate::hostprobe::trust_roots(d) == 0),
            _ => 2,
        },
        "keychain" => i32::from(crate::hostprobe::keychain_search_status(a(1)) != 0),
        "ioprop" => i32::from(!crate::hostprobe::iokit_property(a(1), a(2))),
        "iorootprop" => i32::from(!crate::hostprobe::iokit_root_property(a(1))),
        "iosearch" => i32::from(!crate::hostprobe::iokit_search_property(a(1))),
        "nvram" => i32::from(crate::hostprobe::nvram_variables() == 0),
        "ioopen" => i32::from(!crate::hostprobe::iokit_open(a(1))),
        "iohid" => i32::from(!crate::hostprobe::iokit_open_hid(a(1))),
        // A confined process must be responsible for itself (the disclaim worked): then it has
        // none of the launcher's privacy (TCC) rights. Exit 0 only then: a control probe, so a
        // crash or any other failure fails the self-test. No TCC query at all: even the
        // preflight calls (AXIsProcessTrusted, CGPreflight*) list the asking program under
        // System Settings > Privacy (2026-10-19: lane probe binaries appeared there), and vmmate
        // never asks for Accessibility, Input Monitoring or Screen Recording.
        "own-responsibility" => {
            // SAFETY: plain queries; getpid cannot fail.
            let (me, responsible) = unsafe {
                let me = libc::getpid();
                (me, responsibility_get_pid_responsible_for_pid(me))
            };
            i32::from(responsible != me)
        }
        "escape" => {
            let Some(tok) = issue(a(1)) else { return 1 };
            // SAFETY: tok is a valid NUL-terminated token string.
            if unsafe { sandbox_extension_consume(tok.as_ptr()) } < 0 {
                return 1;
            }
            i32::from(std::fs::read(a(2)).is_err())
        }
        _ => 2,
    }
}

/// Read a file the guest could have written, refusing symlinks at the final component
/// and capping the size, so guest output can never redirect or flood the controller.
pub fn read_guest_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    // O_NONBLOCK: a FIFO planted there cannot block the open; only a regular file is read
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| Error::io(format!("open guest file {}", path.display()), e))?;
    if !f
        .metadata()
        .map_err(|e| Error::io("stat guest file", e))?
        .file_type()
        .is_file()
    {
        return Err(Error::PolicyViolation(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let len = f
        .metadata()
        .map_err(|e| Error::io("stat guest file", e))?
        .len();
    if len > max_bytes {
        return Err(Error::DiskQuota(format!(
            "{} is {len} bytes (cap {max_bytes})",
            path.display()
        )));
    }
    let mut buf = Vec::with_capacity(len as usize);
    f.take(max_bytes)
        .read_to_end(&mut buf)
        .map_err(|e| Error::io("read guest file", e))?;
    Ok(buf)
}

/// Write a controller-owned file and fsync it plus its directory (durable record writes).
/// Each write has its own temp name: two writers of one file never share one.
pub fn write_durable(path: &Path, bytes: &[u8]) -> Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let r = (|| {
        let mut f = std::fs::File::create(&tmp).map_err(|e| Error::io_path("create", &tmp, e))?;
        f.write_all(bytes)
            .map_err(|e| Error::io_path("write", &tmp, e))?;
        f.sync_all().map_err(|e| Error::io_path("fsync", &tmp, e))?;
        std::fs::rename(&tmp, path).map_err(|e| Error::io_path("rename", path, e))
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r?;
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Under the namespace the profile allows only the listed sysctl names: never the host's
    /// network state (net.*) or its name (kern.hostname); without it, everything as before.
    #[test]
    fn sysctl_allowlist_hides_the_hosts_network_and_name() {
        let r = sysctl_rule(true, false);
        assert!(
            r.contains("(deny sysctl-read)\n(allow sysctl-read ("),
            "{r}"
        );
        assert!(
            r.starts_with("(deny process-info*)\n(allow process-info* (target same-sandbox))\n")
        );
        assert!(!r.contains("kern.proc."));
        assert!(
            !r.contains("\"net.")
                && !r.contains("kern.hostname")
                && !r.contains("kern.nisdomainname")
        );
        assert!(
            r.contains("(sysctl-name-prefix \"hw.\")")
                && r.contains("(sysctl-name \"kern.ostype\")")
        );
        assert_eq!(sysctl_rule(false, false), "(allow sysctl-read)\n");
        assert_eq!(
            sysctl_rule(true, true),
            "(deny process-info*)\n(allow process-info* (target same-sandbox))\n(allow sysctl-read (with report))\n"
        );
        for n in SYSCTL_NAMES.iter().chain(SYSCTL_PREFIXES) {
            assert!(!n.starts_with("net.") && !n.starts_with("kern.hostname") && *n != "kern.");
        }
    }

    use super::*;

    /// Mach, IOKit and preferences: denied first, then the measured names; never the clipboard,
    /// FSEvents, configd, the DNS configuration, the privacy daemon, Apple events or Spotlight;
    /// only this environment's own wineserver ports.
    #[test]
    fn privacy_allowlists_leave_out_the_macs_secrets() {
        let r = privacy_rules(
            Path::new("/private/tmp/.wine-501/server-1000012-17a131af"),
            false,
            Default::default(),
        )
        .unwrap();
        for d in [
            "(deny mach-lookup)\n(allow mach-lookup\n",
            "(deny iokit-open*)\n",
            "(deny user-preference-read)\n(allow user-preference-read\n",
            "(iokit-property \"IOPlatformSerialNumber\")",
            "(iokit-property \"IOPlatformUUID\")",
            "(global-name \"/tmp/.wine-501/server-1000012-17a131af\")",
            "(global-name \"/private/tmp/.wine-501/server-1000012-17a131af\")",
            "(global-name \"wine-17a131af-msync\")",
            "(global-name \"com.apple.cache_delete.public\")",
        ] {
            assert!(r.contains(d), "{d}\n{r}");
        }
        // CacheDelete's query interface only, never its purge service
        assert!(
            !r.contains("(global-name \"com.apple.cache_delete\")"),
            "{r}"
        );
        // and no prefix rule that would open it (or any other cache_delete service)
        assert!(
            !r.lines()
                .any(|l| l.contains("global-name-prefix") && l.contains("cache_delete")),
            "{r}"
        );
        for leak in [
            "pasteboard",
            "FSEvents",
            "SystemConfiguration",
            "tccd",
            "appleevents",
            "spotlight",
            "mDNSResponder",
            "com.apple.finder",
            "\"wine-\"",
            "/server-\")",
        ] {
            assert!(!r.contains(leak), "{leak}\n{r}");
        }
        assert!(r.find("(deny mach-lookup)").unwrap() < r.find("(allow mach-lookup").unwrap());
        assert_eq!(
            privacy_rules(Path::new("/x"), true, Default::default())
                .unwrap()
                .matches("(with report)")
                .count(),
            4
        );
        assert!(
            privacy_rules(Path::new("/tmp/a\"b/server-1-2"), false, Default::default()).is_err()
        );
    }

    /// GameController's services only with both the controllers grant and the Game Mode
    /// switch; without the switch the profile is the same text as before it existed.
    #[test]
    fn gamemode_services_need_the_grant_and_the_switch() {
        use crate::grants::Capture;
        let dir = Path::new("/private/tmp/.wine-501/server-1-2");
        let names = |c: Capture| {
            let r = privacy_rules(dir, false, c).unwrap();
            GAMEMODE_MACH_NAMES
                .iter()
                .filter(|n| r.contains(&format!("  (global-name \"{n}\")\n")))
                .count()
        };
        let grant = Capture {
            controllers: true,
            ..Default::default()
        };
        assert_eq!(names(Capture::default()), 0);
        assert_eq!(names(grant), 0);
        assert_eq!(
            names(Capture {
                gamemode: true,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            names(Capture {
                gamemode: true,
                ..grant
            }),
            GAMEMODE_MACH_NAMES.len()
        );
        // without the grant the switch changes nothing; with it, only the two names are added
        assert_eq!(
            privacy_rules(dir, false, Capture::default()).unwrap(),
            privacy_rules(
                dir,
                false,
                Capture {
                    gamemode: true,
                    ..Default::default()
                }
            )
            .unwrap()
        );
        let on = privacy_rules(
            dir,
            false,
            Capture {
                gamemode: true,
                ..grant
            },
        )
        .unwrap();
        let stripped: String = on
            .lines()
            .filter(|l| !GAMEMODE_MACH_NAMES.iter().any(|n| l.contains(n)))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(stripped, privacy_rules(dir, false, grant).unwrap());
    }

    /// Capture devices only with the grant (design 1.4): the device operations, the privacy
    /// daemon and the capture services; in the measuring mode too.
    #[test]
    fn capture_devices_only_with_the_grant() {
        use crate::grants::Capture;
        let dir = Path::new("/private/tmp/.wine-501/server-1-2");
        for report in [false, true] {
            let none = privacy_rules(dir, report, Capture::default()).unwrap();
            assert!(
                none.contains("(deny device-microphone)\n(deny device-camera)\n"),
                "{none}"
            );
            assert!(!none.contains("tccd") && !none.contains("cmio") && !none.contains("camerad"));
        }
        let mic = privacy_rules(
            dir,
            false,
            Capture {
                mic: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(mic.contains("(allow device-microphone)\n(deny device-camera)\n"));
        assert!(mic.contains("\"com.apple.tccd\"") && !mic.contains("applecamerad"));
        let cam = privacy_rules(
            dir,
            false,
            Capture {
                camera: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(cam.contains("(deny device-microphone)\n(allow device-camera)\n"));
        assert!(cam.contains("\"com.apple.applecamerad\""));
        assert_eq!(
            Capture {
                mic: true,
                camera: true,
                ..Default::default()
            }
            .env_value(),
            "mic,camera"
        );
        assert_eq!(Capture::default().env_value(), "");
    }

    /// A Mac window's OpenGL drawable (winemac) opens: without these user clients the default
    /// framebuffer is undefined and desktop GL apps draw nothing (cine lane).
    #[test]
    fn desktop_gl_drawables_open() {
        let r = privacy_rules(
            Path::new("/private/tmp/.wine-501/server-1-2"),
            false,
            crate::grants::Capture::default(),
        )
        .unwrap();
        let allow = r.find("(allow iokit-open-user-client").unwrap();
        let end = allow + r[allow..].find("\n)").unwrap();
        for c in ["IOGPUGLDrawableUserClient", "IOGPUSurfaceMTL"] {
            let at = r
                .find(&format!("(iokit-user-client-class \"{c}\")"))
                .unwrap();
            assert!(allow < at && at < end, "{c}: {r}");
        }
    }

    /// The clipboard and game controllers only with their grants (design 1.5): the pasteboard
    /// service and the HID user client on external devices' classes; never in the default
    /// profile, and never the built-in HID classes.
    #[test]
    fn clipboard_and_controllers_only_with_the_grant() {
        use crate::grants::{Capture, Clipboard};
        let dir = Path::new("/private/tmp/.wine-501/server-1-2");
        let none = privacy_rules(dir, false, Capture::default()).unwrap();
        assert!(!none.contains("pasteboard") && !none.contains("IOHIDLibUserClient"));
        assert_eq!(Capture::default().devices_value(), "");
        for (clip, value) in [
            (Clipboard::In, "clipboard-in"),
            (Clipboard::Both, "clipboard"),
        ] {
            let c = Capture {
                clipboard: clip,
                ..Default::default()
            };
            let r = privacy_rules(dir, false, c).unwrap();
            assert!(
                r.contains("  (global-name \"com.apple.pasteboard.1\")\n"),
                "{r}"
            );
            assert!(!r.contains("IOHIDLibUserClient") && !r.contains("tccd"));
            // the device operations stay denied
            assert!(r.contains("(deny device-microphone)\n(deny device-camera)\n"));
            assert_eq!(c.devices_value(), value);
            assert_eq!(c.env_value(), "");
        }
        let c = Capture {
            controllers: true,
            ..Default::default()
        };
        let r = privacy_rules(dir, false, c).unwrap();
        assert!(!r.contains("pasteboard") && !r.contains("tccd"));
        let hid = "  (require-all (iokit-user-client-class \"IOHIDLibUserClient\")\n    (require-any \
                   (iokit-connection \"AppleUserHIDDevice\") (iokit-connection \"IOBluetoothHIDDriver\") \
                   (iokit-connection \"IOHIDUserDevice\")))\n";
        assert!(r.contains(hid), "{r}");
        // inside the iokit-open-user-client allow, after the deny
        let open = r.find("(deny iokit-open*)").unwrap();
        let allow = r.find("(allow iokit-open-user-client").unwrap();
        let at = r.find(hid).unwrap();
        assert!(open < allow && allow < at && at < r.find("(deny nvram*)").unwrap());
        for builtin in [
            "AppleHIDTransportHIDDevice",
            "AppleSPUHIDDevice",
            "IOHIDDevice\"",
        ] {
            assert!(!r.contains(builtin), "{builtin}");
        }
        assert_eq!(c.devices_value(), "controllers");
        assert_eq!(
            Capture {
                clipboard: Clipboard::In,
                controllers: true,
                ..Default::default()
            }
            .devices_value(),
            "clipboard-in,controllers"
        );
    }

    /// The COM install fixes' switches (MARTA, NDRTL, MSIREF, COSEC) reach every engine process
    /// explicitly, 1 by default, and a caller's VMMATE_<switch>=0 wins; MSIREF joined them in the all-on build.
    #[test]
    fn com_install_switches_are_explicit_and_default_on() {
        let root = std::env::temp_dir().join(format!("vmm-comsw-{}", std::process::id()));
        for d in ["env/drive_c", "engine", "server", "locks"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let sp = ConfinedSpawner::new(&spec(&root)).unwrap();
        let get = |e: &Vec<(OsString, OsString)>, k: &str| {
            e.iter()
                .filter(|(x, _)| x == k)
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };
        let one = |v: &str| vec![OsString::from(v)];
        let env = sp.child_env(&[]);
        for sw in ["MARTA", "NDRTL", "MSIREF", "COSEC"] {
            let m = crate::comcompat::MODULES
                .iter()
                .find(|m| m.switch == sw)
                .unwrap();
            let want = if crate::comcompat::wanted(m) {
                "1"
            } else {
                "0"
            };
            if vmmate_brand::var_os(&format!("VMMATE_{sw}")).is_none() {
                assert_eq!(want, "1", "{sw} on by default");
            }
            assert_eq!(get(&env, &format!("VMMATE_{sw}")), one(want), "{sw}");
            let k = format!("VMMATE_{sw}");
            let env = sp.child_env(&[(k.as_str(), OsStr::new("0"))]);
            assert_eq!(get(&env, &k), one("0"), "{k}=0");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The all-on build: VMMATE_AUDIO_LOWLAT reaches every engine process explicitly as 1 or 0
    /// (engine patch 0256 needs exactly 1), and a caller's VMMATE_AUDIO_LOWLAT=0 wins.
    #[test]
    fn audio_lowlat_is_explicit_and_default_on() {
        assert_eq!(lowlat_value(None), "1");
        assert_eq!(lowlat_value(Some("1")), "1");
        assert_eq!(lowlat_value(Some("0")), "0", "the kill switch");
        let root = std::env::temp_dir().join(format!("vmm-lowlat-{}", std::process::id()));
        for d in ["env/drive_c", "engine", "server", "locks"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let sp = ConfinedSpawner::new(&spec(&root)).unwrap();
        let get = |e: &Vec<(OsString, OsString)>, k: &str| {
            e.iter()
                .filter(|(x, _)| x == k)
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };
        let one = |v: &str| vec![OsString::from(v)];
        let want = lowlat_value(vmmate_brand::var("VMMATE_AUDIO_LOWLAT").ok().as_deref());
        let env = sp.child_env(&[]);
        assert_eq!(get(&env, "VMMATE_AUDIO_LOWLAT"), one(want));
        let env = sp.child_env(&[("VMMATE_AUDIO_LOWLAT", OsStr::new("0"))]);
        assert_eq!(get(&env, "VMMATE_AUDIO_LOWLAT"), one("0"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Lane flips: the GDI engine's switches reach every engine process explicitly, on by
    /// default (flip arm), and a caller's VMMATE_GDI=0 turns GDI_DC off too.
    #[test]
    fn gdi_switches_are_explicit_and_default_on() {
        let root = std::env::temp_dir().join(format!("vmm-gdisw-{}", std::process::id()));
        for d in ["env/drive_c", "engine", "server", "locks"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let sp = ConfinedSpawner::new(&spec(&root)).unwrap();
        let get = |e: &Vec<(OsString, OsString)>, k: &str| {
            e.iter()
                .filter(|(x, _)| x == k)
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };
        let one = |v: &str| vec![OsString::from(v)];
        let env = sp.child_env(&[]);
        for sw in ["GDI", "GDI_DC"] {
            let want = if crate::rustmods::switch_wanted(sw) {
                "1"
            } else {
                "0"
            };
            if vmmate_brand::var_os(&format!("VMMATE_{sw}")).is_none()
                && vmmate_brand::var_os("VMMATE_GDI").is_none()
                && vmmate_brand::var_os("VMMATE_FLIPS").is_none()
            {
                assert_eq!(want, "1", "{sw} flipped on by default");
            }
            assert_eq!(get(&env, &format!("VMMATE_{sw}")), one(want), "{sw}");
        }
        let env = sp.child_env(&[("VMMATE_GDI", OsStr::new("0"))]);
        assert_eq!(get(&env, "VMMATE_GDI"), one("0"));
        // a caller's lone GDI=0 turns the DC tables off too; its own GDI_DC still wins
        assert_eq!(get(&env, "VMMATE_GDI_DC"), one("0"));
        let env = sp.child_env(&[
            ("VMMATE_GDI", OsStr::new("0")),
            ("VMMATE_GDI_DC", OsStr::new("1")),
        ]);
        assert_eq!(get(&env, "VMMATE_GDI_DC"), one("1"));
        // bcrypt: CRYPTO off sends every export to Wine; a caller's kill list wins
        if !crate::rustmods::switch_wanted("CRYPTO")
            && vmmate_brand::var_os("VMMATE_BCRYPT_WINE").is_none()
        {
            let env = sp.child_env(&[]);
            assert_eq!(get(&env, "VMMATE_BCRYPT_WINE"), one("*"));
            let env = sp.child_env(&[("VMMATE_BCRYPT_WINE", OsStr::new("BCryptHash"))]);
            assert_eq!(get(&env, "VMMATE_BCRYPT_WINE"), one("BCryptHash"));
        }
        // BC2: the default-on scope is AES and hashes; a caller's own _SERVE wins
        if crate::rustmods::crypto_scope() == Some("aes,hash")
            && vmmate_brand::var_os("VMMATE_BCRYPT_SERVE").is_none()
        {
            let env = sp.child_env(&[]);
            assert_eq!(get(&env, "VMMATE_BCRYPT_SERVE"), one("aes,hash"));
            assert_eq!(
                get(&env, "VMMATE_BCRYPT_WINE"),
                Vec::<OsString>::new(),
                "on: no kill list"
            );
            let env = sp.child_env(&[("VMMATE_BCRYPT_SERVE", OsStr::new("all"))]);
            assert_eq!(get(&env, "VMMATE_BCRYPT_SERVE"), one("all"));
        }
        // the controller's VMMATE_GDI=0 turns the DC tables off too (rustmods::switch_wanted);
        // a test can only check the rule when the runner's environment leaves both unset
        if vmmate_brand::var_os("VMMATE_GDI_DC").is_none() {
            let dc = crate::rustmods::switch_wanted("GDI_DC");
            let gdi_off = vmmate_brand::var_os("VMMATE_GDI").is_some_and(|v| v == "0");
            if gdi_off {
                assert!(!dc, "VMMATE_GDI=0 covers GDI_DC");
            }
        }
        // MoltenVK's submit mode (G-VK arm c) reaches the engine as the controller has it, 0 or 1
        // only; no other MVK_ variable does
        let env = sp.child_env(&[]);
        let mvk = std::env::var_os(MVK_SYNC_SUBMITS).filter(|v| v == "0" || v == "1");
        assert_eq!(
            get(&env, MVK_SYNC_SUBMITS),
            mvk.into_iter().collect::<Vec<_>>()
        );
        assert!(
            env.iter()
                .all(|(k, _)| k == MVK_SYNC_SUBMITS || !k.to_string_lossy().starts_with("MVK_")),
            "one MVK_ variable"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A secret never reaches a confined process, whether the caller passes it or the
    /// spec carries it as one of its values.
    #[test]
    fn child_env_never_carries_a_secret() {
        let root = std::env::temp_dir().join(format!("vmm-envscrub-{}", std::process::id()));
        for d in ["env/drive_c", "engine", "server", "locks"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let sp = ConfinedSpawner::new(&spec(&root)).unwrap();
        let env = sp.child_env(&[
            ("FAKE_API_KEY", OsStr::new("planted")),
            ("CAPY_API_KEY", OsStr::new("planted")),
            ("GH_TOKEN", OsStr::new("planted")),
            ("K", OsStr::new("v")),
        ]);
        assert!(
            env.iter().all(|(k, _)| !vmmate_envscrub::is_secret(k)),
            "{:?}",
            env.iter().map(|(k, _)| k).collect::<Vec<_>>()
        );
        assert!(env.iter().any(|(k, v)| k == "K" && v == "v"));
        assert!(env.iter().any(|(k, _)| k == "PATH" || k == "HOME"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// VMMATE_CAPTURE, VMMATE_DEVICES, and VMMATE_ROOTS_FILE are always the controller's values,
    /// whatever the caller's or the engine's environment says.
    #[test]
    fn capture_value_is_the_controllers() {
        let root = std::env::temp_dir().join(format!("vmm-capval-{}", std::process::id()));
        for d in ["env/drive_c", "engine", "server", "locks"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let mut sp_spec = spec(&root);
        let none = ConfinedSpawner::new(&sp_spec).unwrap();
        let env = none.child_env(&[("VMMATE_CAPTURE", OsStr::new("mic,camera"))]);
        let get = |e: &Vec<(OsString, OsString)>, k: &str| {
            e.iter()
                .filter(|(x, _)| x == k)
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(get(&env, "VMMATE_CAPTURE"), vec![OsString::from("")]);
        assert_eq!(get(&env, "VMMATE_DEVICES"), vec![OsString::from("")]);
        let env = none.child_env(&[("VMMATE_DEVICES", OsStr::new("clipboard,controllers"))]);
        assert_eq!(get(&env, "VMMATE_DEVICES"), vec![OsString::from("")]);
        // The trust roots file (hostroots.rs), the same way: none here, so empty (no roots, never
        // the Security framework) whatever the caller passes ...
        let env = none.child_env(&[("VMMATE_ROOTS_FILE", OsStr::new("/etc/ssl/cert.pem"))]);
        assert_eq!(get(&env, "VMMATE_ROOTS_FILE"), vec![OsString::from("")]);
        // ... and the controller's file when the profile holds one (readable, never writable)
        let roots = root.join("roots.pem");
        std::fs::write(&roots, b"x").unwrap();
        let mut with_roots = sp_spec.clone();
        with_roots.read_only = vec![(crate::hostroots::ENV, roots.clone())];
        let env = ConfinedSpawner::new(&with_roots)
            .unwrap()
            .child_env(&[("VMMATE_ROOTS_FILE", OsStr::new("/etc/ssl/cert.pem"))]);
        let roots = real_path(&roots);
        assert_eq!(
            get(&env, "VMMATE_ROOTS_FILE"),
            vec![roots.as_os_str().to_os_string()]
        );
        let (read, write) = with_roots
            .render()
            .unwrap()
            .split_once("(allow file-write*")
            .map(|(r, w)| (r.to_string(), w.to_string()))
            .unwrap();
        let lit = format!("(literal \"{}\")", roots.display());
        assert!(read.contains(&lit) && !write.contains(&lit));
        // securityd (keychains) is never in the profile
        assert!(!read.contains("SecurityServer") && !write.contains("SecurityServer"));
        sp_spec.capture = crate::grants::Capture {
            mic: true,
            clipboard: crate::grants::Clipboard::In,
            ..Default::default()
        };
        let mic = ConfinedSpawner::new(&sp_spec).unwrap().child_env(&[
            ("VMMATE_CAPTURE", OsStr::new("camera")),
            ("VMMATE_DEVICES", OsStr::new("controllers")),
        ]);
        assert_eq!(get(&mic, "VMMATE_CAPTURE"), vec![OsString::from("mic")]);
        assert_eq!(
            get(&mic, "VMMATE_DEVICES"),
            vec![OsString::from("clipboard-in")]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn child_env_has_no_duplicate_keys() {
        let root = std::env::temp_dir().join(format!("vmm-uniqenv-{}", std::process::id()));
        for d in ["env/drive_c", "engine", "server", "locks"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let sp = ConfinedSpawner::new(&spec(&root)).unwrap();
        let env = sp.child_env(&[
            ("VMMATE_GDI", OsStr::new("0")),
            ("VMMATE_GDI", OsStr::new("0")),
            ("VMMATE_AUDIO_LOWLAT", OsStr::new("0")),
            ("VMMATE_CAPTURE", OsStr::new("mic")),
            ("VMMATE_DEVICES", OsStr::new("clipboard")),
            ("VMMATE_ROOTS_FILE", OsStr::new("/etc/ssl/cert.pem")),
            ("VMMATE_CUSTOM", OsStr::new("a")),
            ("VMMATE_CUSTOM", OsStr::new("b")),
            ("PATH", OsStr::new("/usr/bin")),
        ]);
        let mut seen = std::collections::BTreeSet::new();
        for (k, _) in &env {
            assert!(seen.insert(k.clone()), "duplicate key in child_env: {k:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Mapped grants (design 2.3): the grants' allows, then their denies, then the
    /// environment's own allows, in this order; none of it without grants.
    #[test]
    fn grant_rules_come_in_their_fixed_order() {
        let root = std::env::temp_dir().join(format!("vmm-grantrules-{}", std::process::id()));
        for d in ["env/drive_c", "engine", "server", "locks", "ro", "rw"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let mut sp = spec(&root);
        assert!(!sp.render().unwrap().contains("(deny file-link"));
        sp.grants = vec![
            crate::mapped::Active {
                path: real_path(&root.join("ro")),
                rw: false,
                mount: "D:".into(),
            },
            crate::mapped::Active {
                path: real_path(&root.join("rw")),
                rw: true,
                mount: "E:".into(),
            },
        ];
        let p = sp.render().unwrap();
        let ro = real_path(&root.join("ro")).display().to_string();
        let rw = real_path(&root.join("rw")).display().to_string();
        let at = |needle: &str| p.find(needle).unwrap_or_else(|| panic!("{needle}\n{p}"));
        let order = [
            at(&format!(
                "(allow file-read* (subpath \"{ro}\") (subpath \"{rw}\"))"
            )),
            at(&format!("(allow file-write* (subpath \"{rw}\"))")),
            at("(deny file-link"),
            at("[aA][pP][pP]"),
            at("(deny file-write-mode"),
            at("(deny file-write-xattr (xattr \"com.apple.quarantine\")"),
            at("[sS][sS][hH]"),
            at("(allow file-read*\n"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{p}");
        // the read-only grant is never writable
        assert!(!p.contains(&format!("(allow file-write* (subpath \"{ro}\")")));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn share(path: &Path) -> crate::mapped::Active {
        crate::mapped::Active {
            path: path.to_path_buf(),
            rw: true,
            mount: "D:".into(),
        }
    }

    /// macOS's volumes and the automounts are refused right after the import, in contents and in
    /// metadata, and only rules for our own folders follow that open anything there.
    #[test]
    fn system_volumes_and_automounts_are_refused_before_our_own_folders() {
        // (never looked at: a grant's path is taken as it is)
        let shared = Path::new("/System/Volumes/Data/home/me/share");
        let mut s = spec(Path::new("/private/tmp/vmm-test"));
        s.grants = vec![share(shared)];
        let p = s.render().unwrap();
        assert!(
            p.starts_with(
                "(version 1)\n(deny default)\n(import \"system.sb\")\n\
                 (deny file-read* file-test-existence (subpath \"/System/Volumes\") \
                 (subpath \"/home\") (subpath \"/net\"))\n\
                 (allow file-read* file-test-existence \
                 (subpath \"/System/Volumes/Data/System/Library\") \
                 (subpath \"/System/Volumes/Preboot/Cryptexes\"))\n"
            ),
            "{p}"
        );
        let at = |needle: &str| p.find(needle).unwrap_or_else(|| panic!("{needle}\n{p}"));
        let names =
            at("(subpath \"/System/Volumes\") (subpath \"/home\") (subpath \"/net\") (subpath \"");
        assert!(names > at("(allow file-read-metadata)\n"), "{p}");
        assert!(
            at("(allow file-read* (subpath \"/System/Volumes/Data/home/me/share\")") > names,
            "{p}"
        );
        // nothing opens all of /System again
        assert!(!p.contains("  (subpath \"/System\")\n"), "{p}");
        assert!(p.contains(
            "  (require-all (subpath \"/System\") (require-not (subpath \"/System/Volumes\")))\n  \
             (subpath \"/System/Volumes/Preboot/Cryptexes\")\n"
        ));
        // every allow that names a volume: macOS's two folders, ours, the share
        for l in p.lines().filter(|l| !l.starts_with("(deny ")) {
            for w in l.split("(subpath \"/System/Volumes").skip(1) {
                let rest = w.split('"').next().unwrap();
                assert!(
                    [
                        "",
                        "/Preboot/Cryptexes",
                        "/Data/System/Library",
                        "/Data/home/me/share"
                    ]
                    .contains(&rest)
                        || rest.starts_with("/Data/private/")
                        || rest.starts_with("/Data/Applications/"),
                    "{rest:?} in {l}"
                );
                assert!(!rest.is_empty() || l.contains("(require-not "), "{l}");
            }
        }
    }

    #[test]
    fn the_home_link_opens_only_for_a_home_or_folder_on_its_mount() {
        let me = PathBuf::from("/Users/me");
        assert_eq!(home_link_rule([&me], [&me]).unwrap(), "");
        let mount = PathBuf::from("/System/Volumes/Data/home");
        assert_eq!(home_link_rule([], [&mount]).unwrap(), "");
        assert_eq!(
            home_link_rule([&mount.join("me/env")], [&mount, &mount.join("me")]).unwrap(),
            "(allow file-read-metadata file-test-existence (literal \"/home\") \
             (subpath \"/home/me/env\") (literal \"/home/me\"))\n"
        );
    }

    /// Whether `argv` succeeds under `profile` (the real sandbox).
    #[allow(
        clippy::disallowed_methods,
        reason = "a system tool under the profile being tested"
    )]
    fn runs_under(profile: &str, argv: &[&str]) -> bool {
        Command::new(SANDBOX_EXEC)
            .args(["-p", profile])
            .args(argv)
            .stdin(Stdio::null())
            .output()
            .unwrap()
            .status
            .success()
    }

    /// The rendered rules under the real sandbox, with a folder of the test in the data volume's
    /// place (nobody but root makes folders on the real one, and a look at the real `/home`
    /// could ask the person): `home`, `mnt` and a folder of `/etc/synthetic.conf` are closed;
    /// macOS's library, an environment below `home` and a shared folder work.
    #[test]
    fn folders_on_system_volumes_are_closed_and_ours_there_work() {
        let top = std::env::temp_dir().join(format!("vmm-datavol-{}", new_id_for_test()));
        for d in [
            "home/me/env",
            "home/other",
            "mnt",
            "synth",
            "share",
            "System/Library",
        ] {
            let d = top.join("vol/Data").join(d);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("f"), b"x").unwrap();
        }
        // macOS's other volumes, one it may add later, and links into them
        let id = "vol/Preboot/00000000-0000-0000-0000-000000000000";
        let closed = [
            &format!("{id}/var/db"),
            &format!("{id}/Library/Preferences"),
            &format!("{id}/PreLoginData"),
            "vol/Preboot/staging",
            "vol/Hardware/FactoryData",
            "vol/Update/SFR",
            "vol/iSCPreboot/LocalPolicy",
            "vol/Later",
        ];
        for d in closed.into_iter().chain(["vol/Preboot/Cryptexes/OS"]) {
            std::fs::create_dir_all(top.join(d)).unwrap();
            std::fs::write(top.join(d).join("f"), b"x").unwrap();
        }
        let top = real_path(&top);
        let data = top.join("vol/Data");
        for (link, to) in [("facts", closed[4]), ("OS", "vol/Preboot/Cryptexes/OS")] {
            std::os::unix::fs::symlink(top.join(to), top.join(link)).unwrap();
        }
        std::os::unix::fs::symlink(data.join("home"), top.join("home")).unwrap();
        let mut s = spec(&data.join("home/me"));
        s.grants = vec![share(&data.join("share"))];
        let t = top.display().to_string();
        // the test's folder holds the volumes, and its parent what system.sb opens
        let stand_in = |p: &str| {
            p.replace(SYSTEM_VOLUMES, &format!("{t}/vol"))
                .replace("\"/home\"", &format!("\"{t}/home\""))
                .replace(
                    "(require-all (subpath \"/System\")",
                    &format!("(require-all (subpath \"{t}\")"),
                )
        };
        let import = "(import \"system.sb\")\n";
        let system = format!("{import}(allow file-read* file-test-existence (subpath \"{t}\"))\n");
        let p = stand_in(&s.render().unwrap()).replace(import, &system);
        let at = |f: &str| format!("{t}/{f}");
        let (cat, ls, test, touch) = ("/bin/cat", "/bin/ls", "/bin/test", "/usr/bin/touch");
        let on_data = [
            "vol/Data/home/other",
            "vol/Data/mnt",
            "vol/Data/synth",
            "home/other",
        ];
        for d in closed.into_iter().chain(on_data).chain(["facts/"]) {
            let (d, f) = (at(d), at(&format!("{d}/f")));
            assert!(!runs_under(&p, &[cat, &f]), "contents: {f}\n{p}");
            assert!(!runs_under(&p, &[ls, &d]), "listing: {d}");
            assert!(!runs_under(&p, &[ls, "-ld", &d]), "metadata: {d}");
            assert!(!runs_under(&p, &[test, "-r", &f]), "existence: {f}");
        }
        for d in ["vol", "vol/Data", "vol/Preboot"] {
            assert!(!runs_under(&p, &[ls, &at(d)]), "listing: {d}");
            assert!(runs_under(&p, &[ls, "-ld", &at(d)]), "on the way: {d}");
        }
        // another spelling of a closed folder
        assert!(!runs_under(&p, &[cat, &at("VOL/hardware/factorydata/F")]));
        assert!(!runs_under(&p, &[ls, "-ld", &at("home")]));
        assert!(!runs_under(&p, &[touch, &at("vol/Data/mnt/new")]));
        for d in [
            "vol/Data/System/Library",
            "vol/Data/home/me/env",
            "vol/Data/share",
            "vol/Preboot/Cryptexes",
            "vol/Preboot/Cryptexes/OS",
            "OS/",
        ] {
            if d == "vol/Preboot/Cryptexes" {
                assert!(runs_under(&p, &[ls, "-l", &at(d)]), "{d}");
                continue;
            }
            assert!(runs_under(&p, &[cat, &at(&format!("{d}/f"))]), "{d}\n{p}");
            assert!(runs_under(&p, &[ls, "-l", &at(d)]), "{d}");
        }
        for f in ["vol/Data/home/me/env/new", "vol/Data/share/new"] {
            assert!(runs_under(&p, &[touch, &at(f)]), "{f}");
        }
        // a home on the mount: the environment also by its path through the link
        let mount = Path::new(DATA_VOLUME).join("home");
        let link = home_link_rule([&mount.join("me/env")], [&mount.join("me")]).unwrap();
        let link = link.replace("\"/home", &format!("\"{t}/home"));
        let through = at("home/me/env/f");
        assert!(!runs_under(&p, &[cat, &through]));
        assert!(runs_under(&format!("{p}{link}"), &[cat, &through]));
        assert!(!runs_under(
            &format!("{p}{link}"),
            &[cat, &at("home/other/f")]
        ));
        // the refusal is what closes them
        let rules = stand_in(&system_volume_rules());
        assert!(p.contains(&rules));
        assert!(runs_under(
            &p.replace(&rules, ""),
            &[cat, &at("vol/Data/mnt/f")]
        ));
        let _ = std::fs::remove_dir_all(&top);
    }

    /// The real data volume, by names only: its own folder does not list, a name of the test and
    /// the second spelling of `/Users` are refused.
    #[test]
    fn the_real_data_volume_does_not_list() {
        let root = std::env::temp_dir().join(format!("vmm-datavol-real-{}", new_id_for_test()));
        std::fs::create_dir_all(root.join("env")).unwrap();
        let p = spec(&root).render().unwrap();
        let ls = "/bin/ls";
        assert!(runs_under(&p, &[ls, "/System/Library/Fonts"]), "{p}");
        assert!(runs_under(
            &p,
            &[ls, &format!("{DATA_VOLUME}/System/Library")]
        ));
        assert!(!runs_under(&p, &[ls, DATA_VOLUME]));
        assert!(!runs_under(&p, &[ls, &format!("{DATA_VOLUME}/Users")]));
        assert!(!runs_under(&p, &[ls, "/Users"]));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The real volumes of this Mac, by names and one file about macOS itself: macOS's libraries
    /// read, also through `/System/Cryptexes`; everything else there is refused, also through the
    /// link `/System/Library` has into it.
    #[test]
    fn the_real_system_volumes_are_closed_except_macos_libraries() {
        let root = std::env::temp_dir().join(format!("vmm-sysvol-real-{}", new_id_for_test()));
        std::fs::create_dir_all(root.join("env")).unwrap();
        let p = spec(&root).render().unwrap();
        let names = |d: &str| -> Vec<String> {
            let all = std::fs::read_dir(d).into_iter().flatten().flatten();
            all.map(|e| e.path().display().to_string()).collect()
        };
        let (ls, test) = ("/bin/ls", "/bin/test");
        for open in [CRYPTEXES, "/System/Cryptexes/OS/", "/System/Cryptexes/App/"] {
            if Path::new(open).is_dir() {
                assert!(runs_under(&p, &[ls, "-l", open]), "{open}\n{p}");
            }
        }
        let preboot = format!("{SYSTEM_VOLUMES}/Preboot");
        for on_the_way in [SYSTEM_VOLUMES, &preboot] {
            assert!(!runs_under(&p, &[ls, on_the_way]), "{on_the_way}");
            assert!(runs_under(&p, &[ls, "-ld", on_the_way]), "{on_the_way}");
        }
        let mut closed: Vec<String> = names(SYSTEM_VOLUMES);
        closed.retain(|d| d != DATA_VOLUME && *d != preboot);
        assert!(!closed.is_empty());
        for id in names(&preboot).into_iter().filter(|d| d != CRYPTEXES) {
            let version = format!("{id}/restore/SystemVersion.plist");
            if std::fs::read(&version).is_ok() {
                assert!(!runs_under(&p, &["/bin/cat", &version]), "{version}");
            }
            closed.extend(names(&id));
            closed.push(id);
        }
        closed.push("/System/Library/Caches/com.apple.factorydata/".into());
        for d in closed.iter().filter(|d| Path::new(d).exists()) {
            assert!(!runs_under(&p, &[ls, d]), "listing: {d}");
            assert!(!runs_under(&p, &[ls, "-ld", d]), "metadata: {d}");
            assert!(!runs_under(&p, &[test, "-e", d]), "existence: {d}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A shared folder on an external disk: opened after the refusals, which name neither it nor
    /// `/Volumes` for its contents, in both spellings.
    #[test]
    fn a_share_on_an_external_disk_stays_open() {
        let mut s = spec(Path::new("/private/tmp/vmm-test"));
        let dir = "/Volumes/My Disk/share";
        s.grants = vec![share(Path::new(dir))];
        let p = s.render().unwrap();
        let last_refusal = p.find(&format!(
            "(subpath \"{SYSTEM_VOLUMES}\") (subpath \"/home\") (subpath \"/net\") ("
        ));
        let last_refusal = last_refusal.unwrap_or_else(|| panic!("{p}"));
        for (rule, name) in [
            ("(allow file-read* ", format!("(subpath \"{dir}\")")),
            ("(allow file-write* ", format!("(subpath \"{dir}\")")),
            (
                "(allow file-read-metadata file-test-existence",
                format!("(subpath \"{dir}\")"),
            ),
            (
                "(allow file-read-metadata file-test-existence",
                "(literal \"/Volumes/My Disk\")".into(),
            ),
            (
                "(allow file-read-metadata file-test-existence",
                format!("(subpath \"{DATA_VOLUME}{dir}\")"),
            ),
        ] {
            let (mut at, mut found) = (0, false);
            for l in p.split_inclusive('\n') {
                found |= at > last_refusal && l.starts_with(rule) && l.contains(&name);
                at += l.len();
            }
            assert!(found, "{rule} {name}\n{p}");
        }
        // the only refusals of reading there: the general one of names, before the share's rules
        for l in p.lines().filter(|l| l.starts_with("(deny file-read")) {
            assert!(
                !l.contains("(subpath \"/Volumes") || l.starts_with("(deny file-read-metadata "),
                "{l}"
            );
        }
        assert!(
            !home_link_rule([&PathBuf::from(dir)], [])
                .unwrap()
                .contains("Disk")
        );
    }

    /// VMMate installed in `/Applications`, which is on the data volume too: its engine reads
    /// under both spellings, and the folder itself and other apps stay closed.
    #[test]
    fn an_engine_in_applications_reads_and_its_neighbours_do_not() {
        let root = std::env::temp_dir().join(format!("vmm-datavol-apps-{}", new_id_for_test()));
        std::fs::create_dir_all(root.join("env")).unwrap();
        let mut s = spec(&root);
        s.engine_root = PathBuf::from("/Applications/VMMate.app/Contents/SharedSupport/engine");
        let engine = s.engine_root.display().to_string();
        let p = s.render().unwrap();
        let at = |needle: &str| p.find(needle).unwrap_or_else(|| panic!("{needle}\n{p}"));
        assert!(at(&format!("  (subpath \"{engine}\")\n")) > at(&system_volume_rules()));
        for kind in [
            format!("(subpath \"{DATA_VOLUME}{engine}\")"),
            format!("(literal \"{DATA_VOLUME}/Applications/VMMate.app\")"),
            "(literal \"/Applications/VMMate.app\")".into(),
        ] {
            assert!(p.contains(&kind), "{kind}\n{p}");
        }
        assert!(!p.contains("(subpath \"/Applications\")"), "{p}");
        // the real sandbox, with apps installed on this Mac in the engine's place
        let info = "Contents/Info.plist";
        let apps: Vec<PathBuf> = std::fs::read_dir("/Applications")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .filter(|a| a.extension().is_some_and(|x| x == "app") && a.join(info).is_file())
            .take(2)
            .collect();
        if let [engine, other] = &apps[..] {
            s.engine_root = engine.clone();
            let p = s.render().unwrap();
            let cat = |f: PathBuf| runs_under(&p, &["/bin/cat", f.to_str().unwrap()]);
            assert!(cat(engine.join(info)), "{engine:?}\n{p}");
            let spelled = |a: &Path| Path::new(DATA_VOLUME).join(a.strip_prefix("/").unwrap());
            assert!(cat(spelled(engine).join(info)), "{engine:?}\n{p}");
            assert!(!cat(other.join(info)), "{other:?}");
            assert!(!cat(spelled(other).join(info)), "{other:?}");
            assert!(!runs_under(&p, &["/bin/ls", "/Applications"]));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    fn spec(root: &Path) -> ProfileSpec {
        ProfileSpec {
            engine_root: PathBuf::from("/Applications/CrossOver.app"),
            env_root: root.join("env"),
            server_dir: PathBuf::from("/tmp/.wine-501/server-100000d-b6c9f60"),
            lock_dir: PathBuf::from("/tmp/locks"),
            guest_dir: Some(root.join("guest")),
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: None,
            devices: vec![],
            capture: Default::default(),
            grants: Default::default(),
        }
    }

    /// fix-ctl (review S3): POSIX shm and semaphores are filtered by name (vmmate's own only).
    #[test]
    fn posix_ipc_is_limited_to_vmmates_names() {
        let root = std::env::temp_dir().join(format!("vmm-ipcnames-{}", std::process::id()));
        std::fs::create_dir_all(root.join("env")).unwrap();
        let p = spec(&root).render().unwrap();
        assert!(!p.contains("(allow ipc-posix-shm* ipc-posix-sem*)"), "{p}");
        assert!(p.contains("(allow ipc-posix-shm* (ipc-posix-name-prefix \"/mvg\"))"));
        assert!(
            !p.contains("ipc-posix-sem"),
            "no semaphore names are allowed"
        );
        // the boundary counters' object (vmmate-bstats unix.rs) is one of them: under any other
        // name every controller-launched process logged "cannot open the boundary counters" (PT2)
        assert!(
            vmmate_bstats::unix::SHM_PREFIX.starts_with(IPC_PREFIX.as_bytes()),
            "the boundary counters' shm name must start with {IPC_PREFIX}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// fix-ctl (review S4): a profile may write only its own environment's bottle lock, never
    /// another environment's.
    #[test]
    fn only_this_environments_bottle_lock_is_writable() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("vmm-bottlelock-{}", std::process::id()));
        std::fs::create_dir_all(root.join("env")).unwrap();
        let m = std::fs::metadata(root.join("env")).unwrap();
        let p = spec(&root).render().unwrap();
        let own = format!(
            "(literal \"/private/tmp/locks/bottle-{:x}-{:x}.lock\")",
            m.dev(),
            m.ino()
        );
        assert!(p.contains(&own), "{p}");
        assert!(
            !p.contains("bottle-[0-9a-f]"),
            "no rule for every environment's locks"
        );
        // a prefix that does not exist: no lock rule at all
        let p = spec(&root.join("missing")).render().unwrap();
        assert!(!p.contains("bottle-"), "{p}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Containment: only a host's profile carries the freeze rules, and they come last (later
    /// rules win in SBPL: the fork deny over `(allow process-fork)`, the trigger's allow with its
    /// flag over the home folders' metadata deny).
    #[test]
    fn host_profiles_end_with_the_freeze_rules() {
        let root = std::env::temp_dir().join(format!("vmm-freezerules-{}", std::process::id()));
        std::fs::create_dir_all(root.join("env")).unwrap();
        std::fs::create_dir_all(root.join("libexec")).unwrap();
        let host = root.join("libexec").join("envhost-0123");
        std::fs::write(&host, b"").unwrap();
        let plain = spec(&root).render().unwrap();
        assert!(!plain.contains(FREEZE_FLAG), "{plain}");
        let mut s = spec(&root);
        s.host_exe = Some(host.clone());
        let p = s.render().unwrap();
        let trigger = freeze_trigger(&real_path(&host));
        let tail = format!(
            "(deny process-fork (state-flag \"{FREEZE_FLAG}\"))\n\
             (allow file-read-metadata (literal \"{}\") (with enable-state-flag \"{FREEZE_FLAG}\"))\n",
            trigger.display()
        );
        let at = p.find(&tail).unwrap_or_else(|| panic!("{p}"));
        assert!(at > p.find("(allow process-fork)").unwrap());
        assert!(
            at > p
                .find("(deny file-read-metadata (subpath \"/Users\")")
                .unwrap()
        );
        let rest = &p[at + tail.len()..];
        let deny = |id: &str| {
            format!(
                "(deny signal (require-all (target-signing-identifier \"{id}\") \
                 (require-not (target self))))\n"
            )
        };
        // (the host copies' fixed identifier is always protected, TP1)
        let host = deny(crate::envhost::HOST_IDENTIFIER);
        match own_signing_identifier() {
            Some(id) if id != crate::envhost::HOST_IDENTIFIER => assert_eq!(rest, deny(id) + &host),
            _ => assert_eq!(rest, host),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn freeze_rules_refuse_unsafe_identifiers_and_name_the_trigger() {
        let h = Path::new("/Users/x/.vmmate/libexec/envhost-0123");
        assert_eq!(
            freeze_trigger(h),
            Path::new("/Users/x/.vmmate/libexec/freeze-trigger")
        );
        assert!(freeze_rules(h, Some("a\" (allow default) \"")).is_err());
        assert!(
            freeze_rules(h, Some("vmmate-0123"))
                .unwrap()
                .contains("(target-signing-identifier \"vmmate-0123\")")
        );
        // without the controller's identifier only the host copies' fixed one is protected (TP1)
        let none = freeze_rules(h, None).unwrap();
        assert_eq!(none.matches("(deny signal").count(), 1, "{none}");
        assert!(none.contains(&format!(
            "(target-signing-identifier \"{}\")",
            crate::envhost::HOST_IDENTIFIER
        )));
        // this test binary is linker-signed: it has an identifier
        assert!(own_signing_identifier().is_some_and(|s| !s.is_empty()));
    }

    #[test]
    fn the_freeze_trigger_is_made_once_and_must_be_a_file() {
        let root = std::env::temp_dir().join(format!("vmm-trigger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        let t = ensure_freeze_trigger(&root.join("a").join("envhost-1")).unwrap();
        assert!(t.is_file());
        assert_eq!(
            ensure_freeze_trigger(&root.join("a").join("envhost-2")).unwrap(),
            t
        );
        std::os::unix::fs::symlink("/etc/hosts", root.join("b").join("freeze-trigger")).unwrap();
        assert!(ensure_freeze_trigger(&root.join("b").join("envhost-1")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn x86_tc_secret_is_per_environment_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("vmmate-tckey-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("envs/a")).unwrap();
        std::fs::create_dir_all(home.join("envs/b")).unwrap();
        let a = x86_tc_secret(&home, &home.join("envs/a")).unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        // stable for the environment, different for another (a clone's path differs)
        assert_eq!(x86_tc_secret(&home, &home.join("envs/a")).unwrap(), a);
        assert_ne!(x86_tc_secret(&home, &home.join("envs/b")).unwrap(), a);
        // forgotten (destroy, reset): the environment made again at the path gets a new one
        remove_x86_tc_secret(&home, &home.join("envs/a"));
        let a2 = x86_tc_secret(&home, &home.join("envs/a")).unwrap();
        assert_ne!(a2, a);
        // no temporaries left behind
        assert!(
            std::fs::read_dir(home.join("tc-keys"))
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with(".tmp-"))
        );
        let dir = home.join("tc-keys");
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(files.len(), 2);
        for f in &files {
            assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        // a key file someone made readable, or of the wrong size, or a link: refused
        let f = files[0].path();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        let env_of = |p: &Path| {
            ["a", "b"]
                .into_iter()
                .map(|e| home.join("envs").join(e))
                .find(|e| {
                    let h = crate::util::sha256_hex(std::os::unix::ffi::OsStrExt::as_bytes(
                        real_path(e).as_os_str(),
                    ));
                    p.file_name().unwrap().to_string_lossy() == h[..32]
                })
                .unwrap()
        };
        let e = env_of(&f);
        assert!(x86_tc_secret(&home, &e).is_err());
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&f, b"short").unwrap();
        assert!(x86_tc_secret(&home, &e).is_err());
        std::fs::remove_file(&f).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", &f).unwrap();
        assert!(x86_tc_secret(&home, &e).is_err());
        // a group-readable key directory: refused
        std::fs::remove_file(&f).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(x86_tc_secret(&home, &e).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn engine_kill_switches_pass_through_with_digits_only() {
        for k in [
            "VMMATE_SRV_QOS",
            "VMMATE_WINESERVER_QOS",
            "VMMATE_PTID_SHIFT",
            "VMMATE_RENDER_QOS",
            "VMMATE_NT_UNFAIR_LOCK",
            "VMMATE_QPC_USER",
            "VMMATE_HANDLEMIRROR",
            "VMMATE_ANON_SHM",
            "VMMATE_SPAWN_FORK",
            "VMMATE_VFS",
            "VMMATE_UXTHEME_EAGER",
            "VMMATE_D2DGEOM",
            "VMMATE_D2D_LIST_BOUNDS",
            "VMMATE_ICON_POOL",
            "VMMATE_NDRTL",
            "VMMATE_MARTA",
            "VMMATE_COSEC",
            "VMMATE_MSIREF",
            "VMMATE_FAUDIO_NATIVE",
            "VMMATE_KUSER_TICK_LEEWAY_MS",
            "VMMATE_STATS_LINE",
            "VMMATE_RUST_VM_NOLOCK",
            "VMMATE_RUST_VM_SIGDEFER",
            "VMMATE_COM_REGEVENT",
            "VMMATE_DIRBULK",
            "VMMATE_LIB_BATCH",
            "VMMATE_IO_POOL",
            "VMMATE_NPIPE_INPROC",
            "VMMATE_IMG_CARRIER",
            "VMMATE_IDLE_UNPARK",
        ] {
            assert!(passes_through_digits(k, OsStr::new("0")), "{k}=0 passes");
            assert!(passes_through_digits(k, OsStr::new("1")), "{k}=1 passes");
            for v in ["", "off", "0;x", "1234567", "-1"] {
                assert!(
                    !passes_through_digits(k, OsStr::new(v)),
                    "{k}={v:?} stays out"
                );
            }
        }
        for k in [
            "VMMATE_SRV_QOSX",
            "SRV_QOS",
            "OTHER_VFS",
            "VMMATE_VFS_X",
            "VMMATE_SRV_STATS",
            "VMMATE_SPARES",
            "VMMATE_SERVER_WATCH",
        ] {
            assert!(!passes_through_digits(k, OsStr::new("0")), "{k} stays out");
        }
    }

    #[test]
    fn nt_off_passes_through_as_a_name_list() {
        for v in [
            "alloc_info",
            "afdfast,msgq,names",
            "all",
            "NtQuerySystemTime,NtClose",
            "spare_warm",
        ] {
            assert!(
                passes_through_nt_off("VMMATE_NT_OFF", OsStr::new(v)),
                "{v:?} passes"
            );
        }
        for v in [
            "",
            ",",
            "msgq,",
            "msgq, names",
            "*",
            "a;b",
            "a b",
            "a=b",
            "../x",
            &"a".repeat(513),
        ] {
            assert!(
                !passes_through_nt_off("VMMATE_NT_OFF", OsStr::new(v)),
                "{v:?} stays out"
            );
        }
        for k in ["VMMATE_NT_ON", "VMMATE_NT_ONLY", "VMMATE_NT_OFFX", "NT_OFF"] {
            assert!(
                !passes_through_nt_off(k, OsStr::new("msgq")),
                "{k} stays out"
            );
        }
    }

    #[test]
    fn xlate_switches_pass_through() {
        for k in [
            "VMMATE_XLATE_POOL",
            "VMMATE_XLATE_CACHE",
            "VMMATE_XLATE_PUT_ASYNC",
            "VMMATE_XLATE_PACK",
        ] {
            assert!(passes_through(k), "{k} passes");
        }
        for k in [
            "VMMATE_XLATE",
            "VMMATE_XLATEPOOL",
            "XLATE_POOL",
            "VMMATE_XLATE_POOLS",
            "VMMATE_XLATE_DIR",
            "VMMATE_XLATE_KEY",
        ] {
            assert!(!passes_through(k), "{k} stays the controller's");
        }
    }

    #[test]
    fn vk_batch_switch_passes_through() {
        assert!(passes_through("VMMATE_VK_BATCH"));
        for k in [
            "VMMATE_VK",
            "VMMATE_VK_BATCHES",
            "VK_BATCH",
            "VMMATE_VK_BATCH_SIZE",
        ] {
            assert!(!passes_through(k), "{k} stays the controller's");
        }
    }

    #[test]
    fn dnsapi_switches_pass_through_by_exact_name() {
        for k in ["VMMATE_DNSAPI", "VMMATE_DNSAPI_STATS"] {
            assert!(passes_through(k), "{k} passes");
        }
        for k in [
            "VMMATE_DNSAPI_WINE_SO",
            "VMMATE_DNSAPI_RESOLV_CONF",
            "VMMATE_DNSAPIX",
        ] {
            assert!(!passes_through(k), "{k} stays out");
        }
    }

    #[test]
    fn spin_park_switch_passes_through_by_exact_name() {
        for k in ["VMMATE_SPIN_PARK", "VMMATE_SPIN_PARK_POLL"] {
            assert!(passes_through(k), "{k} passes");
        }
        for k in ["VMMATE_SPIN_PARKX", "VMMATE_SPIN"] {
            assert!(!passes_through(k), "{k} stays out");
        }
    }

    #[test]
    fn sp1b_switches_pass_through_and_the_library_key_stays_the_controllers() {
        for k in ["VMMATE_MTL4_PIPELINES", "VMMATE_D3D12_PIPELINE_LIBRARY"] {
            assert!(passes_through(k), "{k} passes");
        }
        for k in [
            "VMMATE_D3D12_PSOLIB_KEY",
            "VMMATE_MTL4_PIPELINESX",
            "VMMATE_D3D12_PIPELINE",
            "VMMATE_D3D12_PSOLIB",
        ] {
            assert!(!passes_through(k), "{k} stays the controller's");
        }
    }

    #[test]
    fn d3d12_psolib_key_is_an_hmac_of_the_environment_secret() {
        let a = "00".repeat(32);
        let b = format!("01{}", "00".repeat(31));
        let ka = d3d12_psolib_key(&a).unwrap();
        assert_eq!(ka.len(), 64);
        assert!(ka.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(d3d12_psolib_key(&a).unwrap(), ka, "deterministic");
        assert_ne!(d3d12_psolib_key(&b).unwrap(), ka, "per environment");
        assert_ne!(ka, a, "never the secret itself");
        let mut mac = vmmate_crypto::hmac::Hmac::new(vmmate_crypto::hash::Alg::Sha256, &[0u8; 32]);
        mac.update(b"vmmate-d3d12-psolib v1");
        let mut want = [0u8; 32];
        mac.finish_into(&mut want);
        assert_eq!(
            ka,
            want.iter().map(|x| format!("{x:02x}")).collect::<String>()
        );
        for bad in ["", "00", &"0g".repeat(32), &"00".repeat(33)] {
            assert_eq!(d3d12_psolib_key(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn wic_switches_pass_through_and_nothing_wider() {
        for k in [
            "VMMATE_WIC",
            "VMMATE_RTLSYNC",
            "VMMATE_RTLSYNC_STATS",
            "VMMATE_HEAP",
            "VMMATE_WIC_HEIF",
            "VMMATE_WIC2",
            "VMMATE_CPU_TOPO",
            "VMMATE_QOS",
            "VMMATE_TOKEN_FAST",
            "VMMATE_INSTALL_FAST",
            "VMMATE_CON_RING",
            "VMMATE_SRV_SHM",
            "VMMATE_CABINET",
            "VMMATE_CABINET_WINE",
            "VMMATE_CABINET_THREADS",
            "VMMATE_CABINET_STATS",
            "VMMATE_WIC_IMAGEIO",
            "VMMATE_WIC_IMAGEIO_MIN",
            "VMMATE_WIC_IMAGEIO_TRACE",
            "VMMATE_WINDOWSCODECS_WINE",
            "VMMATE_WINDOWSCODECS_VERIFY",
            "VMMATE_X86_TSO",
            "VMMATE_BCRYPT_WINE",
            "VMMATE_FILE_DIALOGS",
            "VMMATE_COMDLG32_WINE",
            "VMMATE_COMDLG32_VERIFY",
            "VMMATE_MEDIA",
            "VMMATE_MEDIA_OFF",
            "VMMATE_MEDIA_GAPS",
            "VMMATE_MEDIA_VPROC2",
            "VMMATE_CDAUDIO",
            "VMMATE_PRESENT_CAP",
            "VMMATE_D3DCOMPILER",
        ] {
            assert!(passes_through(k), "{k} passes");
        }
        for k in [
            "VMMATE_WICKED",
            "VMMATE_WI",
            "VMMATE_WIC3",
            "VMMATE_CABINETS",
            "CABINET_THREADS",
            "VMMATE_CABINET_FOO",
            "VMMATE_CABINET_THREADSX",
            "VMMATE_CABINET_VERIFY",
            "WIC_HEIF",
            "OTHER_WIC_HEIF",
            "VMMATE_X86_TC_KEY",
            "VMMATE_X86_TC_DIR",
            "VMMATE_HOME",
            "VMMATE_FILE_DIALOGS_SCRIPT",
            "VMMATE_FILE_DIALOGSX",
            "VMMATE_COMDLG32",
            "VMMATE_MEDIAX",
            "VMMATE_MEDIA_OPUS",
            "VMMATE_CDAUDIOX",
            "VMMATE_CPU_TOPOX",
            "VMMATE_QOSX",
            "VMMATE_TOKEN_FASTX",
            "VMMATE_TOKEN",
            "VMMATE_INSTALL_FASTX",
            "VMMATE_INSTALL",
            "VMMATE_CON_RINGX",
            "VMMATE_CON_RING_X",
            "VMMATE_SRV_SHMX",
            "VMMATE_SRV_SHM_X",
            "VMMATE_SRV_QOS",
            "VMMATE_NLS",
            "VMMATE_NLSX",
            "VMMATE_NLS_ORACLE",
        ] {
            assert!(!passes_through(k), "{k} stays the controller's");
        }
    }

    #[test]
    fn boundary_counter_switches_pass_through() {
        for k in ["VMMATE_BOUNDARY_STATS", "VMMATE_BOUNDARY_SYS"] {
            assert!(passes_through(k), "{k} passes");
        }
        for k in ["VMMATE_BOUNDARY", "VMMATE_BOUNDARYX", "BOUNDARY_STATS"] {
            assert!(!passes_through(k), "{k} stays the controller's");
        }
    }

    #[test]
    fn x86_tc_secret_and_test_root_are_the_controllers() {
        let root = std::env::temp_dir().join(format!("vmmate-tcenv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("env")).unwrap();
        let sp = ConfinedSpawner::new(&spec(&root))
            .unwrap()
            .with_tc_key(&root.join("home"));
        let env = sp.child_env(&[]);
        let get = |k: &str| env.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());
        let k = get(X86_TC_KEY_VAR).expect("the secret is set");
        assert_eq!(k.len(), 64);
        // an environment directory in a test root: one per environment
        let tr = root.join("tcroot");
        std::fs::create_dir_all(&tr).unwrap();
        std::fs::set_permissions(&tr, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let d = env_tc_dir(&real_path(&tr), &root.join("env")).unwrap();
        assert_eq!(d.parent().unwrap(), real_path(&tr));
        assert_eq!(d.file_name().unwrap().len(), 16);
        let other = root.join("env2");
        std::fs::create_dir_all(&other).unwrap();
        assert_ne!(env_tc_dir(&real_path(&tr), &other).unwrap(), d);
        // the root with environment directories in it is still a cache-only root
        assert_eq!(
            tc_test_dir_from(Some("1".into()), Some(tr.clone().into())),
            Some(real_path(&tr))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn x86_tc_grants_nothing_outside_the_environment_by_default() {
        let os = |s: &str| Some(OsString::from(s));
        // the cache on, no test root: the environment's own grant covers it, nothing more
        for m in ["save", "verify", "load", "1", ""] {
            assert_eq!(tc_test_dir_from(os(m), None), None, "{m}");
        }
        let d = std::env::temp_dir().join(format!("vmm-tcgrant-{}", std::process::id()));
        let ds = d.to_str().unwrap();
        // an operator's absolute test root while the cache is on: granted (made 0700)
        assert_eq!(tc_test_dir_from(os("1"), os(ds)), Some(real_path(&d)));
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&d).unwrap().permissions())
                & 0o777,
            0o700
        );
        // the default (unset or empty: on for x64 guests) grants it too
        assert_eq!(tc_test_dir_from(None, os(ds)), Some(real_path(&d)));
        assert_eq!(tc_test_dir_from(os(""), os(ds)), Some(real_path(&d)));
        assert_eq!(tc_test_dir_from(None, None), None);
        // the cache off, another value, a relative root: nothing
        assert_eq!(tc_test_dir_from(os("0"), os(ds)), None);
        assert_eq!(tc_test_dir_from(os("yes"), os(ds)), None);
        assert_eq!(tc_test_dir_from(os("1"), os("rel/dir")), None);
        // a group-accessible directory, a link to a private one, the home folder: nothing
        std::fs::set_permissions(&d, std::os::unix::fs::PermissionsExt::from_mode(0o750)).unwrap();
        assert_eq!(tc_test_dir_from(os("1"), os(ds)), None);
        std::fs::set_permissions(&d, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let link = std::env::temp_dir().join(format!("vmm-tcgrant-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&d, &link).unwrap();
        assert_eq!(tc_test_dir_from(os("1"), Some(link.clone().into())), None);
        let _ = std::fs::remove_file(&link);
        if let Some(h) = std::env::var_os("HOME") {
            assert_eq!(tc_test_dir_from(os("1"), Some(h)), None);
        }
        assert_eq!(tc_test_dir_from(os("1"), os("/")), None);
        // anything but a cache in it: nothing
        std::fs::create_dir_all(&d).unwrap();
        std::fs::create_dir(d.join("0123456789abcdef0123456789abcdef")).unwrap();
        std::fs::create_dir(d.join("stats-verify")).unwrap();
        assert_eq!(tc_test_dir_from(os("1"), os(ds)), Some(real_path(&d)));
        std::fs::write(d.join("id_ed25519"), b"x").unwrap();
        assert_eq!(tc_test_dir_from(os("1"), os(ds)), None);
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(X86_TC_DIR, ".vmmate-x86tc");
        // vmmate-gpu shader.rs disk_cache opens the same name
        assert_eq!(XLATE_DIR, ".vmmate-xlate");
    }

    /// Patch 0290's kill switch reaches every engine process; a near miss stays out.
    #[test]
    fn sysmax_switch_passes_through() {
        assert!(passes_through("VMMATE_SYSMAX"));
        for k in ["SYSMAX", "VMMATE_SYSMAX_X"] {
            assert!(!passes_through(k), "{k} stays out");
        }
    }

    #[test]
    fn desktop_appbar_switch_passes_by_exact_name() {
        assert!(passes_through("VMMATE_DESKTOP_APPBAR"));
        assert!(passes_through("VMMATE_DESKTOP_TRAY"));
        for k in [
            "VMMATE_DESKTOP",
            "VMMATE_DESKTOP_APPBARX",
            "VMMATE_DESKTOP_TRAYX",
        ] {
            assert!(!passes_through(k), "{k} stays the controller's");
        }
    }

    #[test]
    fn serial_devices_get_exactly_their_nodes_and_nothing_else_under_dev() {
        let mut s = spec(Path::new("/private/tmp/vmm-test"));
        let base = s.render().unwrap();
        assert!(
            !base.contains("file-ioctl"),
            "no devices, no ioctl rule: {base}"
        );
        s.devices = vec![
            PathBuf::from("/dev/cu.usbserial-A10KXYZA"),
            PathBuf::from("/dev/ttys012"),
        ];
        let p = s.render().unwrap();
        assert!(p.contains(
            "(allow file-read* file-write* file-ioctl\n  (literal \"/dev/cu.usbserial-A10KXYZA\")\n  (literal \"/dev/ttys012\")\n)\n"
        ), "{p}");
        assert_eq!(p.matches("file-ioctl").count(), 1, "{p}");
        assert!(!p.contains("(subpath \"/dev\")"), "{p}");
        // Everything else in the profile is unchanged.
        assert_eq!(
            p.replace(
                "(allow file-read* file-write* file-ioctl\n  (literal \"/dev/cu.usbserial-A10KXYZA\")\n  (literal \"/dev/ttys012\")\n)\n",
                ""
            ),
            base
        );
        for bad in [
            "/dev/rdisk0",
            "/dev/disk2s1",
            "/dev/tty.usbserial-A1",
            "/dev/cu.a/../../rdisk0",
            "/dev/cu.x\")(allow default)(\"",
            "/Users/someone/.ssh/id_ed25519",
            "/dev",
        ] {
            s.devices = vec![PathBuf::from(bad)];
            assert!(
                matches!(s.render(), Err(Error::PolicyViolation(_))),
                "{bad} must be refused"
            );
        }
    }

    #[test]
    fn read_only_files_are_readable_only_and_named() {
        let root = std::env::temp_dir().join(format!("vmm-ro-{}", std::process::id()));
        std::fs::create_dir_all(root.join("env")).unwrap();
        let faces = root.join("cache.faces");
        std::fs::write(&faces, b"x").unwrap();
        let mut s = spec(&root);
        s.read_only = vec![("VMMATE_FONT_FACES", faces.clone())];
        let p = s.render().unwrap();
        let lit = format!("(literal \"{}\")", real_path(&faces).display());
        let (read, write) = p.split_once("(allow file-write*").unwrap();
        assert!(read.contains(&lit), "{p}");
        assert!(!write.contains(&lit), "{p}");
        let sp = ConfinedSpawner::new(&s)
            .unwrap()
            .with_value("VMMATE_GPU", "106b:1".into());
        let c = sp.command(Path::new("/x"), ["a"], &[]);
        let envs: Vec<_> = c.get_envs().collect();
        assert!(envs.contains(&(
            OsStr::new("VMMATE_FONT_FACES"),
            Some(real_path(&faces).as_os_str())
        )));
        assert!(envs.contains(&(OsStr::new("VMMATE_GPU"), Some(OsStr::new("106b:1")))));
        let c = sp.command(
            Path::new("/x"),
            ["a"],
            &[("VMMATE_D3D_ASYNC", OsStr::new("0"))],
        );
        let envs: Vec<_> = c.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("VMMATE_D3D_ASYNC"), Some(OsStr::new("0")))));
        // The loopback namespace is part of every confined environment (G2/G3).
        if std::env::var_os("VMMATE_NETNS").is_none() {
            assert!(envs.contains(&(OsStr::new("VMMATE_NETNS"), Some(OsStr::new("1")))));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shellwin_desktop_switch_passes_by_exact_name() {
        assert!(passes_through("VMMATE_SHELLWIN_DESKTOP"));
        for k in [
            "VMMATE_SHELLWIN",
            "VMMATE_SHELLWINDOWS",
            "VMMATE_SHELLWIN_DESKTOPX",
        ] {
            assert!(!passes_through(k), "{k} stays the controller's");
        }
    }

    /// The helper cargo built beside this test binary (`target/<profile>/vmmate-volumes`).
    /// The helper built with the workspace, as an ad-hoc signed copy: a dev-signed helper
    /// (scripts/dev-sign.sh) runs programs only for the dev-signed controller,
    /// never for this test binary; an ad-hoc one skips that check.
    fn built_helper() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let h = exe.parent()?.parent()?.join(crate::xvol::HELPER_NAME);
        if !h.is_file() {
            return None;
        }
        let dir = std::env::temp_dir().join(format!("vmm-xvhelper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let copy = dir.join(crate::xvol::HELPER_NAME);
        let tmp = dir.join(format!(
            ".{}-{}",
            crate::xvol::HELPER_NAME,
            crate::env::new_id()
        ));
        crate::util::copy_program(&h, &tmp).ok()?;
        #[allow(clippy::disallowed_methods, reason = "codesign on a test copy")]
        let signed = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&tmp)
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(signed, "ad-hoc signing a copy of {}", h.display());
        std::fs::rename(&tmp, &copy).ok()?;
        Some(copy)
    }

    /// Under the helper, a spawn returns once the confined program is the helper's
    /// sandboxed child, and a kill takes the helper's whole process group, so nothing confined
    /// outlives it (a background child of the program included). Needs the helper built with
    /// the workspace; skipped, by name, without it. Nothing here touches an external volume.
    #[test]
    fn a_helper_spawn_is_checked_and_its_kill_takes_the_whole_group() {
        let Some(h) = built_helper() else {
            eprintln!(
                "SKIP a_helper_spawn_is_checked_and_its_kill_takes_the_whole_group: no vmmate-volumes built"
            );
            return;
        };
        let root = std::env::temp_dir().join(format!("vmm-xvkill-{}", std::process::id()));
        std::fs::create_dir_all(root.join("env/drive_c")).unwrap();
        let sp = ConfinedSpawner::new(&spec(&root))
            .unwrap()
            .with_route(crate::xvol::Route::Helper(h));
        let mut c = sp
            .command(
                Path::new("/bin/sh"),
                ["-c", "/bin/sleep 30 & echo $!; exec /bin/sleep 30"],
                &[],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let program = c.program_pid();
        assert_ne!(program, c.id() as i32, "the helper was started");
        assert_eq!(crate::run::sandboxed(program), Some(true));
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(c.take_stdout().unwrap()),
            &mut line,
        )
        .unwrap();
        let background: i32 = line.trim().parse().unwrap();
        c.kill().unwrap();
        let _ = c.wait();
        let t = std::time::Instant::now();
        while [program, background]
            .iter()
            .any(|&p| crate::run::process_start(p).is_some())
            && t.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        for p in [program, background] {
            assert!(
                crate::run::process_start(p).is_none(),
                "pid {p} outlived the kill"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The confined program of `a_helper_program_that_leaves_the_group_dies_with_the_kill`
    /// (run there as a copy of this test binary): it leads a new session, says so, and waits.
    /// A no-op in an ordinary test run.
    #[test]
    fn setsid_sleeper() {
        if std::env::var_os("VMM_XV_SETSID_CHILD").is_none() {
            return;
        }
        // SAFETY: a plain call; this process is not a group leader (the helper's child).
        let sid = unsafe { libc::setsid() };
        println!("setsid {sid} {}", std::process::id());
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    /// Under the helper the confined program is not its session's leader, so it
    /// can call `setsid()` and leave the helper's process group. The kill still takes it: the
    /// program's own pid is signalled first, while the helper keeps it unreaped. Skipped, by
    /// name, without the helper built with the workspace.
    #[test]
    fn a_helper_program_that_leaves_the_group_dies_with_the_kill() {
        let Some(h) = built_helper() else {
            eprintln!(
                "SKIP a_helper_program_that_leaves_the_group_dies_with_the_kill: no vmmate-volumes built"
            );
            return;
        };
        let root = std::env::temp_dir().join(format!("vmm-xvsetsid-{}", std::process::id()));
        std::fs::create_dir_all(root.join("env/drive_c")).unwrap();
        std::fs::create_dir_all(root.join("libexec")).unwrap();
        // the program is this test binary, copied where the profile lets it be read
        let exe = root.join("libexec/envhost-xvsetsid");
        crate::util::copy_program(&std::env::current_exe().unwrap(), &exe).unwrap();
        let mut s = spec(&root);
        s.host_exe = Some(exe.clone());
        let sp = ConfinedSpawner::new(&s)
            .unwrap()
            .with_route(crate::xvol::Route::Helper(h));
        let mut c = sp
            .command(
                &exe,
                [
                    "--exact",
                    "policy::tests::setsid_sleeper",
                    "--nocapture",
                    "--test-threads=1",
                ],
                &[("VMM_XV_SETSID_CHILD", OsStr::new("1"))],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let program = c.program_pid();
        assert_ne!(program, c.id() as i32, "the helper was started");
        let mut out = std::io::BufReader::new(c.take_stdout().unwrap());
        let mut said = None;
        for _ in 0..16 {
            let mut line = String::new();
            if std::io::BufRead::read_line(&mut out, &mut line).unwrap() == 0 {
                break;
            }
            // with one test thread libtest prints "test <name> ... " first, on the same line
            if let Some((_, rest)) = line.trim().split_once("setsid ") {
                said = Some(rest.to_string());
                break;
            }
        }
        let said = said.expect("the program reported its setsid");
        assert_eq!(
            said,
            format!("{program} {program}"),
            "the program leads its own session now"
        );
        c.kill().unwrap();
        let _ = c.wait();
        let t = std::time::Instant::now();
        while crate::run::process_start(program).is_some()
            && t.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            crate::run::process_start(program).is_none(),
            "the program {program} outlived the kill after setsid()"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Mapped folder grants and read-only files count as the environment's paths
    /// for the external-volume route, so with the switch off one on the X9 refuses the spawn
    /// at once instead of reaching the volume.
    #[test]
    fn grants_and_read_only_paths_decide_the_route_too() {
        let mut s = spec(Path::new("/h"));
        s.grants = vec![crate::mapped::Active {
            path: PathBuf::from("/Volumes/X9/Music"),
            rw: false,
            mount: "M".into(),
        }];
        s.read_only = vec![("VMMATE_FONT_FACES", PathBuf::from("/Volumes/X9/faces"))];
        let env_root = PathBuf::from("/h/env");
        let paths = s.data_paths(&env_root);
        for p in ["/h/env", "/Volumes/X9/Music", "/Volumes/X9/faces"] {
            assert!(paths.contains(&Path::new(p)), "{p}: {paths:?}");
        }
        let ext = |p: &Path| p.starts_with("/Volumes/X9");
        let off = crate::xvol::route(&[], &paths, ext, false, || panic!("never looked for"));
        assert!(
            matches!(&off, Err(Error::PolicyViolation(m)) if m.contains("/Volumes/X9/Music")),
            "{off:?}"
        );
        let on = crate::xvol::route(&[], &paths, ext, true, || {
            Ok(PathBuf::from("/h/libexec/vmmate-volumes"))
        });
        assert!(matches!(on, Ok(crate::xvol::Route::Helper(_))), "{on:?}");
        s.grants.clear();
        s.read_only.clear();
        let paths = s.data_paths(&env_root);
        let r = crate::xvol::route(&[], &paths, ext, false, || panic!("never looked for"));
        assert_eq!(r.unwrap(), crate::xvol::Route::Disclaim);
    }

    /// XV1: an environment on the startup disk keeps the disclaimed sandbox-exec; under the
    /// helper route the helper is what is exec'd (disclaimed), with sandbox-exec and the very
    /// same arguments after it, and the Command reports exactly that.
    #[test]
    fn helper_route_execs_the_helper_with_the_same_sandbox_exec_command() {
        let root = std::env::temp_dir().join(format!("vmm-xvol-{}", std::process::id()));
        std::fs::create_dir_all(root.join("env/drive_c")).unwrap();
        let sp = ConfinedSpawner::new(&spec(&root)).unwrap();
        assert!(!sp.via_helper(), "the temp folder is on the startup disk");
        let plain = sp.command(Path::new("/x"), ["a"], &[]);
        let plain_args: Vec<_> = plain.get_args().collect();
        let h = Path::new("/h/libexec/vmmate-volumes");
        let sp = sp.with_route(crate::xvol::Route::Helper(h.into()));
        assert!(sp.via_helper());
        let c = sp.command(Path::new("/x"), ["a"], &[]);
        assert_eq!(c.get_program(), h.as_os_str());
        let args: Vec<_> = c.get_args().collect();
        assert_eq!(args[0], OsStr::new(SANDBOX_EXEC));
        assert_eq!(&args[1..], &plain_args[..]);
        let envs: Vec<_> = c.get_envs().collect();
        assert_eq!(envs, plain.get_envs().collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn command_is_fixed_at_creation() {
        // The real exec is prepared from these arguments and this environment (disclaim_exec):
        // what Command reports must be exactly what runs.
        let root = std::env::temp_dir().join(format!("vmm-fixed-{}", std::process::id()));
        std::fs::create_dir_all(root.join("env/drive_c")).unwrap();
        let sp = ConfinedSpawner::new(&spec(&root)).unwrap();
        let c = sp.command(Path::new("/x"), ["a", "b c"], &[("K", OsStr::new("v"))]);
        assert_eq!(c.get_program(), OsStr::new(SANDBOX_EXEC));
        let args: Vec<_> = c.get_args().collect();
        assert_eq!(
            args,
            [
                OsStr::new("-p"),
                OsStr::new(sp.profile()),
                OsStr::new("/x"),
                OsStr::new("a"),
                OsStr::new("b c")
            ]
        );
        let envs: Vec<_> = c
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(OsStr::to_os_string)))
            .collect();
        let want: Vec<_> = sp
            .child_env(&[("K", OsStr::new("v"))])
            .into_iter()
            .map(|(k, v)| (k, Some(v)))
            .collect();
        let mut a = envs.clone();
        let mut b = want.clone();
        a.sort();
        b.sort();
        assert_eq!(a, b);
        // and the exec really gets these arguments and this environment
        let st = sp
            .command(
                Path::new("/bin/sh"),
                [
                    "-c",
                    r#"[ "$1" = a ] && [ "$2" = "b c" ] && [ "$K" = v ]"#,
                    "sh",
                    "a",
                    "b c",
                ],
                &[("K", OsStr::new("v"))],
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Review exitcode1 F1: the environment writes the exit log's data and nothing else there:
    /// it cannot put a link (or anything) in its place, remove or rename it, or create files
    /// next to it; the variable names it, whatever the caller passed.
    #[test]
    fn exit_log_is_write_data_only() {
        let root = std::env::temp_dir().join(format!("vmm-exitlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("env/drive_c")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        let log = crate::ntexit::prepare(&root.join("home"), &root.join("env")).unwrap();
        let mut s = spec(&root);
        s.exit_log = Some(log.clone());
        let p = s.render().unwrap();
        let lit = format!(
            "(allow file-write-data (literal \"{}\"))",
            real_path(&log).display()
        );
        assert!(p.contains(&lit), "{p}");
        let sp = ConfinedSpawner::new(&s).unwrap();
        let envs = sp.child_env(&[(crate::ntexit::LOG_ENV, OsStr::new("/etc/passwd"))]);
        let named: Vec<_> = envs
            .iter()
            .filter(|(k, _)| k == crate::ntexit::LOG_ENV)
            .collect();
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].1, real_path(&log).into_os_string());
        let log_s = real_path(&log).to_string_lossy().into_owned();
        let dir_s = real_path(log.parent().unwrap())
            .to_string_lossy()
            .into_owned();
        let sh = |script: &str| {
            sp.command(
                Path::new("/bin/sh"),
                ["-c", script, "sh", &log_s, &dir_s],
                &[],
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
        };
        assert!(sh(r#"echo "exit 65b 0 p1 7  vmmate" >> "$1""#), "append");
        assert!(!sh(r#"rm -f "$1""#), "remove");
        assert!(!sh(r#"mv "$1" "$2/moved""#), "rename");
        assert!(!sh(r#"ln -s /etc/passwd "$2/l""#), "symlink");
        assert!(!sh(r#"echo x > "$2/new""#), "create");
        assert!(!sh(r#"cat "$1""#), "read");
        assert!(std::fs::read_to_string(&log).unwrap().contains("p1 7"));
        // a sandbox without a log names none, whatever the caller passed
        let sp = ConfinedSpawner::new(&spec(&root)).unwrap();
        let envs = sp.child_env(&[(crate::ntexit::LOG_ENV, OsStr::new("/etc/passwd"))]);
        assert!(!envs.iter().any(|(k, _)| k == crate::ntexit::LOG_ENV));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workdir_stays_inside_the_environment() {
        let root = std::env::temp_dir().join(format!("vmm-wd-{}", std::process::id()));
        let app = root.join("env/drive_c/apps/game");
        std::fs::create_dir_all(&app).unwrap();
        let sp = ConfinedSpawner::new(&spec(&root)).unwrap();
        let drive_c = real_path(&root.join("env/drive_c"));
        assert_eq!(sp.workdir, drive_c);
        let sp = sp.with_workdir(&app);
        assert_eq!(sp.workdir, real_path(&app));
        // Outside the environment (or missing): ignored.
        let sp = sp
            .with_workdir(Path::new("/Users"))
            .with_workdir(&root.join("nope"));
        assert_eq!(sp.workdir, real_path(&app));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A working directory reached through a guest link is never chosen, and one swapped for a
    /// link after it was chosen is never entered: the spawn's descriptor walk refuses it (the
    /// child would `fchdir` to that descriptor; a path chdir would have followed the link).
    #[test]
    fn a_workdir_link_is_never_followed() {
        let root = std::env::temp_dir().join(format!("vmm-wdl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let app = root.join("env/drive_c/apps/game");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        std::os::unix::fs::symlink(&app, root.join("env/drive_c/apps/alias")).unwrap();
        let sp = ConfinedSpawner::new(&spec(&root)).unwrap();
        let drive_c = real_path(&root.join("env/drive_c"));
        // a link inside the environment, even to a folder there: not chosen
        let sp = sp.with_workdir(&root.join("env/drive_c/apps/alias"));
        assert_eq!(sp.workdir, drive_c);
        let sp = sp.with_workdir(&app);
        assert_eq!(sp.workdir, real_path(&app));
        assert!(sp.open_workdir().is_ok());
        // the chosen folder's parent swapped for a link to a folder outside holding the same name
        std::fs::rename(root.join("env/drive_c/apps"), root.join("outside/apps")).unwrap();
        std::os::unix::fs::symlink(root.join("outside/apps"), root.join("env/drive_c/apps"))
            .unwrap();
        assert_eq!(sp.open_workdir().err(), Some(libc::ELOOP));
        // and a spawn with it fails instead of starting there
        let mut c = sp.command(Path::new("/usr/bin/true"), [] as [&str; 0], &[]);
        assert!(c.status().is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn staged_installers_are_not_writable() {
        let p = spec(Path::new("/private/tmp/vmm-test")).render().unwrap();
        let deny =
            "(deny file-write* (subpath \"/private/tmp/vmm-test/env/drive_c/vmmate/staged\"))";
        let at = p.find(deny).unwrap_or_else(|| panic!("{p}"));
        // After the environment's write allowance, so it wins.
        assert!(at > p.find("(allow file-write*").unwrap(), "{p}");
        // And in every spelling a case-insensitive volume folds to it
        let re = "(deny file-write* (regex #\"^/private/tmp/vmm-test/env/drive_c/[vV][mM][mM][aA][tT][eE]/(([sS]|\u{17f})[tT]|\u{fb05}|\u{fb06})[aA][gG][eE][dD](/|$)\"))\n";
        let r = p.find(re).unwrap_or_else(|| panic!("{p}"));
        assert!(r > at, "{p}");
        // The way there cannot be renamed or replaced (creation stays allowed).
        let way = "(deny file-write-unlink file-write-mode file-write-flags file-write-acl file-write-owner \
             (literal \"/private/tmp/vmm-test/env/drive_c\") \
             (literal \"/private/tmp/vmm-test/env/drive_c/vmmate\") \
             (literal \"/private/tmp/vmm-test/env/dosdevices\") \
             (literal \"/private/tmp/vmm-test/env/dosdevices/c:\"))\n";
        let w = p.find(way).unwrap_or_else(|| panic!("{p}"));
        assert!(w > at, "{p}");
    }

    /// A guest must not remove or rename the wineserver's lock, the loopback
    /// namespace directory or the URL broker's name in it.
    #[test]
    fn server_lock_and_namespace_cannot_be_removed() {
        let p = spec(Path::new("/private/tmp/vmm-test")).render().unwrap();
        let s = "/private/tmp/.wine-501/server-100000d-b6c9f60";
        let deny = format!(
            "(deny file-write-unlink file-write-mode file-write-flags file-write-acl \
             file-write-owner (literal \"{s}/lock\") (literal \"{s}/lo\") \
             (literal \"{s}/lo/t4-1\"))\n"
        );
        let at = p.find(&deny).unwrap_or_else(|| panic!("{p}"));
        assert!(at > p.find("(allow file-write*").unwrap(), "{p}");
    }

    /// A guest cannot exec the external-volume helper, and the deny comes after
    /// the process-exec* allow it narrows.
    #[test]
    fn the_external_volume_helper_cannot_be_executed() {
        let p = spec(Path::new("/private/tmp/vmm-test")).render().unwrap();
        let libexec = real_path(
            &crate::default_home()
                .join("libexec")
                .join(crate::xvol::HELPER_NAME),
        );
        let lines: Vec<&str> = p.lines().collect();
        let deny = lines
            .iter()
            .rposition(|l| l.starts_with("(deny process-exec* "))
            .unwrap_or_else(|| panic!("{p}"));
        let line = lines[deny];
        assert!(
            line.contains(&format!("(literal \"{}\")", libexec.display())),
            "{line}"
        );
        let allow = lines
            .iter()
            .position(|l| l.contains("(allow process-exec*)"))
            .unwrap();
        assert!(deny > allow, "{p}");
        assert!(
            !lines[deny + 1..].iter().any(|l| l.contains("process-exec")),
            "{p}"
        );
    }

    #[test]
    fn profile_is_deny_by_default_and_names_only_listed_roots() {
        let p = spec(Path::new("/private/tmp/vmm-test")).render().unwrap();
        assert!(p.starts_with("(version 1)\n(deny default)\n"));
        assert!(
            p.contains("(subpath \"/private/tmp/.wine-501/server-100000d-b6c9f60\")"),
            "server dir must be real path: {p}"
        );
        assert!(
            !p.contains("(subpath \"/dev\")"),
            "all of /dev would expose raw disks"
        );
        // the helper's exec deny names its home paths only to refuse them
        let opens: String = p
            .lines()
            .filter(|l| !l.contains("file-read-metadata") && !l.starts_with("(deny process-exec* "))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !opens.contains("/Users"),
            "no home paths in a profile without a home-based env (beyond the M1 metadata rules)"
        );
        assert!(
            !p.contains("network-outbound (remote ip"),
            "no IP egress in v0"
        );
        assert!(
            p.contains("(allow mach-register (local-name-prefix \"\") (global-name \"")
                && !p.contains("(allow mach-register)"),
            "wineserver needs mach-register, for its own names only"
        );
    }

    #[test]
    fn metal_cache_rule_is_one_extension_class_on_the_env_cache_only() {
        let mut s = spec(Path::new("/private/tmp/vmm-test"));
        let p = s.render().unwrap();
        assert!(!p.contains("file-issue-extension"), "off by default: {p}");
        s.metal_cache = true;
        let p = s.render().unwrap();
        assert_eq!(p.matches("file-issue-extension").count(), 1, "{p}");
        assert!(p.contains(
            "(allow file-issue-extension (require-all\n  \
             (extension-class \"com.apple.app-sandbox.read-write\")\n  \
             (subpath \"/private/tmp/vmm-test/env/.vmmate-metal-cache\")))\n"
        ));
        // MPSGraph's LLVM temporaries: regular files of that one name pattern in this
        // environment's own Darwin temp dir, T/<suffix>, and nowhere else
        let user_tmp = darwin_dir(CS_DARWIN_USER_TEMP_DIR).unwrap();
        let own = user_tmp.join(MetalCache::suffix_for(&s.env_root));
        let rule = |dir: &Path| {
            format!(
                "(allow file-read-data file-read-metadata file-write-create file-write-data \
                 file-write-unlink (require-all\n  (vnode-type REGULAR-FILE)\n  \
                 (regex #\"^{}/payload-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]\\.bin$\")))\n",
                regex_escape(&sbpl_path(dir).unwrap())
            )
        };
        assert!(p.contains(&rule(&own)), "{p}");
        let own_re = regex_escape(&sbpl_path(&own).unwrap());
        assert!(
            p.contains(&format!(
                "(deny file-link (regex #\"^{own_re}/payload-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]\\.bin$\"))\n"
            )),
            "no hard link to the name: {p}"
        );
        assert_eq!(p.matches("payload-").count(), 2, "{p}");
        let other = user_tmp.join(MetalCache::suffix_for(Path::new(
            "/private/tmp/vmm-other/env",
        )));
        assert!(
            !p.contains(&rule(&other)),
            "another environment's suffix dir: {p}"
        );
        assert!(!p.contains(&rule(&user_tmp)), "the shared T/: {p}");
        let t = regex_escape(&sbpl_path(&user_tmp).unwrap());
        assert!(
            !p.contains(&format!("^{t}/payload-")),
            "no T/-wide payload rule: {p}"
        );
        // anchored at both ends, so the shared T/ and another environment's dir never match
        // (the self-test probes the same names under the real sandbox)
        assert!(p.contains(&format!(
            "#\"^{}/payload-",
            regex_escape(&sbpl_path(&own).unwrap())
        )));
        assert!(p.contains("\\.bin$\")"), "{p}");
        // No other new file access: the cache is inside the environment, reached by symlink.
        assert_eq!(
            p.matches(t.as_str()).count(),
            2,
            "the payload rule only: {p}"
        );
        assert!(!p.contains("com.apple.metal"), "{p}");
        let without = {
            s.metal_cache = false;
            s.render().unwrap()
        };
        assert!(p.starts_with(&without), "the Metal rule only appends");
    }

    #[test]
    fn metal_cache_suffix_is_per_environment_and_stable() {
        let a = MetalCache::for_env(Path::new("/private/tmp/vmm-a/env")).unwrap();
        let a2 = MetalCache::for_env(Path::new("/tmp/vmm-a/env")).unwrap();
        let b = MetalCache::for_env(Path::new("/private/tmp/vmm-b/env")).unwrap();
        assert_eq!(a.suffix, a2.suffix, "same real path, same suffix");
        assert_ne!(a.suffix, b.suffix);
        assert!(a.suffix.starts_with("vmmate-") && a.suffix.len() == "vmmate-".len() + 16);
        assert_eq!(
            a.dir,
            PathBuf::from("/private/tmp/vmm-a/env/.vmmate-metal-cache")
        );
        assert_eq!(a.link.file_name().unwrap(), a.suffix.as_str());
        assert_eq!(
            a.link.parent().unwrap(),
            darwin_dir(CS_DARWIN_USER_CACHE_DIR).unwrap()
        );
    }

    #[test]
    fn metal_cache_prepare_links_into_the_env_and_never_follows_plants() {
        let root = real_path(&std::env::temp_dir().join(format!("vmm-mc-{}", std::process::id())));
        let env = root.join("env");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&env).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let mc = MetalCache::for_env(&env).unwrap();
        // A guest-planted symlink where the cache goes is replaced, not followed.
        std::os::unix::fs::symlink(&elsewhere, &mc.dir).unwrap();
        mc.prepare().unwrap();
        assert!(std::fs::symlink_metadata(&mc.dir).unwrap().is_dir());
        assert!(elsewhere.is_dir(), "the plant's target is untouched");
        assert_eq!(std::fs::read_link(&mc.link).unwrap(), mc.dir);
        // A stale link (e.g. to a destroyed env at the same path) is repointed.
        std::fs::remove_file(&mc.link).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &mc.link).unwrap();
        mc.prepare().unwrap();
        assert_eq!(std::fs::read_link(&mc.link).unwrap(), mc.dir);
        mc.prepare().unwrap(); // idempotent
        // MPSGraph's temp name leads into the cache; a plant at the scratch dir is replaced
        assert_eq!(std::fs::read_link(&mc.mps_link).unwrap(), mc.mps_dir);
        assert!(mc.mps_dir.starts_with(&mc.dir));
        std::fs::remove_dir(&mc.mps_dir).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &mc.mps_dir).unwrap();
        mc.prepare().unwrap();
        assert!(std::fs::symlink_metadata(&mc.mps_dir).unwrap().is_dir());
        mc.remove_link();
        assert!(std::fs::symlink_metadata(&mc.link).is_err());
        assert!(std::fs::symlink_metadata(&mc.mps_link).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn profile_refuses_quote_injection() {
        let mut s = spec(Path::new("/private/tmp/x"));
        s.env_root = PathBuf::from("/private/tmp/evil\")(allow default)(\"");
        match s.render() {
            Err(Error::PolicyViolation(_)) => {}
            other => panic!("expected PolicyViolation, got {other:?}"),
        }
    }

    #[test]
    fn profile_refuses_relative_paths() {
        let mut s = spec(Path::new("/private/tmp/x"));
        s.engine_root = PathBuf::from("relative/engine");
        assert!(matches!(s.render(), Err(Error::PolicyViolation(_))));
    }

    #[test]
    fn real_path_resolves_tmp_for_missing_children() {
        let r = real_path(Path::new("/tmp/does-not-exist-vmmate/child"));
        assert_eq!(r, PathBuf::from("/private/tmp/does-not-exist-vmmate/child"));
    }

    #[test]
    fn regex_escape_escapes_dots_and_parens() {
        assert_eq!(regex_escape("/a.b(c)"), "/a\\.b\\(c\\)");
    }

    #[test]
    fn guest_file_symlink_is_refused() {
        let d = std::env::temp_dir().join(format!("vmm-nofollow-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let link = d.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("/etc/hosts", &link).unwrap();
        assert!(read_guest_file(&link, 1 << 20).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn guest_file_over_cap_is_disk_quota() {
        let d = std::env::temp_dir().join(format!("vmm-cap-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("big");
        std::fs::write(&f, vec![0u8; 100]).unwrap();
        assert!(matches!(read_guest_file(&f, 10), Err(Error::DiskQuota(_))));
        assert_eq!(read_guest_file(&f, 100).unwrap().len(), 100);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Live sandbox test: runs the real probe matrix through /usr/bin/sandbox-exec.
    #[test]
    fn selftest_probe_matrix_passes_on_this_mac() {
        let scratch = std::env::temp_dir().join(format!("mvst-{}", std::process::id()));
        let r = run_selftest(&scratch).unwrap();
        for p in &r.probes {
            assert_eq!(p.denied, p.expect_denied, "probe {:?}", p.name);
        }
        assert!(r.passed);
        // nothing left behind: no scratch directory, no Metal-cache link
        let left: Vec<_> = std::fs::read_dir(&scratch)
            .map(|rd| rd.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "self-test left {left:?}");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    fn new_id_for_test() -> String {
        format!("{}-{:?}", std::process::id(), std::thread::current().id()).replace(['(', ')'], "")
    }

    /// What a controller that exited mid self-test leaves is swept by the next self-test;
    /// a live pid's directory stays.
    #[test]
    fn selftest_leftovers_of_dead_controllers_are_swept() {
        let root =
            std::env::temp_dir().join(format!("vmmate-selftest-sweep-{}", new_id_for_test()));
        let (scratch, cache, user_tmp) = (
            root.join("tmp"),
            root.join("darwin-cache"),
            root.join("darwin-tmp"),
        );
        std::fs::create_dir_all(&cache).unwrap();
        // a pid no process has (ESRCH; macOS pids stay below 100000)
        let dead_pid = (90_000..99_999).rev().find(|&p| pid_gone(p)).unwrap();
        let gone = scratch.join(format!("selftest-{dead_pid}-0"));
        let live = scratch.join(format!("selftest-{}-7", std::process::id()));
        let tomb = scratch.join(format!("selftest-dead-{dead_pid}-1"));
        for d in [&gone, &live, &tomb] {
            std::fs::create_dir_all(d.join("env/.vmmate-metal-cache")).unwrap();
        }
        // the dead one's Metal-cache link, as MetalCache::prepare made it (in the test's cache dir)
        let m = MetalCache::for_env(&gone.join("env")).unwrap();
        let link = cache.join(&m.suffix);
        std::os::unix::fs::symlink(&m.dir, &link).unwrap();
        // and the empty suffix dir _dirhelper made for it in the user temp dir
        std::fs::create_dir_all(user_tmp.join(&m.suffix)).unwrap();
        // a dangling link into some other home's self-test scratch, and one that is not ours
        let dangling = cache.join("vmmate-0000000000000000");
        std::os::unix::fs::symlink(root.join("x/tmp/selftest-1-0/env/c"), &dangling).unwrap();
        std::fs::create_dir_all(user_tmp.join("vmmate-0000000000000000")).unwrap();
        let foreign = cache.join("other-app");
        std::os::unix::fs::symlink(root.join("x/tmp/selftest-1-0"), &foreign).unwrap();
        assert_eq!(
            sweep_selftest_in(&scratch, Some(&cache), std::slice::from_ref(&user_tmp)),
            3
        ); // 2 dirs + the dangling link
        assert!(!gone.exists() && !tomb.exists());
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "link left: {link:?}"
        );
        assert!(std::fs::symlink_metadata(&dangling).is_err());
        assert!(!user_tmp.join("vmmate-0000000000000000").exists());
        assert!(std::fs::symlink_metadata(&foreign).is_ok());
        assert!(!user_tmp.join(&m.suffix).exists());
        assert!(live.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The self-test stamp (profiling 2026-10-18): only a private 0600 regular file of ours
    /// holding its key counts; a symlink, a looser mode or other content does not, and a
    /// group- or world-writable directory is not private.
    #[test]
    fn a_selftest_stamp_counts_only_when_private_and_exact() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("vmm-stamp-{}", crate::env::new_id()));
        let dir = root.join("cache").join("selftest");
        assert!(private_dir(&dir), "made 0700");
        let key = "k".repeat(64);
        let p = dir.join("pass-x");
        write_stamp(&p, &key, None);
        assert_eq!(stamp_valid(&p, &key), Some(None));
        assert_eq!(stamp_valid(&p, &"j".repeat(64)), None, "another key");
        // the freeze probe's verdict rides along (contain2, Phase 1b)
        for v in [Some(true), Some(false)] {
            write_stamp(&p, &key, v);
            assert_eq!(stamp_valid(&p, &key), Some(v));
        }
        std::fs::write(&p, format!("{key}\nfreeze 2")).unwrap();
        assert_eq!(stamp_valid(&p, &key), None, "other content");
        write_stamp(&p, &key, Some(true));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(stamp_valid(&p, &key), None, "mode");
        std::fs::remove_file(&p).unwrap();
        let target = root.join("forged");
        std::fs::write(&target, &key).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, &p).unwrap();
        assert_eq!(stamp_valid(&p, &key), None, "symlink");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(!private_dir(&dir), "group-writable");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The stamp's key changes with the rendered profile (here: an emulator grant moved by the
    /// controller's environment would change it the same way), so a pass never carries over.
    /// Review of contain2 (MEDIUM): only a fork that succeeded after the trigger's stat (exit 1)
    /// says the freeze is broken; a failed first fork, stat or other errno, a signal or a timeout
    /// is unknown, and an unknown verdict is never stamped (the next start probes again, and
    /// leaders stay on: `freeze_works` is None).
    #[test]
    fn only_a_fork_after_the_freeze_means_broken_and_unknown_is_not_stamped() {
        assert_eq!(freeze_verdict(Some(0)), FreezeVerdict::Works);
        assert_eq!(freeze_verdict(Some(1)), FreezeVerdict::Broken);
        for e in [Some(2), Some(3), Some(4), Some(5), Some(127), None] {
            assert_eq!(freeze_verdict(e), FreezeVerdict::Unknown, "{e:?}");
        }
        let r = |freeze, freeze_unknown| SelfTestReport {
            passed: true,
            probes: vec![],
            freeze,
            freeze_unknown,
        };
        assert!(stampable(&r(Some(true), false), true));
        assert!(
            stampable(&r(Some(false), false), true),
            "a clear 'broken' is stamped"
        );
        assert!(
            stampable(&r(None, false), true),
            "not probed (no host copy)"
        );
        assert!(
            !stampable(&r(None, true), true),
            "unknown: probed again next start"
        );
        assert!(!stampable(&r(Some(true), false), false));
    }

    #[test]
    fn the_selftest_key_has_a_stamp_dir_and_is_stable() {
        let root = std::env::temp_dir().join(format!("vmm-stampkey-{}", crate::env::new_id()));
        let scratch = root.join("tmp");
        let a = selftest_stamp(&scratch).expect("key");
        let b = selftest_stamp(&scratch).expect("key");
        assert_eq!(a, b, "same boot, binary and profile");
        assert!(a.0.starts_with(root.join("cache").join("selftest")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Every canary names a probe of the matrix (a rename would make each other controller
    /// fall back to the full run).
    #[test]
    fn every_canary_is_a_probe_of_the_matrix() {
        let src = include_str!("policy.rs");
        for c in SELFTEST_CANARY
            .iter()
            .filter(|c| **c != RESPONSIBILITY_PROBE)
        {
            assert!(src.matches(&format!("\"{c}\",")).count() >= 2, "{c}");
        }
        // the named probe is a case of the matrix too (the const, used in the cases list)
        assert!(src.contains("                RESPONSIBILITY_PROBE,\n                false,"));
    }

    /// warm-teardown (2026-11-04): `mcp` blocks SIGTERM/SIGHUP/SIGINT in every thread
    /// (`ctl::block_termination_signals`); a confined program must not inherit that mask, or
    /// wineserver never takes the controller's SIGINT (every stop waited 3-5 s and SIGKILLed the
    /// server). A shell that sends itself SIGINT and SIGTERM must die of one of them although its
    /// spawner blocks both.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the disclaimed exec under test is the confined spawn path"
    )]
    fn a_confined_program_starts_with_termination_signals_unblocked() {
        use std::os::unix::process::ExitStatusExt;
        // a thread of its own: the mask change stays out of the test harness's threads
        let st = std::thread::spawn(|| {
            let mut blocked = clean_sigmask();
            for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
                // SAFETY: `blocked` is initialised; sigaddset only writes into it.
                unsafe { libc::sigaddset(&mut blocked, sig) };
            }
            // SAFETY: blocking signals in this thread only.
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, std::ptr::null_mut()) };
            let sh = Path::new("/bin/sh");
            let argv: Vec<OsString> = ["sh", "-c", "kill -INT $$; kill -TERM $$; exit 3"]
                .iter()
                .map(OsString::from)
                .collect();
            let mut cmd = Command::new(sh);
            disclaim_exec(&mut cmd, sh, &argv, &[], false);
            cmd.status().expect("spawn")
        })
        .join()
        .unwrap();
        // (SIGINT is ignored, not blocked, under a shell's background job: then SIGTERM ends it;
        // dispositions are inherited as they are, only the mask is reset)
        assert!(
            matches!(st.signal(), Some(libc::SIGINT | libc::SIGTERM)),
            "a blocked mask was inherited: {st:?}"
        );
    }

    /// XVF1 fixture: a fake data root `x9` (a temp folder, never a real drive), a home beside it,
    /// links from the home to the root and one on the root that leads back home.
    fn xvf1_roots(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base =
            real_path(&std::env::temp_dir()).join(format!("vmm-xvf1{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let x9 = base.join("X9 drive/vmmate");
        let home = base.join("home");
        std::fs::create_dir_all(x9.join("prefixes/e")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&x9, home.join("x9link")).unwrap();
        std::os::unix::fs::symlink(x9.join("prefixes/e"), home.join("elink")).unwrap();
        std::os::unix::fs::symlink(&home, x9.join("back")).unwrap();
        (base, x9, home)
    }

    fn os(v: &[&dyn AsRef<OsStr>]) -> Vec<OsString> {
        v.iter().map(|s| s.as_ref().to_os_string()).collect()
    }

    /// XVF1: a disclaimed child is refused any path on a data root, as an argument (also
    /// `--x=/path`), an environment value (also an element of a `:` list), its working directory
    /// or its program, also when a link in the home leads there; unrelated paths pass, and with no
    /// mapping nothing is checked.
    #[test]
    fn a_disclaimed_child_gets_no_path_on_a_data_root() {
        let (base, x9, home) = xvf1_roots("g");
        let g = RootGuard::new(vec![("x9".into(), x9.clone())], vec![], vec![]);
        let exe = Path::new("/usr/bin/true");
        let none: [(OsString, OsString); 0] = [];
        let refuse = |argv: &[OsString], env: &[(OsString, OsString)], cwd: Option<&Path>| {
            g.refusal(exe, argv, env, cwd)
        };
        let frames = home.join("frames/0123456789abcdef");
        assert_eq!(
            refuse(
                &os(&[
                    &exe,
                    &"--frames",
                    &frames,
                    &"-p",
                    &"(version 1)\n(deny default)"
                ]),
                &[
                    ("HOME".into(), home.clone().into()),
                    ("PATH".into(), "/usr/bin:/bin".into())
                ],
                Some(home.as_path()),
            ),
            None
        );
        let why = refuse(
            &os(&[&exe, &"--frames", &x9.join("prefixes/e/frames")]),
            &none,
            None,
        )
        .unwrap();
        assert!(
            why.starts_with("argument ") && why.contains("is on data root x9"),
            "{why}"
        );
        let eq = format!("--frames={}", x9.join("prefixes/e/frames").display());
        assert!(
            refuse(&os(&[&exe, &eq]), &none, None)
                .unwrap()
                .starts_with("argument ")
        );
        let env: [(OsString, OsString); 1] = [("WINEPREFIX".into(), x9.join("prefixes/e").into())];
        let why = refuse(&os(&[&exe]), &env, None).unwrap();
        assert!(why.starts_with("env WINEPREFIX "), "{why}");
        let list = format!("/usr/bin:{}/bin:/bin", x9.display());
        let why = refuse(&os(&[&exe]), &[("PATH".into(), list.clone().into())], None).unwrap();
        assert!(why.starts_with("env PATH "), "{why}");
        let cwd = x9.join("prefixes/e/drive_c");
        let why = refuse(&os(&[&exe]), &none, Some(cwd.as_path())).unwrap();
        assert!(why.starts_with("cwd "), "{why}");
        let why = g
            .refusal(&x9.join("bin/tool"), &os(&[&"tool"]), &none, None)
            .unwrap();
        assert!(why.starts_with("program "), "{why}");
        // a link in the home on the way (its parent), a link as the last component, and .. out of
        // a home folder
        for p in [
            home.join("x9link/prefixes/e/frames"),
            home.join("elink"),
            home.join("../X9 drive/vmmate/prefixes"),
        ] {
            assert!(
                refuse(&os(&[&exe, &p]), &none, None).is_some(),
                "{}",
                p.display()
            );
        }
        // APFS ignores case: another spelling of the same folder is the root too
        let upper = PathBuf::from(x9.to_string_lossy().to_uppercase()).join("prefixes");
        assert!(
            refuse(&os(&[&exe, &upper]), &none, None).is_some(),
            "{}",
            upper.display()
        );
        // only roots on a mounted volume are guarded when the mapping is loaded
        assert!(on_mounted_volume(Path::new("/Volumes/External SSD/vmmate")));
        assert!(on_mounted_volume(Path::new(
            "/System/Volumes/Data/Volumes/X9/vmmate"
        )));
        assert!(!on_mounted_volume(Path::new("/Volumes")));
        assert!(!on_mounted_volume(&x9));
        // nothing on the root is looked at: its link that leads home is not followed
        assert!(refuse(&os(&[&exe, &x9.join("back/frames")]), &none, None).is_some());
        // the root as the mapping may spell it (through /var -> /private/var on a Mac)
        let spelled = std::env::temp_dir()
            .join(format!("vmm-xvf1g-{}", std::process::id()))
            .join("X9 drive/vmmate");
        let g2 = RootGuard::new(vec![("x9".into(), spelled)], vec![], vec![]);
        assert!(
            g2.refusal(exe, &os(&[&exe, &x9.join("f")]), &none, None)
                .is_some()
        );
        // the inherited environment of a helper leaves such values out, only the elements of a list
        assert_eq!(
            g.without_roots(OsStr::new(&list)),
            Some("/usr/bin:/bin".into())
        );
        assert_eq!(g.without_roots(x9.join("t").as_os_str()), None);
        assert_eq!(
            g.without_roots(OsStr::new("/usr/bin")),
            Some("/usr/bin".into())
        );
        // no mapping (the switch off): nothing is checked
        let off = RootGuard::new(vec![], vec![], vec![]);
        assert_eq!(
            off.refusal(exe, &os(&[&exe, &x9.join("f")]), &env, Some(x9.as_path())),
            None
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// XVF1 (plan review): a confined spawn on the helper route (`xvol::Route::Helper`: the
    /// vmmate-volumes helper execs sandbox-exec, WINEPREFIX and the working directory on the root)
    /// passes; the same spawn exec'd as sandbox-exec itself (`Route::Disclaim`), or by a program
    /// that only shares the helper's name, is refused.
    #[test]
    fn only_the_external_volume_helper_may_be_given_a_data_root_path() {
        let (base, x9, home) = xvf1_roots("h");
        let helper = home.join("libexec").join(crate::xvol::HELPER_NAME);
        let g = RootGuard::new(
            vec![("x9".into(), x9.clone())],
            vec![helper.clone()],
            vec![],
        );
        let prefix = x9.join("prefixes/e");
        let env: [(OsString, OsString); 1] = [("WINEPREFIX".into(), prefix.clone().into())];
        let tail: [&dyn AsRef<OsStr>; 4] =
            [&"-p", &"(version 1)", &"/engine/bin/wine", &"C:\\app.exe"];
        let mut via_helper = os(&[&helper, &SANDBOX_EXEC]);
        via_helper.extend(os(&tail));
        let cwd = prefix.join("drive_c");
        assert_eq!(
            g.refusal(&helper, &via_helper, &env, Some(cwd.as_path())),
            None
        );
        let mut direct = os(&[&SANDBOX_EXEC]);
        direct.extend(os(&tail));
        let why = g
            .refusal(Path::new(SANDBOX_EXEC), &direct, &env, Some(cwd.as_path()))
            .unwrap();
        assert!(
            why.starts_with("env WINEPREFIX ") && why.contains("data root x9"),
            "{why}"
        );
        let other = home.join("other").join(crate::xvol::HELPER_NAME);
        assert!(g.refusal(&other, &via_helper, &env, None).is_some());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// XVF1: a refused disclaimed spawn fails with ENOTSUP and runs nothing; the same spawn
    /// without the data-root path runs.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the disclaimed exec under test is the confined spawn path"
    )]
    fn a_refused_disclaimed_spawn_fails_with_enotsup_and_runs_nothing() {
        let (base, x9, _) = xvf1_roots("s");
        let g = RootGuard::new(vec![("x9".into(), x9.clone())], vec![], vec![]);
        let sh = Path::new("/bin/sh");
        let marker = base.join("ran");
        let script = format!("/usr/bin/touch '{}'", marker.display());
        let argv = os(&[&"sh", &"-c", &script, &x9.join("prefixes/e")]);
        let refused = g.refusal(sh, &argv, &[], None);
        assert!(refused.is_some());
        let mut cmd = Command::new(sh);
        disclaim_exec_unless(&mut cmd, sh, &argv, &[], false, None, refused);
        let e = cmd.status().unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOTSUP), "{e}");
        assert!(!marker.exists());
        let argv = os(&[&"sh", &"-c", &script]);
        let mut cmd = Command::new(sh);
        let refused = g.refusal(sh, &argv, &[], None);
        disclaim_exec_unless(&mut cmd, sh, &argv, &[], false, None, refused);
        assert!(cmd.status().unwrap().success());
        assert!(marker.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// XVF1: a home-side frames folder is granted like the run's guest folder: read-write inside,
    /// the folder itself neither removable nor replaceable, its ancestors' metadata readable.
    #[test]
    fn a_home_side_frames_folder_is_granted_like_the_guest_folder() {
        let root = std::env::temp_dir().join(format!("vmm-xvf1p-{}", std::process::id()));
        std::fs::create_dir_all(root.join("env")).unwrap();
        let frames = root.join("home/frames/0123456789abcdef");
        let p = ProfileSpec {
            frames_dir: Some(frames.clone()),
            ..spec(&root)
        }
        .render()
        .unwrap();
        let f = sbpl_path(&real_path(&frames)).unwrap();
        let g = sbpl_path(&real_path(&root.join("guest"))).unwrap();
        let sub = |d: &str| format!("  (subpath \"{d}\")\n");
        assert_eq!(p.matches(&sub(&f)).count(), 2, "{p}");
        assert_eq!(p.matches(&sub(&f)).count(), p.matches(&sub(&g)).count());
        assert!(
            p.contains(&format!(" (literal \"{g}\") (literal \"{f}\"))")),
            "{p}"
        );
        assert!(!spec(&root).render().unwrap().contains(&f));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// XVF1: the loader guards a root by where it is mounted, links on the
    /// way resolved: under /Volumes/<v> in any case, through a home link that leads there, or on
    /// an external volume mounted anywhere (the kernel's table, never the volume); a root on the
    /// startup disk is not guarded.
    #[test]
    fn roots_are_guarded_where_they_are_mounted() {
        let (base, x9, home) = xvf1_roots("m");
        let mnt = base.join("mnt");
        std::fs::create_dir_all(mnt.join("vmmate")).unwrap();
        std::os::unix::fs::symlink("/Volumes/Some Drive", home.join("drive")).unwrap();
        std::os::unix::fs::symlink(&mnt, home.join("mntlink")).unwrap();
        let ext = vec![fold_case(&mnt)];
        assert!(guarded_root(Path::new("/Volumes/External SSD/vmmate"), &[]));
        assert!(guarded_root(Path::new("/volumes/external ssd/vmmate"), &[]));
        assert!(guarded_root(&home.join("drive/vmmate"), &[]));
        assert!(guarded_root(&mnt.join("vmmate"), &ext));
        assert!(guarded_root(&home.join("mntlink/vmmate"), &ext));
        assert!(!guarded_root(&x9, &ext));
        assert!(!guarded_root(&mnt.join("vmmate"), &[]));
        assert!(on_mounted_volume(Path::new("/VOLUMES/x9/v")));
        // the real mount table: the startup disk is there and never counts as external
        let all = mount_points();
        assert!(all.iter().any(|m| m == Path::new("/")), "{all:?}");
        assert!(!external_mounts().iter().any(|m| m == Path::new("/")));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// XVF1: the guard is wired into each spawn path, through the loader: with
    /// a temp root added (`guard_extra_roots`, this thread only), `disclaim_exec`,
    /// `disclaim_exec_fd3` and a confined spawn (`command_with_fd3`) given a path there fail with
    /// ENOTSUP and run nothing; an unreadable mapping is not needed for that and the hook ends with
    /// an empty list.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the disclaimed exec under test is the confined spawn path"
    )]
    fn every_disclaimed_spawn_path_refuses_a_data_root_path() {
        let (base, x9, _) = xvf1_roots("w");
        let marker = base.join("ran");
        let script = format!("/usr/bin/touch '{}'", marker.display());
        let sh = Path::new("/bin/sh");
        let argv = os(&[&"sh", &"-c", &script, &x9.join("prefixes/e")]);
        guard_extra_roots(vec![("x9".into(), x9.clone())]);
        let mut a = Command::new(sh);
        disclaim_exec(&mut a, sh, &argv, &[], false);
        let ea = a.status().unwrap_err();
        let mut b = Command::new(sh);
        let null = std::fs::File::open("/dev/null").unwrap();
        disclaim_exec_fd3(
            &mut b,
            sh,
            &argv,
            &[],
            false,
            Some(high_dup(std::os::fd::AsFd::as_fd(&null))),
        );
        let eb = b.status().unwrap_err();
        let mut c = Command::new(sh);
        c.current_dir(x9.join("prefixes/e"));
        disclaim_exec(&mut c, sh, &os(&[&"sh", &"-c", &"exit 0"]), &[], false);
        let ec = c.status().unwrap_err();
        // a confined spawn of an environment inside the root (its working directory is there)
        std::fs::create_dir_all(x9.join("env")).unwrap();
        let sp = ConfinedSpawner::new(&spec(&x9)).unwrap();
        let ed = sp
            .command(sh, ["-c", script.as_str()], &[])
            .status()
            .unwrap_err();
        guard_extra_roots(vec![]);
        for (what, e) in [
            ("disclaim_exec", ea),
            ("disclaim_exec_fd3", eb),
            ("cwd", ec),
            ("confined", ed),
        ] {
            assert_eq!(e.raw_os_error(), Some(libc::ENOTSUP), "{what}: {e}");
        }
        assert!(!marker.exists());
        // the hook ended: the same spawn runs
        let mut a = Command::new(sh);
        disclaim_exec(&mut a, sh, &argv, &[], false);
        assert!(a.status().unwrap().success());
        assert!(marker.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// XVF1: an unreadable mapping refuses every disclaimed spawn but the
    /// helper's; a firmlinked spelling of a path on the root is refused; a helper's inherited
    /// environment loses the variables there and the root's elements of a list.
    #[test]
    fn the_guard_fails_closed_and_strips_inherited_values() {
        let (base, x9, home) = xvf1_roots("c");
        let helper = home.join("libexec").join(crate::xvol::HELPER_NAME);
        let mut broken = RootGuard::new(vec![], vec![helper.clone()], vec![]);
        broken.broken = Some("bad json".into());
        let why = broken
            .refusal(Path::new("/usr/bin/true"), &[], &[], None)
            .unwrap();
        assert!(
            why.contains("cannot be read") && why.contains("bad json"),
            "{why}"
        );
        assert_eq!(broken.refusal(&helper, &[], &[], None), None);
        let g = RootGuard::new(vec![("x9".into(), x9.clone())], vec![], vec![]);
        let firm = Path::new("/System/Volumes/Data")
            .join(x9.strip_prefix("/").unwrap())
            .join("f");
        if firm.parent().is_some_and(Path::exists) {
            assert!(
                g.refusal(Path::new("/usr/bin/true"), &os(&[&firm]), &[], None)
                    .is_some()
            );
        }
        let list = format!("/usr/bin:{}/bin", x9.display());
        let out = g.strip_env([
            ("PATH".into(), list.into()),
            ("CARGO_TARGET_DIR".into(), x9.join("targets/l").into()),
            ("HOME".into(), home.clone().into()),
        ]);
        assert_eq!(
            out,
            vec![
                (OsString::from("PATH"), OsString::from("/usr/bin")),
                (OsString::from("HOME"), home.into_os_string()),
            ]
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
