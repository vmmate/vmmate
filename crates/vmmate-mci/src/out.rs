//! The waveOut player: one thread per play decodes the plan's tracks and keeps four buffers
//! of about 1/8 s queued on a waveOut device opened in the track's own format (Wine's winmm
//! and the engine's CoreAudio driver do any conversion). Written from the waveOut
//! documentation (waveOutOpen with CALLBACK_EVENT, WAVEHDR, waveOutGetPosition).
//!
//! The command thread and the play thread share only [`Shared`]: atomics, and the current
//! waveOut handle behind a mutex that both take for every call on it (open, close, pause,
//! restart, volume), so a pause can never reach a handle being closed. The pending
//! notification is an atomic swap: whoever takes it (the thread at the play's end, a command
//! that aborts or supersedes it) posts it, exactly once.

use crate::device::{Hwnd, Player, State, mci};
use crate::disc::{Disc, Media, Segment};
use crate::msf::{FPS, frames_to_samples};
use crate::source::Pcm;
use crate::wav::Fmt;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

type Handle = *mut c_void;

/// Byte-packed as mmsystem.h declares it (18 bytes).
#[repr(C, packed)]
struct WaveFormatEx {
    tag: u16,
    channels: u16,
    rate: u32,
    bytes_per_sec: u32,
    block: u16,
    bits: u16,
    extra: u16,
}

#[repr(C)]
struct WaveHdr {
    data: *mut u8,
    len: u32,
    recorded: u32,
    user: usize,
    flags: u32,
    loops: u32,
    next: *mut WaveHdr,
    reserved: usize,
}

#[repr(C)]
struct MmTime {
    kind: u32,
    u: [u32; 2],
}

const WAVE_MAPPER: u32 = u32::MAX;
const CALLBACK_EVENT: u32 = 0x0005_0000;
const WHDR_DONE: u32 = 1;
const TIME_BYTES: u32 = 4;
const NOTIFY_FAILURE: u16 = 8;

#[link(name = "winmm")]
unsafe extern "system" {
    fn waveOutOpen(
        h: *mut Handle,
        dev: u32,
        fmt: *const WaveFormatEx,
        cb: usize,
        inst: usize,
        flags: u32,
    ) -> u32;
    fn waveOutPrepareHeader(h: Handle, hdr: *mut WaveHdr, size: u32) -> u32;
    fn waveOutUnprepareHeader(h: Handle, hdr: *mut WaveHdr, size: u32) -> u32;
    fn waveOutWrite(h: Handle, hdr: *mut WaveHdr, size: u32) -> u32;
    fn waveOutReset(h: Handle) -> u32;
    fn waveOutPause(h: Handle) -> u32;
    fn waveOutRestart(h: Handle) -> u32;
    fn waveOutClose(h: Handle) -> u32;
    fn waveOutGetPosition(h: Handle, t: *mut MmTime, size: u32) -> u32;
    fn waveOutSetVolume(h: Handle, v: u32) -> u32;
    fn mciDriverNotify(cb: Handle, dev: u32, status: u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(sa: *mut c_void, manual: i32, initial: i32, name: *const u16) -> Handle;
    fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
    fn SetEvent(h: Handle) -> i32;
    fn CloseHandle(h: Handle) -> i32;
}

/// Posts MM_MCINOTIFY to `cb` for device `dev`.
pub fn notify(cb: Hwnd, dev: u32, status: u16) {
    // SAFETY: mciDriverNotify posts a message; any window handle value is safe to pass
    unsafe { mciDriverNotify(cb as Handle, dev, u32::from(status)) };
}

const PLAYING: u8 = 0;
const PAUSED: u8 = 1;
const DONE: u8 = 2;

struct Shared {
    pos: AtomicU32,
    state: AtomicU8,
    notify: AtomicUsize,
    stop: AtomicBool,
    /// The waveOut handle in use (null: none), and whether the play is paused.
    hwo: Mutex<(usize, bool)>,
    volume: AtomicU32,
    /// Wakes the thread (buffer done, stop); auto-reset.
    event: usize,
}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: the event this play created; the thread holding it has ended (it holds an Arc)
        unsafe { CloseHandle(self.event as Handle) };
    }
}

