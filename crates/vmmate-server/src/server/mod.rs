// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The native vmmate-server (docs/designs/vmmate-server.md, phase 2): one arm64 process per
//! environment, started by the wineserver (patch 0046) inside the environment's sandbox,
//! owning the registry family. Two threads:
//! - the **request thread** serves the rings (proto.rs): it scans the pending bitmap, handles
//!   every posted channel, spins briefly while requests keep coming and otherwise sleeps on
//!   the doorbell (`os_sync_wait_on_address`): 0 % CPU at rest;
//! - the **event thread** sleeps in kqueue on what is not a request: client processes exiting
//!   (their key handles close, their channels are freed), the wineserver's control socket
//!   (flush now / it exited), the 30 s save timer and termination signals; it hands each
//!   event to the request thread, which owns all state.

#[cfg(test)]
mod con4_tests;
pub mod dq;
#[cfg(test)]
mod fuzz_tests;
pub mod host;
#[cfg(test)]
mod inst1_tests;
#[cfg(test)]
mod local_tests;
// the wineserver's Mach msync port; Linux (a test host) has none, so connect always fails there
#[cfg_attr(target_os = "linux", path = "msync_linux.rs")]
pub mod msync;
#[cfg(test)]
mod offloop_tests;
pub mod reg;
pub mod saver;
#[cfg(test)]
mod saver_tests;
pub mod sec;
#[cfg(test)]
mod snap_tests;
#[cfg(test)]
mod tests;

use crate::client::{now_ns, wait, wake};
use crate::layout;
use crate::proto::*;
use host::{malloc_stats, own_footprint};
use reg::{Ctx, HiveSource, PrefixType, Reg, Reply, Snap};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::io::{FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex};
use vmmate_server::host::{kq, pthread_set_qos_class_self_np};

/// Wine's SERVER_PROTOCOL_VERSION this server's request layouts are written for.
pub const WINE_PROTOCOL: u32 = 1813;

/// What the wineserver tells the native server at start (control socket, little endian):
/// magic "VMMS", version, protocol, prefix type, default prefix type, server start (i64),
/// pagesize, msync on, casemap entries, user path chars, machines, then the strings and tables.
pub struct Init {
    pub protocol: u32,
    pub prefix_type: PrefixType,
    pub default_type: PrefixType,
    pub server_start: i64,
    pub pagesize: usize,
    pub msync: bool,
    pub casemap: Vec<u16>,
    pub user_path: Vec<u16>,
    pub machines: Vec<u16>,
    pub config_dir: PathBuf,
    pub server_dir: PathBuf,
    pub msync_name: String,
}

fn prefix(n: u32) -> PrefixType {
    match n {
        1 => PrefixType::B32,
        2 => PrefixType::B64,
        _ => PrefixType::Unknown,
    }
}

impl Init {
    pub fn read(r: &mut impl Read) -> std::io::Result<Init> {
        let mut h = [0u8; 56];
        r.read_exact(&mut h)?;
        let g = |o: usize| get32(&h, o).unwrap_or(0);
        if &h[0..4] != b"VMMS" || g(4) != 1 {
            return Err(std::io::Error::other("bad init header"));
        }
        let (casemap_len, user_len, nmach) = (g(36) as usize, g(40) as usize, g(44) as usize);
        let (cfg_len, srv_len, ms_len) = (g(48) as usize, g(52) as usize, 0usize);
        let mut rest =
            vec![0u8; casemap_len * 2 + user_len * 2 + nmach * 2 + cfg_len + srv_len + 4];
        r.read_exact(&mut rest)?;
        let mut off = 0;
        let mut take = |n: usize| {
            let s = rest[off..off + n].to_vec();
            off += n;
            s
        };
        let casemap = reg::bytes_u16s(&take(casemap_len * 2));
        let user_path = reg::bytes_u16s(&take(user_len * 2));
        let machines = reg::bytes_u16s(&take(nmach * 2));
        let config_dir = PathBuf::from(String::from_utf8_lossy(&take(cfg_len)).into_owned());
        let server_dir = PathBuf::from(String::from_utf8_lossy(&take(srv_len)).into_owned());
        let ms = u32::from_le_bytes(take(4).try_into().unwrap()) as usize + ms_len;
        let mut name = vec![0u8; ms];
        r.read_exact(&mut name)?;
        Ok(Init {
            protocol: g(8),
            prefix_type: prefix(g(12)),
            default_type: prefix(g(16)),
            server_start: get64(&h, 20).unwrap_or(0) as i64,
            pagesize: g(28) as usize,
            msync: g(32) != 0,
            casemap,
            user_path,
            machines,
            config_dir,
            server_dir,
            msync_name: String::from_utf8_lossy(&name).into_owned(),
        })
    }
}

enum Ev {
    ProcExit(u32),
    Save,
    /// the saver thread has a result
    SaveDone,
    Stats,
    Flush,
    Stop,
}

struct Shared {
    queue: Mutex<VecDeque<Ev>>,
    flag: AtomicBool,
    spin_ns: AtomicU64,
}

#[derive(Default)]
struct Chan {
    input: Vec<u8>,
    output: Vec<u8>,
}

/// The channels a request has come through (bit `ch % 64` of word `ch / 64`), and the only
/// channel headers the exit and shutdown scans read. A client claims a channel just before
/// posting its first request, so an owned channel is one served or pending (a client that dies
/// between the claim and the post keeps its channel). Reading every header instead put one page
/// per channel (4096 x 16 KiB = 64 MiB) of the anonymous shared ring into the server's
/// footprint at the first process exit (MP107-REG).
struct Served([u64; CHANNELS / 64]);

impl Served {
    fn add(&mut self, ch: usize) {
        if ch < CHANNELS {
            self.0[ch / 64] |= 1 << (ch % 64);
        }
    }

    /// The served channels and those with a request pending (not yet taken off the bitmap).
    fn with_pending(&self, r: Ring) -> [u64; CHANNELS / 64] {
        core::array::from_fn(|wi| self.0[wi] | r.pending(wi).load(Ordering::Acquire))
    }
}

/// The channels named by `words`' set bits, in order.
fn channels_of(words: [u64; CHANNELS / 64]) -> impl Iterator<Item = usize> {
    (0..CHANNELS / 64).flat_map(move |wi| {
        let mut bits = words[wi];
        core::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let b = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            Some(wi * 64 + b)
        })
    })
}

pub struct Server {
    pub reg: Reg,
    ring: Ring,
    chans: Vec<Chan>,
    served: Served,
    msync: Option<msync::Msync>,
    config_dir: PathBuf,
    server_dir: PathBuf,
    kq: RawFd,
    ctl: RawFd,
    shared: Arc<Shared>,
    pub requests: u64,
    /// the one-shot save timer is armed (a hive is dirty)
    save_armed: bool,
    save_secs: isize,
    saver: saver::Saver,
    /// spin budgets (normal, machine overloaded) and the last load check
    spin_base: u64,
    spin_overload: u64,
    load_checked: u64,
    ncpu: f64,
    /// the spin keeps its budget through a burst (INST1 part 2, piece S: [`burst_spin_on`])
    spin_bursts: bool,
    /// CON4 (`VMMATE_SRV_SHM=1`): the mirror's read-only and the ring's read-write descriptors,
    /// sent to the wineserver with the ready byte (main_ctl), then closed
    client_fds: Option<[RawFd; 2]>,
    /// CON4: the controller's 4 KiB copy of the change counter (`vmmate-registry`, never mapped)
    snapshot: Option<Snapshot>,
}

/// CON4: `<server dir>/vmmate-registry` when the mirror is a shared-memory object: 4 KiB that
/// crates/vmmate/src/warm.rs `read_counters` parses (the mirror magic at 0, the change block at
/// layout.rs `W_CHG_MAGIC`..), written through the server's own descriptor and never mapped or
/// read, so truncating, replacing or planting it can mislead only the controller, which already
/// treats it as hostile. The counters come from the writer's own values.
struct Snapshot {
    fd: RawFd,
    dir: PathBuf,
    last: (u64, u64, u64),
    written_ns: u64,
}

/// The change block of a snapshot: the change magic, then gen, watch gen, watch mask.
fn snapshot_block(c: (u64, u64, u64)) -> [u8; 32] {
    let mut b = [0u8; 32];
    b[0..8].copy_from_slice(&layout::CHG_MAGIC.to_le_bytes());
    b[8..16].copy_from_slice(&c.0.to_le_bytes());
    b[16..24].copy_from_slice(&c.1.to_le_bytes());
    b[24..32].copy_from_slice(&c.2.to_le_bytes());
    b
}

/// The whole snapshot: the mirror magic at 0, the change block, zeros elsewhere (4 KiB).
fn snapshot_page(c: (u64, u64, u64)) -> [u8; layout::HEADER_SIZE] {
    let mut page = [0u8; layout::HEADER_SIZE];
    page[layout::H_MAGIC..layout::H_MAGIC + 8].copy_from_slice(&layout::MAGIC.to_le_bytes());
    page[layout::W_CHG_MAGIC..layout::W_CHG_MAGIC + 32].copy_from_slice(&snapshot_block(c));
    page
}

