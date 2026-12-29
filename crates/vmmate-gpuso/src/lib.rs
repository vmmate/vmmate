//! vmmate-gpuso: the host-wide lease token that serialises geometry-shader and stream-output
//! command buffers across Direct3D devices, processes and environments (vmmate-gpu soserial.rs,
//! `VMMATE_GPU_SO_SERIAL=1`, default off; docs/designs/gpu-so-serial.md).
//!
//! A command buffer that encodes a geometry-shader mesh draw, a stream-output draw or a D3D12
//! mesh draw is *marked*; before a marked batch is committed its executor claims a token that
//! lives in one POSIX shared memory page ([`SHM_NAME`], inside the sandbox's `/mvg` prefix), so
//! marked work of different executors, processes and environments does not run on the GPU at
//! the same time. The page holds four words ([`Words`]):
//!
//! - `owner`: 0 when free, else `pid << 40 | executor id << 16 | epoch` (24, 24 and 16 bits). The
//!   epoch counts the executor's claims, so every claim (a re-entry too) writes a new value: a
//!   release (`owner` token -> 0) that saw a claim's work complete can never free a later claim.
//! - `lease`: the uptime (ns) until which the holder's claim stands: its newest marked commit
//!   plus [`LEASE_NS`] (`fences::GPU_WAIT`).
//! - `tail` and `head`: a FIFO of tickets. A client that has to wait draws a ticket (`tail` += 1)
//!   and claims when the token is free and `head` is its ticket, then moves `head` on. Nobody
//!   barges past a queued ticket.
//!
//! Every claim, re-entries included, moves `lease` first (a CAS from the value it read), then
//! `owner` (a CAS from the value it read): of two clients that read the same state only one
//! wins, and a new owner never sits beside a stale lease another waiter could take as expired.
//!
//! **Fairness.** The holder's next marked batch re-enters (its queue runs in order) while no
//! ticket is queued, and for [`QUANTUM_NS`] (about one frame) after it first sees one; then it
//! queues behind the ticket. While it waits it frees its own token as soon as its own marked work
//! completed (the `completed` callback: nobody else can, since its release normally runs on the
//! very thread that now waits), and the first ticket takes the token. Two always-busy clients
//! so alternate, each waiting about one quantum plus the other's marked work in flight.
//!
//! **Bounds** (no thread waits unboundedly, nothing is held across a wait): a claim waits at most
//! the budget ([`budget`], 250 ms) and then commits unserialised ([`Claim::TimedOut`]); a holder
//! whose pid is gone (`kill(pid, 0)` = ESRCH) is taken over at once; a holder whose lease ended is
//! taken over, so a holder whose work never completes, or a dead one whose pid was reused,
//! blocks nobody longer than [`LEASE_NS`] after its last marked commit (only its own claims move
//! its lease). When the served ticket leaves a free token untaken for [`SKIP_NS`], a waiter moves
//! `head` straight to its own ticket: a whole run of orphaned tickets (waiters that timed out or
//! died, or a flooded `tail`) costs one [`SKIP_NS`], and a live waiter it passed queues again. A
//! holder that reaches the budget while its own token still stands re-enters it for the new
//! batch, so its claim always covers its newest marked work. The page is untrusted (any process of
//! the user can write it): every value read is validated, and after [`TIMEOUTS_TO_BYPASS`]
//! timeouts in [`TIMEOUT_WINDOW_NS`] (honest clients do not time out under the fair queue), or
//! [`WAIT_CAP_NS`] of charged wait in that window ([`LONG_WAIT_NS`]: a writer that frees the token
//! just before the budget, or floods the queue every frame), an executor stops asking for
//! [`BYPASS_NS`] ([`Claim::Bypassed`]).

#![cfg(unix)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// How long a holder's claim stands after its newest marked commit (`fences::GPU_WAIT`).
pub const LEASE_NS: u64 = 10_000_000_000;
/// A lease further ahead than this is not believed (a hostile or corrupt page): expired.
const LEASE_CAP_NS: u64 = 2 * LEASE_NS;
/// The default wait budget of a claim (`VMMATE_GPU_SO_SERIAL_WAIT_MS`).
const WAIT_DEFAULT_MS: u64 = 250;
/// The longest budget the switch may set (an app's render thread may be the waiter).
const WAIT_MAX_MS: u64 = 1000;
/// A holder keeps re-entering this long after it first sees a queued ticket (one 60 Hz frame).
pub const QUANTUM_NS: u64 = 16_700_000;
/// A served ticket that leaves a free token untaken this long is skipped, with every ticket up to
/// the observer's own.
pub const SKIP_NS: u64 = 10_000_000;
/// More queued tickets than this is a corrupt or hostile queue (it is reset).
const MAX_QUEUE: u64 = 4096;
/// A waiting claim spins this long, then naps [`NAP`] between polls.
const SPIN_NS: u64 = 50_000;
const NAP: std::time::Duration = std::time::Duration::from_micros(100);
/// Timeouts within [`TIMEOUT_WINDOW_NS`] that start a bypass of [`BYPASS_NS`].
pub const TIMEOUTS_TO_BYPASS: usize = 3;
pub const TIMEOUT_WINDOW_NS: u64 = 10_000_000_000;
pub const BYPASS_NS: u64 = 60_000_000_000;
/// Charged wait within [`TIMEOUT_WINDOW_NS`] that also starts a bypass: the part of each wait past
/// [`LONG_WAIT_NS`] plus time spent skipping idle tickets. It caps a writer that frees the token just
/// before the budget, or floods the queue every frame, without ever causing a timeout. Honest
/// waits (about one quantum plus the other client's marked work, 17-19 ms in the fairness test)
/// are not charged, so two alternating GPU-heavy clients do not bypass each other.
pub const WAIT_CAP_NS: u64 = 1_000_000_000;
pub const LONG_WAIT_NS: u64 = 100_000_000;
/// The low bits of `owner`: the claim epoch.
const EPOCH_MASK: u64 = 0xFFFF;
/// The highest pid and executor id a token holds (24 bits each; macOS pids stay below 100000).
pub const PID_MAX: u32 = (1 << 24) - 1;
pub const ID_MAX: u32 = (1 << 24) - 1;

/// The shared memory object (one per user: shm names are one namespace for every process of the
/// user; never unlinked). Starts with the sandbox's prefix (crates/vmmate policy.rs
/// `IPC_PREFIX`, `/mvg`).
pub const SHM_NAME: &std::ffi::CStr = c"/mvgso.v1";
/// The object's size: one 16 KB page (an object of another size is refused).
pub const PAGE: usize = 16384;
/// The object's mode: the user's own processes only (every environment runs as the user).
const MODE: libc::mode_t = 0o600;

/// The page's words (one cache line).
#[repr(C, align(128))]
#[derive(Default)]
pub struct Words {
    pub owner: AtomicU64,
    pub lease: AtomicU64,
    pub tail: AtomicU64,
    pub head: AtomicU64,
}

impl Words {
    /// Tickets queued (0: nobody waits). A corrupt queue reads as long.
    fn queued(&self) -> u64 {
        let h = self.head.load(Ordering::Acquire);
        self.tail.load(Ordering::Acquire).wrapping_sub(h)
    }
}

/// What a claim reads from the world: the clock, whether a pid lives, how to wait.
pub trait Host {
    /// Uptime in ns, the same clock in every process of the host.
    fn now_ns(&self) -> u64;
    /// Whether process `pid` (1..=[`PID_MAX`]) may still exist.
    fn alive(&self, pid: u32) -> bool;
    /// One pause of a waiting claim that has waited `waited_ns` so far.
    fn pause(&self, waited_ns: u64);
}

/// The host's real clock, `kill(pid, 0)` and naps.
pub struct RealHost;

impl Host for RealHost {
    fn now_ns(&self) -> u64 {
        #[cfg(target_os = "macos")]
        let clock = libc::CLOCK_UPTIME_RAW;
        #[cfg(not(target_os = "macos"))]
        let clock = libc::CLOCK_MONOTONIC;
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: plain clock read into a local.
        unsafe { libc::clock_gettime(clock, &mut ts) };
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64)
    }

    fn alive(&self, pid: u32) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        // SAFETY: signal 0 sends nothing; pid is a single positive pid.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return true;
        }
        // EPERM (another user's process, or the sandbox refusing): it exists
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }

    fn pause(&self, waited_ns: u64) {
        if waited_ns < SPIN_NS {
            for _ in 0..64 {
                std::hint::spin_loop();
            }
        } else {
            std::thread::sleep(NAP);
        }
    }
}

