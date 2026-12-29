//! VMMATE_GPU_TIMESTAMPS in the executor (docs/designs/gpu-timestamps.md): `Ext::Timestamp`.
//!
//! GPU kind: the timestamp is recorded in the executor's command buffer through vmmate-metal's counters
//! (PT1's stage-boundary slots), which writes it before the buffer's next signal; [pick] chooses its
//! sample ([crate::tsquery::attribute]). CLOCK kind: a (GPU clock, host clock, rate) answer into the upload
//! heap at once. Sampling starts with the first such command (the front asks for the clock when it makes
//! its device); without it encoders stay unsampled (PT1's one relaxed load per encoder). Off (the switch
//! unset in this process): GPU timestamps write nothing and CLOCK answers rate 0, so the front keeps CPU
//! times.

use crate::tsquery::{self, At, Enc, Rate, Source};
use crate::{ExecError, Executor, Object};
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::timestamp::{self, Clock};
use vmmate_metal::counters::{self, Cursor, EncView, Pending, Pick};

/// Whether this process measures GPU timestamps (`VMMATE_GPU_TIMESTAMPS`, on unless `=0` since
/// the platform-defaults block; FUNDAMENTALS-FIXES G31). Off, every clock answer says 0 and the
/// front keeps CPU times.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_switches::GPU_TIMESTAMPS.on())
}

/// The process's GPU clock rate in ticks per second once measured (0: not yet).
static RATE_HZ: AtomicU64 = AtomicU64::new(0);
/// The GPU clock's rate the front reports through GetTimestampFrequency once fixed (0: not yet, or
/// GPU timestamps off in this process): native D3D12 lists' counter heaps must tick at it.
pub(crate) fn rate_hz() -> u64 {
    if on() {
        RATE_HZ.load(Ordering::Acquire)
    } else {
        0
    }
}

/// Sampling was enabled (true) or found impossible (false), once per process; concurrent first
/// callers wait for the one deciding.
static SAMPLING: OnceLock<bool> = OnceLock::new();

fn pick(view: &[EncView], at: Cursor) -> Pick {
    let encs: Vec<Enc> = view
        .iter()
        .map(|&(kind, first, worked)| Enc {
            kind: match kind {
                counters::Kind::Render => tsquery::Kind::Render,
                counters::Kind::Compute => tsquery::Kind::Compute,
                counters::Kind::Blit => tsquery::Kind::Blit,
            },
            first,
            worked,
        })
        .collect();
    let at = At {
        entries: at.entries,
        open: at.open,
        open_worked: at.open_worked,
    };
    match tsquery::attribute(&encs, at) {
        Source::Slot(s) => Pick::Slot(s),
        Source::Marker => Pick::Marker,
    }
}

/// Turns sampling on for `dev` (once): PT1's sink when VMMATE_GPU_PASS_TIMES already enabled it, else
/// one that only gives sample buffers back after their command buffers completed.
fn start(dev: &vmmate_metal::Device) -> bool {
    *SAMPLING.get_or_init(|| start_once(dev))
}

fn start_once(dev: &vmmate_metal::Device) -> bool {
    counters::set_picker(pick);
    let ok = counters::on() || counters::enable(dev, recycler()).is_ok_and(|()| counters::on());
    if ok {
        measure_rate();
    } else {
        eprintln!("tsquery: this GPU cannot sample timestamps: D3D timestamps stay CPU times");
    }
    ok
}

/// A sink that holds committed command buffers' samples until they completed (dropping a completed one
/// recycles its buffers), polled every 25 ms on a utility thread; one that never completes is dropped
/// after GPU_WAIT (its buffers leaked, never reused).
fn recycler() -> Box<dyn Fn(Pending) + Send + Sync> {
    let (tx, rx) = std::sync::mpsc::channel::<Pending>();
    let spawned = std::thread::Builder::new()
        .name("vmmate-tsquery".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            #[cfg(target_os = "macos")]
            // SAFETY: plain call on the current thread.
            unsafe {
                libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
            }
            let mut held: Vec<(Pending, Instant)> = Vec::new();
            loop {
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(p) => held.push((p, Instant::now())),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
                while let Ok(p) = rx.try_recv() {
                    held.push((p, Instant::now()));
                }
                held.retain(|(p, t)| !p.is_done() && t.elapsed() < crate::fences::GPU_WAIT);
            }
        });
    let tx = spawned.is_ok().then_some(Mutex::new(tx));
    Box::new(move |p| {
        // without the thread, dropping a pending buffer keeps it out of the pool (leaked) until done
        if let Some(tx) = &tx
            && let Ok(tx) = tx.lock()
        {
            let _ = tx.send(p);
        }
    })
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_continuous_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> i32;
}