impl Snapshot {
    /// Create the file (after removing a previous server's) with `c`, or None: a name a guest
    /// planted first wins and the controller sees no counter (no warm session, the safe answer).
    fn create(dir: &Path, c: (u64, u64, u64)) -> Option<Snapshot> {
        let _ = std::fs::remove_file(dir.join(MIRROR_NAME));
        let mut s = Snapshot {
            fd: Self::open_new(dir)?,
            dir: dir.to_path_buf(),
            last: c,
            written_ns: now_ns(),
        };
        if s.write(c) {
            return Some(s);
        }
        // SAFETY: our own descriptor, not kept.
        unsafe { libc::close(s.fd) };
        None
    }

    /// `<dir>/vmmate-registry`, created here (O_EXCL, no link followed), or None.
    fn open_new(dir: &Path) -> Option<RawFd> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::IntoRawFd;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir.join(MIRROR_NAME))
            .ok()?;
        Some(f.into_raw_fd())
    }

    /// The whole 4 KiB at offset 0 (so a truncated file is whole again), true when written.
    fn write(&mut self, c: (u64, u64, u64)) -> bool {
        let page = snapshot_page(c);
        // SAFETY: pwrite of a local buffer through our own descriptor.
        let n = unsafe { libc::pwrite(self.fd, page.as_ptr().cast(), page.len(), 0) };
        n == page.len() as isize
    }

    /// Write `c` if it changed. The name no longer exists (a guest removed our file or renamed
    /// it away): make a new one there (a name a guest took stays the guest's; the controller
    /// already treats the file as hostile). A failed write is retried next time.
    fn update(&mut self, c: (u64, u64, u64), now: u64) {
        if c == self.last {
            return;
        }
        self.written_ns = now;
        let gone = std::fs::symlink_metadata(self.dir.join(MIRROR_NAME))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if gone && let Some(fd) = Self::open_new(&self.dir) {
            // SAFETY: our previous descriptor, replaced.
            unsafe { libc::close(self.fd) };
            self.fd = fd;
        }
        if self.write(c) {
            self.last = c;
        }
    }
}

const MIRROR_NAME: &str = "vmmate-registry";
const RING_NAME: &str = "vmmate-ring";

fn now_ticks() -> i64 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    reg::TICKS_1601_TO_1970 + (d.as_nanos() / 100) as i64
}

/// Create `<dir>/<name>` of `size` bytes, mode 0600, mapped read-write; the file is created
/// under a temporary name and renamed into place by `publish_file`.
fn create_mapping(dir: &Path, name: &str, size: usize) -> std::io::Result<(*mut u8, PathBuf)> {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = dir.join(format!(".{name}.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.set_len(size as u64)?;
    use std::os::unix::io::AsRawFd;
    // SAFETY: mapping a file we own, of the stated size.
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            f.as_raw_fd(),
            0,
        )
    };
    if p == libc::MAP_FAILED {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::last_os_error());
    }
    Ok((p.cast(), tmp))
}

/// CON4: the mirror (read-only for clients) and the ring (read-write), whole 16 KiB pages each, or
/// None (both released).
fn server_objects() -> Option<(crate::shmobj::Obj, crate::shmobj::Obj)> {
    use crate::shmobj::{create, round_up};
    let m = create(round_up(layout::TOTAL_SIZE), true)?;
    let Some(r) = create(round_up(TOTAL_SIZE), false) else {
        // SAFETY: the object made just above, unused.
        unsafe {
            libc::munmap(m.base.cast(), m.len);
            libc::close(m.fd);
        }
        return None;
    };
    Some((m, r))
}

impl Server {
    /// CON4: the controller's snapshot of the change counter, when it changed (`force`: now;
    /// otherwise at most once per millisecond while requests keep coming).
    fn snapshot(&mut self, now: u64, force: bool) {
        let Some(s) = self.snapshot.as_mut() else {
            return;
        };
        if !force && now.saturating_sub(s.written_ns) < 1_000_000 {
            return;
        }
        if let Some(m) = self.reg.mirror.as_ref() {
            s.update(m.changes(), now);
        }
    }

    /// CON4: the descriptors for the wineserver (main_ctl sends them with the ready byte).
    pub fn take_client_fds(&mut self) -> Option<[RawFd; 2]> {
        self.client_fds.take()
    }