/// Whether lease `l` no longer stands at `now` (ended, or implausibly far ahead).
fn expired(l: u64, now: u64) -> bool {
    l <= now || l > now.saturating_add(LEASE_CAP_NS)
}

/// One executor's claim state, shared with its fence thread (the release side).
pub struct Lease {
    /// `pid << 40 | executor id << 16`.
    base: u64,
    /// The newest claim: `serial << 16 | epoch` (0: none). Written by the claiming thread,
    /// cleared by a release.
    last: AtomicU64,
}

impl Lease {
    /// None if `pid` or `id` is 0 or does not fit 24 bits (the guard is then off for the executor).
    pub fn new(pid: u32, id: u32) -> Option<Lease> {
        if pid == 0 || pid > PID_MAX || id == 0 || id > ID_MAX {
            return None;
        }
        Some(Lease {
            base: (u64::from(pid) << 40) | (u64::from(id) << 16),
            last: AtomicU64::new(0),
        })
    }

    /// The `owner` value of claim `last`.
    fn token(&self, last: u64) -> u64 {
        self.base | (last & EPOCH_MASK)
    }

    /// The serial of the newest claim that may still hold the token (0: none).
    pub fn serial(&self) -> u64 {
        self.last.load(Ordering::Acquire) >> 16
    }

    /// Releases the token once the newest claim's serial completed (`completed` >= it): one
    /// local load when there is nothing to release. True if it freed the token. A token taken
    /// over meanwhile is left alone. Lock-free; safe on any thread.
    pub fn release(&self, w: &Words, completed: u64) -> bool {
        let last = self.last.load(Ordering::Acquire);
        if last == 0 || completed < last >> 16 {
            return false;
        }
        let freed = w
            .owner
            .compare_exchange(self.token(last), 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok();
        // freed, or no longer ours (taken over, or re-entered by a newer claim, which stores
        // its own `last` after this)
        let _ = self
            .last
            .compare_exchange(last, 0, Ordering::AcqRel, Ordering::Relaxed);
        freed
    }

    /// Whether the newest claim still holds the token.
    pub fn holds(&self, w: &Words) -> bool {
        let last = self.last.load(Ordering::Acquire);
        last != 0 && w.owner.load(Ordering::Acquire) == self.token(last)
    }
}

/// The result of one marked commit's claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    /// This executor held the token already (its own marked work in flight).
    Reentered,
    /// Claimed, after `waited_ns` (0: at once); `took_over`: from a holder that was gone or
    /// whose lease had ended.
    Claimed { waited_ns: u64, took_over: bool },
    /// The budget ended first: committed unserialised (`so_serial_timeout`); `bypass`: this
    /// timeout started a bypass.
    TimedOut { waited_ns: u64, bypass: bool },
    /// In a bypass: committed unserialised without asking (`so_serial_bypass`).
    Bypassed,
}

/// One executor's claim side (its committing thread only; the release side is
/// [`Client::lease`]).
pub struct Client {
    lease: Arc<Lease>,
    budget_ns: u64,
    quantum_ns: u64,
    skip_ns: u64,
    /// The newest claim's epoch.
    epoch: u64,
    /// When this holder first saw a queued ticket while re-entering (0: none queued).
    queued_since: u64,
    /// The newest timeouts (uptime ns, 0: none), oldest overwritten.
    timeouts: [u64; TIMEOUTS_TO_BYPASS],
    next_timeout: usize,
    /// Asks again from this uptime on (0: not in a bypass).
    bypass_until: u64,
    /// The charged-wait window: its start (uptime ns, 0: none) and the wait charged in it.
    charge_since: u64,
    charged_ns: u64,
    /// Time the current wait spent with a free token behind idle tickets (skipped runs).
    idle_ns: u64,
}

impl Client {
    pub fn new(lease: Arc<Lease>, budget_ms: u64) -> Client {
        Client {
            lease,
            budget_ns: budget_ms.saturating_mul(1_000_000),
            quantum_ns: QUANTUM_NS,
            skip_ns: SKIP_NS,
            epoch: 0,
            queued_since: 0,
            timeouts: [0; TIMEOUTS_TO_BYPASS],
            next_timeout: 0,
            bypass_until: 0,
            charge_since: 0,
            charged_ns: 0,
            idle_ns: 0,
        }
    }

    /// Other quantum and skip times (tests).
    pub fn with_timing(mut self, quantum_ns: u64, skip_ns: u64) -> Client {
        self.quantum_ns = quantum_ns;
        self.skip_ns = skip_ns;
        self
    }

    pub fn lease(&self) -> &Arc<Lease> {
        &self.lease
    }

    /// Claims the token for marked serial `serial` (the serial its batch signals; claims of one
    /// batch share it, and serials never decrease) before that batch is committed. Bounded by
    /// the budget; never blocks while holding anything. `completed` returns the newest serial
    /// whose work (every command buffer of it and before) is known finished; it is called only
    /// while this executor's own token stands and the claim waits.
    pub fn claim(
        &mut self,
        w: &Words,
        serial: u64,
        host: &impl Host,
        completed: &mut dyn FnMut() -> u64,
    ) -> Claim {
        let now = host.now_ns();
        if self.bypass_until != 0 {
            if now < self.bypass_until {
                return Claim::Bypassed;
            }
            self.bypass_until = 0;
        }
        let prev = self.lease.last.load(Ordering::Relaxed);
        if prev != 0 {
            let queued = w.queued() != 0;
            if !queued {
                self.queued_since = 0;
            } else if self.queued_since == 0 {
                self.queued_since = now;
            }
            let in_quantum = !queued || now.saturating_sub(self.queued_since) < self.quantum_ns;
            if in_quantum && self.reenter(w, prev, serial, now) {
                return Claim::Reentered;
            }
        }
        self.idle_ns = 0;
        let c = self.wait(w, serial, host, completed, now);
        if let Claim::Claimed { waited_ns, .. } | Claim::TimedOut { waited_ns, .. } = c {
            let idle = self.idle_ns.min(waited_ns);
            let charge = idle + (waited_ns - idle).saturating_sub(LONG_WAIT_NS);
            self.charge_wait(host.now_ns(), charge);
        }
        c
    }

    /// The next claim's `last` for `serial` (a new epoch).
    fn next_last(&mut self, serial: u64) -> u64 {
        self.epoch = (self.epoch + 1) & EPOCH_MASK;
        (serial << 16) | self.epoch
    }

    /// Re-enters the token our claim `prev` holds: lease, then owner, as every claim.
    fn reenter(&mut self, w: &Words, prev: u64, serial: u64, now: u64) -> bool {
        let l = w.lease.load(Ordering::Acquire);
        if expired(l, now) {
            return false; // our claim may be taken over: claim it like anyone
        }
        let next = self.next_last(serial);
        self.try_claim(w, (self.lease.token(prev), l), next, now)
    }

