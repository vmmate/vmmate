// SPDX-License-Identifier: LGPL-2.1-or-later (licenses/COPYING.LGPLv2.1)
// Derived from Wine's dlls/winecoreaudio.drv/coreaudio.c (LGPL-2.1-or-later; copyright the Wine
// authors named in that file's header): the ring bookkeeping (wri_offs/lcl_offs/held,
// written) and the GetBuffer/ReleaseBuffer protocol with its wrap-around buffer (getbuf_last's
// sign selecting ring or tmp buffer, the silence fill, the copy back into the ring on release)
// follow that driver so mmdevapi sees the same results. The rest of this file is vmmate's.
//
//! One render stream of the shared-mode engine: its ring buffer in the application's memory, the
//! IAudioClient/IAudioRenderClient bookkeeping (padding, positions, the GetBuffer/ReleaseBuffer
//! protocol, Wine's driver semantics), and the mixer's side: pull frames, decode, map channels
//! with the stream's volumes, convert the rate, add into the device buffer.
//!
//! The ring is single-producer single-consumer, split in two:
//! - [`Core`]: what both sides see. `held` is the hand-over: the application publishes frames with
//!   a Release add, the mixer takes them with an Acquire load and gives the space back with a
//!   Release subtract. Application threads serialise among themselves on `app`, which the mixer
//!   never takes.
//! - [`State`]: what only the mixer touches, behind the caller's lock (host.rs). `Reset` and
//!   `SetSampleRate` are the only application calls that need it.
//!
//! Host-independent: the CoreAudio output and the Wine boundary (host.rs) own the locking of
//! [`State`] and the memory the ring lives in.

use crate::abi::*;
use crate::format::{self, Format};
use crate::lock::UnfairLock;
use crate::resample::{self, Resampler};
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// frames pulled from a ring per mixing step (bounds the scratch buffers)
pub const CHUNK: usize = 1024;

/// Where the ring and the wrap-around buffer live: memory the application can address
/// (NtAllocateVirtualMemory below 2 GiB for 32-bit callers).
pub trait GuestMem {
    fn alloc(&self, bytes: usize) -> *mut u8;
    /// # Safety
    /// `p` came from `alloc` of the same object and is not used afterwards.
    unsafe fn free(&self, p: *mut u8);
}

/// The application's side of the ring (under `Core::app`).
struct App {
    tmp: *mut u8,
    tmp_frames: u32,
    wri_offs: u32,
    getbuf_last: i32,
}

/// What the application's threads and the mixer share.
pub struct Core {
    pub fmt: Format,
    pub share: u32,
    pub flags: u32,
    pub period: i64,
    pub period_frames: u32,
    /// what GetBufferSize answers
    pub bufsize_frames: u32,
    /// the ring's real size: `bufsize_frames`, or two of them for an exclusive event stream
    /// (Windows' double buffer: the application writes a whole buffer on every event)
    capacity_frames: u32,
    buf: AtomicPtr<u8>,
    /// frames written and not yet mixed (<= capacity_frames)
    held: AtomicU32,
    /// frames mixed since the last Reset
    played: AtomicU64,
    playing: AtomicBool,
    event: AtomicUsize,
    /// per stream channel: master x session x channel volume (f32 bits)
    gains: Vec<AtomicU32>,
    /// moved by every SetVolume; the mixer folds `gains` in when it sees a new value
    gains_gen: AtomicU32,
    app: UnfairLock<App>,
}

// SAFETY: `buf` and `App`'s pointers are the stream's own allocations. The ring's bytes are handed
// over by `held` (see the module comment); `App` is only touched under `app`.
unsafe impl Send for Core {}
// SAFETY: as above.
unsafe impl Sync for Core {}

/// The mixer's side of a stream. Application calls reach [`Core`] through `Deref`.
pub struct State {
    pub core: Arc<Core>,
    lcl_offs: u32,
    matrix: Vec<f32>,
    /// matrix with the gains applied, `[s * dev_ch + d]`
    eff: Vec<f32>,
    eff_kind: MapKind,
    seen_gains_gen: u32,
    pub dev_ch: usize,
    pub dev_rate: u32,
    rs: Option<Resampler>,
    /// the input rate the stream is converted from (IAudioClockAdjustment can move it)
    in_rate: f64,
    /// moved by every rate change installed (a RatePrep built before it is stale)
    rate_seq: u64,
    dec: Vec<f32>,
    mapped: Vec<f32>,
}

impl Deref for State {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}