    /// Load the hives, create the mirror and the ring. `ctl` is the control socket.
    pub fn start(init: Init, ctl: RawFd) -> Result<Server, String> {
        if init.protocol != WINE_PROTOCOL {
            return Err(format!(
                "protocol {} (built for {WINE_PROTOCOL})",
                init.protocol
            ));
        }
        if !init.msync {
            return Err("msync is off".into());
        }
        let msync = msync::Msync::connect(&init.msync_name, init.pagesize)
            .ok_or_else(|| format!("msync port {} not found", init.msync_name))?;
        let mut reg = Reg::new(init.casemap.clone(), now_ticks());
        // The base's hive snapshot the controller found for these hives:
        // validated here, used only when its key is the sha256 of the hive files below.
        let t0 = std::time::Instant::now();
        let snap = std::env::var_os(SNAPSHOT_ENV)
            .filter(|p| !p.is_empty())
            .and_then(|p| match Snap::open(Path::new(&p)) {
                Ok(s) => Some(s),
                Err(e) => {
                    eprintln!("vmmate-server: hive snapshot not used: {e}");
                    None
                }
            });
        let used = reg.init_registry_from(
            &HiveSource::Dir(&init.config_dir),
            &init.user_path,
            &init.machines,
            init.default_type,
            snap,
            None,
        );
        // a save killed mid-write (crash, kill -9, panic) left its temporary file behind
        let stale = reg::remove_stale_temps(&init.config_dir);
        if stale > 0 {
            eprintln!("vmmate-server: removed {stale} temporary hive file(s) of a killed save");
        }
        if std::env::var_os("VMMATE_SRV_STATS").is_some() {
            eprintln!(
                "vmmate-server: hives loaded in {:.1} ms ({})",
                t0.elapsed().as_secs_f64() * 1e3,
                match (snap.is_some(), used) {
                    (true, true) => "from the snapshot".to_string(),
                    (true, false) => format!(
                        "parsed, {} names and data shared with the snapshot",
                        reg.stats.interned
                    ),
                    _ => "parsed".to_string(),
                }
            );
        }
        if init.prefix_type != PrefixType::Unknown && reg.prefix_type != init.prefix_type {
            return Err(format!(
                "prefix type {:?} differs from the wineserver's {:?}",
                reg.prefix_type, init.prefix_type
            ));
        }
        // CON4 (VMMATE_SRV_SHM=1): the mirror and the ring are objects handed to the wineserver
        // with the ready byte (main_ctl), not files; failing to make one is a failed start (the
        // wineserver then keeps the registry)
        let shm = crate::shmobj::family_on(crate::shmobj::Family::Registry);
        let objs = if shm {
            let (m, r) = server_objects().ok_or("shared memory for the mirror and the ring")?;
            Some((m, r))
        } else {
            None
        };
        // the mirror (layout.rs), now written by its owner
        let mname = MIRROR_NAME;
        let (mbase, mtmp) = match &objs {
            Some((m, _)) => (m.base, None),
            None => {
                let (b, t) = create_mapping(&init.server_dir, mname, layout::TOTAL_SIZE)
                    .map_err(|e| e.to_string())?;
                (b, Some(t))
            }
        };
        // SAFETY: a fresh zeroed mapping of TOTAL_SIZE bytes, never unmapped.
        let w = unsafe {
            crate::writer::Writer::init(
                mbase,
                layout::TOTAL_SIZE,
                init.server_start,
                &init.casemap,
                std::process::id(),
            )
        };
        let Some(w) = w else {
            return Err("mirror init".into());
        };
        if let Some(mtmp) = &mtmp {
            std::fs::rename(mtmp, init.server_dir.join(mname)).map_err(|e| e.to_string())?;
        }
        reg.mirror = Some(w);
        // The change counter, from here on (the hives loaded above are not changes); only
        // this native owner of the registry advertises it (controller-warm-session.md).
        let linked = reg.watched_links();
        if let Some(m) = reg.mirror.as_mut() {
            m.enable_changes(linked);
        }
        // local opens (docs/designs/registry.md); VMMATE_REG_LOCAL=0 keeps every open a request
        reg.vmm_root(std::env::var("VMMATE_REG_LOCAL").as_deref() != Ok("0"));
        // the ring
        let rname = RING_NAME;
        let (rbase, rtmp) = match &objs {
            Some((_, r)) => (r.base, None),
            None => {
                let (b, t) = create_mapping(&init.server_dir, rname, TOTAL_SIZE)
                    .map_err(|e| e.to_string())?;
                (b, Some(t))
            }
        };
        let ring = Ring { base: rbase };
        ring.a32(H_VERSION).store(VERSION, Ordering::Relaxed);
        ring.a64(H_SERVER_START)
            .store(init.server_start as u64, Ordering::Relaxed);
        ring.a32(H_SERVER_PID)
            .store(std::process::id(), Ordering::Relaxed);
        ring.a32(H_PROTOCOL).store(WINE_PROTOCOL, Ordering::Relaxed);
        // this server empties deferred-close slots (dq.rs); a client defers only if it sees the bit
        ring.a32(H_FEATURES).store(HF_DCLOSE, Ordering::Relaxed);
        ring.a64(H_MAGIC).store(MAGIC, Ordering::Release);
        if let Some(rtmp) = &rtmp {
            std::fs::rename(rtmp, init.server_dir.join(rname)).map_err(|e| e.to_string())?;
        }
        // CON4: no file names either object; the controller's counter gets its own small file
        let snapshot = objs.as_ref().and_then(|_| {
            let _ = std::fs::remove_file(init.server_dir.join(rname));
            let c = reg.mirror.as_ref().map_or((0, 0, 0), |m| m.changes());
            Snapshot::create(&init.server_dir, c)
        });
        let client_fds = objs.map(|(m, r)| [m.fd, r.fd]);

        // SAFETY: plain kqueue creation.
        let kq = unsafe { kq::kqueue() };
        if kq < 0 {
            return Err("kqueue".into());
        }
        let spin_us: u64 = std::env::var("VMMATE_SRV_SPIN_US")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            flag: AtomicBool::new(false),
            spin_ns: AtomicU64::new(spin_us * 1000),
        });
        let mut chans = Vec::with_capacity(CHANNELS);
        chans.resize_with(CHANNELS, Chan::default);
        let saver = {
            let (sh, ring) = (shared.clone(), ring);
            let sync = match std::env::var("VMMATE_SRV_SAVE_SYNC") {
                Err(_) => false,
                Ok(v) if v == "0" => false,
                Ok(v) if v == "1" => true,
                Ok(v) => {
                    eprintln!(
                        "vmmate-server: VMMATE_SRV_SAVE_SYNC={v:?} is not 0 or 1: background saves"
                    );
                    false
                }
            };
            saver::Saver::new(sync, Arc::new(move || post(&sh, ring, Ev::SaveDone)))
        };
        Ok(Server {
            reg,
            ring,
            chans,
            served: Served([0; CHANNELS / 64]),
            msync: Some(msync),
            config_dir: init.config_dir,
            server_dir: init.server_dir,
            kq,
            ctl,
            shared,
            requests: 0,
            save_armed: false,
            save_secs: std::env::var("VMMATE_SRV_SAVE_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
            saver,
            spin_base: spin_us * 1000,
            spin_overload: std::env::var("VMMATE_SRV_OVERLOAD_SPIN_US")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0)
                * 1000,
            load_checked: 0,
            // SAFETY: plain sysconf.
            ncpu: unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as f64,
            spin_bursts: burst_spin_on(&|name| std::env::var_os(name)),
            client_fds,
            snapshot,
        })
    }

    fn watch_pid(&self, pid: u32) -> bool {
        let ev = kq::kevent {
            ident: pid as usize,
            filter: kq::EVFILT_PROC,
            flags: kq::EV_ADD | kq::EV_ONESHOT,
            fflags: kq::NOTE_EXIT,
            data: 0,
            udata: core::ptr::null_mut(),
        };
        // SAFETY: registering one event on our kqueue.
        let r = unsafe { kq::kevent(self.kq, &ev, 1, core::ptr::null_mut(), 0, core::ptr::null()) };
        r == 0
    }

    /// Spawn the event thread.
    pub fn spawn_events(&self) {
        let kq = self.kq;
        let ctl = self.ctl;
        let shared = self.shared.clone();
        let ring = self.ring;
        std::thread::Builder::new()
            .name("events".into())
            .spawn(move || event_thread(kq, ctl, shared, ring))
            .expect("event thread");
    }

    fn post_reply(&self, ch: usize, kind: u32, off: usize, part: &[u8], total: usize) {
        let r = &self.ring;
        if !part.is_empty() {
            // SAFETY: part.len() <= PAYLOAD; the channel's payload is in the mapping.
            unsafe { core::ptr::copy_nonoverlapping(part.as_ptr(), r.payload(ch), part.len()) };
        }
        r.ch32(ch, C_KIND).store(kind, Ordering::Relaxed);
        r.ch32(ch, C_PART_OFF).store(off as u32, Ordering::Relaxed);
        r.ch32(ch, C_PART_LEN)
            .store(part.len() as u32, Ordering::Relaxed);
        r.ch32(ch, C_TOTAL).store(total as u32, Ordering::Relaxed);
        r.ch32(ch, C_STATE).store(REPLY, Ordering::Release);
        fence(Ordering::SeqCst);
        if r.ch32(ch, C_WAITS).load(Ordering::Relaxed) != 0 {
            wake(r.ch32(ch, C_STATE));
        }
    }

    fn send_output(&mut self, ch: usize, off: usize) {
        let total = self.chans[ch].output.len();
        if off > total {
            self.post_reply(ch, PART_ERR, 0, &[], 0);
            return;
        }
        let end = (off + PAYLOAD).min(total);
        let part = std::mem::take(&mut self.chans[ch].output);
        self.post_reply(ch, PART_REP, off, &part[off..end], total);
        self.chans[ch].output = part;
    }

    fn serve_channel(&mut self, ch: usize) {
        self.served.add(ch);
        let r = self.ring;
        if r.ch32(ch, C_STATE).load(Ordering::Acquire) != REQUEST {
            return;
        }
        let owner = r.ch32(ch, C_OWNER).load(Ordering::Acquire);
        if owner == 0 {
            return;
        }
        match r.ch32(ch, C_KIND).load(Ordering::Relaxed) {
            PART_REQ => {
                let off = r.ch32(ch, C_PART_OFF).load(Ordering::Relaxed) as usize;
                let len = r.ch32(ch, C_PART_LEN).load(Ordering::Relaxed) as usize;
                let total = r.ch32(ch, C_TOTAL).load(Ordering::Relaxed) as usize;
                if len > PAYLOAD || total > MESSAGE_MAX || off + len > total {
                    self.post_reply(ch, PART_ERR, 0, &[], 0);
                    return;
                }
                if off == 0 {
                    self.chans[ch].input.clear();
                }
                if off != self.chans[ch].input.len() {
                    self.post_reply(ch, PART_ERR, 0, &[], 0);
                    return;
                }
                let mut part = vec![0u8; len];
                // SAFETY: len <= PAYLOAD.
                unsafe { core::ptr::copy_nonoverlapping(r.payload(ch), part.as_mut_ptr(), len) };
                self.chans[ch].input.extend_from_slice(&part);
                if self.chans[ch].input.len() < total {
                    self.post_reply(ch, PART_ACK, 0, &[], 0);
                    return;
                }
                let msg = std::mem::take(&mut self.chans[ch].input);
                let winpid = r.ch32(ch, C_WINPID).load(Ordering::Relaxed);
                let flags = r.ch32(ch, C_FLAGS).load(Ordering::Relaxed);
                // the sender's deferred closes (dq.rs); a slot that is not its own fails the
                // request: closes it believes done could not be applied
                let dslot = r.ch32(ch, C_DSLOT).load(Ordering::Relaxed);
                let Ok(dslot) = dq::slot_of(r, dslot, owner, winpid) else {
                    self.chans[ch].input = msg;
                    self.post_reply(ch, PART_ERR, 0, &[], 0);
                    return;
                };
                let out = self.handle_message(&msg, owner, winpid, flags, dslot);
                self.chans[ch].output = out;
                self.chans[ch].input = msg;
                self.send_output(ch, 0);
            }
            PART_PULL => {
                let off = r.ch32(ch, C_PART_OFF).load(Ordering::Relaxed) as usize;
                self.send_output(ch, off);
            }
            _ => self.post_reply(ch, PART_ERR, 0, &[], 0),
        }
    }

    /// Make sure `winpid` is the live process `unix_pid` (a new process with a reused id
    /// replaces a stale table).
    fn register(&mut self, winpid: u32, unix_pid: u32, wow64: bool) {
        let mut fresh = false;
        match self.reg.procs.get(&winpid).map(|p| p.unix_pid) {
            Some(u) if u == unix_pid => {}
            Some(0) => fresh = true,
            Some(_) => {
                self.reg.process_gone(winpid);
                fresh = true;
            }
            None => fresh = true,
        }
        if fresh {
            let p = self.reg.proc_mut(winpid);
            p.unix_pid = unix_pid;
            p.wow64 = wow64;
            if !self.watch_pid(unix_pid) {
                // already gone
                self.process_exit(unix_pid);
            }
        } else if wow64 {
            // a process started without a parent becomes WoW64 once its main image is known (patch 0091)
            self.reg.proc_mut(winpid).wow64 = true;
        }
    }

    fn handle_message(
        &mut self,
        msg: &[u8],
        unix_pid: u32,
        winpid: u32,
        flags: u32,
        dslot: Option<usize>,
    ) -> Vec<u8> {
        self.requests += 1;
        let parsed = (|| {
            let op = get32(msg, 0)?;
            let mflags = get32(msg, 4)?;
            let reply_max = get32(msg, 8)? as usize;
            let data_len = get32(msg, 12)? as usize;
            let extra_len = get32(msg, 16)? as usize;
            let fixed = msg.get(MSG_HEADER..MSG_HEADER + FIXED)?;
            let d0 = MSG_HEADER + FIXED;
            let data = msg.get(d0..d0.checked_add(data_len)?)?;
            let extra = msg.get(d0 + data_len..(d0 + data_len).checked_add(extra_len)?)?;
            Some((op, mflags, reply_max, fixed, data, extra))
        })();
        let Some((op, mflags, reply_max, fixed, data, extra)) = parsed else {
            return reply_message(
                reg::STATUS_INVALID_PARAMETER,
                &[0; 64],
                &Reply::default(),
                &[],
            );
        };
        let (token, extra) = if mflags & MF_TOKEN != 0 {
            let tl = get32(extra, 0).unwrap_or(0) as usize;
            let t = extra.get(4..4 + tl).and_then(sec::Token::parse);
            (t, extra.get(4 + tl..).unwrap_or(&[]))
        } else {
            (None, extra)
        };
        self.register(winpid, unix_pid, flags & CF_WOW64 != 0);
        self.reg.now = now_ticks();
        // deferred closes (dq.rs), in front of the request: the sender's, and everybody's when
        // the request can see another process's handles
        dq::prelude(&mut self.reg, self.ring, dslot, winpid, op, fixed, extra);
        let ctx = Ctx {
            pid: winpid,
            wow64: flags & CF_WOW64 != 0,
            token: token.as_ref(),
            reply_max,
        };
        let mut rep = Reply::default();
        let f = if op == OP_STATS {
            rep.extra = self.stats_text().into_bytes();
            [0u8; 64]
        } else {
            self.reg.dispatch(op, &ctx, fixed, data, extra, &mut rep)
        };
        // events set or reset by this request, before its reply
        let signals = std::mem::take(&mut self.reg.signals);
        let resets = std::mem::take(&mut self.reg.resets);
        if let Some(m) = self.msync.as_mut() {
            for i in resets {
                m.reset_event(i);
            }
            for i in signals {
                m.set_event(i);
            }
        }
        self.arm_save_timer();
        // (MF_KEEP_CLOSES: the sender is not the bridge; the list waits for the bridge's next request)
        let closes = if mflags & MF_KEEP_CLOSES != 0 {
            Vec::new()
        } else {
            self.reg
                .procs
                .get_mut(&winpid)
                .map(|p| std::mem::take(&mut p.pending_close))
                .unwrap_or_default()
        };
        if rep.need_token {
            return reply_message(STATUS_VMM_NEED_TOKEN, &[0; 64], &Reply::default(), &closes);
        }
        let status = u32::from_le_bytes(f[0..4].try_into().unwrap());
        reply_message(status, &f, &rep, &closes)
    }

    fn arm_save_timer(&mut self) {
        if !self.save_armed && self.reg.any_dirty() {
            // Wine's periodic save, but only while there is something to save
            let ev = kq::kevent {
                ident: 1,
                filter: kq::EVFILT_TIMER,
                flags: kq::EV_ADD | kq::EV_ONESHOT,
                fflags: kq::NOTE_SECONDS,
                data: self.save_secs,
                udata: core::ptr::null_mut(),
            };
            // SAFETY: registering one event on our kqueue.
            unsafe { kq::kevent(self.kq, &ev, 1, core::ptr::null_mut(), 0, core::ptr::null()) };
            self.save_armed = true;
        }
    }

    fn process_exit(&mut self, unix_pid: u32) {
        let gone: Vec<u32> = self
            .reg
            .procs
            .iter()
            .filter(|(_, p)| p.unix_pid == unix_pid)
            .map(|(&w, _)| w)
            .collect();
        for w in gone {
            self.reg.process_gone(w);
        }
        let signals = std::mem::take(&mut self.reg.signals);
        if let Some(m) = self.msync.as_mut() {
            for i in signals {
                m.set_event(i);
            }
        }
        for ch in channels_of(self.served.with_pending(self.ring)) {
            let owner = self.ring.ch32(ch, C_OWNER);
            if owner.load(Ordering::Relaxed) == unix_pid {
                self.chans[ch] = Chan::default();
                self.ring.ch32(ch, C_STATE).store(IDLE, Ordering::Relaxed);
                self.ring.ch32(ch, C_DSLOT).store(0, Ordering::Relaxed);
                owner.store(0, Ordering::Release);
            }
        }
        dq::exit(&mut self.reg, self.ring, unix_pid);
    }

    /// The server is about to sleep: the deferred closes of every slot a request has named are
    /// taken now, off every request's path (dq.rs), with the events those closes set.
    /// Slots whose owner the server does not know are watched from here, and freed at once when
    /// the owner is gone already.
    fn dq_sweep(&mut self) {
        let mut unknown = dq::sweep(&mut self.reg, self.ring);
        while unknown != 0 {
            let s = unknown.trailing_zeros() as usize;
            unknown &= unknown - 1;
            let owner = self.ring.dq32(s, DQ_OWNER).load(Ordering::Acquire);
            // the watch's own ESRCH is the exit (XNU's filt_procattach refuses a process that
            // has exited, a zombie included, while kill(pid, 0) still succeeds on a zombie); a
            // watch that fails otherwise is not an exit
            if owner != 0 && !self.watch_pid(owner) {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    self.process_exit(owner);
                } else {
                    // not watched after all: the next sweep tries again
                    self.reg.dq_watched[s] = 0;
                }
            }
        }
        let signals = std::mem::take(&mut self.reg.signals);
        let resets = std::mem::take(&mut self.reg.resets);
        if let Some(m) = self.msync.as_mut() {
            for i in resets {
                m.reset_event(i);
            }
            for i in signals {
                m.set_event(i);
            }
        }
    }

    /// Answer `n` flush requests of the wineserver ('S': everything is on disk).
    fn flush_answers(&self, n: u32) {
        for _ in 0..n {
            // SAFETY: writing one byte to the control socket.
            unsafe { libc::write(self.ctl, b"S".as_ptr().cast(), 1) };
        }
    }

    pub fn stats_text(&self) -> String {
        let s = &self.reg.stats;
        // SAFETY: libc::rusage is plain C data; all-zero is a valid value.
        let mut ru: libc::rusage = unsafe { core::mem::zeroed() };
        // SAFETY: getrusage into a local.
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
        let cpu = ru.ru_utime.tv_sec as f64
            + ru.ru_stime.tv_sec as f64
            + (ru.ru_utime.tv_usec + ru.ru_stime.tv_usec) as f64 / 1e6;
        format!(
            "cpu={cpu:.4}s keys={} snapshot={} procs={} requests={} published={} saves={} notifications={} per-op={:?}\n",
            self.reg.key_count(),
            s.snapshot_files,
            self.reg.procs.len(),
            self.requests,
            s.published,
            s.saves,
            s.notifications,
            &s.requests[..43]
        )
    }

    fn shutdown(&mut self) -> ! {
        let dir = self.config_dir.clone();
        let n = self.saver.shutdown(&mut self.reg, &dir);
        self.flush_answers(n);
        self.ring.a32(H_STOP).store(1, Ordering::Release);
        for ch in channels_of(self.served.with_pending(self.ring)) {
            if self.ring.ch32(ch, C_WAITS).load(Ordering::Relaxed) != 0 {
                wake(self.ring.ch32(ch, C_STATE));
            }
        }
        let _ = std::fs::remove_file(self.server_dir.join(RING_NAME));
        let _ = std::fs::remove_file(self.server_dir.join(MIRROR_NAME));
        if std::env::var_os("VMMATE_SRV_STATS").is_some() {
            eprint!("vmmate-server: {}", self.stats_text());
        }
        std::process::exit(0);
    }

    fn drain_events(&mut self) {
        let evs: Vec<Ev> = self.shared.queue.lock().unwrap().drain(..).collect();
        for e in evs {
            match e {
                Ev::ProcExit(pid) => self.process_exit(pid),
                Ev::Save => {
                    self.save_armed = false;
                    let dir = self.config_dir.clone();
                    self.saver.save(&mut self.reg, &dir);
                    // (sync mode or a failed write: still dirty, saved on the next timer)
                    self.arm_save_timer();
                }
                Ev::SaveDone => {
                    let dir = self.config_dir.clone();
                    let n = self.saver.done(&mut self.reg, &dir);
                    self.flush_answers(n);
                    self.arm_save_timer();
                }
                Ev::Stats => eprint!("vmmate-server: {}", self.stats_text()),
                Ev::Flush => {
                    let dir = self.config_dir.clone();
                    let n = self.saver.flush(&mut self.reg, &dir);
                    self.flush_answers(n);
                }
                Ev::Stop => self.shutdown(),
            }
        }
    }

    /// The request loop (never returns).
    pub fn run(&mut self) -> ! {
        // every registry request blocks an app thread: latency-critical (VMMATE_SRV_QOS=0: default)
        if std::env::var("VMMATE_SRV_QOS").as_deref() != Ok("0") {
            // SAFETY: sets this thread's QoS class.
            unsafe {
                pthread_set_qos_class_self_np(0x21 /* QOS_CLASS_USER_INTERACTIVE */, 0)
            };
        }
        let r = self.ring;
        let mut last_work = now_ns();
        let mut spin = AdaptiveSpin::with_bursts(self.spin_bursts);
        let mut spinning = false;
        // S: the last clock reading before the scan that found work, and the last reply's time
        let (mut seen, mut served) = (last_work, 0u64);
        loop {
            if self.shared.flag.swap(false, Ordering::AcqRel) {
                self.drain_events();
            }
            let mut worked = false;
            for wi in 0..CHANNELS / 64 {
                let mut bits = r.pending(wi).swap(0, Ordering::AcqRel);
                while bits != 0 {
                    let b = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    self.serve_channel(wi * 64 + b);
                    worked = true;
                }
            }
            if worked {
                let now = now_ns();
                self.snapshot(now, false);
                // S: how long after the last reply this request was there (asleep or not)
                spin.arrived(seen.saturating_sub(served));
                served = now;
                if spinning {
                    // the spin caught the next request: worth more next time
                    spin.caught(now.saturating_sub(last_work));
                    spinning = false;
                }
                last_work = now;
                seen = now;
                continue;
            }
            let budget = spin.budget(self.shared.spin_ns.load(Ordering::Relaxed));
            let now = now_ns();
            if now.saturating_sub(last_work) < budget {
                // CON4: a long spin (VMMATE_SRV_SPIN_US) still keeps the counter fresh
                self.snapshot(now, false);
                spinning = true;
                seen = now;
                for _ in 0..64 {
                    core::hint::spin_loop();
                }
                continue;
            }
            if spinning {
                spin.missed(self.shared.spin_ns.load(Ordering::Relaxed));
                spinning = false;
            }
            // D: closes that processes deferred are done now, while nobody waits
            if dq::idle_work(&self.reg, self.ring) {
                self.dq_sweep();
            }
            // CON4: the controller's counter is current whenever the server is idle
            if self.snapshot.is_some() {
                self.snapshot(now_ns(), true);
            }
            // sleep on the doorbell (Dekker pairing with the client's fence)
            let bell = r.a32(H_DOORBELL).load(Ordering::Acquire);
            r.a32(H_SLEEPING).store(1, Ordering::Relaxed);
            fence(Ordering::SeqCst);
            let any = (0..CHANNELS / 64).any(|wi| r.pending(wi).load(Ordering::Relaxed) != 0)
                || self.shared.flag.load(Ordering::Relaxed);
            if !any {
                wait(r.a32(H_DOORBELL), bell);
            }
            r.a32(H_SLEEPING).store(0, Ordering::Relaxed);
            last_work = now_ns();
            seen = last_work;
            // spin only while the machine has cores to spare (checked at most every 2 s, when
            // woken: nothing runs at rest)
            if last_work.saturating_sub(self.load_checked) > 2_000_000_000 {
                self.load_checked = last_work;
                let mut la = [0f64; 3];
                // SAFETY: getloadavg into a local array.
                let ok = unsafe { libc::getloadavg(la.as_mut_ptr(), 1) } == 1;
                let spin = if ok && la[0] > 2.0 * self.ncpu {
                    self.spin_overload
                } else {
                    self.spin_base
                };
                self.shared.spin_ns.store(spin, Ordering::Relaxed);
            }
        }
    }
}