    /// Lease first, then owner, each a CAS from the state observed (`seen`: owner, lease).
    fn try_claim(&self, w: &Words, seen: (u64, u64), next: u64, now: u64) -> bool {
        let (o, l) = seen;
        let mut until = now.saturating_add(LEASE_NS);
        if until == l {
            until += 1; // a claim always moves the lease, so only one CAS from `l` wins
        }
        if w.lease
            .compare_exchange(l, until, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        if w.owner
            .compare_exchange(
                o,
                self.lease.token(next),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return false;
        }
        self.lease.last.store(next, Ordering::Release);
        true
    }

    /// The waiting claim: frees our own finished token, queues a ticket, claims at our turn.
    fn wait(
        &mut self,
        w: &Words,
        serial: u64,
        host: &impl Host,
        completed: &mut dyn FnMut() -> u64,
        t0: u64,
    ) -> Claim {
        let deadline = t0.saturating_add(self.budget_ns);
        let mut ticket: Option<u64> = None;
        // `kill(pid, 0)` once per holder (pid and executor) seen in this wait
        let mut checked: Option<(u64, bool)> = None;
        // (head, since): the served ticket left a claimable token untaken since then
        let mut idle_turn: Option<(u64, u64)> = None;
        // the first look is at `t0`: a claim that wins it waited 0 (a second clock read would
        // count an uncontended claim as a wait of a few ns)
        let mut now = t0;
        loop {
            let mut o = w.owner.load(Ordering::Acquire);
            let l = w.lease.load(Ordering::Acquire);
            let prev = self.lease.last.load(Ordering::Relaxed);
            let expired = expired(l, now);
            let mut own = prev != 0 && o == self.lease.token(prev);
            if own && !expired && self.lease.release(w, completed()) {
                // our own marked work finished: the token is free for the queue
                own = false;
                o = w.owner.load(Ordering::Acquire);
            }
            let free = o == 0;
            let holder = o & !EPOCH_MASK;
            let gone = !free && !own && !expired && {
                let pid = (o >> 40) as u32;
                // no process (a corrupt or hostile word), or our own identity in a claim we no
                // longer hold (a dead process whose pid we reuse): gone
                if pid == 0 || holder == self.lease.base {
                    true
                } else {
                    match checked {
                        Some((c, alive)) if c == holder => !alive,
                        _ => {
                            let alive = host.alive(pid);
                            checked = Some((holder, alive));
                            !alive
                        }
                    }
                }
            };
            let claimable = free || gone || expired;
            let h = w.head.load(Ordering::Acquire);
            let tl = w.tail.load(Ordering::Acquire);
            if tl.wrapping_sub(h) > MAX_QUEUE {
                // corrupt or hostile: an empty queue from here on
                let _ = w
                    .head
                    .compare_exchange(h, tl, Ordering::AcqRel, Ordering::Relaxed);
            } else {
                let my_turn = match ticket {
                    None => tl == h,
                    Some(t) => h == t,
                };
                if claimable && my_turn {
                    let next = self.next_last(serial);
                    if self.try_claim(w, (o, l), next, now) {
                        if let Some(t) = ticket {
                            let _ = w.head.compare_exchange(
                                t,
                                t.wrapping_add(1),
                                Ordering::AcqRel,
                                Ordering::Relaxed,
                            );
                        }
                        self.queued_since = 0;
                        return Claim::Claimed {
                            waited_ns: now.saturating_sub(t0),
                            took_over: !free,
                        };
                    }
                } else if let Some(t) = ticket {
                    if t.wrapping_sub(h) > MAX_QUEUE {
                        // our ticket was skipped: to the back of the queue
                        ticket = Some(w.tail.fetch_add(1, Ordering::AcqRel));
                    } else if claimable {
                        match idle_turn {
                            Some((ih, since)) if ih == h => {
                                if now.saturating_sub(since) >= self.skip_ns {
                                    // the whole idle run up to our ticket at once (orphans of
                                    // timed-out or killed waiters, a flooded tail); a live
                                    // waiter passed here queues again
                                    let _ = w.head.compare_exchange(
                                        h,
                                        t,
                                        Ordering::AcqRel,
                                        Ordering::Relaxed,
                                    );
                                    self.idle_ns += now.saturating_sub(since);
                                    idle_turn = None;
                                }
                            }
                            _ => idle_turn = Some((h, now)),
                        }
                    } else {
                        idle_turn = None;
                    }
                } else {
                    ticket = Some(w.tail.fetch_add(1, Ordering::AcqRel));
                }
            }
            if now >= deadline {
                if let Some(t) = ticket {
                    // our turn passes on at once
                    let _ = w.head.compare_exchange(
                        t,
                        t.wrapping_add(1),
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                }
                // our own token still stands (our marked work outlived the budget): the new
                // batch joins it, so the claim covers our newest marked work
                let prev = self.lease.last.load(Ordering::Relaxed);
                if prev != 0
                    && w.owner.load(Ordering::Acquire) == self.lease.token(prev)
                    && self.reenter(w, prev, serial, now)
                {
                    self.queued_since = 0;
                    return Claim::Claimed {
                        waited_ns: now.saturating_sub(t0),
                        took_over: false,
                    };
                }
                if !self.lease.holds(w) {
                    self.lease.last.store(0, Ordering::Release);
                }
                let bypass = self.note_timeout(now);
                return Claim::TimedOut {
                    waited_ns: now.saturating_sub(t0),
                    bypass,
                };
            }
            host.pause(now.saturating_sub(t0));
            now = host.now_ns();
        }
    }

    /// Charges `ns` of wait at `now`; a window's charge past [`WAIT_CAP_NS`] starts a bypass (the
    /// next claims return [`Claim::Bypassed`]).
    fn charge_wait(&mut self, now: u64, ns: u64) {
        if ns == 0 && self.charge_since == 0 {
            return;
        }
        if self.charge_since == 0 || now.saturating_sub(self.charge_since) >= TIMEOUT_WINDOW_NS {
            self.charge_since = now.max(1);
            self.charged_ns = 0;
        }
        self.charged_ns += ns;
        if self.charged_ns >= WAIT_CAP_NS {
            self.charge_since = 0;
            self.charged_ns = 0;
            self.bypass_until = now.saturating_add(BYPASS_NS).max(1);
        }
    }

    /// Records a timeout at `now`; true if it starts a bypass.
    fn note_timeout(&mut self, now: u64) -> bool {
        self.timeouts[self.next_timeout] = now;
        self.next_timeout = (self.next_timeout + 1) % TIMEOUTS_TO_BYPASS;
        let recent = self
            .timeouts
            .iter()
            .filter(|&&t| t != 0 && now.saturating_sub(t) < TIMEOUT_WINDOW_NS)
            .count();
        if recent < TIMEOUTS_TO_BYPASS {
            return false;
        }
        self.timeouts = [0; TIMEOUTS_TO_BYPASS];
        self.bypass_until = now.saturating_add(BYPASS_NS).max(1);
        true
    }
}

/// The switch's value: on only for exactly `1`.
pub fn switch(v: Option<&str>) -> bool {
    v == Some("1")
}

/// The wait budget in ms from `VMMATE_GPU_SO_SERIAL_WAIT_MS`: 0..=1000, else 250.
pub fn budget(v: Option<&str>) -> u64 {
    v.and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms <= WAIT_MAX_MS)
        .unwrap_or(WAIT_DEFAULT_MS)
}

/// The page's name: [`SHM_NAME`], or `VMMATE_GPU_SO_SERIAL_PAGE` when that names another object
/// under `/mvgso.` of at most 31 bytes (macOS's limit) with no further `/`: the executor tests'
/// private page, so they never touch the host's token.
pub fn page(v: Option<&str>) -> std::ffi::CString {
    v.filter(|v| {
        v.len() <= 31
            && v.strip_prefix("/mvgso.")
                .is_some_and(|rest| !rest.is_empty() && !rest.contains(['/', '\0']))
    })
    .and_then(|v| std::ffi::CString::new(v).ok())
    .unwrap_or_else(|| SHM_NAME.to_owned())
}

/// Opens (creating it if missing) and maps the object `name`: exactly [`PAGE`] bytes, owned by
/// this user, mode [`MODE`]; anything else is refused. A page left empty by a creator that died
/// before sizing it is sized here. A page this call created with a narrower mode (the umask
/// cleared an owner bit; macOS has no `fchmod` for shared memory) is unlinked again, so the next
/// opener with a usual umask makes it right. The mapping lives for the process.
pub fn map(name: &std::ffi::CStr) -> Result<&'static Words, String> {
    let os = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    // SAFETY: NUL-terminated name; the mode goes through the variadic argument as a c_uint
    // (mode_t is u16 on macOS).
    let mut fd = unsafe {
        libc::shm_open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            MODE as libc::c_uint,
        )
    };
    let created = fd >= 0;
    if !created {
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
            return Err(os("shm_open"));
        }
        // SAFETY: as above, no creation.
        fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR, 0 as libc::c_uint) };
        if fd < 0 {
            return Err(os("shm_open"));
        }
    }
    // SAFETY: fd is ours and open.
    let r = unsafe { map_fd(fd) };
    // SAFETY: fd is ours; the mapping outlives it.
    unsafe { libc::close(fd) };
    if created && r.as_ref().is_err_and(|e| e.starts_with("mode")) {
        // SAFETY: NUL-terminated name; we made this object a moment ago.
        unsafe { libc::shm_unlink(name.as_ptr()) };
    }
    r
}