/// ns of mach_continuous_time (the clock Wine's QueryPerformanceCounter counts on macOS); 0 elsewhere.
fn host_ns() -> u64 {
    #[cfg(target_os = "macos")]
    {
        static TB: OnceLock<(u32, u32)> = OnceLock::new();
        let (numer, denom) = *TB.get_or_init(|| {
            let mut tb = Timebase { numer: 0, denom: 0 };
            // SAFETY: writes the struct.
            unsafe { mach_timebase_info(&mut tb) };
            (tb.numer, tb.denom.max(1))
        });
        // SAFETY: no arguments.
        let t = unsafe { mach_continuous_time() };
        (u128::from(t) * u128::from(numer) / u128::from(denom)) as u64
    }
    #[cfg(not(target_os = "macos"))]
    {
        0
    }
}

/// A (host ns, GPU clock) pair: mach_continuous_time read before and after the GPU clock, midpoint.
fn pair() -> Option<(u64, u64)> {
    let h0 = host_ns();
    let g = counters::clock_pair()?.1;
    let h1 = host_ns();
    Some((h0 / 2 + h1 / 2, g))
}

/// Measures the GPU clock's rate on a utility thread ([tsquery::Rate]: pairs [tsquery::RATE_SPAN_NS]
/// apart, a few tries if a clock went back) and publishes it in [RATE_HZ].
fn measure_rate() {
    let _ = std::thread::Builder::new()
        .name("vmmate-tsrate".into())
        .stack_size(64 * 1024)
        .spawn(|| {
            let mut r = Rate::new();
            for _ in 0..8 {
                let Some((h, g)) = pair() else { return };
                if let Some(hz) = r.feed(h, g) {
                    RATE_HZ.store(hz, Ordering::Release);
                    return;
                }
                let wait = r.wait_ns(h).unwrap_or(tsquery::RATE_SPAN_NS);
                std::thread::sleep(Duration::from_nanos(
                    wait.clamp(1_000_000, tsquery::RATE_SPAN_NS),
                ));
            }
            eprintln!(
                "tsquery: the GPU clock's rate could not be measured: D3D timestamps stay CPU times"
            );
        });
}

/// A clock answer: a pair and the rate ([timestamp::PENDING] while it is measured, 0 when sampling is off).
fn clock(sampling: bool) -> Clock {
    let p = sampling.then(pair).flatten();
    let Some((host_ns, gpu)) = p else {
        return Clock::default();
    };
    let hz = RATE_HZ.load(Ordering::Acquire);
    Clock {
        gpu,
        host_ns,
        frequency: if hz == 0 { timestamp::PENDING } else { hz },
    }
}

impl Executor {
    /// `Ext::Timestamp` (see the module docs).
    pub(crate) fn timestamp(
        &mut self,
        op: u16,
        (kind, target, offset): (u32, u32, u64),
        heap: &mut crate::Heap<'_>,
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let sampling = on() && start(&self.device);
        if kind == timestamp::CLOCK {
            let words = timestamp::clock_words(clock(sampling), target);
            let Some(mut bytes) = heap.bytes_mut() else {
                // nowhere to answer: the producer's wait times out and it keeps CPU times
                return Ok(());
            };
            let start = usize::try_from(offset).map_err(|_| bad("clock offset"))?;
            let out = start
                .checked_add(timestamp::CLOCK_BYTES as usize)
                .and_then(|end| bytes.get_mut(start..end))
                .ok_or(bad("clock answer outside the upload heap"))?;
            if !(out.as_ptr() as usize).is_multiple_of(8) {
                return Err(bad("clock answer not 8-aligned"));
            }
            for (i, w) in words[..3].iter().enumerate() {
                out[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
            }
            // the tag last, with Release: a reader that loads it with Acquire sees the words
            // SAFETY: 8 bytes inside the heap slice (checked above), 8-aligned (checked); the front
            // reads them only through atomics.
            unsafe { AtomicU64::from_ptr(out[24..32].as_mut_ptr().cast()) }
                .store(words[3], Ordering::Release);
            return Ok(());
        }
        let b = match self.objects.get(&target) {
            Some(Object::Buffer(b)) => b.clone(),
            _ => return Err(bad("timestamp target is not a buffer")),
        };
        let at = usize::try_from(offset).map_err(|_| bad("timestamp offset"))?;
        if at.checked_add(8).is_none_or(|end| end as u64 > b.len) {
            return Err(bad("timestamp outside its buffer"));
        }
        if !sampling {
            return Ok(());
        }
        let serial = self.encoding_serial();
        let cb = self.command_buffer_tracked();
        // SAFETY: at + 8 <= the buffer's length (checked above; b.len is its MTLBuffer's size) and at is
        // a multiple of 8 (decoder).
        if unsafe { counters::stamp(cb, &b.buffer, at, kind == timestamp::GPU_REPEAT) } {
            b.gpu_writes(serial);
        } else {
            static ONCE: AtomicBool = AtomicBool::new(false);
            if !ONCE.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "tsquery: a GPU timestamp could not be sampled: its query keeps its old value"
                );
            }
        }
        Ok(())
    }
}