/// The server's spin budget after its last request: spinning catches the next request of a
/// burst at ~0.3 us instead of a futex wake-up each way (~2-20 us), but is pure CPU when requests
/// are sparse. The budget grows when a spin caught a request (to twice the gap that was waited,
/// at least) and halves when it ran out; it never exceeds the cap (`VMMATE_SRV_SPIN_US`, 50 us,
/// or 0 while the machine is overloaded) and keeps a small floor so that bursts are noticed.
///
/// **Bursts (INST1 part 2, piece S; `with_bursts(true)`, only with `spin` named, measured as a
/// loss at an install's cadence: see [`burst_spin_on`]).** Only a catch grows the
/// budget, so once it is under the gap inside a burst (lone requests at start-up or in any idle
/// stretch halve it to the floor) a workload of short bursts separated by long gaps (an MSI
/// install: create, a few us, set, then a millisecond of file work) never raises it again, and
/// the second request of each burst finds the server asleep. With the switch the spin also learns the gap inside
/// bursts, from every request that arrives within [`Self::BURST_NS`] of the last reply, spinning
/// or asleep ([`Self::arrived`]), and a spin that runs out after such a burst does not shrink
/// the budget below twice that gap. A spin that runs out after a lone request halves as before
/// and halves the learnt gap, so steady idle still ends at the floor. Timing only; the cap and
/// the overload rule are unchanged, so the cost is at most one cap (50 us) of spinning at the
/// end of each burst instead of the floor's 4 us.
pub struct AdaptiveSpin {
    cur: u64,
    /// S is on
    bursts: bool,
    /// the gap inside bursts: the largest lately seen (it shrinks by an eighth at each sample)
    gap: u64,
    /// a request arrived inside a burst since the last spin that ran out
    in_burst: bool,
}