/// # Safety
/// `fd` is an open shared memory descriptor of this process.
unsafe fn map_fd(fd: libc::c_int) -> Result<&'static Words, String> {
    let os = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    // SAFETY: plain calls on our descriptor and a local stat buffer.
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let mut st: libc::stat = core::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return Err(os("fstat"));
        }
        if st.st_uid != libc::getuid() {
            return Err(format!("owned by uid {}, not this user", st.st_uid));
        }
        let mode = st.st_mode & 0o7777;
        if mode != MODE {
            return Err(format!("mode {mode:o}, not {MODE:o}"));
        }
        if st.st_size == 0 {
            // new, or left empty by a creator that died before sizing it: sized here (macOS
            // sizes an object once; a racing opener's EINVAL is fine if the size is right)
            libc::ftruncate(fd, PAGE as libc::off_t);
            if libc::fstat(fd, &mut st) != 0 {
                return Err(os("fstat"));
            }
        }
        if st.st_size != PAGE as libc::off_t {
            return Err(format!("size {}, not {PAGE}", st.st_size));
        }
        let p = libc::mmap(
            core::ptr::null_mut(),
            PAGE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        if p == libc::MAP_FAILED {
            return Err(os("mmap"));
        }
        // page-aligned, PAGE bytes, shared and never unmapped; only atomics touch it
        Ok(&*p.cast::<Words>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    type OnPause = RefCell<Option<Box<dyn FnMut(u64)>>>;

    /// A clock that moves only when a claim pauses, and a list of dead pids.
    struct Fake {
        now: Cell<u64>,
        step: u64,
        dead: RefCell<Vec<u32>>,
        alive_calls: Cell<u32>,
        /// Run at each pause (other clients acting meanwhile).
        on_pause: OnPause,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                now: Cell::new(1_000_000_000),
                step: 100_000,
                dead: RefCell::new(Vec::new()),
                alive_calls: Cell::new(0),
                on_pause: RefCell::new(None),
            }
        }

        fn advance(&self, ns: u64) {
            self.now.set(self.now.get() + ns);
        }
    }

    impl Host for Fake {
        fn now_ns(&self) -> u64 {
            self.now.get()
        }

        fn alive(&self, pid: u32) -> bool {
            self.alive_calls.set(self.alive_calls.get() + 1);
            !self.dead.borrow().contains(&pid)
        }

        fn pause(&self, _waited: u64) {
            self.advance(self.step);
            if let Some(f) = self.on_pause.borrow_mut().as_mut() {
                f(self.now.get());
            }
        }
    }

    fn client(pid: u32, id: u32) -> Client {
        Client::new(
            Arc::new(Lease::new(pid, id).expect("valid")),
            WAIT_DEFAULT_MS,
        )
    }

    /// A completion callback: nothing of ours has finished.
    fn none() -> impl FnMut() -> u64 {
        || 0
    }

    fn tok(pid: u64, id: u64, epoch: u64) -> u64 {
        (pid << 40) | (id << 16) | epoch
    }

    /// Another process keeps the token: a live holder with a fresh lease.
    fn busy(w: &Words, h: &Fake) {
        w.owner.store(tok(200, 1, 1), Ordering::Relaxed);
        w.lease.store(h.now_ns() + LEASE_NS, Ordering::Relaxed);
    }

    const FREE: Claim = Claim::Claimed {
        waited_ns: 0,
        took_over: false,
    };
    const TAKEN_AT_ONCE: Claim = Claim::Claimed {
        waited_ns: 0,
        took_over: true,
    };

    #[test]
    fn identities_must_fit() {
        assert!(Lease::new(1, 1).is_some());
        assert!(Lease::new(PID_MAX, ID_MAX).is_some());
        for (pid, id) in [(0, 1), (1, 0), (PID_MAX + 1, 1), (1, ID_MAX + 1)] {
            assert!(Lease::new(pid, id).is_none(), "{pid} {id}");
        }
    }

    #[test]
    fn a_free_token_is_claimed_and_released_after_its_serial() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        assert_eq!(a.claim(&w, 7, &h, &mut none()), FREE);
        assert_eq!(w.owner.load(Ordering::Relaxed), tok(100, 1, 1));
        assert_eq!(w.lease.load(Ordering::Relaxed), h.now_ns() + LEASE_NS);
        assert_eq!(w.queued(), 0, "no ticket for a free token");
        assert!(a.lease().holds(&w));
        assert_eq!(a.lease().serial(), 7);
        assert!(!a.lease().release(&w, 6), "serial 7 is not complete yet");
        assert!(a.lease().holds(&w));
        assert!(a.lease().release(&w, 7));
        assert_eq!(w.owner.load(Ordering::Relaxed), 0);
        assert!(!a.lease().release(&w, 9), "nothing left to release");
    }

    #[test]
    fn every_claim_writes_a_new_owner_value() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        let first = w.owner.load(Ordering::Relaxed);
        h.advance(5_000_000);
        // a cut and a commit of one batch claim with the same serial
        assert_eq!(a.claim(&w, 1, &h, &mut none()), Claim::Reentered);
        let second = w.owner.load(Ordering::Relaxed);
        assert_ne!(first, second);
        assert_eq!(
            w.lease.load(Ordering::Relaxed),
            h.now_ns() + LEASE_NS,
            "lease refreshed"
        );
        assert_eq!(a.claim(&w, 2, &h, &mut none()), Claim::Reentered);
        // a release that saw serial 1 complete does not free serial 2's claim
        assert!(!a.lease().release(&w, 1));
        assert!(a.lease().holds(&w));
        assert!(a.lease().release(&w, 2));
        assert_eq!(a.claim(&w, 3, &h, &mut none()), FREE);
    }

    #[test]
    fn a_release_racing_a_re_entry_never_frees_the_newer_claim() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        // the fence thread read the claim of serial 1 and saw it complete, then was preempted
        let stale = w.owner.load(Ordering::Relaxed);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), Claim::Reentered);
        assert!(
            w.owner
                .compare_exchange(stale, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
        );
        assert!(a.lease().holds(&w));
        // the other order: the release wins, the re-entry then finds the token free
        assert!(a.lease().release(&w, 1));
        assert_eq!(a.claim(&w, 2, &h, &mut none()), FREE);
    }

    /// X's lease ended while it holds; waiter A has moved the lease
    /// (its first CAS) but not yet the owner when X re-enters. Exactly one owner results, for a
    /// new serial and for the same serial (a cut and a commit of one batch).
    #[test]
    fn a_re_entry_racing_a_takeover_leaves_one_owner() {
        for same_serial in [false, true] {
            let (w, h) = (Words::default(), Fake::new());
            let mut x = client(100, 1);
            assert_eq!(x.claim(&w, 1, &h, &mut none()), FREE);
            h.advance(LEASE_NS + 1);
            let (o, l) = (
                w.owner.load(Ordering::Relaxed),
                w.lease.load(Ordering::Relaxed),
            );
            assert!(expired(l, h.now_ns()));
            // A: the lease CAS of its takeover
            let a_lease = h.now_ns() + LEASE_NS;
            assert!(
                w.lease
                    .compare_exchange(l, a_lease, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            );
            // X re-enters: it sees a fresh lease and moves it, then the owner
            let serial = if same_serial { 1 } else { 2 };
            assert_eq!(x.claim(&w, serial, &h, &mut none()), Claim::Reentered);
            // A: the owner CAS of its takeover fails
            let a_owner = tok(200, 1, 1);
            let a_won = w
                .owner
                .compare_exchange(o, a_owner, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok();
            assert!(!a_won, "same serial {same_serial}");
            assert!(x.lease().holds(&w));
        }
        // the other order: A's takeover completes first; X's re-entry fails and X waits
        let (w, h) = (Words::default(), Fake::new());
        let mut x = client(100, 1);
        let mut a = client(200, 1);
        assert_eq!(x.claim(&w, 1, &h, &mut none()), FREE);
        h.advance(LEASE_NS + 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), TAKEN_AT_ONCE);
        assert!(matches!(
            x.claim(&w, 2, &h, &mut none()),
            Claim::TimedOut { .. }
        ));
        assert!(a.lease().holds(&w));
        assert!(!x.lease().holds(&w));
    }

    #[test]
    fn contention_queues_a_ticket_and_claims_when_the_holder_releases() {
        let (w, h) = (Arc::new(Words::default()), Fake::new());
        let mut a = client(100, 1);
        let mut b = client(200, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        let (wa, la) = (w.clone(), a.lease().clone());
        let start = h.now_ns();
        let queued_seen = Arc::new(AtomicU64::new(0));
        let q = queued_seen.clone();
        *h.on_pause.borrow_mut() = Some(Box::new(move |now| {
            q.fetch_max(wa.queued(), Ordering::Relaxed);
            if now >= start + 3_000_000 {
                la.release(&wa, 1);
            }
        }));
        match b.claim(&w, 1, &h, &mut none()) {
            Claim::Claimed {
                waited_ns,
                took_over: false,
            } => assert!((3_000_000..3_200_000).contains(&waited_ns), "{waited_ns}"),
            c => panic!("{c:?}"),
        }
        assert_eq!(
            queued_seen.load(Ordering::Relaxed),
            1,
            "B waited with a ticket"
        );
        assert_eq!(w.queued(), 0, "its ticket was served");
        assert!(b.lease().holds(&w));
        assert_eq!(h.alive_calls.get(), 1, "kill(pid, 0) once per holder");
    }

    #[test]
    fn the_budget_ends_in_a_timeout_that_holds_nothing_and_passes_its_turn() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        let mut b = client(200, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        match b.claim(&w, 4, &h, &mut none()) {
            Claim::TimedOut {
                waited_ns,
                bypass: false,
            } => assert!(
                (250_000_000..250_200_000).contains(&waited_ns),
                "{waited_ns}"
            ),
            c => panic!("{c:?}"),
        }
        assert_eq!(w.queued(), 0, "the served ticket moved on");
        assert!(a.lease().holds(&w));
        assert!(!b.lease().holds(&w));
        assert!(
            !b.lease().release(&w, 99),
            "a timed-out claim releases nothing"
        );
        assert!(a.lease().holds(&w));
    }

    /// The holder re-enters for one quantum after a ticket appears, then queues: it frees its
    /// own token when its work completed, the waiter takes it, and the holder gets it back
    /// once the waiter releases.
    #[test]
    fn a_holder_yields_to_a_queued_ticket_after_one_quantum() {
        let (w, h) = (Arc::new(Words::default()), Fake::new());
        let mut a = client(100, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        // B queues (its claim waits on another thread)
        let b_ticket = w.tail.fetch_add(1, Ordering::AcqRel);
        assert_eq!(a.claim(&w, 2, &h, &mut none()), Claim::Reentered);
        h.advance(QUANTUM_NS / 2);
        assert_eq!(a.claim(&w, 3, &h, &mut none()), Claim::Reentered);
        h.advance(QUANTUM_NS / 2 + 1);
        // the quantum is over: A's next claim queues behind B
        let b_owner = tok(200, 1, 1);
        let (wb, t_start) = (w.clone(), h.now_ns());
        let b_got = Arc::new(AtomicU64::new(0));
        let bg = b_got.clone();
        *h.on_pause.borrow_mut() = Some(Box::new(move |now| {
            // B: claims at its turn when free; releases 5 ms later
            if bg.load(Ordering::Relaxed) == 0
                && wb.owner.load(Ordering::Relaxed) == 0
                && wb.head.load(Ordering::Relaxed) == b_ticket
            {
                wb.lease.store(now + LEASE_NS, Ordering::Relaxed);
                wb.owner.store(b_owner, Ordering::Relaxed);
                wb.head.store(b_ticket + 1, Ordering::Relaxed);
                bg.store(now, Ordering::Relaxed);
            } else if bg.load(Ordering::Relaxed) != 0
                && now >= bg.load(Ordering::Relaxed) + 5_000_000
            {
                let _ = wb
                    .owner
                    .compare_exchange(b_owner, 0, Ordering::AcqRel, Ordering::Relaxed);
            }
        }));
        // A's own work (serials up to 3) finishes 2 ms into its wait
        let a_done = t_start + 2_000_000;
        let clock = &h.now;
        let mut completed = || if clock.get() >= a_done { 3 } else { 1 };
        let got = a.claim(&w, 4, &h, &mut completed);
        let b_at = b_got.load(Ordering::Relaxed);
        assert!(
            b_at >= a_done,
            "B got the token only after A's work completed"
        );
        match got {
            Claim::Claimed {
                waited_ns,
                took_over: false,
            } => {
                assert!((7_000_000..8_000_000).contains(&waited_ns), "{waited_ns}")
            }
            c => panic!("{c:?}"),
        }
        assert!(a.lease().holds(&w));
        assert_eq!(w.queued(), 0);
    }

    #[test]
    fn a_holder_alone_re_enters_forever() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        for s in 2..200 {
            h.advance(QUANTUM_NS);
            assert_eq!(a.claim(&w, s, &h, &mut none()), Claim::Reentered, "{s}");
        }
    }

    #[test]
    fn a_served_ticket_that_leaves_a_free_token_is_skipped() {
        let (w, h) = (Words::default(), Fake::new());
        // a waiter drew ticket 0 and died (or timed out behind others)
        w.tail.store(1, Ordering::Relaxed);
        let mut a = client(100, 1);
        match a.claim(&w, 1, &h, &mut none()) {
            Claim::Claimed {
                waited_ns,
                took_over: false,
            } => assert!(
                (SKIP_NS..SKIP_NS + 300_000).contains(&waited_ns),
                "{waited_ns}"
            ),
            c => panic!("{c:?}"),
        }
        assert_eq!(w.queued(), 0);
    }

    #[test]
    fn a_skipped_ticket_queues_again() {
        let (w, h) = (Arc::new(Words::default()), Fake::new());
        let mut a = client(100, 1);
        busy(&w, &h);
        let (wb, released) = (w.clone(), Cell::new(false));
        let n = Cell::new(0u32);
        *h.on_pause.borrow_mut() = Some(Box::new(move |_| {
            n.set(n.get() + 1);
            if n.get() == 3 {
                // somebody moved head past our ticket (it skipped us)
                let t = wb.tail.fetch_add(2, Ordering::AcqRel);
                wb.head.store(t + 2, Ordering::Relaxed);
            }
            if n.get() == 10 && !released.get() {
                wb.owner.store(0, Ordering::Relaxed);
                released.set(true);
            }
        }));
        assert!(matches!(
            a.claim(&w, 1, &h, &mut none()),
            Claim::Claimed {
                took_over: false,
                ..
            }
        ));
        assert_eq!(w.queued(), 0);
    }

    #[test]
    fn a_dead_holder_is_taken_over_at_once() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        let mut b = client(200, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        h.dead.borrow_mut().push(100);
        assert_eq!(b.claim(&w, 1, &h, &mut none()), TAKEN_AT_ONCE);
        assert!(b.lease().holds(&w));
        assert!(
            !a.lease().release(&w, 1),
            "the old holder's late release frees nothing"
        );
        assert!(b.lease().holds(&w));
    }

    #[test]
    fn an_expired_lease_is_taken_over_even_if_the_holder_lives() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        let mut b = client(200, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        h.advance(LEASE_NS); // its work never completed, its pid lives
        assert_eq!(b.claim(&w, 1, &h, &mut none()), TAKEN_AT_ONCE);
        // the old holder's next marked batch finds the token gone: it waits like anyone
        assert!(matches!(
            a.claim(&w, 2, &h, &mut none()),
            Claim::TimedOut { .. }
        ));
        assert!(b.lease().holds(&w));
    }

    #[test]
    fn the_lease_bounds_a_dead_holder_whose_pid_was_reused() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        let mut b = Client::new(Arc::new(Lease::new(200, 1).expect("valid")), 1000);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        drop(a); // it died, and pid 100 now belongs to an unrelated live process
        h.advance(LEASE_NS - 2_000_000_000);
        assert!(matches!(
            b.claim(&w, 1, &h, &mut none()),
            Claim::TimedOut { .. }
        ));
        h.advance(500_000_000);
        match b.claim(&w, 2, &h, &mut none()) {
            Claim::Claimed {
                took_over: true,
                waited_ns,
            } => assert!(waited_ns <= 500_000_000, "{waited_ns}"),
            c => panic!("{c:?}"),
        }
    }

    #[test]
    fn a_stale_claim_with_our_own_identity_is_taken_over() {
        let (w, h) = (Words::default(), Fake::new());
        // a dead process with our pid (reused) and executor id left its token
        w.owner.store(tok(300, 1, 9), Ordering::Relaxed);
        w.lease.store(h.now_ns() + LEASE_NS, Ordering::Relaxed);
        let mut a = client(300, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), TAKEN_AT_ONCE);
        assert_eq!(h.alive_calls.get(), 0);
    }

    #[test]
    fn hostile_values_are_validated() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        // a lease far in the future (past 2 x LEASE_NS): taken as expired
        w.owner.store(tok(200, 1, 1), Ordering::Relaxed);
        w.lease.store(u64::MAX, Ordering::Relaxed);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), TAKEN_AT_ONCE);
        assert!(a.lease().release(&w, 1));
        // owner words naming no process (pid 0): never passed to kill
        for o in [0x0000_00ff_dead_beef_u64, 1, 0xFFFF] {
            w.owner.store(o, Ordering::Relaxed);
            w.lease.store(h.now_ns() + LEASE_NS, Ordering::Relaxed);
            assert_eq!(a.claim(&w, 2, &h, &mut none()), TAKEN_AT_ONCE, "{o:#x}");
            assert!(a.lease().release(&w, 2));
        }
        assert_eq!(h.alive_calls.get(), 0, "kill never saw an invalid pid");
        // a corrupt queue (billions of tickets, or head past tail) is reset
        for (tail, head) in [(4_000_000_000u64, 0u64), (0, 7)] {
            w.tail.store(tail, Ordering::Relaxed);
            w.head.store(head, Ordering::Relaxed);
            assert!(matches!(
                a.claim(&w, 3, &h, &mut none()),
                Claim::Claimed {
                    took_over: false,
                    ..
                }
            ));
            assert_eq!(w.queued(), 0);
            assert!(a.lease().release(&w, 3));
        }
        // a lease just within the cap, from a live holder: honoured (waits, times out)
        w.owner.store(tok(200, 1, 1), Ordering::Relaxed);
        w.lease
            .store(h.now_ns() + LEASE_CAP_NS - 1, Ordering::Relaxed);
        assert!(matches!(
            a.claim(&w, 4, &h, &mut none()),
            Claim::TimedOut { .. }
        ));
        // a lease of 0 from a live holder: expired
        w.lease.store(0, Ordering::Relaxed);
        assert!(matches!(
            a.claim(&w, 5, &h, &mut none()),
            Claim::Claimed {
                took_over: true,
                ..
            }
        ));
    }

    #[test]
    fn an_owner_that_never_changes_costs_three_budgets_a_minute() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        let mut waited = 0;
        for i in 0..TIMEOUTS_TO_BYPASS {
            busy(&w, &h);
            match a.claim(&w, i as u64 + 1, &h, &mut none()) {
                Claim::TimedOut { waited_ns, bypass } => {
                    waited += waited_ns;
                    assert_eq!(bypass, i + 1 == TIMEOUTS_TO_BYPASS, "{i}");
                }
                c => panic!("{c:?}"),
            }
        }
        assert!(waited < 760_000_000, "{waited}");
        let t = h.now_ns();
        let calls = h.alive_calls.get();
        assert_eq!(a.claim(&w, 10, &h, &mut none()), Claim::Bypassed);
        assert_eq!(h.now_ns(), t, "a bypassed claim does not wait");
        h.advance(BYPASS_NS - 1_000_000);
        busy(&w, &h);
        assert_eq!(a.claim(&w, 11, &h, &mut none()), Claim::Bypassed);
        assert_eq!(h.alive_calls.get(), calls, "nor read the page");
        h.advance(1_000_000);
        busy(&w, &h);
        assert!(matches!(
            a.claim(&w, 12, &h, &mut none()),
            Claim::TimedOut { bypass: false, .. }
        ));
    }

    /// A word that keeps changing (or a queue that never drains) must
    /// not escape the bypass: any 3 timeouts in 10 s start it.
    #[test]
    fn timeouts_behind_a_changing_owner_also_start_a_bypass() {
        let (w, h) = (Arc::new(Words::default()), Fake::new());
        let mut a = client(100, 1);
        let wb = w.clone();
        let e = Cell::new(1u64);
        *h.on_pause.borrow_mut() = Some(Box::new(move |now| {
            e.set(e.get() % 0xFFFF + 1);
            wb.owner
                .store(tok(200 + (e.get() & 1), 1, e.get()), Ordering::Relaxed);
            wb.lease.store(now + LEASE_NS, Ordering::Relaxed);
        }));
        for i in 0..TIMEOUTS_TO_BYPASS {
            busy(&w, &h);
            match a.claim(&w, i as u64 + 1, &h, &mut none()) {
                Claim::TimedOut { bypass, .. } => assert_eq!(bypass, i + 1 == TIMEOUTS_TO_BYPASS),
                c => panic!("{c:?}"),
            }
        }
        assert_eq!(a.claim(&w, 9, &h, &mut none()), Claim::Bypassed);
    }

    /// A same-user process adds 4000 to `tail` (orphan tickets nobody
    /// serves). A holder that re-enters every frame pays one skip for the whole run, not 10 ms
    /// per orphan or the budget per claim, and never times out; repeated floods cost one skip each.
    #[test]
    fn a_flooded_queue_costs_one_skip_per_flood() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        let frame = 16_000_000;
        let mut stall = 0;
        let mut floods = 0;
        for s in 1..=300u64 {
            if s % 30 == 1 {
                w.tail.fetch_add(4000, Ordering::AcqRel);
                floods += 1;
            }
            // our marked work up to the previous frame is done
            let done = s - 1;
            match a.claim(&w, s, &h, &mut || done) {
                Claim::Reentered => {}
                Claim::Claimed { waited_ns, .. } => stall += waited_ns,
                c => panic!("serial {s}: {c:?}"),
            }
            assert!(a.lease().holds(&w));
            h.advance(frame);
        }
        assert!(
            stall <= floods * (SKIP_NS + 1_000_000),
            "{stall} ns over {floods} floods"
        );
        assert_eq!(w.queued(), 0);
    }

    /// A writer that frees the token just before every budget runs out
    /// (no timeout ever) is capped by the charged wait: the bypass starts within about 1 s of
    /// long waits.
    #[test]
    fn a_holder_that_frees_just_before_the_budget_is_capped() {
        let (w, h) = (Arc::new(Words::default()), Fake::new());
        let mut a = client(100, 1);
        let wb = w.clone();
        let since = Cell::new(h.now_ns());
        let hostile = tok(200, 1, 1);
        busy(&w, &h);
        *h.on_pause.borrow_mut() = Some(Box::new(move |now| {
            // frees after 240 ms, takes the token back once A releases
            if wb.owner.load(Ordering::Relaxed) == hostile && now - since.get() >= 240_000_000 {
                wb.owner.store(0, Ordering::Relaxed);
            }
            if wb.owner.load(Ordering::Relaxed) == 0 && now - since.get() < 240_000_000 {
                wb.owner.store(hostile, Ordering::Relaxed);
                wb.lease.store(now + LEASE_NS, Ordering::Relaxed);
            }
            if now - since.get() >= 240_000_000 && wb.owner.load(Ordering::Relaxed) != hostile {
                since.set(now);
            }
        }));
        let mut long = 0;
        let mut bypassed = false;
        for s in 1..=20u64 {
            match a.claim(&w, s, &h, &mut || s) {
                Claim::Claimed { waited_ns, .. } => {
                    assert!(waited_ns < 250_000_000, "{waited_ns}");
                    long += 1;
                    assert!(a.lease().release(&w, s));
                    w.owner.store(hostile, Ordering::Relaxed);
                    w.lease.store(h.now_ns() + LEASE_NS, Ordering::Relaxed);
                }
                Claim::Bypassed => {
                    bypassed = true;
                    break;
                }
                c => panic!("{c:?}"),
            }
        }
        assert!(bypassed, "never bypassed");
        // each wait charges about 140 ms past LONG_WAIT_NS: the cap is reached in 8
        assert!(
            (6..=9).contains(&long),
            "{long} long waits before the bypass"
        );
    }

    /// One orphan ticket added every frame (a bigger flood past 4096 is
    /// reset at once) keeps the queue busy and charges one skip per yield; the bypass starts once
    /// those reach about 1 s within 10 s.
    #[test]
    fn a_queue_flooded_every_frame_is_capped() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        let (mut stall, mut bypassed_at) = (0, None);
        for s in 1..=1000u64 {
            w.tail.fetch_add(1, Ordering::AcqRel);
            let done = s - 1;
            match a.claim(&w, s, &h, &mut || done) {
                Claim::Reentered => {}
                Claim::Claimed { waited_ns, .. } => stall += waited_ns,
                Claim::Bypassed => {
                    bypassed_at = Some(s);
                    break;
                }
                c => panic!("serial {s}: {c:?}"),
            }
            h.advance(16_000_000);
        }
        assert!(bypassed_at.is_some(), "never bypassed (stall {stall} ns)");
        // each skip charges its 10 ms plus up to one poll step
        assert!(
            stall <= WAIT_CAP_NS * 21 / 20,
            "{stall} ns before the bypass"
        );
    }

    /// A waiter killed while queued (its ticket at the head) costs the next claimer one skip.
    #[test]
    fn a_killed_waiter_costs_one_skip() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        let mut b = client(200, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        // C queues behind A's token, then is killed; A finishes and releases
        w.tail.fetch_add(1, Ordering::AcqRel);
        h.dead.borrow_mut().push(300);
        assert!(a.lease().release(&w, 1));
        match b.claim(&w, 1, &h, &mut none()) {
            Claim::Claimed {
                waited_ns,
                took_over: false,
            } => assert!(
                (SKIP_NS..SKIP_NS + 300_000).contains(&waited_ns),
                "{waited_ns}"
            ),
            c => panic!("{c:?}"),
        }
        assert_eq!(w.queued(), 0);
    }

    /// A holder whose own marked work outlives the budget while
    /// it waits behind a ticket keeps the token, now covering the new batch too.
    #[test]
    fn a_holder_that_reaches_the_budget_extends_its_claim_to_the_new_batch() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        w.tail.fetch_add(1, Ordering::AcqRel); // a waiter queues
        assert_eq!(a.claim(&w, 2, &h, &mut none()), Claim::Reentered);
        h.advance(QUANTUM_NS);
        // serial 2 never completes within the budget
        let mut done = || 1;
        match a.claim(&w, 3, &h, &mut done) {
            Claim::Claimed {
                waited_ns,
                took_over: false,
            } => assert!(waited_ns >= 250_000_000, "{waited_ns}"),
            c => panic!("{c:?}"),
        }
        assert_eq!(a.lease().serial(), 3);
        assert!(a.lease().holds(&w));
        assert!(
            !a.lease().release(&w, 2),
            "serial 2 done does not free serial 3's claim"
        );
        assert!(a.lease().release(&w, 3));
    }

    #[test]
    fn timeouts_spread_wider_than_the_window_start_no_bypass() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        for i in 0..10 {
            busy(&w, &h);
            assert!(
                matches!(
                    a.claim(&w, i + 1, &h, &mut none()),
                    Claim::TimedOut { bypass: false, .. }
                ),
                "{i}"
            );
            h.advance(TIMEOUT_WINDOW_NS / 2);
        }
    }

    #[test]
    fn two_claimers_that_saw_the_same_state_cannot_both_win() {
        let h = Fake::new();
        let a = client(100, 1);
        let b = client(200, 1);
        let now = h.now_ns();
        for seen in [(0, 0), (0, now + LEASE_NS), (tok(300, 1, 1), 1)] {
            let w = Words::default();
            w.owner.store(seen.0, Ordering::Relaxed);
            w.lease.store(seen.1, Ordering::Relaxed);
            assert!(a.try_claim(&w, seen, 1 << 16 | 1, now), "{seen:?}");
            assert!(!b.try_claim(&w, seen, 1 << 16 | 1, now), "{seen:?}");
            assert!(a.lease().holds(&w));
            assert!(!b.lease().holds(&w));
            assert_ne!(w.lease.load(Ordering::Relaxed), seen.1, "the lease moved");
        }
    }

    #[test]
    fn the_switch_and_the_budget_parse_strictly() {
        assert!(switch(Some("1")));
        for v in [
            None,
            Some("0"),
            Some(""),
            Some("yes"),
            Some("01"),
            Some("1 "),
        ] {
            assert!(!switch(v), "{v:?}");
        }
        assert_eq!(budget(None), 250);
        assert_eq!(budget(Some("0")), 0);
        assert_eq!(budget(Some("40")), 40);
        assert_eq!(budget(Some("1000")), 1000);
        for v in ["1001", "-1", "x", "", "250ms", "99999999999999999999999"] {
            assert_eq!(budget(Some(v)), 250, "{v}");
        }
    }

    #[test]
    fn a_private_page_name_stays_under_mvgso() {
        assert_eq!(page(None).as_c_str(), SHM_NAME);
        assert_eq!(page(Some("/mvgso.t123")).as_c_str(), c"/mvgso.t123");
        let longest = "/mvgso.".to_owned() + &"x".repeat(24);
        assert_eq!(page(Some(&longest)).to_str().unwrap(), longest);
        for v in [
            "",
            "/mvgso.",
            "/mvgso",
            "mvgso.t1",
            "/other.t1",
            "/mvgso./t1",
            "/mvgso.t\0x",
            &(longest.clone() + "x"),
        ] {
            assert_eq!(page(Some(v)).as_c_str(), SHM_NAME, "{v:?}");
        }
    }

    /// A real clock's shape: every read is later than the one before.
    struct Ticking(Cell<u64>);

    impl Host for Ticking {
        fn now_ns(&self) -> u64 {
            self.0.set(self.0.get() + 7);
            self.0.get()
        }

        fn alive(&self, _pid: u32) -> bool {
            true
        }

        fn pause(&self, _waited: u64) {}
    }

    #[test]
    fn an_uncontended_claim_waits_zero_on_a_moving_clock() {
        let (w, h) = (Words::default(), Ticking(Cell::new(1_000_000_000)));
        let mut c = client(100, 1);
        assert_eq!(c.claim(&w, 1, &h, &mut none()), FREE);
        assert!(c.lease().release(&w, 1));
        assert_eq!(
            c.claim(&w, 2, &h, &mut none()),
            FREE,
            "a fresh claim after a release"
        );
    }

    #[test]
    fn a_zero_budget_polls_once() {
        let (w, h) = (Words::default(), Fake::new());
        let mut a = client(100, 1);
        let mut b = Client::new(Arc::new(Lease::new(200, 1).expect("valid")), 0);
        assert_eq!(a.claim(&w, 1, &h, &mut none()), FREE);
        assert!(matches!(
            b.claim(&w, 1, &h, &mut none()),
            Claim::TimedOut { waited_ns: 0, .. }
        ));
        assert!(a.lease().release(&w, 1));
        assert_eq!(b.claim(&w, 2, &h, &mut none()), FREE);
    }

    #[test]
    fn real_host_treats_invalid_and_missing_pids_as_gone() {
        let h = RealHost;
        assert!(h.alive(std::process::id()));
        for pid in [0, u32::MAX, i32::MAX as u32 + 1] {
            assert!(!h.alive(pid), "{pid}");
        }
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = child.id();
        child.wait().expect("reap it");
        assert!(!h.alive(pid), "a reaped child is gone");
        let t0 = h.now_ns();
        h.pause(SPIN_NS);
        assert!(h.now_ns() > t0);
    }

    /// Two always-busy clients on two threads (marked work 2-3 batches deep, real clock): they
    /// alternate, never overlap, and never time out.
    #[test]
    fn two_always_busy_clients_alternate() {
        const FRAMES: u64 = 400;
        const FRAME: std::time::Duration = std::time::Duration::from_millis(2);
        const GPU_NS: u64 = 5_000_000;
        const Q: u64 = 8_000_000;
        let w = Arc::new(Words::default());
        // per client: the newest committed serial and when its work ends (uptime ns)
        let work: Arc<[[AtomicU64; 2]; 2]> = Arc::new(Default::default());
        let run = |me: usize| {
            let (w, work) = (w.clone(), work.clone());
            std::thread::spawn(move || {
                let h = RealHost;
                let lease = Arc::new(Lease::new(std::process::id(), me as u32 + 1).expect("ok"));
                let mut c = Client::new(lease.clone(), 1000).with_timing(Q, SKIP_NS);
                let ends: RefCell<Vec<u64>> = RefCell::new(Vec::new());
                let completed =
                    |now: u64| ends.borrow().iter().take_while(|&&e| e <= now).count() as u64;
                let (mut fresh, mut max_wait, mut timeouts) = (0u64, 0u64, 0u64);
                let mut waits: Vec<u64> = Vec::new();
                for s in 1..=FRAMES {
                    lease.release(&w, completed(h.now_ns()));
                    let got = c.claim(&w, s, &h, &mut || completed(RealHost.now_ns()));
                    let now = h.now_ns();
                    match got {
                        Claim::Claimed { waited_ns, .. } => {
                            fresh += 1;
                            max_wait = max_wait.max(waited_ns);
                            waits.push(waited_ns);
                        }
                        Claim::TimedOut { .. } => timeouts += 1,
                        Claim::Bypassed => panic!("honest alternation bypassed at serial {s}"),
                        Claim::Reentered => {}
                    }
                    if !matches!(got, Claim::TimedOut { .. }) {
                        assert!(lease.holds(&w));
                        // the other client's marked work is over
                        let other = &work[1 - me];
                        assert!(
                            other[1].load(Ordering::Acquire) <= now,
                            "overlap at serial {s} of client {me}"
                        );
                    }
                    let end = now + GPU_NS;
                    ends.borrow_mut().push(end);
                    work[me][0].store(s, Ordering::Release);
                    work[me][1].store(end, Ordering::Release);
                    std::thread::sleep(FRAME);
                }
                // drain: its work completes, the token is freed
                std::thread::sleep(std::time::Duration::from_nanos(GPU_NS));
                lease.release(&w, FRAMES);
                waits.sort_unstable();
                let median_wait = waits.get(waits.len() / 2).copied().unwrap_or(0);
                (fresh, max_wait, timeouts, median_wait)
            })
        };
        let (a, b) = (run(0), run(1));
        let (a, b) = (a.join().expect("a"), b.join().expect("b"));
        eprintln!("(claims, longest wait ns, timeouts, median wait ns): {a:?} {b:?}");
        assert_eq!((a.2, b.2), (0, 0), "no timeouts: {a:?} {b:?}");
        assert!(a.0 >= 20 && b.0 >= 20, "they alternate: {a:?} {b:?}");
        // a healthy alternation waits about one quantum plus the other's work in flight
        // (8 + 5 ms): bound the median in quanta so it is robust to a descheduled thread, and
        // bound the longest single wait at half the 1000 ms budget because under host load one
        // wait can include scheduler delay (250 ms seen in train gate 142-1)
        assert!(a.3 <= 4 * Q && b.3 <= 4 * Q, "median wait: {a:?} {b:?}");
        assert!(
            a.1 < 500_000_000 && b.1 < 500_000_000,
            "longest wait: {a:?} {b:?}"
        );
        assert_eq!(w.owner.load(Ordering::Relaxed), 0);
        assert_eq!(w.queued(), 0);
    }

    /// Unlinks a test object when dropped (also when the test fails).
    struct Unlink(std::ffi::CString);

    impl Unlink {
        fn new(kind: &str) -> Unlink {
            let n = std::ffi::CString::new(format!("/mvgso.{kind}.{}", std::process::id()))
                .expect("no NUL");
            // SAFETY: NUL-terminated name.
            unsafe { libc::shm_unlink(n.as_ptr()) };
            Unlink(n)
        }
    }

    impl Drop for Unlink {
        fn drop(&mut self) {
            // SAFETY: NUL-terminated name.
            unsafe { libc::shm_unlink(self.0.as_ptr()) };
        }
    }

    /// Creates object `name` with `mode` and `size` bytes (0: never sized); the actual mode.
    fn make(name: &std::ffi::CStr, mode: u32, size: usize) -> libc::mode_t {
        // SAFETY: NUL-terminated name; the fd is closed here.
        unsafe {
            libc::shm_unlink(name.as_ptr());
            let fd = libc::shm_open(
                name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                mode as libc::c_uint,
            );
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            if size > 0 {
                assert_eq!(libc::ftruncate(fd, size as libc::off_t), 0);
            }
            let mut st: libc::stat = core::mem::zeroed();
            assert_eq!(libc::fstat(fd, &mut st), 0);
            libc::close(fd);
            st.st_mode & 0o7777
        }
    }

    #[test]
    fn a_page_of_the_wrong_size_or_mode_is_refused() {
        let n = Unlink::new("bad");
        // macOS rounds sizes up to 16 KB: a wrong size is a larger one
        make(&n.0, 0o600, 2 * PAGE);
        let e = map(&n.0).err().unwrap_or_default();
        assert!(e.contains("size"), "{e}");
        if make(&n.0, 0o644, PAGE) == 0o644 {
            let e = map(&n.0).err().unwrap_or_default();
            assert!(e.contains("mode"), "{e}");
            // SAFETY: NUL-terminated name; the fd is closed here.
            let still = unsafe {
                let fd = libc::shm_open(n.0.as_ptr(), libc::O_RDONLY, 0 as libc::c_uint);
                if fd >= 0 {
                    libc::close(fd);
                }
                fd >= 0
            };
            assert!(still, "a page this call did not create is never unlinked");
        }
        make(&n.0, 0o600, PAGE);
        let w = map(&n.0).expect("a page of the right size and mode");
        assert_eq!(w.owner.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_page_its_creator_left_empty_is_sized_by_the_next_opener() {
        let n = Unlink::new("empty");
        make(&n.0, 0o600, 0);
        let w = map(&n.0).expect("sized and mapped");
        w.head.store(3, Ordering::Relaxed);
        let again = map(&n.0).expect("reopened");
        assert_eq!(again.head.load(Ordering::Relaxed), 3, "one object");
    }

    #[test]
    fn a_page_is_created_with_the_right_size_and_mode() {
        let n = Unlink::new("new");
        let w = map(&n.0).expect("created");
        w.owner.store(1, Ordering::Relaxed);
        let again = map(&n.0).expect("reopened");
        assert_eq!(again.owner.load(Ordering::Relaxed), 1, "one object");
    }

    /// The two-process test's holder (a no-op unless that test spawned it): claims the token on
    /// page `MVGSO_TEST_PAGE` for serial 1, says so on stdout, then releases it after
    /// `MVGSO_TEST_HOLD_MS` (the parent may kill it first).
    #[test]
    fn two_process_holder() {
        let (Ok(page), Ok(hold)) = (
            std::env::var("MVGSO_TEST_PAGE"),
            std::env::var("MVGSO_TEST_HOLD_MS"),
        ) else {
            return;
        };
        let name = std::ffi::CString::new(page).expect("no NUL");
        let w = map(&name).expect("the holder maps the page");
        let lease = Lease::new(std::process::id(), 1).expect("pid fits");
        let mut c = Client::new(Arc::new(lease), WAIT_DEFAULT_MS);
        assert!(matches!(
            c.claim(w, 1, &RealHost, &mut none()),
            Claim::Claimed { .. }
        ));
        use std::io::Write;
        println!("MVGSO-CLAIMED");
        std::io::stdout().flush().expect("stdout");
        let hold: u64 = hold.parse().expect("hold ms");
        std::thread::sleep(std::time::Duration::from_millis(hold));
        assert!(c.lease().release(w, 1));
    }

    /// Spawns this test binary as the holder of page `name` and returns once it claimed.
    fn spawn_holder(name: &std::ffi::CStr, hold_ms: u64) -> std::process::Child {
        use std::io::BufRead;
        let mut child = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                "tests::two_process_holder",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MVGSO_TEST_PAGE", name.to_str().expect("utf-8"))
            .env("MVGSO_TEST_HOLD_MS", hold_ms.to_string())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the holder");
        let out = child.stdout.take().expect("piped");
        let mut lines = std::io::BufReader::new(out).lines();
        let claimed = lines
            .by_ref()
            .map_while(Result::ok)
            .any(|l| l.contains("MVGSO-CLAIMED"));
        assert!(claimed, "the holder never claimed");
        // keep draining its stdout so it never blocks on a full pipe
        std::thread::spawn(move || lines.for_each(drop));
        child
    }

    #[test]
    fn two_processes_serialise_through_a_real_page() {
        let n = Unlink::new("test");
        let w = map(&n.0).expect("the parent maps the page");
        let lease = Lease::new(std::process::id(), 2).expect("pid fits");
        let mut me = Client::new(Arc::new(lease), 1000);
        let h = RealHost;
        // 1: the holder releases after 300 ms; this claim queues and waits for it
        let mut child = spawn_holder(&n.0, 300);
        match me.claim(w, 1, &h, &mut none()) {
            Claim::Claimed {
                took_over: false,
                waited_ns,
            } => assert!(waited_ns > 50_000_000, "{waited_ns}"),
            c => panic!("{c:?}"),
        }
        assert!(child.wait().expect("the holder exits").success());
        assert!(me.lease().release(w, 1));
        // 2: a holder that never releases is killed: taken over at once (its pid is gone),
        // long before its lease ends
        let mut child = spawn_holder(&n.0, 30_000);
        child.kill().expect("kill the holder");
        child
            .wait()
            .expect("reap it (a zombie still answers kill(pid, 0))");
        let t0 = std::time::Instant::now();
        let got = me.claim(w, 2, &h, &mut none());
        assert!(
            matches!(
                got,
                Claim::Claimed {
                    took_over: true,
                    ..
                }
            ),
            "{got:?}"
        );
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(100),
            "{:?}",
            t0.elapsed()
        );
        assert!(me.lease().release(w, 2));
        assert_eq!(w.owner.load(Ordering::Relaxed), 0);
        assert_eq!(w.queued(), 0);
    }
}