struct Play {
    s: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

pub struct WaveOut {
    disc: Arc<Disc>,
    dev: u32,
    cur: Option<Play>,
    volume: u32,
}

impl WaveOut {
    pub fn new(disc: Arc<Disc>, dev: u32) -> Self {
        WaveOut {
            disc,
            dev,
            cur: None,
            volume: u32::MAX,
        }
    }

    fn join(&mut self) {
        if let Some(p) = &mut self.cur
            && let Some(t) = p.thread.take()
        {
            let _ = t.join();
        }
    }
}

impl Drop for WaveOut {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl Player for WaveOut {
    fn start(&mut self, plan: Vec<Segment>, end: u32, notify_cb: Option<Hwnd>) -> Result<(), u32> {
        let _ = self.stop();
        // SAFETY: an unnamed auto-reset event
        let event = unsafe { CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(mci::ERR_OUT_OF_MEMORY);
        }
        let s = Arc::new(Shared {
            pos: AtomicU32::new(plan[0].at),
            state: AtomicU8::new(PLAYING),
            notify: AtomicUsize::new(notify_cb.unwrap_or(0)),
            stop: AtomicBool::new(false),
            hwo: Mutex::new((0, false)),
            volume: AtomicU32::new(self.volume),
            event: event as usize,
        });
        let jobs: Vec<(Segment, Media)> = plan
            .into_iter()
            .filter_map(|g| {
                self.disc
                    .tracks
                    .get(g.track)
                    .map(|t| (g.clone(), t.media.clone()))
            })
            .collect();
        let (t, dev) = (s.clone(), self.dev);
        let thread = std::thread::Builder::new()
            .name("vmmate cdaudio".into())
            .stack_size(512 * 1024)
            .spawn(move || run(&t, jobs, end, dev))
            .map_err(|_| mci::ERR_OUT_OF_MEMORY)?;
        self.cur = Some(Play {
            s,
            thread: Some(thread),
        });
        Ok(())
    }

    fn stop(&mut self) -> (Option<u32>, Option<Hwnd>) {
        let Some(p) = &self.cur else {
            return (None, None);
        };
        p.s.stop.store(true, SeqCst);
        // SAFETY: the play's own event, alive while `p.s` is
        unsafe { SetEvent(p.s.event as Handle) };
        self.join();
        let p = self.cur.take().expect("current play");
        let n = p.s.notify.swap(0, SeqCst);
        (Some(p.s.pos.load(SeqCst)), (n != 0).then_some(n))
    }

    fn pause(&mut self) -> Option<Hwnd> {
        let p = self.cur.as_ref()?;
        {
            let mut g = p.s.hwo.lock().unwrap_or_else(|e| e.into_inner());
            // a compare-exchange: the thread may store DONE at any moment (without this lock), and
            // a play that has ended must never read as paused
            if p.s
                .state
                .compare_exchange(PLAYING, PAUSED, SeqCst, SeqCst)
                .is_err()
            {
                return None;
            }
            g.1 = true;
            if g.0 != 0 {
                // SAFETY: the open handle, which the thread only closes under this lock
                unsafe { waveOutPause(g.0 as Handle) };
            }
        }
        let n = p.s.notify.swap(0, SeqCst);
        (n != 0).then_some(n)
    }

    fn resume(&mut self) -> bool {
        let Some(p) = &self.cur else { return false };
        let mut g = p.s.hwo.lock().unwrap_or_else(|e| e.into_inner());
        if p.s
            .state
            .compare_exchange(PAUSED, PLAYING, SeqCst, SeqCst)
            .is_err()
        {
            return false;
        }
        g.1 = false;
        if g.0 != 0 {
            // SAFETY: as in pause
            unsafe { waveOutRestart(g.0 as Handle) };
        }
        true
    }