impl AdaptiveSpin {
    pub const FLOOR_NS: u64 = 4_000;
    /// A request this soon after the last reply belongs to the same burst.
    pub const BURST_NS: u64 = 100_000;

    pub fn new() -> AdaptiveSpin {
        Self::with_bursts(false)
    }
    pub fn with_bursts(bursts: bool) -> AdaptiveSpin {
        AdaptiveSpin {
            cur: 20_000,
            bursts,
            gap: 0,
            in_burst: false,
        }
    }
    pub fn budget(&self, cap: u64) -> u64 {
        self.cur.min(cap)
    }
    pub fn caught(&mut self, waited: u64) {
        self.cur = self
            .cur
            .max(waited.saturating_mul(2))
            .saturating_add(self.cur / 2)
            .min(1_000_000);
    }
    /// A request was found `since_reply` ns after the last reply (S only; nothing while off).
    pub fn arrived(&mut self, since_reply: u64) {
        if self.bursts && since_reply < Self::BURST_NS {
            self.in_burst = true;
            self.gap = since_reply.max(self.gap - self.gap / 8);
        }
    }
    /// A spin ran out (`cap`: the cap the budget was taken under).
    pub fn missed(&mut self, cap: u64) {
        let half = (self.cur / 2).max(Self::FLOOR_NS);
        // (gap < BURST_NS, so twice it cannot overflow; caught's ceiling holds here too). Kept
        // only when a spin of twice the gap fits the cap: a steady stream whose gaps are above
        // half the cap would otherwise spin the whole cap before every request and catch none
        let keep = self.gap.saturating_mul(2);
        if self.in_burst && keep <= cap {
            self.cur = half.max(keep).min(1_000_000);
        } else {
            self.cur = half;
            self.gap /= 2;
        }
        self.in_burst = false;
    }
}

/// S's switch: `spin` in `VMMATE_INSTALL_FAST`, read from the
/// server's own environment: the one place that decides S (dclose.rs `names_spin`). Anything
/// else, `1` and `reg` included: the spin is today's.
pub fn burst_spin_on(get: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    use std::os::unix::ffi::OsStrExt;
    get("VMMATE_INSTALL_FAST").is_some_and(|v| crate::dclose::names_spin(v.as_bytes()))
}

impl Default for AdaptiveSpin {
    fn default() -> Self {
        Self::new()
    }
}

fn reply_message(status: u32, fixed: &[u8; 64], rep: &Reply, closes: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        REP_HEADER + FIXED + rep.data.len() + rep.extra.len() + closes.len() * 4,
    );
    for v in [
        status,
        rep.data.len() as u32,
        rep.extra.len() as u32,
        closes.len() as u32,
    ] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(fixed);
    out.extend_from_slice(&rep.data);
    out.extend_from_slice(&rep.extra);
    for c in closes {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out
}

fn post(shared: &Shared, ring: Ring, e: Ev) {
    shared.queue.lock().unwrap().push_back(e);
    shared.flag.store(true, Ordering::Release);
    fence(Ordering::SeqCst);
    ring.a32(H_DOORBELL).fetch_add(1, Ordering::Release);
    wake(ring.a32(H_DOORBELL));
}

