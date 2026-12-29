//! The executor's side of the host-wide GS/stream-output lease (`VMMATE_GPU_SO_SERIAL=1`, default
//! off; docs/designs/gpu-so-serial.md; the token itself is crates/vmmate-gpuso).
//!
//! A batch that encodes a geometry-shader mesh draw, a stream-output draw or a D3D12 mesh draw
//! is marked (`Executor::so_marked`, one bool store per such draw); before its buffers are
//! committed (`Executor::commit`, or `cut` handing a job to a worker) the executor claims the
//! token for the batch's serial, and it releases it once that serial completed (`retire`,
//! `sync`, or the fence thread). With the switch off nothing is opened or counted: a marked
//! commit reads the switch's `OnceLock` and stops.

use crate::Stats;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vmmate_gpuso::{Claim, Client, Lease, RealHost, Words};

/// The switch: `VMMATE_GPU_SO_SERIAL=1`, read once.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        vmmate_gpuso::switch(vmmate_brand::var("VMMATE_GPU_SO_SERIAL").ok().as_deref())
    })
}

/// This process's mapped page (`vmmate_gpuso::page`: the host's, or the tests' private one from
/// `VMMATE_GPU_SO_SERIAL_PAGE`): opened on the first marked commit with the switch on; None
/// (logged once) if it cannot be, and then nothing is serialised.
fn words() -> Option<&'static Words> {
    static PAGE: std::sync::OnceLock<Option<&'static Words>> = std::sync::OnceLock::new();
    *PAGE.get_or_init(|| {
        let name = vmmate_gpuso::page(
            vmmate_brand::var("VMMATE_GPU_SO_SERIAL_PAGE")
                .ok()
                .as_deref(),
        );
        match vmmate_gpuso::map(&name) {
            Ok(w) => Some(w),
            Err(e) => {
                vmmate_gpucmd::diag::line(
                    "vmmate-gpu: ",
                    format_args!(
                        "VMMATE_GPU_SO_SERIAL=1 but {}: {e}; GS/stream-output buffers are not serialised",
                        name.to_string_lossy()
                    ),
                );
                None
            }
        }
    })
}

/// A new executor's id in the token: a per-process count that never wraps, so no two
/// executors of a process ever share an identity (None past 2^24 executors: that executor
/// runs without the guard).
fn next_id() -> Option<u32> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    u32::try_from(id)
        .ok()
        .filter(|&id| id <= vmmate_gpuso::ID_MAX)
}

static TIMEOUT_LOGGED: AtomicBool = AtomicBool::new(false);
static BYPASS_LOGGED: AtomicBool = AtomicBool::new(false);
static IDENTITY_LOGGED: AtomicBool = AtomicBool::new(false);

fn log_once(flag: &AtomicBool, what: std::fmt::Arguments<'_>) {
    if !flag.swap(true, Ordering::Relaxed) {
        vmmate_gpucmd::diag::line("vmmate-gpu: ", what);
    }
}

/// The release side, handed to the fence thread.
#[derive(Clone)]
pub(crate) struct Releaser {
    lease: Arc<Lease>,
    words: &'static Words,
}

impl Releaser {
    /// Frees the token if this executor's newest marked serial is at most `completed`
    /// (lock-free, any thread; one local load when there is nothing to free).
    pub(crate) fn release(&self, completed: u64) {
        self.lease.release(self.words, completed);
    }
}

/// One executor's claim side.
pub(crate) struct SoSerial {
    client: Client,
    releaser: Releaser,
}

impl SoSerial {
    /// None if the page cannot be opened, or the process's pid or the executor's id does not
    /// fit the token (logged once).
    pub(crate) fn open() -> Option<SoSerial> {
        let words = words()?;
        let pid = std::process::id();
        let Some(lease) = next_id().and_then(|id| Lease::new(pid, id)) else {
            log_once(
                &IDENTITY_LOGGED,
                format_args!(
                    "VMMATE_GPU_SO_SERIAL=1 but pid {pid} or the executor count does not fit the token (24 bits each); this executor is not serialised"
                ),
            );
            return None;
        };
        let lease = Arc::new(lease);
        let budget = vmmate_gpuso::budget(
            vmmate_brand::var("VMMATE_GPU_SO_SERIAL_WAIT_MS")
                .ok()
                .as_deref(),
        );
        Some(SoSerial {
            client: Client::new(lease.clone(), budget),
            releaser: Releaser { lease, words },
        })
    }

    pub(crate) fn releaser(&self) -> &Releaser {
        &self.releaser
    }

    /// Whether a marked serial past `completed` may still hold the token.
    pub(crate) fn pending(&self, completed: u64) -> bool {
        self.releaser.lease.serial() > completed
    }

    /// Claims the token for the batch that signals `serial` (bounded; see vmmate-gpuso).
    /// `completed` retires the executor and returns its completed serial (every buffer of it
    /// and before finished): the claim frees the executor's own finished token with it while it
    /// waits.
    pub(crate) fn claim(&mut self, serial: u64, completed: &mut dyn FnMut() -> u64) -> Claim {
        self.client
            .claim(self.releaser.words, serial, &RealHost, completed)
    }

    /// Counts a claim's outcome.
    pub(crate) fn count(c: Claim, stats: &mut Stats) {
        stats.so_serial_commits += 1;
        let waited = match c {
            Claim::Reentered => 0,
            Claim::Claimed {
                waited_ns,
                took_over,
            } => {
                stats.so_serial_waits += u64::from(waited_ns > 0);
                stats.so_serial_takeovers += u64::from(took_over);
                waited_ns
            }
            Claim::TimedOut { waited_ns, .. } => {
                stats.so_serial_timeout += 1;
                log_once(
                    &TIMEOUT_LOGGED,
                    format_args!(
                        "the GS/stream-output token stayed busy for {} ms; committed unserialised (so_serial_timeout, logged once)",
                        waited_ns / 1_000_000
                    ),
                );
                waited_ns
            }
            Claim::Bypassed => {
                stats.so_serial_bypass += 1;
                log_once(
                    &BYPASS_LOGGED,
                    format_args!(
                        "GS/stream-output token: {} timeouts or {} ms of long waits in {} s; not asking for {} s (so_serial_bypass, logged once)",
                        vmmate_gpuso::TIMEOUTS_TO_BYPASS,
                        vmmate_gpuso::WAIT_CAP_NS / 1_000_000,
                        vmmate_gpuso::TIMEOUT_WINDOW_NS / 1_000_000_000,
                        vmmate_gpuso::BYPASS_NS / 1_000_000_000
                    ),
                );
                0
            }
        };
        stats.so_serial_wait_us += waited / 1000;
    }
}