/// What GetBuffer gives back (see [`Core::try_get_buffer`]).
#[derive(Debug, PartialEq)]
pub enum Got {
    Ptr(*mut u8),
    /// a wrap-around buffer of this many frames has to be made first
    NeedTmp(u32),
}

/// Fills `frames` frames at `p` with the format's silence.
///
/// # Safety
/// `p` spans `frames` frames of `fmt`.
pub unsafe fn fill_silence(fmt: &Format, p: *mut u8, frames: u32) {
    // SAFETY: the caller's span
    unsafe {
        std::ptr::write_bytes(
            p,
            format::silence_byte(fmt.sample),
            frames as usize * fmt.block_align as usize,
        )
    };
}

/// A rate change's snapshot of the stream (taken under its lock).
pub struct RateRequest {
    in_rate: f64,
    dev_ch: usize,
    dev_rate: u32,
    /// the current resampler's cut-off, if there is one
    cutoff: Option<f32>,
    seq: u64,
}

/// What a rate change allocates, built with no lock held; after [`State::apply_rate`] it holds
/// what was replaced.
pub struct RatePrep {
    in_rate: f64,
    dev_rate: u32,
    seq: u64,
    rs: Option<Resampler>,
    table: Option<(f32, Vec<f32>)>,
}

impl RatePrep {
    pub fn build(req: &RateRequest) -> RatePrep {
        let dev_rate = req.dev_rate as f64;
        let mut prep = RatePrep {
            in_rate: req.in_rate,
            dev_rate: req.dev_rate,
            seq: req.seq,
            rs: None,
            table: None,
        };
        if (req.in_rate - dev_rate).abs() < 1e-9 {
            return prep;
        }
        match req.cutoff {
            Some(c) => {
                let want = resample::cutoff_for(req.in_rate, dev_rate);
                if (want - c).abs() > 1e-4 {
                    prep.table = Some((want, resample::make_table(want)));
                }
            }
            None => prep.rs = Some(Resampler::new(req.dev_ch, req.in_rate, dev_rate)),
        }
        prep
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum MapKind {
    /// stereo in, stereo out, no cross terms
    Stereo,
    /// mono in, the same gain on every device channel
    MonoToAll,
    General,
}

impl Core {
    fn ring(&self) -> *mut u8 {
        self.buf.load(Ordering::Relaxed)
    }

    /// Frees the ring and the wrap buffer (release_stream).
    ///
    /// # Safety
    /// `mem` is the allocator the stream was made with; nothing reads the buffers afterwards.
    pub unsafe fn free(&self, mem: &dyn GuestMem) {
        let buf = self.buf.swap(std::ptr::null_mut(), Ordering::AcqRel);
        let tmp = std::mem::replace(&mut self.app.lock().tmp, std::ptr::null_mut());
        // SAFETY: both came from `mem` (the caller's contract)
        unsafe {
            if !buf.is_null() {
                mem.free(buf);
            }
            if !tmp.is_null() {
                mem.free(tmp);
            }
        }
    }

    fn silence(&self, p: *mut u8, frames: u32) {
        // SAFETY: callers pass a span inside the ring or the wrap buffer
        unsafe { fill_silence(&self.fmt, p, frames) };
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Acquire)
    }

    pub fn event(&self) -> usize {
        self.event.load(Ordering::Acquire)
    }

    pub fn start(&self) -> Hresult {
        if self.flags & AUDCLNT_STREAMFLAGS_EVENTCALLBACK != 0 && self.event() == 0 {
            AUDCLNT_E_EVENTHANDLE_NOT_SET
        } else if self.playing.swap(true, Ordering::AcqRel) {
            AUDCLNT_E_NOT_STOPPED
        } else {
            S_OK
        }
    }

    pub fn stop(&self) -> Hresult {
        if self.playing.swap(false, Ordering::AcqRel) {
            S_OK
        } else {
            S_FALSE
        }
    }

    pub fn padding(&self) -> u32 {
        // an exclusive event stream's second buffer is not the application's to see
        self.held.load(Ordering::Acquire).min(self.bufsize_frames)
    }

    pub fn next_packet_size(&self) -> u32 {
        if self.held.load(Ordering::Acquire) >= self.period_frames {
            self.period_frames
        } else {
            0
        }
    }

    /// Frames played (shared mode: bytes, the stream's GetFrequency unit).
    pub fn position(&self) -> u64 {
        let p = self.played.load(Ordering::Acquire);
        if self.share == AUDCLNT_SHAREMODE_SHARED {
            p * self.fmt.block_align as u64
        } else {
            p
        }
    }

    pub fn frequency(&self) -> u64 {
        if self.share == AUDCLNT_SHAREMODE_SHARED {
            self.fmt.rate as u64 * self.fmt.block_align as u64
        } else {
            self.fmt.rate as u64
        }
    }

    pub fn set_event(&self, event: usize) -> Hresult {
        if self.flags & AUDCLNT_STREAMFLAGS_EVENTCALLBACK == 0 {
            AUDCLNT_E_EVENTHANDLE_NOT_EXPECTED
        } else if self
            .event
            .compare_exchange(0, event, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            HR_ERROR_INVALID_NAME
        } else {
            S_OK
        }
    }

    pub fn set_volumes(&self, master: f32, vols: &[f32], session: &[f32]) {
        for (i, g) in self.gains.iter().enumerate() {
            let v = vols.get(i).copied().unwrap_or(1.0);
            let s = session.get(i).copied().unwrap_or(1.0);
            g.store(
                (master * v * s).clamp(0.0, 1.0).to_bits(),
                Ordering::Relaxed,
            );
        }
        self.gains_gen.fetch_add(1, Ordering::Release);
    }

    /// IAudioRenderClient::GetBuffer without allocating or touching the buffer: the pointer the
    /// application writes to (the caller fills it with silence, [`fill_silence`]), or the size of
    /// the wrap-around buffer to make first ([`Core::install_tmp`]).
    pub fn try_get_buffer(&self, frames: u32) -> Result<Got, Hresult> {
        let mut a = self.app.lock();
        if a.getbuf_last != 0 {
            return Err(AUDCLNT_E_OUT_OF_ORDER);
        }
        if frames == 0 {
            return Ok(Got::Ptr(std::ptr::null_mut()));
        }
        // the mixer only lowers `held`: the room seen here stays
        let held = self.held.load(Ordering::Acquire) as u64;
        if held + frames as u64 > self.capacity_frames as u64 || frames > self.bufsize_frames {
            return Err(AUDCLNT_E_BUFFER_TOO_LARGE);
        }
        let ba = self.fmt.block_align as usize;
        let p = if a.wri_offs + frames > self.capacity_frames {
            if a.tmp_frames < frames {
                return Ok(Got::NeedTmp(frames));
            }
            a.getbuf_last = -(frames as i32);
            a.tmp
        } else {
            a.getbuf_last = frames as i32;
            // SAFETY: wri_offs + frames <= capacity_frames
            unsafe { self.ring().add(a.wri_offs as usize * ba) }
        };
        Ok(Got::Ptr(p))
    }

    /// Makes `p` (`frames` frames from the stream's GuestMem) the wrap-around buffer if it is
    /// still needed. Returns the pointer to free outside the lock: the old buffer, or `p` itself
    /// when it is not taken (a bigger one is there, or a GetBuffer is pending on the current one).
    pub fn install_tmp(&self, p: *mut u8, frames: u32) -> *mut u8 {
        let mut a = self.app.lock();
        if a.getbuf_last != 0 || a.tmp_frames >= frames {
            return p;
        }
        a.tmp_frames = frames;
        std::mem::replace(&mut a.tmp, p)
    }

    /// GetBuffer in one call (allocates and fills on the caller's thread: tests; host.rs takes the
    /// steps above itself).
    pub fn get_buffer(&self, frames: u32, mem: &dyn GuestMem) -> Result<*mut u8, Hresult> {
        loop {
            match self.try_get_buffer(frames)? {
                Got::Ptr(p) => {
                    if !p.is_null() {
                        // SAFETY: try_get_buffer's span of `frames` frames
                        unsafe { fill_silence(&self.fmt, p, frames) };
                    }
                    return Ok(p);
                }
                Got::NeedTmp(n) => {
                    let p = mem.alloc(n as usize * self.fmt.block_align as usize);
                    if p.is_null() {
                        return Err(E_OUTOFMEMORY);
                    }
                    let old = self.install_tmp(p, n);
                    if !old.is_null() {
                        // SAFETY: from `mem`, no longer the stream's
                        unsafe { mem.free(old) };
                    }
                }
            }
        }
    }

    /// IAudioRenderClient::ReleaseBuffer. The bytes reach the ring before `held` publishes them.
    pub fn release_buffer(&self, written: u32, flags: u32) -> Hresult {
        let mut a = self.app.lock();
        if written == 0 {
            a.getbuf_last = 0;
            return S_OK;
        }
        if a.getbuf_last == 0 {
            return AUDCLNT_E_OUT_OF_ORDER;
        }
        if written > a.getbuf_last.unsigned_abs() {
            return AUDCLNT_E_INVALID_SIZE;
        }
        let ba = self.fmt.block_align as usize;
        let ring = self.ring();
        let src = if a.getbuf_last > 0 {
            // SAFETY: inside the ring (checked by try_get_buffer)
            unsafe { ring.add(a.wri_offs as usize * ba) }
        } else {
            a.tmp
        };
        if flags & AUDCLNT_BUFFERFLAGS_SILENT != 0 {
            self.silence(src, written);
        }
        if a.getbuf_last < 0 {
            // wrap the bytes into the ring
            let total = self.capacity_frames as usize * ba;
            let off = a.wri_offs as usize * ba;
            let len = written as usize * ba;
            let first = len.min(total - off);
            // SAFETY: tmp holds `len` bytes; the two spans lie inside the ring, in the free part
            // (try_get_buffer checked the room, and the mixer only makes more)
            unsafe {
                std::ptr::copy_nonoverlapping(src, ring.add(off), first);
                std::ptr::copy_nonoverlapping(src.add(first), ring, len - first);
            }
        }
        a.wri_offs = (a.wri_offs + written) % self.capacity_frames;
        a.getbuf_last = 0;
        self.held.fetch_add(written, Ordering::Release);
        S_OK
    }
}

impl State {
    /// A stream for `fmt` with a ring of `bufsize_frames`, mixed into `dev_ch` channels at
    /// `dev_rate`. The ring comes from `mem`, filled with silence.
    #[allow(
        clippy::too_many_arguments,
        reason = "create_stream's parameters, passed through"
    )]
    pub fn new(
        fmt: Format,
        share: u32,
        flags: u32,
        duration: i64,
        period: i64,
        dev_ch: usize,
        dev_mask: u32,
        dev_rate: u32,
        mem: &dyn GuestMem,
    ) -> Result<State, Hresult> {
        let period_frames = muldiv(period, fmt.rate as i64, 10_000_000).max(0) as u32;
        let mut bufsize_frames = muldiv(duration, fmt.rate as i64, 10_000_000).max(0) as u32;
        if share == AUDCLNT_SHAREMODE_EXCLUSIVE && period_frames > 0 {
            bufsize_frames -= bufsize_frames % period_frames;
        }
        if bufsize_frames == 0 {
            return Err(E_INVALIDARG);
        }
        let capacity_frames = if share == AUDCLNT_SHAREMODE_EXCLUSIVE
            && flags & AUDCLNT_STREAMFLAGS_EVENTCALLBACK != 0
        {
            bufsize_frames.checked_mul(2).ok_or(E_OUTOFMEMORY)?
        } else {
            bufsize_frames
        };
        let bytes = capacity_frames as usize * fmt.block_align as usize;
        let buf = mem.alloc(bytes);
        if buf.is_null() {
            return Err(E_OUTOFMEMORY);
        }
        // SAFETY: `buf` is a fresh allocation of `bytes`
        unsafe { std::ptr::write_bytes(buf, format::silence_byte(fmt.sample), bytes) };
        let cs = fmt.channels as usize;
        let matrix = format::channel_matrix(fmt.channels, fmt.mask, dev_ch as u32, dev_mask);
        let core = Arc::new(Core {
            fmt,
            share,
            flags,
            period,
            period_frames,
            bufsize_frames,
            capacity_frames,
            buf: AtomicPtr::new(buf),
            held: AtomicU32::new(0),
            played: AtomicU64::new(0),
            playing: AtomicBool::new(false),
            event: AtomicUsize::new(0),
            gains: (0..cs).map(|_| AtomicU32::new(1f32.to_bits())).collect(),
            gains_gen: AtomicU32::new(0),
            app: UnfairLock::new(App {
                tmp: std::ptr::null_mut(),
                tmp_frames: 0,
                wri_offs: 0,
                getbuf_last: 0,
            }),
        });
        let mut s = State {
            core,
            lcl_offs: 0,
            matrix,
            eff: vec![0.0; cs * dev_ch],
            eff_kind: MapKind::General,
            seen_gains_gen: 0,
            dev_ch,
            dev_rate,
            rs: None,
            in_rate: fmt.rate as f64,
            rate_seq: 0,
            dec: vec![0.0; CHUNK * cs],
            mapped: vec![0.0; CHUNK * dev_ch],
        };
        s.update_eff();
        s.update_resampler();
        Ok(s)
    }

    /// Folds the gains into the matrix in place (no allocation: `eff` is sized by `new`).
    fn update_eff(&mut self) {
        let (cs, cd) = (self.core.fmt.channels as usize, self.dev_ch);
        for (i, e) in self.eff.iter_mut().enumerate().take(cs * cd) {
            let g = f32::from_bits(self.core.gains[i / cd].load(Ordering::Relaxed));
            *e = self.matrix[i] * g;
        }
        self.eff_kind = if cs == 2 && cd == 2 && self.eff[1] == 0.0 && self.eff[2] == 0.0 {
            MapKind::Stereo
        } else if cs == 1 && self.eff.iter().all(|&g| g == self.eff[0]) {
            MapKind::MonoToAll
        } else {
            MapKind::General
        };
    }

    fn update_resampler(&mut self) {
        if (self.in_rate - self.dev_rate as f64).abs() < 1e-9 {
            self.rs = None;
        } else if let Some(r) = &mut self.rs {
            r.set_ratio(self.in_rate, self.dev_rate as f64);
        } else {
            self.rs = Some(Resampler::new(
                self.dev_ch,
                self.in_rate,
                self.dev_rate as f64,
            ));
        }
    }

    /// IAudioClient::Reset. Needs the mixer's side: the caller holds this State's lock, so no pass
    /// is running, and takes the application's lock here (always in that order).
    pub fn reset(&mut self) -> Hresult {
        let core = self.core.clone();
        let mut a = core.app.lock();
        if core.is_playing() {
            AUDCLNT_E_NOT_STOPPED
        } else if a.getbuf_last != 0 {
            AUDCLNT_E_BUFFER_OPERATION_PENDING
        } else {
            core.held.store(0, Ordering::Release);
            core.played.store(0, Ordering::Release);
            a.wri_offs = 0;
            self.lcl_offs = 0;
            if let Some(r) = &mut self.rs {
                r.clear();
            }
            S_OK
        }
    }

    /// IAudioClockAdjustment::SetSampleRate, first step (under the stream's lock, no allocation):
    /// checks the call and returns what [`RatePrep::build`] needs.
    pub fn rate_request(&self, rate: f32) -> Result<RateRequest, Hresult> {
        if self.core.flags & AUDCLNT_STREAMFLAGS_RATEADJUST == 0 {
            return Err(AUDCLNT_E_UNSUPPORTED_FORMAT);
        }
        if !(rate.is_finite() && rate > 0.0 && rate <= format::MAX_RATE as f32) {
            return Err(E_INVALIDARG);
        }
        Ok(self.request(rate as f64, self.dev_rate))
    }

    /// The device's rate moved: the same steps as SetSampleRate, the input rate kept.
    pub fn device_rate_request(&self, dev_rate: u32) -> RateRequest {
        self.request(self.in_rate, dev_rate)
    }

    fn request(&self, in_rate: f64, dev_rate: u32) -> RateRequest {
        RateRequest {
            in_rate,
            dev_ch: self.dev_ch,
            dev_rate,
            cutoff: self.rs.as_ref().map(|r| r.cutoff()),
            seq: self.rate_seq,
        }
    }

    /// A rate change, last step (under the lock, no allocation): installs what `prep` built and
    /// leaves what it replaced in `prep` (the caller drops it after unlocking). False when the
    /// stream changed since the request and `prep` does not fit: build it again.
    pub fn apply_rate(&mut self, prep: &mut RatePrep) -> bool {
        if prep.seq != self.rate_seq {
            return false;
        }
        let (in_rate, dev_rate) = (prep.in_rate, prep.dev_rate as f64);
        if (in_rate - dev_rate).abs() < 1e-9 {
            prep.rs = self.rs.take();
        } else if let Some(r) = &mut self.rs {
            if !r.set_ratio_with(in_rate, dev_rate, &mut prep.table) {
                return false;
            }
        } else if let Some(r) = prep.rs.take() {
            self.rs = Some(r);
        } else {
            return false;
        }
        self.in_rate = in_rate;
        self.dev_rate = prep.dev_rate;
        self.rate_seq += 1;
        true
    }

    /// SetSampleRate in one step (allocates under the caller's lock: tests and single-threaded
    /// users; host.rs takes the three steps).
    pub fn set_sample_rate(&mut self, rate: f32) -> Hresult {
        match self.rate_request(rate) {
            Ok(req) => {
                let mut prep = RatePrep::build(&req);
                let done = self.apply_rate(&mut prep);
                debug_assert!(done);
                S_OK
            }
            Err(hr) => hr,
        }
    }

    /// Takes `k` (<= CHUNK, <= held) frames from the ring into `self.mapped` (device channels,
    /// volumes applied). `held`'s Acquire load in the caller made the bytes visible.
    fn pull(&mut self, k: usize) {
        let core = &*self.core;
        let cs = core.fmt.channels as usize;
        let ba = core.fmt.block_align as usize;
        let ring = core.ring();
        let first = k.min((core.capacity_frames - self.lcl_offs) as usize);
        // SAFETY: the two spans lie inside the ring, in the held part the application does not
        // write until `held` gives them back below
        let (a, b) = unsafe {
            (
                std::slice::from_raw_parts(ring.add(self.lcl_offs as usize * ba), first * ba),
                std::slice::from_raw_parts(ring, (k - first) * ba),
            )
        };
        format::decode(core.fmt.sample, a, &mut self.dec[..first * cs]);
        if k > first {
            format::decode(core.fmt.sample, b, &mut self.dec[first * cs..k * cs]);
        }
        self.lcl_offs = ((self.lcl_offs as usize + k) % core.capacity_frames as usize) as u32;
        core.played.fetch_add(k as u64, Ordering::AcqRel);
        core.held.fetch_sub(k as u32, Ordering::Release);
        let cd = self.dev_ch;
        let (dec, out) = (&self.dec[..k * cs], &mut self.mapped[..k * cd]);
        match self.eff_kind {
            MapKind::Stereo => {
                let (g0, g1) = (self.eff[0], self.eff[3]);
                for (o, i) in out
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(dec.as_chunks::<2>().0)
                {
                    o[0] = i[0] * g0;
                    o[1] = i[1] * g1;
                }
            }
            MapKind::MonoToAll => {
                let g = self.eff[0];
                for (o, &i) in out.chunks_exact_mut(cd).zip(dec) {
                    o.fill(i * g);
                }
            }
            MapKind::General => {
                for (o, i) in out.chunks_exact_mut(cd).zip(dec.chunks_exact(cs)) {
                    for (d, od) in o.iter_mut().enumerate() {
                        let mut acc = 0.0;
                        for (s, &v) in i.iter().enumerate() {
                            acc += v * self.eff[s * cd + d];
                        }
                        *od = acc;
                    }
                }
            }
        }
    }

    /// The mixer's call: adds up to `frames` device frames of this stream into `out`
    /// (interleaved, `dev_ch` channels). Returns the frames taken from the ring.
    pub fn mix(&mut self, out: &mut [f32], frames: usize) -> usize {
        if !self.core.is_playing() {
            return 0;
        }
        let gen_now = self.core.gains_gen.load(Ordering::Acquire);
        if gen_now != self.seen_gains_gen {
            self.seen_gains_gen = gen_now;
            self.update_eff();
        }
        let cd = self.dev_ch;
        let mut taken = 0;
        let mut done = 0;
        if self.rs.is_none() {
            while done < frames {
                let held = self.core.held.load(Ordering::Acquire) as usize;
                if held == 0 {
                    break;
                }
                let k = (frames - done).min(held).min(CHUNK);
                self.pull(k);
                for (o, m) in out[done * cd..(done + k) * cd]
                    .iter_mut()
                    .zip(&self.mapped[..k * cd])
                {
                    *o += *m;
                }
                done += k;
                taken += k;
            }
            return taken;
        }
        while done < frames {
            let n = (frames - done).min(CHUNK);
            let need = self.rs.as_ref().map_or(0, |r| r.input_needed(n));
            let held = self.core.held.load(Ordering::Acquire) as usize;
            let k = need.min(held).min(CHUNK);
            if k > 0 {
                self.pull(k);
                taken += k;
                let (rs, mapped) = (&mut self.rs, &self.mapped);
                if let Some(r) = rs {
                    r.push(&mapped[..k * cd]);
                }
            }
            let made = match &mut self.rs {
                Some(r) => r.produce_add(&mut out[done * cd..(done + n) * cd]),
                None => 0,
            };
            done += made;
            if made < n && held == k {
                break;
            }
            if made == 0 && k == 0 {
                break;
            }
        }
        taken
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::alloc::{Layout, alloc, dealloc};

    pub struct HeapMem;
    impl GuestMem for HeapMem {
        fn alloc(&self, bytes: usize) -> *mut u8 {
            // SAFETY: non-zero size, 16-byte alignment; a size header precedes the block
            unsafe {
                let p = alloc(Layout::from_size_align(bytes + 16, 16).unwrap());
                *(p as *mut usize) = bytes;
                p.add(16)
            }
        }
        unsafe fn free(&self, p: *mut u8) {
            // SAFETY: p came from alloc above
            unsafe {
                let b = p.sub(16);
                dealloc(
                    b,
                    Layout::from_size_align(*(b as *mut usize) + 16, 16).unwrap(),
                );
            }
        }
    }

    fn f(sample: format::Sample, ch: u32, rate: u32) -> Format {
        Format {
            sample,
            channels: ch,
            rate,
            block_align: ch * sample.bytes() as u32,
            mask: 0,
        }
    }

    #[test]
    fn buffer_protocol_matches_the_driver() {
        let m = HeapMem;
        let mut s = State::new(
            f(format::Sample::I16, 2, 48000),
            0,
            0,
            1_000_000,
            100_000,
            2,
            3,
            48000,
            &m,
        )
        .unwrap();
        assert_eq!(s.bufsize_frames, 4800);
        assert_eq!(s.period_frames, 480);
        assert_eq!(s.get_buffer(4801, &m), Err(AUDCLNT_E_BUFFER_TOO_LARGE));
        let p = s.get_buffer(4000, &m).unwrap();
        assert_eq!(s.get_buffer(1, &m), Err(AUDCLNT_E_OUT_OF_ORDER));
        // SAFETY: p spans 4000 frames of 4 bytes
        unsafe { std::ptr::write_bytes(p, 0x10, 16000) };
        assert_eq!(s.release_buffer(4001, 0), AUDCLNT_E_INVALID_SIZE);
        assert_eq!(s.release_buffer(4000, 0), S_OK);
        assert_eq!(s.padding(), 4000);
        assert_eq!(s.position(), 0);
        assert_eq!(s.start(), S_OK);
        assert_eq!(s.start(), AUDCLNT_E_NOT_STOPPED);
        let mut out = vec![0f32; 2 * 3000];
        assert_eq!(s.mix(&mut out, 3000), 3000);
        assert!((out[0] - 0x1010 as f32 / 32768.0).abs() < 1e-6);
        assert_eq!(s.padding(), 1000);
        assert_eq!(s.position(), 3000 * 4);
        // wrapping write goes through the temporary buffer
        let p = s.get_buffer(3000, &m).unwrap();
        // SAFETY: p spans 3000 frames
        unsafe { std::ptr::write_bytes(p, 0x20, 12000) };
        assert_eq!(s.release_buffer(3000, 0), S_OK);
        let mut out = vec![0f32; 2 * 4000];
        assert_eq!(s.mix(&mut out, 4000), 4000);
        assert!((out[2 * 999] - 0x1010 as f32 / 32768.0).abs() < 1e-6);
        assert!((out[2 * 1000] - 0x2020 as f32 / 32768.0).abs() < 1e-6);
        assert!((out[2 * 3999] - 0x2020 as f32 / 32768.0).abs() < 1e-6);
        assert_eq!(s.reset(), AUDCLNT_E_NOT_STOPPED);
        assert_eq!(s.stop(), S_OK);
        assert_eq!(s.stop(), S_FALSE);
        assert_eq!(s.reset(), S_OK);
        assert_eq!(s.position(), 0);
        // SAFETY: allocated by m
        unsafe { s.free(&m) };
    }

    #[test]
    fn volumes_and_resampling() {
        let m = HeapMem;
        let mut s = State::new(
            f(format::Sample::F32, 1, 44100),
            0,
            AUDCLNT_STREAMFLAGS_RATEADJUST,
            2_000_000,
            100_000,
            2,
            3,
            48000,
            &m,
        )
        .unwrap();
        let p = s.get_buffer(8000, &m).unwrap() as *mut f32;
        for i in 0..8000 {
            // SAFETY: 8000 f32 frames
            unsafe { *p.add(i) = 0.5 };
        }
        assert_eq!(s.release_buffer(8000, 0), S_OK);
        s.set_volumes(1.0, &[0.5], &[1.0]);
        s.start();
        let mut out = vec![0f32; 2 * 4800];
        let taken = s.mix(&mut out, 4800);
        assert!((taken as i64 - 4410).abs() < 20, "{taken}");
        assert!((out[2 * 100] - 0.25).abs() < 1e-3 && (out[2 * 100 + 1] - 0.25).abs() < 1e-3);
        assert_eq!(s.set_sample_rate(48000.0), S_OK);
        let mut out = vec![0f32; 2 * 1000];
        assert_eq!(s.mix(&mut out, 1000), 1000);
        // SAFETY: allocated by m
        unsafe { s.free(&m) };
    }

    #[test]
    fn underrun_leaves_silence() {
        let m = HeapMem;
        let mut s = State::new(
            f(format::Sample::I16, 2, 48000),
            0,
            0,
            1_000_000,
            100_000,
            2,
            3,
            48000,
            &m,
        )
        .unwrap();
        s.get_buffer(100, &m).unwrap();
        s.release_buffer(100, AUDCLNT_BUFFERFLAGS_SILENT);
        s.start();
        let mut out = vec![0f32; 2 * 480];
        assert_eq!(s.mix(&mut out, 480), 100);
        assert_eq!(s.padding(), 0);
        // SAFETY: allocated by m
        unsafe { s.free(&m) };
    }

    /// Windows' double buffer for an exclusive event stream: GetBufferSize says one buffer, the
    /// application may queue a whole one while the last is still being played, and padding never
    /// shows the second.
    #[test]
    fn exclusive_event_ring_is_double_and_reports_one() {
        let m = HeapMem;
        let s = State::new(
            f(format::Sample::I16, 2, 48000),
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            30_000,
            30_000,
            2,
            3,
            48000,
            &m,
        )
        .unwrap();
        assert_eq!(s.bufsize_frames, 144);
        for _ in 0..2 {
            s.get_buffer(144, &m).unwrap();
            assert_eq!(s.release_buffer(144, 0), S_OK);
        }
        assert_eq!(s.padding(), 144);
        assert_eq!(s.get_buffer(1, &m), Err(AUDCLNT_E_BUFFER_TOO_LARGE));
        // never more than one buffer at once, as GetBufferSize said
        let s2 = State::new(
            f(format::Sample::I16, 2, 48000),
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            30_000,
            30_000,
            2,
            3,
            48000,
            &m,
        )
        .unwrap();
        assert_eq!(s2.get_buffer(145, &m), Err(AUDCLNT_E_BUFFER_TOO_LARGE));
        // SAFETY: allocated by m
        unsafe {
            s.free(&m);
            s2.free(&m);
        }
    }

    /// An exclusive event stream filled before Start that also got an event at
    /// Start queues its second buffer at once, so the next event, if it comes before a whole buffer
    /// played, finds no room for the buffer the application writes per event (host::start sets
    /// its event only while nothing is held).
    #[test]
    fn a_pre_rolled_exclusive_event_stream_has_no_room_until_a_buffer_plays() {
        let m = HeapMem;
        let mut s = State::new(
            f(format::Sample::I16, 2, 48000),
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            30_000,
            30_000,
            2,
            3,
            48000,
            &m,
        )
        .unwrap();
        s.get_buffer(144, &m).unwrap();
        assert_eq!(s.release_buffer(144, 0), S_OK);
        assert_eq!(s.set_event(1), S_OK);
        assert_eq!(s.start(), S_OK);
        assert_ne!(s.padding(), 0, "pre-rolled: Start sets no event");
        // an event at Start anyway: the application writes its next buffer, the ring is full
        s.get_buffer(144, &m).unwrap();
        assert_eq!(s.release_buffer(144, 0), S_OK);
        // the timer's event comes after half a buffer played: no room for a whole one
        let mut out = vec![0f32; 2 * 72];
        assert_eq!(s.mix(&mut out, 72), 72);
        assert_eq!(s.get_buffer(144, &m), Err(AUDCLNT_E_BUFFER_TOO_LARGE));
        // after a whole buffer, there is
        assert_eq!(s.mix(&mut out, 72), 72);
        s.get_buffer(144, &m).unwrap();
        assert_eq!(s.release_buffer(144, 0), S_OK);
        // SAFETY: allocated by m
        unsafe { s.free(&m) };
    }

    /// Other exclusive streams and shared ones keep a ring of exactly what they report.
    #[test]
    fn other_rings_are_not_doubled() {
        let m = HeapMem;
        let s = State::new(
            f(format::Sample::I16, 2, 48000),
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            0,
            240_000,
            30_000,
            2,
            3,
            48000,
            &m,
        )
        .unwrap();
        assert_eq!(s.bufsize_frames, 1152);
        s.get_buffer(1152, &m).unwrap();
        assert_eq!(s.release_buffer(1152, 0), S_OK);
        assert_eq!(s.get_buffer(1, &m), Err(AUDCLNT_E_BUFFER_TOO_LARGE));
        // SAFETY: allocated by m
        unsafe { s.free(&m) };
    }
}