fn event_thread(kq: RawFd, ctl: RawFd, shared: Arc<Shared>, ring: Ring) {
    let mk = |ident: usize, filter: i16, flags: u16, fflags: u32, data: isize| kq::kevent {
        ident,
        filter,
        flags,
        fflags,
        data,
        udata: core::ptr::null_mut(),
    };
    let mut changes = vec![mk(ctl as usize, kq::EVFILT_READ, kq::EV_ADD, 0, 0)];
    if std::env::var_os("VMMATE_SRV_STATS").is_some() {
        // (debug: counters every 10 s; at rest the server otherwise never wakes)
        changes.push(mk(3, kq::EVFILT_TIMER, kq::EV_ADD, kq::NOTE_SECONDS, 10));
    }
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: ignoring the signal so that kqueue reports it instead.
        unsafe { libc::signal(sig, libc::SIG_IGN) };
        changes.push(mk(sig as usize, kq::EVFILT_SIGNAL, kq::EV_ADD, 0, 0));
    }
    // SAFETY: registering events on our kqueue.
    unsafe {
        kq::kevent(
            kq,
            changes.as_ptr(),
            changes.len() as i32,
            core::ptr::null_mut(),
            0,
            core::ptr::null(),
        )
    };
    let mut evs = [mk(0, 0, 0, 0, 0); 16];
    loop {
        // SAFETY: waiting for events into our buffer.
        let n = unsafe {
            kq::kevent(
                kq,
                core::ptr::null(),
                0,
                evs.as_mut_ptr(),
                evs.len() as i32,
                core::ptr::null(),
            )
        };
        if n < 0 {
            continue;
        }
        for e in &evs[..n as usize] {
            match e.filter {
                kq::EVFILT_PROC => post(&shared, ring, Ev::ProcExit(e.ident as u32)),
                kq::EVFILT_TIMER if e.ident == 1 => post(&shared, ring, Ev::Save),
                kq::EVFILT_TIMER => post(&shared, ring, Ev::Stats),
                kq::EVFILT_SIGNAL => post(&shared, ring, Ev::Stop),
                kq::EVFILT_READ => {
                    let mut b = [0u8; 16];
                    // SAFETY: reading into a local buffer.
                    let r = unsafe { libc::read(ctl, b.as_mut_ptr().cast(), b.len()) };
                    if r <= 0 {
                        post(&shared, ring, Ev::Stop);
                        // nothing more to wait for on this socket
                        let del = mk(ctl as usize, kq::EVFILT_READ, kq::EV_DELETE, 0, 0);
                        // SAFETY: removing the event.
                        unsafe {
                            kq::kevent(kq, &del, 1, core::ptr::null_mut(), 0, core::ptr::null())
                        };
                    } else {
                        for &c in &b[..r as usize] {
                            if c == b'S' {
                                post(&shared, ring, Ev::Flush);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// `load_intl_file`'s lower-case table from an l_intl.nls file.
pub fn read_casemap(path: &Path) -> Option<Vec<u16>> {
    let b = std::fs::read(path).ok()?;
    let at = |i: usize| -> Option<u16> {
        Some(u16::from_le_bytes([*b.get(i * 2)?, *b.get(i * 2 + 1)?]))
    };
    let mut offset = at(0)? as usize;
    if offset == 0 {
        return None;
    }
    let up = at(offset)? as usize;
    if up == 0 {
        return None;
    }
    offset += up;
    let lo = at(offset)? as usize;
    if lo == 0 {
        return None;
    }
    offset += 1;
    (0..lo - 1).map(|i| at(offset + i)).collect()
}

/// The variable naming the hive snapshot the controller found for the environment's hives.
pub const SNAPSHOT_ENV: &str = "VMMATE_HIVE_SNAPSHOT";

/// The builder's clock: never a whole second, so no time a hive file gives a key equals it
/// (a key that took the load's clock instead cannot be snapshotted).
const BUILD_NOW: i64 = reg::TICKS_1601_TO_1970 + 1_234_567;
const BUILD_USER: &str = "User\\S-1-5-21-0-0-0-1000";

/// Build the snapshot of three hive texts (in [`reg::snap::HIVES`] order): parse them,
/// record the result, then check that the image validates and rebuilds the very same
/// registry (key ids, serials, names, values, flags, times, branch hashes) before returning it.
/// The check leaks one copy of the image (its slices are 'static): for the one-shot builder
/// CLI, the gates and tests only, never in a running server.
pub fn build_snapshot(texts: [Option<&[u8]>; 3], casemap: &[u16]) -> Result<Vec<u8>, String> {
    let src = HiveSource::Texts(texts);
    let mut b = reg::snap::Builder::new();
    let mut parsed = Reg::new(casemap.to_vec(), BUILD_NOW);
    parsed.init_registry_from(
        &src,
        &reg::w(BUILD_USER),
        &[0x8664, 0x14c],
        PrefixType::B64,
        None,
        Some(&mut b),
    );
    let lens = texts.map(|t| t.map_or(reg::snap::ABSENT, |t| t.len() as u64));
    let img = b.finish(
        reg::snap::hive_key(texts),
        reg::snap::casemap_sha(casemap),
        lens,
    )?;
    // the check runs on a copy that lives as long as the process (a snapshot's slices are
    // 'static): one image per build, in a process that builds once
    let copy: &'static [u8] = Box::leak(img.clone().into_boxed_slice());
    let s: &'static Snap = Box::leak(Box::new(Snap::validate(copy)?));
    let mut rebuilt = Reg::new(casemap.to_vec(), BUILD_NOW);
    if !rebuilt.init_registry_from(
        &src,
        &reg::w(BUILD_USER),
        &[0x8664, 0x14c],
        PrefixType::B64,
        Some(s),
        None,
    ) {
        return Err("the image was not used to rebuild the hives".into());
    }
    parsed.same_as(&rebuilt)?;
    Ok(img)
}

/// `--hive-snapshot <l_intl.nls>`: the controller's builder (crates/vmmate hivesnap.rs),
/// run sandboxed with no file access but the engine. Reads the three hive texts from stdin
/// (per file: u64 LE length, u64::MAX when absent, then the bytes), writes the image to
/// stdout. Exit status 0 with an image, 3 when the hives cannot be snapshotted, 2 on bad
/// input. `--hive-snapshot <l_intl.nls> <prefix> <out>` reads a prefix's files and writes
/// `<out>` instead (development and gates).
pub fn hive_snapshot_cli(nls: &Path, files: Option<(&Path, &Path)>) -> i32 {
    let Some(casemap) = read_casemap(nls) else {
        eprintln!("cannot read {}", nls.display());
        return 2;
    };
    let mut bufs: Vec<Option<Vec<u8>>> = Vec::new();
    match files {
        Some((prefix, _)) => {
            for name in reg::snap::HIVES {
                match std::fs::read(prefix.join(name)) {
                    Ok(b) => bufs.push(Some(b)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => bufs.push(None),
                    Err(e) => {
                        eprintln!("{name}: {e}");
                        return 2;
                    }
                }
            }
        }
        None => {
            let mut inp = std::io::stdin().lock();
            for _ in 0..3 {
                let mut l = [0u8; 8];
                if inp.read_exact(&mut l).is_err() {
                    return 2;
                }
                let n = u64::from_le_bytes(l);
                if n == u64::MAX {
                    bufs.push(None);
                    continue;
                }
                if n > reg::snap::MAX_HIVE {
                    return 2;
                }
                let mut b = vec![0u8; n as usize];
                if inp.read_exact(&mut b).is_err() {
                    return 2;
                }
                bufs.push(Some(b));
            }
        }
    }
    let texts = [bufs[0].as_deref(), bufs[1].as_deref(), bufs[2].as_deref()];
    let img = match build_snapshot(texts, &casemap) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("vmmate-server: no hive snapshot: {e}");
            return 3;
        }
    };
    let r = match files {
        Some((_, out)) => std::fs::write(out, &img),
        None => std::io::stdout().lock().write_all(&img),
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("vmmate-server: writing the snapshot: {e}");
            2
        }
    }
}

/// Development check (`vmmate-server --roundtrip <prefix> <l_intl.nls>`): start a registry
/// from the prefix's files and save every branch again into a scratch directory; files Wine
/// wrote must come back byte for byte. Prints one line per file; exit status 1 on a difference.
pub fn roundtrip(prefix: &Path, nls: &Path) -> i32 {
    let Some(casemap) = read_casemap(nls) else {
        eprintln!("cannot read {}", nls.display());
        return 2;
    };
    // the user path from user.reg's header (";; All keys relative to REGISTRY\\User\\S-...")
    let user = std::fs::read_to_string(prefix.join("user.reg")).unwrap_or_default();
    let upath = user
        .lines()
        .nth(1)
        .and_then(|l| l.strip_prefix(";; All keys relative to REGISTRY\\\\"))
        .map(|p| p.replace("\\\\", "\\"))
        .unwrap_or_else(|| "User\\S-1-5-21-0-0-0-1000".into());
    let t0 = std::time::Instant::now();
    let mut reg = Reg::new(casemap, now_ticks());
    reg.init_registry(prefix, &reg::w(&upath), &[0x8664, 0x14c], PrefixType::B64);
    let load = t0.elapsed();
    let mut bad = 0;
    for b in reg.branches.clone() {
        let t1 = std::time::Instant::now();
        let text = reg.save_all_subkeys(b.key);
        let save = t1.elapsed();
        let orig = std::fs::read(prefix.join(&b.filename)).unwrap_or_default();
        let same = text == orig;
        bad += !same as i32;
        println!(
            "{} {}: {} bytes, loaded={} dirty={} save {:.1} ms",
            if same { "SAME" } else { "DIFF" },
            b.filename,
            text.len(),
            b.loaded,
            reg.is_dirty(b.key),
            save.as_secs_f64() * 1e3
        );
        if !same {
            let n = text
                .iter()
                .zip(orig.iter())
                .position(|(a, b)| a != b)
                .unwrap_or(text.len().min(orig.len()));
            let lo = n.saturating_sub(200);
            println!(
                "  first difference at byte {n}:\n  ours: {:?}\n  file: {:?}",
                String::from_utf8_lossy(&text[lo..(n + 200).min(text.len())]),
                String::from_utf8_lossy(&orig[lo..(n + 200).min(orig.len())])
            );
        }
    }
    println!(
        "keys {} load {:.1} ms",
        reg.key_count(),
        load.as_secs_f64() * 1e3
    );
    // the same through a hive snapshot: built, validated, rebuilt; then a
    // registry started from it must equal the parsed one and save the same files
    let texts: Vec<Option<Vec<u8>>> = reg::snap::HIVES
        .iter()
        .map(|n| std::fs::read(prefix.join(n)).ok())
        .collect();
    let t = [
        texts[0].as_deref(),
        texts[1].as_deref(),
        texts[2].as_deref(),
    ];
    let t1 = std::time::Instant::now();
    let img = match build_snapshot(t, &reg.casemap) {
        Ok(i) => i,
        Err(e) => {
            println!("SNAPSHOT refused: {e}");
            return bad + 1;
        }
    };
    let build = t1.elapsed();
    let copy: &'static [u8] = Box::leak(img.clone().into_boxed_slice());
    let s: &'static Snap = match Snap::validate(copy) {
        Ok(s) => Box::leak(Box::new(s)),
        Err(e) => {
            println!("SNAPSHOT invalid: {e}");
            return bad + 1;
        }
    };
    let t2 = std::time::Instant::now();
    let mut from = Reg::new(reg.casemap.clone(), reg.now);
    let used = from.init_registry_from(
        &HiveSource::Dir(prefix),
        &reg::w(&upath),
        &[0x8664, 0x14c],
        PrefixType::B64,
        Some(s),
        None,
    );
    let sload = t2.elapsed();
    let same = from.same_as(&reg);
    println!(
        "{} snapshot: {} bytes, built in {:.1} ms, used={used}, load {:.1} ms{}",
        if used && same.is_ok() { "SAME" } else { "DIFF" },
        img.len(),
        build.as_secs_f64() * 1e3,
        sload.as_secs_f64() * 1e3,
        same.as_ref()
            .err()
            .map(|e| format!(": {e}"))
            .unwrap_or_default()
    );
    bad += !(used && same.is_ok()) as i32;
    for b in from.branches.clone() {
        let text = from.save_all_subkeys(b.key);
        let orig = std::fs::read(prefix.join(&b.filename)).unwrap_or_default();
        let same = text == orig;
        bad += !same as i32;
        println!(
            "{} {} saved from the snapshot: {} bytes",
            if same { "SAME" } else { "DIFF" },
            b.filename,
            text.len()
        );
    }
    // hives that differ from the snapshot's (here: a comment line more in user.reg, as an
    // environment's own hives differ from its base's) are parsed, sharing the snapshot's
    // strings; the result is the parse's
    {
        let mut user = texts[2].clone().unwrap_or_default();
        user.extend_from_slice(b";\n");
        let t = [texts[0].as_deref(), texts[1].as_deref(), Some(&user[..])];
        let load = |s: Option<&'static Snap>| {
            let mut r = Reg::new(reg.casemap.clone(), reg.now);
            let used = r.init_registry_from(
                &HiveSource::Texts(t),
                &reg::w(&upath),
                &[0x8664, 0x14c],
                PrefixType::B64,
                s,
                None,
            );
            (r, used)
        };
        let (plain, _) = load(None);
        let t3 = std::time::Instant::now();
        let (shared, used) = load(Some(s));
        let ms = t3.elapsed().as_secs_f64() * 1e3;
        let same = shared.same_as(&plain);
        let saved_same = shared
            .branches
            .clone()
            .iter()
            .zip(reg.branches.clone())
            .all(|(b, o)| {
                shared.save_all_subkeys(b.key)
                    == std::fs::read(prefix.join(&o.filename)).unwrap_or_default()
            });
        let ok = !used && same.is_ok() && saved_same && shared.stats.interned > 0;
        bad += !ok as i32;
        println!(
            "{} parse of other hives with the snapshot: {} of {} slices shared, load {ms:.1} ms{}",
            if ok { "SAME" } else { "DIFF" },
            shared.stats.interned,
            plain.key_count()
                + plain
                    .keys
                    .iter()
                    .flatten()
                    .map(|k| k.values.len() * 2)
                    .sum::<usize>(),
            same.err().map(|e| format!(": {e}")).unwrap_or_default()
        );
    }
    // a write gives the value it changes its own copy (copy on write); the rest stays shared
    let shared_before = from.shared_slices();
    let target = from.keys.iter().enumerate().find_map(|(id, k)| {
        let k = k.as_ref()?;
        if k.flags & reg::KEY_SYMLINK != 0 {
            return None;
        }
        let vi = k
            .values
            .iter()
            .position(|v| v.data.as_ref().is_some_and(|d| d.is_shared()))?;
        Some((id as reg::KeyId, k.values[vi].name.to_vec()))
    });
    if let Some((id, name)) = target {
        from.set_value(id, &name, reg::REG_SZ, b"x\0");
        let after = from.shared_slices();
        let v = from.k(id).values.iter().find(|v| *v.name == *name);
        let ok = after + 1 == shared_before
            && v.is_some_and(|v| v.data.as_deref() == Some(&b"x\0"[..]) && v.name.is_shared());
        bad += !ok as i32;
        println!(
            "{} write after a snapshot load: shared slices {shared_before} -> {after}",
            if ok { "SAME" } else { "DIFF" },
        );
    }
    bad
}

/// Development measurement (`--savebench <prefix> <l_intl.nls> <out dir> [seconds]`,
/// registry.md section 5.1): the request latency a hive save adds. Loads the prefix's hives
/// (read only), then serves an open-loop stream of HKLM value writes (one every 200 us, the
/// latency of each counted from its arrival time, so a request queued behind a save waits for
/// it) while a save runs every second, once with the save on the request thread
/// (`VMMATE_SRV_SAVE_SYNC=1`'s path) and once on the saver thread. Files go to `<out dir>/sync`
/// and `<out dir>/async`; the async files must equal the final tree's text (exit status 1).
pub fn savebench(prefix: &Path, nls: &Path, out: &Path, secs: f64) -> i32 {
    let Some(casemap) = read_casemap(nls) else {
        eprintln!("cannot read {}", nls.display());
        return 2;
    };
    // the request thread's QoS, as in Server::run
    // SAFETY: sets this thread's QoS class.
    unsafe {
        pthread_set_qos_class_self_np(0x21 /* QOS_CLASS_USER_INTERACTIVE */, 0)
    };
    let mut la = [0f64; 3];
    // SAFETY: getloadavg into a local array.
    unsafe { libc::getloadavg(la.as_mut_ptr(), 3) };
    println!("load {:.1} {:.1} {:.1}", la[0], la[1], la[2]);
    let mut bad = 0;
    for sync in [true, false] {
        let mode = if sync { "sync" } else { "async" };
        let dir = out.join(mode);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("{}: {e}", dir.display());
            return 2;
        }
        let mut reg = Reg::new(casemap.clone(), now_ticks());
        reg.init_registry(
            prefix,
            &reg::w("User\\S-1-5-21-0-0-0-1000"),
            &[0x8664, 0x14c],
            PrefixType::B64,
        );
        // the HKLM keys a write may hit (not volatile, not links, not predefined)
        let mut keys = Vec::new();
        let mut stack = vec![reg.branches[0].key];
        while let Some(k) = stack.pop() {
            let key = reg.k(k);
            if key.flags & (reg::KEY_VOLATILE | reg::KEY_SYMLINK | reg::KEY_PREDEF) == 0 {
                keys.push(k);
            }
            stack.extend_from_slice(&key.subkeys);
        }
        if keys.is_empty() {
            eprintln!("{}: no HKLM keys to write", prefix.display());
            return 2;
        }
        let ready = Arc::new(AtomicBool::new(false));
        let r2 = ready.clone();
        let mut saver =
            saver::Saver::new(sync, Arc::new(move || r2.store(true, Ordering::Release)));
        let name = reg::w("vmmsavebench");
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let period = std::time::Duration::from_micros(200);
        let t0 = std::time::Instant::now();
        let ns = |t: std::time::Instant| t.duration_since(t0).as_nanos() as u64;
        let mut next = t0;
        let mut next_save = t0 + std::time::Duration::from_secs(1);
        // (arrival, completion) of every request; [start, end] of every save
        let mut reqs: Vec<(u64, u64)> = Vec::new();
        let mut windows: Vec<(u64, u64)> = Vec::new();
        let (mut step_max, mut step_cpu_max, mut write_max) = (0u64, 0u64, 0u64);
        let mut i = 0u32;
        while t0.elapsed().as_secs_f64() < secs {
            // idle between requests like the server (a thread spinning 100 % loses priority to
            // the scheduler's decay and measures preemption, not saves): sleep, spin the end
            let gap = next.saturating_duration_since(std::time::Instant::now());
            if gap > std::time::Duration::from_micros(120) {
                std::thread::sleep(gap - std::time::Duration::from_micros(80));
            }
            while std::time::Instant::now() < next {
                core::hint::spin_loop();
            }
            let arrival = next;
            next += period;
            // a request: one value write on a random HKLM key
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let k = keys[(rng % keys.len() as u64) as usize];
            i += 1;
            let tw = std::time::Instant::now();
            reg.set_value(k, &name, reg::REG_DWORD, &i.to_le_bytes());
            reg.clear_error();
            write_max = write_max.max(tw.elapsed().as_nanos() as u64);
            // the loop's own work between requests: the save timer and the saver's result
            let now = std::time::Instant::now();
            // (the server's timer is 30 s; here a save that is still running skips a tick)
            if now >= next_save && !saver.inflight() {
                next_save = now + std::time::Duration::from_secs(1);
                let c0 = thread_cpu_ns();
                saver.save(&mut reg, &dir);
                let end = std::time::Instant::now();
                step_max = step_max.max((end - now).as_nanos() as u64);
                step_cpu_max = step_cpu_max.max(thread_cpu_ns() - c0);
                windows.push((ns(now), if sync { ns(end) } else { u64::MAX }));
            }
            if ready.swap(false, Ordering::Acquire) {
                let td = std::time::Instant::now();
                saver.done(&mut reg, &dir);
                step_max = step_max.max(td.elapsed().as_nanos() as u64);
                if let Some(w) = windows.last_mut() {
                    w.1 = ns(std::time::Instant::now());
                }
            }
            reqs.push((ns(arrival), ns(std::time::Instant::now())));
        }
        saver.shutdown(&mut reg, &dir);
        // requests whose wait overlapped a save, and the rest (the machine's noise floor)
        let (mut during, mut outside): (Vec<u64>, Vec<u64>) = (Vec::new(), Vec::new());
        for &(a, c) in &reqs {
            let hit = windows.iter().any(|&(s, e)| a <= e && c >= s);
            if hit { &mut during } else { &mut outside }.push(c - a);
        }
        let stats = |v: &mut Vec<u64>| -> String {
            if v.is_empty() {
                return "none".into();
            }
            v.sort_unstable();
            let q = |p: f64| v[((v.len() - 1) as f64 * p) as usize] as f64 / 1e3;
            format!(
                "{} requests p50 {:.1} p99 {:.1} p99.9 {:.1} max {:.1} us, over 1 ms {}",
                v.len(),
                q(0.5),
                q(0.99),
                q(0.999),
                *v.last().unwrap() as f64 / 1e3,
                v.iter().filter(|&&l| l > 1_000_000).count()
            )
        };
        let save_ms: Vec<String> = windows
            .iter()
            .map(|&(s, e)| format!("{:.0}", e.saturating_sub(s) as f64 / 1e6))
            .collect();
        println!(
            "{mode:5}: {} keys, {} saves ({} written, each {} ms), save step on the request thread max {:.2} ms wall / {:.2} ms CPU, slowest write {:.2} ms\n  during a save: {}\n  outside:       {}",
            reg.key_count(),
            windows.len(),
            reg.stats.saves,
            save_ms.join("/"),
            step_max as f64 / 1e6,
            step_cpu_max as f64 / 1e6,
            write_max as f64 / 1e6,
            stats(&mut during),
            stats(&mut outside),
        );
        for b in &reg.branches {
            let path = dir.join(&b.filename);
            if !path.exists() {
                continue;
            }
            let same = std::fs::read(&path).ok() == Some(reg.save_all_subkeys(b.key));
            bad += !same as i32;
            println!(
                "{} {mode}/{}",
                if same { "SAME" } else { "DIFF" },
                b.filename
            );
        }
    }
    bad
}

/// This thread's CPU time (ns).
fn thread_cpu_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain clock read into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Opened for a gate: a snapshot file named on the command line (exit status 2 when invalid).
fn gate_snapshot(path: Option<&Path>) -> Result<Option<&'static Snap>, i32> {
    let t = std::time::Instant::now();
    match path.map(Snap::open) {
        None => Ok(None),
        Some(Ok(s)) => {
            println!(
                "snapshot opened and validated in {:.2} ms",
                t.elapsed().as_secs_f64() * 1e3
            );
            Ok(Some(s))
        }
        Some(Err(e)) => {
            eprintln!("snapshot: {e}");
            Err(2)
        }
    }
}

/// Development measurement (`--membench <prefix> <l_intl.nls> [snapshot]`): the footprint
/// the loaded hives cost, and the allocator's view of it.
pub fn membench(prefix: &Path, nls: &Path, snapshot: Option<&Path>) -> i32 {
    let Some(casemap) = read_casemap(nls) else {
        return 2;
    };
    let snap = match gate_snapshot(snapshot) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let f0 = own_footprint();
    let mut reg = Reg::new(casemap, now_ticks());
    let used = reg.init_registry_from(
        &HiveSource::Dir(prefix),
        &reg::w("User\\S-1-5-21-0-0-0-1000"),
        &[0x8664, 0x14c],
        PrefixType::B64,
        snap,
        None,
    );
    let f1 = own_footprint();
    let mib = |b: u64| b as f64 / 1048576.0;
    {
        let (blocks, in_use, allocated) = malloc_stats();
        println!(
            "malloc: {} blocks, in use {:.2} MiB, allocated {:.2} MiB",
            blocks,
            mib(in_use as u64),
            mib(allocated as u64)
        );
    }
    println!(
        "keys {}{}: footprint before load {:.2} MiB, loaded {:.2} MiB (+{:.2})",
        reg.key_count(),
        match (snap.is_some(), used) {
            (true, true) => " (rebuilt from the snapshot)".to_string(),
            (true, false) => format!(" (parsed, {} shared)", reg.stats.interned),
            _ => String::new(),
        },
        mib(f0),
        mib(f1),
        mib(f1.saturating_sub(f0))
    );
    std::hint::black_box(&reg);
    0
}

/// Development measurement (`--loadbench <prefix> <l_intl.nls> <n> [snapshot]`): load the
/// hives n times (with a snapshot: its hive key check, the rebuild and the branch hashes).
pub fn loadbench(prefix: &Path, nls: &Path, n: usize, snapshot: Option<&Path>) -> i32 {
    let Some(casemap) = read_casemap(nls) else {
        return 2;
    };
    let snap = match gate_snapshot(snapshot) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let cpu = || {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: plain clock read (native arm64: nanoseconds).
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6
    };
    let (mut best, mut best_cpu) = (f64::MAX, f64::MAX);
    let mut mode = "";
    for _ in 0..n {
        let t = std::time::Instant::now();
        let c = cpu();
        let mut reg = Reg::new(casemap.clone(), now_ticks());
        let used = reg.init_registry_from(
            &HiveSource::Dir(prefix),
            &reg::w("User\\S-1-5-21-0-0-0-1000"),
            &[0x8664, 0x14c],
            PrefixType::B64,
            snap,
            None,
        );
        mode = match (snap.is_some(), used) {
            (true, true) => "rebuilt from the snapshot",
            (true, false) => "parsed, strings shared with the snapshot",
            _ => "parsed",
        };
        best = best.min(t.elapsed().as_secs_f64() * 1e3);
        best_cpu = best_cpu.min(cpu() - c);
        std::hint::black_box(&reg);
    }
    println!("best of {n}: {best:.1} ms wall, {best_cpu:.1} ms CPU ({mode})");
    0
}

/// The binary's main: read the init block from the control socket (fd 3), start, report
/// ready ('R') or failure ('F' + message), run.
pub fn main_ctl(ctl: RawFd) -> i32 {
    // loading the hives is on the environment's start path (the wineserver waits for it): run
    // it at the request thread's QoS, not the one inherited from the wineserver
    if std::env::var("VMMATE_SRV_QOS").as_deref() != Ok("0") {
        // SAFETY: sets this thread's QoS class.
        unsafe { pthread_set_qos_class_self_np(0x21, 0) };
    }
    // SAFETY: fd 3 is the control socket the wineserver passed us; we own it from here.
    let mut sock = unsafe { std::fs::File::from_raw_fd(ctl) };
    let init = match Init::read(&mut sock) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("vmmate-server: bad start: {e}");
            return 1;
        }
    };
    std::mem::forget(sock);
    let mut srv = match Server::start(init, ctl) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("vmmate-server: not starting: {e}");
            // SAFETY: `ctl` is still open (`sock` was forgotten above, not closed); ManuallyDrop
            // keeps this File from closing it again.
            let mut f = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(ctl) });
            let _ = f.write_all(b"F");
            return 1;
        }
    };
    srv.spawn_events();
    if let Some(fds) = srv.take_client_fds() {
        // CON4: the ready byte carries the objects' client descriptors; ours go (the mappings stay)
        let _ = crate::shmobj::send_with_fds(ctl, b'R', &fds);
        for fd in fds {
            // SAFETY: descriptors this server owns and no longer needs.
            unsafe { libc::close(fd) };
        }
    } else {
        // SAFETY: borrowing the control socket for one write.
        let mut f = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(ctl) });
        let _ = f.write_all(b"R");
    }
    srv.run()
}