    fn state(&self) -> State {
        let Some(p) = &self.cur else {
            return State::Idle;
        };
        let pos = p.s.pos.load(SeqCst);
        match p.s.state.load(SeqCst) {
            PLAYING => State::Playing(pos),
            PAUSED => State::Paused(pos),
            _ => State::Done(pos),
        }
    }

    fn set_notify(&mut self, n: Option<Hwnd>) -> Option<Hwnd> {
        let p = self.cur.as_ref()?;
        if p.s.state.load(SeqCst) == DONE {
            // the play has ended (and posted): a new notification has nothing to wait for
            return None;
        }
        let old = p.s.notify.swap(n.unwrap_or(0), SeqCst);
        // the thread may have ended between the check and the swap: post what it will not
        if p.s.state.load(SeqCst) == DONE {
            let late = p.s.notify.swap(0, SeqCst);
            if late != 0 {
                notify(late, self.dev, mci::NOTIFY_SUCCESSFUL);
            }
        }
        (old != 0).then_some(old)
    }

    fn wait(&mut self) {
        self.join();
    }

    fn mute(&mut self, left: bool, right: bool) {
        self.volume = (if left { 0 } else { 0xffff }) | (if right { 0 } else { 0xffff_0000 });
        if let Some(p) = &self.cur {
            p.s.volume.store(self.volume, SeqCst);
            let g = p.s.hwo.lock().unwrap_or_else(|e| e.into_inner());
            if g.0 != 0 {
                // SAFETY: as in pause
                unsafe { waveOutSetVolume(g.0 as Handle, self.volume) };
            }
        }
    }
}

const BUFFERS: usize = 4;

/// The play thread.
fn run(s: &Shared, jobs: Vec<(Segment, Media)>, end: u32, dev: u32) {
    let mut failed = false;
    for (seg, media) in jobs {
        if s.stop.load(SeqCst) {
            break;
        }
        s.pos.store(seg.at, SeqCst);
        let Media::Audio { file, kind, .. } = media else {
            continue;
        };
        // an unreadable track is skipped, as a scratched one would be
        let Ok(mut pcm) = Pcm::open(&file, &kind, seg.file_frame) else {
            continue;
        };
        match play_segment(s, &mut pcm, &seg) {
            Ok(()) => {}
            Err(()) => {
                failed = true;
                break;
            }
        }
    }
    if s.stop.load(SeqCst) {
        return;
    }
    s.pos.store(end, SeqCst);
    s.state.store(DONE, SeqCst);
    let n = s.notify.swap(0, SeqCst);
    if n != 0 {
        notify(
            n,
            dev,
            if failed {
                NOTIFY_FAILURE
            } else {
                mci::NOTIFY_SUCCESSFUL
            },
        );
    }
}

/// Plays one segment to its end (Ok) or until stopped (Ok); Err when no waveOut device opens.
fn play_segment(s: &Shared, pcm: &mut Pcm, seg: &Segment) -> Result<(), ()> {
    let fmt: Fmt = pcm.fmt();
    let block = fmt.block() as u64;
    let mut left = frames_to_samples(u64::from(seg.frames), fmt.rate) * block;
    // what the file holds of it; the rest (a gap not in the file, a file that ends early) is silence
    let mut from_file = (frames_to_samples(u64::from(seg.audible), fmt.rate) * block).min(left);
    let silence = if fmt.bits == 8 { 0x80u8 } else { 0 };
    let wfx = WaveFormatEx {
        tag: 1,
        channels: fmt.channels,
        rate: fmt.rate,
        bytes_per_sec: fmt.rate * fmt.block(),
        block: fmt.block() as u16,
        bits: fmt.bits,
        extra: 0,
    };
    let size = ((fmt.rate / 8).max(256) * fmt.block()) as usize;
    let mut bufs: Vec<Vec<u8>> = (0..BUFFERS).map(|_| vec![0u8; size]).collect();
    let mut hdrs: Vec<WaveHdr> = bufs
        .iter_mut()
        .map(|b| WaveHdr {
            data: b.as_mut_ptr(),
            len: 0,
            recorded: 0,
            user: 0,
            flags: 0,
            loops: 0,
            next: std::ptr::null_mut(),
            reserved: 0,
        })
        .collect();
    let mut queued = [false; BUFFERS];
    let hsize = std::mem::size_of::<WaveHdr>() as u32;
    let h: Handle = {
        let mut g = s.hwo.lock().unwrap_or_else(|e| e.into_inner());
        let mut h: Handle = std::ptr::null_mut();
        // SAFETY: valid out pointer and format; the event outlives the device (closed below)
        let r = unsafe { waveOutOpen(&mut h, WAVE_MAPPER, &wfx, s.event, 0, CALLBACK_EVENT) };
        if r != 0 || h.is_null() {
            return Err(());
        }
        // SAFETY: the handle just opened
        unsafe {
            if g.1 {
                waveOutPause(h);
            }
            waveOutSetVolume(h, s.volume.load(SeqCst));
        }
        g.0 = h as usize;
        h
    };
    loop {
        if s.stop.load(SeqCst) {
            break;
        }
        // refill every buffer the device is done with
        for i in 0..BUFFERS {
            // SAFETY: winmm sets WHDR_DONE from its own thread
            let flags = unsafe { std::ptr::read_volatile(&hdrs[i].flags) };
            if queued[i] && flags & WHDR_DONE == 0 {
                continue;
            }
            if queued[i] {
                // SAFETY: a done header of this device
                unsafe { waveOutUnprepareHeader(h, &mut hdrs[i], hsize) };
                queued[i] = false;
            }
            if left == 0 {
                continue;
            }
            let want = (size as u64).min(left) as usize;
            let mut n = if from_file > 0 {
                let k = pcm
                    .read(&mut bufs[i][..want.min(from_file as usize)])
                    .unwrap_or(0);
                if k == 0 {
                    from_file = 0;
                }
                from_file -= (k as u64).min(from_file);
                k
            } else {
                0
            };
            if n == 0 {
                bufs[i][..want].fill(silence);
                n = want;
            }
            left -= n as u64;
            hdrs[i].len = n as u32;
            hdrs[i].flags = 0;
            // SAFETY: the header points into bufs[i], which lives until the device is closed
            unsafe {
                if waveOutPrepareHeader(h, &mut hdrs[i], hsize) == 0 {
                    if waveOutWrite(h, &mut hdrs[i], hsize) == 0 {
                        queued[i] = true;
                    } else {
                        waveOutUnprepareHeader(h, &mut hdrs[i], hsize);
                    }
                }
            }
        }
        let mut t = MmTime {
            kind: TIME_BYTES,
            u: [0; 2],
        };
        // SAFETY: valid MMTIME
        if unsafe { waveOutGetPosition(h, &mut t, std::mem::size_of::<MmTime>() as u32) } == 0
            && t.kind == TIME_BYTES
        {
            let played = u64::from(t.u[0]) / block;
            let frames = (played * u64::from(FPS) / u64::from(fmt.rate)).min(u64::from(seg.frames));
            s.pos.store(seg.at + frames as u32, SeqCst);
        }
        if left == 0 && !queued.iter().any(|&q| q) {
            break;
        }
        // SAFETY: the play's event
        unsafe { WaitForSingleObject(s.event as Handle, 50) };
    }
    let mut g = s.hwo.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: after a reset every header is done and may be unprepared; then the device closes
    unsafe {
        waveOutReset(h);
        for i in 0..BUFFERS {
            if queued[i] {
                waveOutUnprepareHeader(h, &mut hdrs[i], hsize);
            }
        }
        waveOutClose(h);
    }
    g.0 = 0;
    drop(g);
    drop(bufs);
    Ok(())
}
