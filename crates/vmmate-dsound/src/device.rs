// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsound/LICENSE)
// Ported from Wine's dlls/dsound/dsound.c, primary.c, mixer.c and dsound_main.c:
// Copyright 1998 Marcus Meissner
// Copyright 1998 Rob Riggs
// Copyright 2000-2002 TransGaming Technologies, Inc.
// Copyright 2004 Robert Reif
// Copyright 2007 Peter Dons Tychsen
// Copyright 2007 Maarten Lankhorst
// Copyright 2011 Owen Rudge for CodeWeavers
// Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors.
//! The playback device: one per IDirectSound object (Wine's DirectSoundDevice; since Wine 11.x
//! every object opens its own, so two objects have independent primary buffers, as on Windows). It owns the shared-mode IAudioClient (event-driven, float in the endpoint's
//! mix rate), the mixer thread, the primary buffer state and every secondary buffer's mixing
//! state ([`Voice`]); the COM objects (com.rs) only hold an `Arc<Device>` and their voice's slot.
//!
//! One mutex (`Device::st`) guards all of it: app calls take it briefly, the mixer thread for one
//! pass (a GetCurrentPadding, a GetBuffer, one kernel call over every playing voice, a
//! ReleaseBuffer, then the notifications). The kernel is vmmate-dsmix; on the i386 face it is
//! reached through this DLL's `vmmate_dsound_mix` export, which VMMate's emulator runs natively.
//!
//! Follows Wine's dsound (dsound.c, primary.c, mixer.c, dsound_main.c); differences: device
//! lifetime (a buffer keeps its device's memory alive; the device stops mixing when its last
//! IDirectSound goes, Wine frees buffers the app still holds), the committed-chunk copy of
//! Lock (not done: data is mixed at most three periods ahead), an Unlock counts its bytes once
//! (Wine once per duplicate), and the resampler (16-tap polyphase, Wine 0.5-66k-tap FIR).

use crate::logic::*;
use crate::sys::*;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use vmmate_dsmix as mix;

pub const STATE_STOPPED: u8 = 0;
pub const STATE_STARTING: u8 = 1;
pub const STATE_PLAYING: u8 = 2;

/// Wine's ds_hel_buflen default.
const HEL_BUFLEN: u32 = 32768 * 2;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A buffer's sample memory, shared by duplicates.
pub struct BufMem {
    ptr: *mut u8,
    len: usize,
    /// bytes locked and not unlocked (SetFX refuses while > 0)
    pub locked: AtomicI64,
}

// SAFETY: the memory is plain bytes the app and the mixer access concurrently by design (as on
// Windows: the app writes regions it locked, the mixer reads); the pointer is owned.
unsafe impl Send for BufMem {}
// SAFETY: as above.
unsafe impl Sync for BufMem {}

impl BufMem {
    pub fn new(len: usize, fill: u8) -> Option<Arc<BufMem>> {
        let mut v: Vec<u8> = Vec::new();
        v.try_reserve_exact(len).ok()?;
        v.resize(len, fill);
        let b = Box::into_raw(v.into_boxed_slice());
        Some(Arc::new(BufMem {
            ptr: b as *mut u8,
            len,
            locked: AtomicI64::new(0),
        }))
    }
    pub fn ptr(&self) -> *mut u8 {
        self.ptr
    }
}

impl Drop for BufMem {
    fn drop(&mut self) {
        // SAFETY: the boxed slice made in new(), freed once.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(self.ptr, self.len)) });
    }
}

/// One effect (DMO) of a buffer.
pub struct Filter {
    pub guid: GUID,
    pub obj: Com,
    pub inplace: Option<Com>,
}

/// A secondary buffer's state.
pub struct Voice {
    pub mem: Arc<BufMem>,
    pub wfx: Vec<u8>,
    pub w: Wfx,
    pub flags: u32,
    pub buflen: u32,
    pub state: u8,
    pub playflags: u32,
    pub mv: mix::Voice,
    pub freq: u32,
    pub volpan: VolPan,
    pub b3d: Buffer3d,
    pub vol3d: i32,
    pub freq3d: u32,
    pub need_recalc: bool,
    /// (offset, event), sorted (DSBPN_OFFSETSTOP first)
    pub notifies: Vec<(u32, usize)>,
    /// VMMATE_AUDIO_LOWLAT=1: where the next pass looks for notifications, when the last one held
    /// back those of a one-shot buffer's tail (see `mix_to_primary`)
    pub notify_from: Option<u32>,
    pub writelead: u32,
    pub filters: Vec<Filter>,
    /// effects on the buffer's own format (VMMATE_DSOUND_FX=1 at SetFX): the processed source
    /// frames the mixer reads (docs/designs/dsound-fx.md); None: effects on the mixed stream
    pub fxw: Option<mix::fx::Window>,
}

impl Voice {
    pub fn block(&self) -> u32 {
        u32::from(self.w.block).max(1)
    }
    pub fn pos(&self) -> u32 {
        self.mv.frame * self.block()
    }
    pub fn set_pos(&mut self, bytes: u32) {
        self.mv.frame = bytes / self.block();
        self.mv.frac = 0;
        if let Some(w) = &mut self.fxw {
            w.invalidate();
        }
        self.notify_from = None;
    }

    /// DSOUND_RecalcFormat (step, write lead) and the gain matrix, for the device's format.
    pub fn recalc(&mut self, dev_rate: u32, dev_ch: usize) {
        self.mv
            .set_step(crate::logic::resample_step(self.freq, dev_rate));
        self.writelead = (self.freq / 100) * self.block();
        let (g, audible) = gains(
            self.flags,
            &self.volpan,
            usize::from(self.w.channels),
            dev_ch,
        );
        self.mv.gains = g;
        if audible {
            self.mv.flags &= !mix::FLAG_SILENT;
        } else {
            self.mv.flags |= mix::FLAG_SILENT;
        }
    }

    /// DSOUND_Calc3DBuffer, then the format/gains.
    pub fn calc3d(&mut self, l: &Listener, sp: &Speakers, dev_rate: u32, dev_ch: usize) {
        let r = calc_3d(
            &self.b3d,
            self.vol3d,
            self.freq3d,
            self.flags,
            l,
            sp,
            dev_ch,
            self.volpan,
        );
        self.volpan = r.volpan;
        if let Some(f) = r.freq {
            self.freq = f;
        }
        self.recalc(dev_rate, dev_ch);
    }
}

pub struct Client {
    pub client: Com,
    pub render: Com,
    pub volume: Com,
}

pub struct DevState {
    pub cl: Option<Client>,
    /// the device (client) format
    pub fmt: Vec<u8>,
    pub dw: Wfx,
    pub primary_fmt: Vec<u8>,
    pub prio: u32,
    pub buflen: u32,
    pub buffer: Vec<u8>,
    pub playpos: u32,
    pub pad: u32,
    pub stopped: bool,
    pub ac_frames: u32,
    /// the most `ac_frames` may grow to when the ring runs dry (the low-latency client); 0: fixed
    pub ac_max: u32,
    /// what the timing first gave `ac_frames`: it shrinks back towards this after a stable period
    pub ac_base: u32,
    pub ahead: AheadTrack,
    pub frag_frames: u32,
    pub sleep_ms: u32,
    pub writelead: u32,
    pub speakers: Speakers,
    pub listener: Listener,
    pub listener_recalc: bool,
    pub volpan: VolPan,
    pub voices: Vec<Option<Voice>>,
    pub dead: bool,
    #[cfg(target_arch = "x86")]
    job: Vec<mix::Src32>,
    mixed: Vec<(usize, u32)>,
    fire: Vec<usize>,
    /// voices with effects this pass (scratch, like `mixed`: no allocation per pass)
    fx: Vec<usize>,
    tmp: Vec<f32>,
}

impl DevState {
    /// A device's state before its first client: Wine's default primary format, stereo.
    fn new() -> DevState {
        let speaker_config = speaker_combined(DSSPEAKER_STEREO, DSSPEAKER_GEOMETRY_WIDE);
        let pf = default_primary_format();
        DevState {
            cl: None,
            fmt: Vec::new(),
            // SAFETY: a 40-byte format.
            dw: unsafe { Wfx::read(pf.as_ptr()) },
            primary_fmt: pf,
            prio: DSSCL_NORMAL,
            buflen: HEL_BUFLEN,
            buffer: Vec::new(),
            playpos: 0,
            pad: 0,
            stopped: true,
            ac_frames: 0,
            ac_max: 0,
            ac_base: 0,
            ahead: AheadTrack::default(),
            frag_frames: 0,
            sleep_ms: 25,
            writelead: 0,
            speakers: Speakers::parse(speaker_config),
            listener: Listener::default(),
            listener_recalc: false,
            volpan: VolPan::default(),
            voices: Vec::new(),
            dead: false,
            #[cfg(target_arch = "x86")]
            job: Vec::new(),
            mixed: Vec::new(),
            fire: Vec::new(),
            fx: Vec::new(),
            tmp: Vec::new(),
        }
    }
    pub fn dev_rate(&self) -> u32 {
        self.dw.rate
    }
    pub fn dev_ch(&self) -> usize {
        usize::from(self.dw.channels).max(1)
    }
    pub fn voice(&mut self, id: usize) -> &mut Voice {
        self.voices[id].as_mut().expect("live voice")
    }
    pub fn recalc_all(&mut self) {
        let (r, c) = (self.dev_rate(), self.dev_ch());
        for v in self.voices.iter_mut().flatten() {
            v.recalc(r, c);
        }
    }
    pub fn add_voice(&mut self, v: Voice) -> usize {
        if let Some(i) = self.voices.iter().position(Option::is_none) {
            self.voices[i] = Some(v);
            i
        } else {
            self.voices.push(Some(v));
            self.voices.len() - 1
        }
    }
}

pub struct Device {
    users: AtomicU32,
    pub mmdevice: Com,
    pub event: Event,
    pub st: Mutex<DevState>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    quit: AtomicBool,
    mta: AtomicPtr<c_void>,
    /// the primary buffer object (com.rs), made on first request
    pub primary: AtomicPtr<c_void>,
}

/// The COM apartment dsound's enumerator calls need on the calling thread (Wine: CoInitialize,
/// undone when the call is over if it took).
struct ComInit(bool);
impl ComInit {
    fn new() -> ComInit {
        // SAFETY: plain COM initialisation of the calling thread.
        ComInit(unsafe { CoInitialize(null_mut()) } >= 0)
    }
}
impl Drop for ComInit {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful CoInitialize above.
            unsafe { CoUninitialize() };
        }
    }
}

type FnEnum = unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> HRESULT;
type FnU32Out = unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT;
type FnItem = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT;
type FnOpenStore = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT;
type FnGetValue =
    unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *mut PROPVARIANT) -> HRESULT;
type FnActivate = unsafe extern "system" fn(
    *mut c_void,
    *const GUID,
    u32,
    *mut c_void,
    *mut *mut c_void,
) -> HRESULT;

fn enumerator() -> Result<Com, HRESULT> {
    let mut p = null_mut();
    // SAFETY: plain CoCreateInstance with an out pointer.
    let hr = unsafe {
        CoCreateInstance(
            &CLSID_MMDEVICEENUMERATOR,
            null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IMMDEVICEENUMERATOR,
            &mut p,
        )
    };
    if hr < 0 || p.is_null() {
        Err(hr)
    } else {
        Ok(Com(p))
    }
}

fn prop(dev: &Com, key: &PROPERTYKEY) -> Option<PROPVARIANT> {
    let mut ps = null_mut();
    // SAFETY: IMMDevice::OpenPropertyStore (slot 4).
    let hr = unsafe { dev.call::<FnOpenStore>(4)(dev.raw(), STGM_READ, &mut ps) };
    if hr < 0 || ps.is_null() {
        return None;
    }
    let ps = Com(ps);
    let mut pv = PROPVARIANT {
        vt: 0,
        r: [0; 3],
        val: [0; 2],
    };
    // SAFETY: IPropertyStore::GetValue (slot 5).
    let hr = unsafe { ps.call::<FnGetValue>(5)(ps.raw(), key, &mut pv) };
    (hr >= 0).then_some(pv)
}

/// An endpoint's dsound GUID (PKEY_AudioEndpoint_GUID, a string).
fn endpoint_guid(dev: &Com) -> Option<GUID> {
    let mut pv = prop(dev, &PKEY_AUDIOENDPOINT_GUID)?;
    let mut g = GUID_NULL;
    if pv.vt == VT_LPWSTR && pv.val[0] != 0 {
        // SAFETY: a VT_LPWSTR value is a NUL-terminated string.
        unsafe { CLSIDFromString(pv.val[0] as *const u16, &mut g) };
    }
    // SAFETY: a value GetValue filled.
    unsafe { PropVariantClear(&mut pv) };
    Some(g)
}

fn physical_speakers(dev: &Com) -> Option<u32> {
    let mut pv = prop(dev, &PKEY_AUDIOENDPOINT_PHYSICALSPEAKERS)?;
    let r = (pv.vt == VT_UI4).then_some(pv.val[0] as u32);
    // SAFETY: a value GetValue filled.
    unsafe { PropVariantClear(&mut pv) };
    r
}

/// GetDeviceID for playback: the default endpoints' GUIDs, others unchanged.
fn device_id(src: &GUID) -> Result<GUID, HRESULT> {
    let role = if *src == DSDEVID_DEFAULTPLAYBACK {
        E_MULTIMEDIA
    } else if *src == DSDEVID_DEFAULTVOICEPLAYBACK {
        E_COMMUNICATIONS
    } else {
        return Ok(*src);
    };
    let _ci = ComInit::new();
    let en = enumerator()?;
    let mut d = null_mut();
    // SAFETY: IMMDeviceEnumerator::GetDefaultAudioEndpoint (slot 4).
    let hr = unsafe { en.call::<FnEnum>(4)(en.raw(), E_RENDER, role, &mut d) };
    if hr < 0 || d.is_null() {
        return Err(DSERR_NODRIVER);
    }
    endpoint_guid(&Com(d)).ok_or(E_FAIL)
}

/// The active render endpoint whose GUID is `tgt` (get_mmdevice).
fn find_endpoint(tgt: &GUID) -> Result<Com, HRESULT> {
    let _ci = ComInit::new();
    let en = enumerator()?;
    let mut coll = null_mut();
    // SAFETY: IMMDeviceEnumerator::EnumAudioEndpoints (slot 3).
    let hr = unsafe { en.call::<FnEnum>(3)(en.raw(), E_RENDER, DEVICE_STATE_ACTIVE, &mut coll) };
    if hr < 0 || coll.is_null() {
        return Err(hr);
    }
    let coll = Com(coll);
    let mut n = 0u32;
    // SAFETY: IMMDeviceCollection::GetCount (slot 3).
    let hr = unsafe { coll.call::<FnU32Out>(3)(coll.raw(), &mut n) };
    if hr < 0 {
        return Err(hr);
    }
    for i in 0..n {
        let mut d = null_mut();
        // SAFETY: IMMDeviceCollection::Item (slot 4).
        if unsafe { coll.call::<FnItem>(4)(coll.raw(), i, &mut d) } < 0 || d.is_null() {
            continue;
        }
        let d = Com(d);
        if endpoint_guid(&d) == Some(*tgt) {
            return Ok(d);
        }
    }
    Err(DSERR_INVALIDPARAM)
}

impl Device {
    /// DirectSoundDevice_Initialize: a new device for `guid`, or an error. Never shared between
    /// IDirectSound objects (Wine 11.18; Wine's dsound tests test_primary_independent).
    pub fn open(guid: Option<GUID>) -> Result<Arc<Device>, HRESULT> {
        let mut g = guid.unwrap_or(GUID_NULL);
        if g == GUID_NULL {
            g = DSDEVID_DEFAULTPLAYBACK;
        }
        if g == DSDEVID_DEFAULTCAPTURE || g == DSDEVID_DEFAULTVOICECAPTURE {
            return Err(DSERR_NODRIVER);
        }
        let dg = device_id(&g)?;
        let mmdevice = find_endpoint(&dg)?;
        let event = Event::new().ok_or(DSERR_OUTOFMEMORY)?;
        let st = DevState::new();
        let dev = Arc::new(Device {
            users: AtomicU32::new(1),
            mmdevice,
            event,
            st: Mutex::new(st),
            thread: Mutex::new(None),
            quit: AtomicBool::new(false),
            mta: AtomicPtr::new(null_mut()),
            primary: AtomicPtr::new(null_mut()),
        });
        {
            let mut st = lock(&dev.st);
            let hr = dev.reopen(&mut st, false);
            if hr < 0 {
                return Err(hr);
            }
        }
        let mut cookie = null_mut();
        // SAFETY: an out pointer for the cookie.
        if unsafe { CoIncrementMTAUsage(&mut cookie) } >= 0 {
            dev.mta.store(cookie, Ordering::Release);
        }
        let d2 = dev.clone();
        let th = std::thread::Builder::new()
            .name("vmmate_dsound_mixer".into())
            .spawn(move || d2.mixer_thread())
            .map_err(|_| DSERR_OUTOFMEMORY)?;
        *lock(&dev.thread) = Some(th);
        Ok(dev)
    }

    /// One IDirectSound less; the last one stops the mixer and the stream (DirectSoundDevice_Release).
    pub fn release_user(self: &Arc<Device>) {
        if self.users.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        self.quit.store(true, Ordering::Release);
        self.event.set();
        if let Some(t) = lock(&self.thread).take() {
            let _ = t.join();
        }
        let cookie = self.mta.swap(null_mut(), Ordering::AcqRel);
        if !cookie.is_null() {
            // SAFETY: the cookie CoIncrementMTAUsage gave, given back once.
            unsafe { CoDecrementMTAUsage(cookie) };
        }
        let mut st = lock(&self.st);
        st.dead = true;
        for v in st.voices.iter_mut().flatten() {
            v.state = STATE_STOPPED;
        }
        if let Some(cl) = st.cl.take() {
            type FnStop = unsafe extern "system" fn(*mut c_void) -> HRESULT;
            // SAFETY: IAudioClient::Stop (slot 11).
            unsafe { cl.client.call::<FnStop>(11)(cl.client.raw()) };
        }
    }

    fn mixer_thread(self: Arc<Device>) {
        // SAFETY: the current thread's pseudo handle.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
        while !self.quit.load(Ordering::Acquire) {
            let ms = lock(&self.st).sleep_ms;
            self.event.wait(ms);
            if self.quit.load(Ordering::Acquire) {
                break;
            }
            self.perform_mix();
        }
    }

    /// DSOUND_WaveFormat: the client format for the mixer (float, the endpoint's rate, at most
    /// the speaker layout's channels) or, for DSSCL_WRITEPRIMARY, the primary's format.
    fn wave_format(
        &self,
        st: &mut DevState,
        client: &Com,
        forcewave: bool,
    ) -> Result<Vec<u8>, HRESULT> {
        if !forcewave {
            type FnMix = unsafe extern "system" fn(*mut c_void, *mut *mut u8) -> HRESULT;
            let mut p = null_mut();
            // SAFETY: IAudioClient::GetMixFormat (slot 8).
            let hr = unsafe { client.call::<FnMix>(8)(client.raw(), &mut p) };
            if hr < 0 || p.is_null() {
                return Err(hr);
            }
            // SAFETY: a mix format mmdevapi allocated (WAVEFORMATEXTENSIBLE).
            let m = unsafe { Wfx::read(p) };
            // SAFETY: freed once, as mmdevapi allocated it.
            unsafe { CoTaskMemFree(p as *mut c_void) };
            let mut ch = m.channels;
            let mut mask = m.mask;
            if usize::from(ch) < st.speakers.count {
                let cfg = find_speaker_config(physical_speakers(&self.mmdevice), u32::from(ch));
                st.speakers = Speakers::parse(cfg);
            } else if usize::from(ch) > st.speakers.count {
                ch = st.speakers.count as u16;
                mask = speaker_mask(st.speakers.config);
            }
            return Ok(wfx_ext(ch, m.rate, 32, 32, mask, SUBTYPE_FLOAT));
        }
        // SAFETY: primary_fmt is a whole WAVEFORMATEX copy.
        let p = unsafe { Wfx::read(st.primary_fmt.as_ptr()) };
        if p.tag == WAVE_FORMAT_PCM || p.tag == WAVE_FORMAT_IEEE_FLOAT {
            let float = p.tag == WAVE_FORMAT_IEEE_FLOAT;
            let bits = if float { 32 } else { p.bits };
            let mut v = wfx_ext(
                p.channels,
                p.rate,
                p.bits,
                bits,
                0,
                if float { SUBTYPE_FLOAT } else { SUBTYPE_PCM },
            );
            v[14..16].copy_from_slice(&bits.to_le_bytes());
            Ok(v)
        } else {
            Ok(st.primary_fmt.clone())
        }
    }

    /// DSOUND_ReopenDevice: a new client in the mixer's (or WRITEPRIMARY's) format.
    pub fn reopen(&self, st: &mut DevState, forcewave: bool) -> HRESULT {
        let old_speakers = st.speakers;
        let mut c = null_mut();
        // SAFETY: IMMDevice::Activate (slot 3).
        let hr = unsafe {
            self.mmdevice.call::<FnActivate>(3)(
                self.mmdevice.raw(),
                &IID_IAUDIOCLIENT,
                CLSCTX_INPROC_SERVER,
                null_mut(),
                &mut c,
            )
        };
        if hr < 0 || c.is_null() {
            return hr;
        }
        let client = Com(c);
        let wfx = match self.wave_format(st, &client, forcewave) {
            Ok(w) => w,
            Err(hr) => return hr,
        };
        let fail = |st: &mut DevState, hr: HRESULT| {
            st.speakers = old_speakers;
            hr
        };
        type FnInit = unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            i64,
            i64,
            *const u8,
            *const GUID,
        ) -> HRESULT;
        let flags = AUDCLNT_STREAMFLAGS_NOPERSIST
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
        // SAFETY: wfx is a whole format.
        let low_frames = lowlat_period_frames(unsafe { Wfx::read(wfx.as_ptr()) }.rate);
        let low = lowlat() && init_low_latency(&client, flags, low_frames, wfx.as_ptr());
        if !low {
            // SAFETY: IAudioClient::Initialize (slot 3), the format is a whole
            // WAVEFORMATEX(TENSIBLE).
            let hr = unsafe {
                client.call::<FnInit>(3)(
                    client.raw(),
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    800_000,
                    0,
                    wfx.as_ptr(),
                    std::ptr::null(),
                )
            };
            if hr < 0 {
                return fail(st, hr);
            }
        }
        type FnHandle = unsafe extern "system" fn(*mut c_void, HANDLE) -> HRESULT;
        // SAFETY: IAudioClient::SetEventHandle (slot 13).
        let hr = unsafe { client.call::<FnHandle>(13)(client.raw(), self.event.0) };
        if hr < 0 {
            return fail(st, hr);
        }
        type FnSvc =
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
        let svc = |iid: &GUID| {
            let mut p = null_mut();
            // SAFETY: IAudioClient::GetService (slot 14).
            let hr = unsafe { client.call::<FnSvc>(14)(client.raw(), iid, &mut p) };
            if hr < 0 || p.is_null() {
                Err(hr)
            } else {
                Ok(Com(p))
            }
        };
        let render = match svc(&IID_IAUDIORENDERCLIENT) {
            Ok(r) => r,
            Err(hr) => return fail(st, hr),
        };
        let volume = match svc(&IID_IAUDIOSTREAMVOLUME) {
            Ok(r) => r,
            Err(hr) => return fail(st, hr),
        };
        type FnStart = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        // SAFETY: IAudioClient::Start (slot 10).
        let hr = unsafe { client.call::<FnStart>(10)(client.raw()) };
        if hr < 0 {
            return fail(st, hr);
        }
        type FnLat = unsafe extern "system" fn(*mut c_void, *mut i64) -> HRESULT;
        let mut period = 0i64;
        // SAFETY: IAudioClient::GetStreamLatency (slot 5).
        let hr = unsafe { client.call::<FnLat>(5)(client.raw(), &mut period) };
        if hr < 0 {
            return fail(st, hr);
        }
        let mut acbuf = 0u32;
        // SAFETY: IAudioClient::GetBufferSize (slot 4).
        let hr = unsafe { client.call::<FnU32Out>(4)(client.raw(), &mut acbuf) };
        if hr < 0 {
            return fail(st, hr);
        }
        // SAFETY: wfx is a whole format.
        let w = unsafe { Wfx::read(wfx.as_ptr()) };
        let timing = if low {
            lowlat_timing(w.rate, low_frames, acbuf)
        } else {
            classic_timing(w.rate, period, acbuf)
        };
        let (frag, aclen) = (timing.frag_frames, timing.ac_frames);
        // DSOUND_PrimaryOpen
        let block = u32::from(w.block).max(1);
        let mut new_buflen = st.buflen - st.buflen % block;
        let float = w.is_float();
        if forcewave || !float {
            if !forcewave {
                new_buflen = aclen * u32::from(w.channels) * 4;
            }
            st.buffer = vec![if w.bits == 8 { 128 } else { 0 }; new_buflen as usize];
        } else {
            st.buffer = Vec::new();
        }
        st.buflen = new_buflen.max(1);
        st.fmt = wfx;
        st.dw = w;
        st.writelead = (w.rate / 100) * block;
        st.playpos = 0;
        st.recalc_all();
        // DSOUND_ReleaseDevice of the old client
        if st.cl.is_some() {
            st.cl = None;
            if st.pad != 0 {
                st.playpos = (st.playpos + st.pad) % st.buflen;
                st.pad = 0;
            }
        }
        st.cl = Some(Client {
            client,
            render,
            volume,
        });
        st.frag_frames = frag;
        st.ac_frames = aclen;
        st.ac_base = aclen;
        st.ahead = AheadTrack::default();
        // not while a raw primary buffer of `aclen` mirrors the client
        st.ac_max = if low && st.buffer.is_empty() {
            acbuf
        } else {
            0
        };
        st.sleep_ms = timing.sleep_ms;
        DS_OK
    }

    /// GetCurrentPadding, in frames.
    pub fn padding(st: &DevState) -> Result<u32, HRESULT> {
        let Some(cl) = st.cl.as_ref() else {
            return Ok(0);
        };
        let mut pad = 0u32;
        // SAFETY: IAudioClient::GetCurrentPadding (slot 6).
        let hr = unsafe { cl.client.call::<FnU32Out>(6)(cl.client.raw(), &mut pad) };
        if hr < 0 { Err(hr) } else { Ok(pad) }
    }

    /// DSOUND_PerformMix.
    fn perform_mix(&self) {
        let mut guard = lock(&self.st);
        let st = &mut *guard;
        if st.dead {
            return;
        }
        let Ok(pad_frames) = Device::padding(st) else {
            return;
        };
        let Some(cl) = st.cl.as_ref() else { return };
        let render = cl.render.raw();
        let block = u32::from(st.dw.block).max(1);
        let pad_bytes = pad_frames * block;
        st.ac_frames = adapt_ahead(
            st.ac_frames,
            st.frag_frames,
            st.ac_base,
            st.ac_max,
            st.pad,
            pad_frames,
            &mut st.ahead,
        );
        st.playpos = (st.playpos.wrapping_add(st.pad).wrapping_sub(pad_bytes)) % st.buflen;
        st.pad = pad_bytes;
        let mut frames = st.ac_frames.saturating_sub(pad_frames);
        if frames == 0 {
            return;
        }
        frames = frames.min(st.frag_frames * 3);
        type FnGet = unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> HRESULT;
        type FnRel = unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT;
        if st.prio != DSSCL_WRITEPRIMARY {
            let mut p = null_mut();
            // SAFETY: IAudioRenderClient::GetBuffer (slot 3).
            if unsafe { slot::<FnGet>(render, 3)(render, frames, &mut p) } < 0 || p.is_null() {
                return;
            }
            let n = (frames * block) as usize;
            // SAFETY: GetBuffer handed frames * block writable bytes.
            unsafe { std::ptr::write_bytes(p, if st.dw.bits == 8 { 128 } else { 0 }, n) };
            if st.dw.is_float() && st.dw.bits == 32 {
                // SAFETY: as above; float frames (4-byte aligned from mmdevapi).
                let out = unsafe { std::slice::from_raw_parts_mut(p as *mut f32, n / 4) };
                mix_to_primary(st, out);
            }
            // SAFETY: IAudioRenderClient::ReleaseBuffer (slot 4).
            unsafe { slot::<FnRel>(render, 4)(render, frames, 0) };
            st.pad += frames * block;
        } else if !st.stopped && !st.buffer.is_empty() {
            let writepos = (st.playpos + pad_bytes) % st.buflen;
            let bytes = (frames * block).min(st.buflen);
            let queue = |from: u32, len: u32, st: &mut DevState| {
                let f = len / block;
                if f == 0 {
                    return;
                }
                let mut p = null_mut();
                // SAFETY: IAudioRenderClient::GetBuffer.
                if unsafe { slot::<FnGet>(render, 3)(render, f, &mut p) } < 0 || p.is_null() {
                    return;
                }
                // SAFETY: from + len <= buflen; GetBuffer handed f * block bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        st.buffer.as_ptr().add(from as usize),
                        p,
                        (f * block) as usize,
                    )
                };
                // SAFETY: IAudioRenderClient::ReleaseBuffer.
                unsafe { slot::<FnRel>(render, 4)(render, f, 0) };
                st.pad += f * block;
            };
            if writepos + bytes > st.buflen {
                queue(writepos, st.buflen - writepos, st);
                queue(0, writepos + bytes - st.buflen, st);
            } else {
                queue(writepos, bytes, st);
            }
        }
    }
}

/// IAudioClient3::InitializeSharedAudioStream on a fresh client at `frames` a period. False leaves
/// the client uninitialized, for the classic Initialize.
fn init_low_latency(client: &Com, flags: u32, frames: u32, wfx: *const u8) -> bool {
    type FnInit3 =
        unsafe extern "system" fn(*mut c_void, u32, u32, *const u8, *const GUID) -> HRESULT;
    let Ok(c3) = client.qi(&IID_IAUDIOCLIENT3) else {
        return false;
    };
    // SAFETY: IAudioClient3::InitializeSharedAudioStream (slot 20: IAudioClient ends at 14,
    // IAudioClient2 adds 3, IAudioClient3 3 more), a whole format from the caller.
    unsafe { c3.call::<FnInit3>(20)(c3.raw(), flags, frames, wfx, std::ptr::null()) >= 0 }
}

impl Drop for Device {
    fn drop(&mut self) {
        let p = self.primary.swap(null_mut(), Ordering::AcqRel);
        if !p.is_null() {
            crate::com::primary_orphaned(p);
        }
    }
}

/// The i386 kernel entry: an export of this DLL (`vmmate_dsound_mix`), which VMMate's x86
/// emulator binds to the same kernel built natively (vmmate-xtajit, ndll.rs `Kind::DsMix`).
/// Unbound (another emulator, a hook on it) it runs here, translated.
///
/// # Safety
/// `job` is a valid [`mix::Job32`] (checked again before use).
#[cfg(target_arch = "x86")]
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn vmmate_dsound_mix(job: *mut mix::Job32) -> u32 {
    // SAFETY: the caller's contract.
    unsafe { mix::run_job32(job) }
}

/// The kernel entry called through its address (never inlined or specialised, so every call
/// reaches the export the emulator binds).
#[cfg(target_arch = "x86")]
static MIX_ENTRY: unsafe extern "C" fn(*mut mix::Job32) -> u32 = vmmate_dsound_mix;

/// DSOUND_MixToPrimary: every playing voice into `out` (the device's float frames), then states
/// and notifications.
fn mix_to_primary(st: &mut DevState, out: &mut [f32]) {
    let out_ch = st.dev_ch();
    let frames = out.len() / out_ch;
    st.mixed.clear();
    st.fx.clear();
    for (i, v) in st.voices.iter_mut().enumerate() {
        let Some(v) = v else { continue };
        if v.buflen == 0 || v.state == STATE_STOPPED {
            continue;
        }
        if v.state == STATE_STARTING {
            v.state = STATE_PLAYING;
        }
        if v.playflags & DSBPLAY_LOOPING != 0 {
            v.mv.flags |= mix::FLAG_LOOP;
        } else {
            v.mv.flags &= !mix::FLAG_LOOP;
        }
        st.mixed.push((i, v.pos()));
        if !v.filters.is_empty() {
            st.fx.push(i);
        }
    }
    #[cfg(target_arch = "x86")]
    {
        st.job.clear();
        for &(i, _) in &st.mixed {
            let v = st.voices[i].as_ref().expect("live voice");
            if v.filters.is_empty() {
                st.job.push(mix::Src32 {
                    mem: v.mem.ptr() as usize as u32,
                    v: v.mv,
                });
            }
        }
        if !st.job.is_empty() {
            let mut job = mix::Job32 {
                magic: mix::JOB_MAGIC,
                out: out.as_mut_ptr() as usize as u32,
                frames: frames as u32,
                out_ch: out_ch as u32,
                nsrc: st.job.len() as u32,
                srcs: st.job.as_mut_ptr() as usize as u32,
            };
            // SAFETY: a volatile read of the entry's address (opaque to the optimiser).
            let f = unsafe { std::ptr::read_volatile(&MIX_ENTRY) };
            // SAFETY: the job's buffers are live under the device lock.
            unsafe { f(&mut job) };
            let mut k = 0;
            for &(i, _) in &st.mixed {
                let v = st.voices[i].as_mut().expect("live voice");
                if v.filters.is_empty() {
                    v.mv = st.job[k].v;
                    k += 1;
                }
            }
        }
    }
    #[cfg(not(target_arch = "x86"))]
    for &(i, _) in &st.mixed {
        let v = st.voices[i].as_mut().expect("live voice");
        if v.filters.is_empty() {
            // SAFETY: the voice's memory is live (held by the voice), the voice valid.
            unsafe { mix::mix_voice(v.mem.ptr(), &mut v.mv, out, out_ch) };
        }
    }
    let fx = std::mem::take(&mut st.fx);
    for &i in &fx {
        mix_with_effects(st, i, out, frames, out_ch);
    }
    st.fx = fx;
    // states and notifications
    st.fire.clear();
    for k in 0..st.mixed.len() {
        let (i, mut old) = st.mixed[k];
        let v = st.voices[i].as_mut().expect("live voice");
        if v.mv.ended != 0 {
            v.state = STATE_STOPPED;
        }
        if v.flags & DSBCAPS_CTRLPOSITIONNOTIFY != 0 && !v.notifies.is_empty() {
            if let Some(from) = v.notify_from.take() {
                old = from;
            }
            let new = v.pos();
            let mut len = if new >= old {
                new - old
            } else {
                v.buflen + new - old
            };
            // Low-latency passes need not end on the buffer's end: a one-shot buffer left with
            // less than a pass to play ends in the next one. Its tail's notifications wait for
            // that pass, so an application woken by one sees the buffer stopped, as on Windows
            // (Wine's dsound test dsound.c:1779: an event 4 bytes before the end, then status 0).
            if lowlat()
                && v.state != STATE_STOPPED
                && v.playflags & DSBPLAY_LOOPING == 0
                && let Some(hold) = notify_hold(old, new, len, v.buflen)
            {
                len = hold - old;
                v.notify_from = Some(hold);
            }
            let (notifies, fire) = (&v.notifies, &mut st.fire);
            notify_events(
                notifies.len(),
                |j| notifies[j].0,
                old,
                len,
                v.buflen,
                v.state == STATE_STOPPED,
                |j| fire.push(notifies[j].1),
            );
        }
    }
    for &h in &st.fire {
        // SAFETY: an event handle the app registered (Wine signals it the same way).
        unsafe { SetEvent(h as HANDLE) };
    }
}

/// A voice with effects. On the buffer's own format (`fxw`): its source frames run through its
/// DMOs in its window, then it is mixed from there (vmmate-dsmix fx). Otherwise: mixed alone into a
/// scratch, run through its DMOs in place, then added.
fn mix_with_effects(st: &mut DevState, i: usize, out: &mut [f32], frames: usize, out_ch: usize) {
    let v = st.voices[i].as_mut().expect("live voice");
    if let Some(w) = &mut v.fxw {
        let filters = &v.filters;
        // SAFETY: the voice's memory is live, the voice valid, the window made for its block.
        unsafe {
            mix::fx::mix_voice_fx(v.mem.ptr(), &mut v.mv, w, out, out_ch, &mut |s| {
                run_filters(filters, s)
            })
        };
        return;
    }
    let mut tmp = std::mem::take(&mut st.tmp);
    tmp.clear();
    tmp.resize(frames * out_ch, 0.0);
    let v = st.voices[i].as_mut().expect("live voice");
    // SAFETY: the voice's memory is live, the voice valid.
    unsafe { mix::mix_voice(v.mem.ptr(), &mut v.mv, &mut tmp, out_ch) };
    // SAFETY: the scratch's floats as bytes (f32 has no invalid bit patterns).
    run_filters(&v.filters, unsafe {
        std::slice::from_raw_parts_mut(tmp.as_mut_ptr().cast::<u8>(), tmp.len() * 4)
    });
    for (o, t) in out.iter_mut().zip(&tmp) {
        *o += *t;
    }
    st.tmp = tmp;
}

/// IMediaObjectInPlace::Process of every filter on `data`, in order, as Wine's filter_samples: no
/// time stamp, DMO_INPLACE_NORMAL, the result ignored (a DMO may answer S_FALSE).
fn run_filters(filters: &[Filter], data: &mut [u8]) {
    type FnProc = unsafe extern "system" fn(*mut c_void, u32, *mut u8, i64, u32) -> HRESULT;
    for f in filters {
        if let Some(ip) = &f.inplace {
            // SAFETY: IMediaObjectInPlace::Process (slot 3) on our scratch, `data.len()` bytes.
            unsafe { ip.call::<FnProc>(3)(ip.raw(), data.len() as u32, data.as_mut_ptr(), 0, 0) };
        }
    }
}

/// The window for a voice's effects on its own format: sized for the largest period at its step
/// (three fragments, or 1440 frames before the first client), raised or lowered by
/// [`mix::fx::Window::new`]; a longer period makes more, smaller Process calls. None: out of memory.
pub fn fx_window(v: &Voice, frag_frames: u32) -> Option<mix::fx::Window> {
    let period = if frag_frames == 0 {
        1440
    } else {
        frag_frames as usize * 3
    };
    let frames = period
        .saturating_mul(v.mv.step_int as usize + 1)
        .saturating_add(mix::TAPS + 2);
    mix::fx::Window::try_new(v.mv.block, frames)
}

/// The DMO media type's sample size and format size for a buffer's own format, as Wine's SetFX
/// (dsound/buffer.c:741-749): nBlockAlign, and the WAVEFORMATEX plus cbSize unless the tag is PCM.
pub fn fx_buffer_type(w: &Wfx) -> (u32, u32) {
    let extra = if w.tag == WAVE_FORMAT_PCM {
        0
    } else {
        u32::from(w.cb)
    };
    (u32::from(w.block), 18 + extra)
}

/// A switch on by default since the all-on build (docs/release/all-on-switches.md): on unless
/// exactly `0`, its kill switch.
fn on_unless_0(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Whether SetFX runs effects on the buffer's own format (VMMATE_DSOUND_FX, read once, on unless
/// `0`; `0`: on the mixed float stream).
pub fn fx_own() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| on_unless_0(env("VMMATE_DSOUND_FX").as_deref()))
}

/// A fresh voice for a buffer description (secondarybuffer_create's state).
pub fn new_voice(mem: Arc<BufMem>, wfx: Vec<u8>, flags: u32, buflen: u32, st: &DevState) -> Voice {
    // SAFETY: wfx is a whole copied format.
    let w = unsafe { Wfx::read(wfx.as_ptr()) };
    let kind = w.kind();
    let in_ch = u32::from(w.channels).clamp(1, mix::MAX_CH as u32);
    let block = u32::from(w.block).max(in_ch * mix::kind_bytes(kind));
    let mut v = Voice {
        mem,
        w,
        wfx,
        flags,
        buflen,
        state: STATE_STOPPED,
        playflags: 0,
        mv: mix::Voice {
            buf_frames: (buflen / block).max(1),
            block,
            kind,
            in_ch,
            flags: 0,
            frame: 0,
            frac: 0,
            step_int: 1,
            step_frac: 0,
            ended: 0,
            gains: [0.0; mix::MAX_CH * mix::MAX_CH],
        },
        freq: w.rate,
        volpan: VolPan::default(),
        b3d: Buffer3d::default(),
        vol3d: 0,
        freq3d: w.rate,
        need_recalc: false,
        notifies: Vec::new(),
        notify_from: None,
        writelead: 0,
        filters: Vec::new(),
        fxw: None,
    };
    if flags & DSBCAPS_CTRL3D != 0 {
        v.calc3d(&st.listener, &st.speakers, st.dev_rate(), st.dev_ch());
    } else {
        v.volpan.recalc();
        v.recalc(st.dev_rate(), st.dev_ch());
    }
    v
}

/// The device format's channel count and rate for the primary's GetFrequency.
pub fn device_rate(st: &DevState) -> u32 {
    st.dev_rate()
}

/// Whether the low-latency client is on: VMMATE_AUDIO_LOWLAT not `0`, read once, on the Rust audio
/// engine (VMMATE_AUDIO=1), whose ring sizes follow the device's buffer.
pub fn lowlat() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| enabled() && on_unless_0(env("VMMATE_AUDIO_LOWLAT").as_deref()))
}

/// Whether mixing is opted in (VMMATE_AUDIO=1, read once).
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env("VMMATE_AUDIO").as_deref() == Some("1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn lowlat_and_fx_are_on_unless_exactly_0() {
        assert!(on_unless_0(None), "on since the all-on build");
        assert!(on_unless_0(Some("1")));
        assert!(!on_unless_0(Some("0")), "the kill switch");
    }

    /// An in-place DMO for the effects path: halves the samples, counts its calls.
    #[repr(C)]
    struct FxVtbl {
        qi: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        process: unsafe extern "system" fn(*mut c_void, u32, *mut u8, i64, u32) -> HRESULT,
    }
    #[repr(C)]
    struct FxObj {
        vt: &'static FxVtbl,
    }
    static FX_CALLS: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "system" fn fx_qi(
        _: *mut c_void,
        _: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: the caller's out pointer.
        unsafe { *out = null_mut() };
        -1
    }
    unsafe extern "system" fn fx_ref(_: *mut c_void) -> u32 {
        1
    }
    unsafe extern "system" fn fx_process(
        _: *mut c_void,
        bytes: u32,
        p: *mut u8,
        _: i64,
        _: u32,
    ) -> HRESULT {
        FX_CALLS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the mixer's scratch, `bytes` long, float samples.
        let v = unsafe { std::slice::from_raw_parts_mut(p as *mut f32, bytes as usize / 4) };
        for x in v {
            *x *= 0.5;
        }
        0
    }
    static FX_VT: FxVtbl = FxVtbl {
        qi: fx_qi,
        add_ref: fx_ref,
        release: fx_ref,
        process: fx_process,
    };
    static FX: FxObj = FxObj { vt: &FX_VT };

    fn fx_filter() -> Filter {
        let p = std::ptr::from_ref(&FX).cast_mut().cast::<c_void>();
        Filter {
            guid: GUID_NULL,
            obj: Com(p),
            inplace: Some(Com(p)),
        }
    }

    /// Once the scratch vectors have grown to what a period of passes needs, a mixer
    /// pass over looping voices that cross their position notifications, one with an effect,
    /// allocates nothing. Run on x86_64 only: the i686 job path (`st.job`) is in the same pass but
    /// its test binary does not link on Ubuntu's mingw, so that path has never run here.
    #[test]
    fn a_mixer_pass_allocates_nothing_after_warm_up() {
        let mut st = DevState::new();
        st.fmt = wfx_ext(2, 48000, 32, 32, 3, SUBTYPE_FLOAT);
        // SAFETY: a 40-byte format.
        st.dw = unsafe { Wfx::read(st.fmt.as_ptr()) };
        for (rate, flags, fx) in [
            (44100, DSBCAPS_CTRLPOSITIONNOTIFY, false),
            (48000, 0, false),
            (22050, DSBCAPS_CTRLPOSITIONNOTIFY, false),
            (32000, DSBCAPS_CTRLPOSITIONNOTIFY, true),
        ] {
            let buflen = 4096u32;
            let mem = BufMem::new(buflen as usize, 0x40).expect("buffer");
            let wfx = wfx_ext(2, rate, 16, 16, 3, SUBTYPE_PCM);
            let mut v = new_voice(mem, wfx, flags, buflen, &st);
            v.state = STATE_PLAYING;
            v.playflags = DSBPLAY_LOOPING;
            v.notifies = vec![
                (DSBPN_OFFSETSTOP, 0),
                (0, 0),
                (1024, 0),
                (2048, 0),
                (3072, 0),
            ];
            if fx {
                v.filters.push(fx_filter());
            }
            st.voices.push(Some(v));
        }
        let mut out = vec![0f32; 480 * 2];
        for _ in 0..32 {
            mix_to_primary(&mut st, &mut out);
        }
        let mut fired = 0;
        // the counter counts
        let before = crate::test_alloc::count();
        drop(std::hint::black_box(vec![0u8; 16]));
        assert!(crate::test_alloc::count() > before);
        let before = crate::test_alloc::count();
        let calls = FX_CALLS.load(Ordering::Relaxed);
        for _ in 0..64 {
            mix_to_primary(&mut st, &mut out);
            fired += st.fire.len();
        }
        assert_eq!(crate::test_alloc::count() - before, 0);
        assert!(fired > 0, "the notification path ran");
        assert_eq!(
            FX_CALLS.load(Ordering::Relaxed) - calls,
            64,
            "the effects path ran"
        );
        assert!(out.iter().any(|x| *x != 0.0), "the voices were mixed");
    }
    /// An in-place DMO shaped like Wine's dsound8 test DMO (8-bit PCM only, answers S_FALSE): records
    /// every byte it is given, then flips it.
    static PCM8_SEEN: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
    static PCM8_CALLS: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "system" fn pcm8_process(
        _: *mut c_void,
        bytes: u32,
        p: *mut u8,
        start: i64,
        flags: u32,
    ) -> HRESULT {
        assert_eq!((start, flags), (0, 0));
        PCM8_CALLS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the voice's window, `bytes` long, 8-bit frames.
        let v = unsafe { std::slice::from_raw_parts_mut(p, bytes as usize) };
        PCM8_SEEN.lock().unwrap().extend_from_slice(v);
        for x in v {
            *x ^= 0xff;
        }
        S_FALSE
    }
    static PCM8_VT: FxVtbl = FxVtbl {
        qi: fx_qi,
        add_ref: fx_ref,
        release: fx_ref,
        process: pcm8_process,
    };
    static PCM8: FxObj = FxObj { vt: &PCM8_VT };
    /// An in-place DMO that only counts its calls (its own counter: tests run in parallel).
    static CNT_CALLS: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "system" fn cnt_process(
        _: *mut c_void,
        _: u32,
        _: *mut u8,
        _: i64,
        _: u32,
    ) -> HRESULT {
        CNT_CALLS.fetch_add(1, Ordering::Relaxed);
        0
    }
    static CNT_VT: FxVtbl = FxVtbl {
        qi: fx_qi,
        add_ref: fx_ref,
        release: fx_ref,
        process: cnt_process,
    };
    static CNT: FxObj = FxObj { vt: &CNT_VT };

    /// Wine's SetFX media type for the buffer's own format (buffer.c:741-749): nBlockAlign, and
    /// cbSize past the WAVEFORMATEX only for tags other than PCM.
    #[test]
    fn fx_buffer_type_is_the_buffers_format() {
        // SAFETY: whole formats.
        let pcm = unsafe { Wfx::read(wfx_ext(1, 22050, 8, 8, 0, SUBTYPE_PCM).as_ptr()) };
        let mut w = wfx_ext(1, 22050, 8, 8, 0, SUBTYPE_PCM);
        w[0..2].copy_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
        // SAFETY: as above.
        let plain = unsafe { Wfx::read(w.as_ptr()) };
        assert_eq!(fx_buffer_type(&plain), (1, 18));
        assert_eq!(pcm.tag, WAVE_FORMAT_EXTENSIBLE);
        assert_eq!(fx_buffer_type(&pcm), (1, 40));
        // SAFETY: as above.
        let s16 = unsafe { Wfx::read(wfx_ext(2, 48000, 16, 16, 3, SUBTYPE_PCM).as_ptr()) };
        assert_eq!(fx_buffer_type(&s16), (4, 40));
    }

    /// Effects on the buffer's own format: an 8-bit mono 22 kHz looping buffer
    /// with the 8-bit-only DMO, through the device mixer at 48 kHz stereo. The DMO sees the buffer's
    /// own bytes, each source frame once and in order across loop wraps and a SetFrequency, and
    /// what it wrote is what is heard (silence in the buffer, the DMO's 0xff..: full-scale output).
    #[test]
    fn effects_on_the_buffers_own_format_see_each_frame_once() {
        let mut st = DevState::new();
        st.fmt = wfx_ext(2, 48000, 32, 32, 3, SUBTYPE_FLOAT);
        // SAFETY: a 40-byte format.
        st.dw = unsafe { Wfx::read(st.fmt.as_ptr()) };
        let buflen = 1000u32;
        let mem = BufMem::new(buflen as usize, 0).expect("buffer");
        // SAFETY: the buffer's buflen bytes.
        let bytes = unsafe { std::slice::from_raw_parts_mut(mem.ptr(), buflen as usize) };
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i * 7 % 251) as u8;
        }
        let pattern = bytes.to_vec();
        let wfx = wfx_ext(1, 22050, 8, 8, 0, SUBTYPE_PCM);
        let mut v = new_voice(mem, wfx, DSBCAPS_CTRLFX, buflen, &st);
        v.state = STATE_PLAYING;
        v.playflags = DSBPLAY_LOOPING;
        let p = std::ptr::from_ref(&PCM8).cast_mut().cast::<c_void>();
        v.filters.push(Filter {
            guid: GUID_NULL,
            obj: Com(p),
            inplace: Some(Com(p)),
        });
        v.fxw = fx_window(&v, 0);
        st.voices.push(Some(v));
        PCM8_SEEN.lock().unwrap().clear();
        let mut out = vec![0f32; 480 * 2];
        let mut consumed = 0u64;
        let mut heard = false;
        for pass in 0..40 {
            if pass == 20 {
                let v = st.voice(0);
                v.freq = 37000;
                v.recalc(48000, 2);
            }
            let v = st.voice(0);
            let before = (u64::from(v.mv.frame), u64::from(v.mv.frac));
            let step = v.mv.step();
            out.fill(0.0);
            mix_to_primary(&mut st, &mut out);
            heard |= out.iter().any(|x| *x != 0.0);
            consumed += (before.1 + 480 * step) >> 32;
            assert_eq!(
                u64::from(st.voice(0).mv.frame),
                (before.0 + ((before.1 + 480 * step) >> 32)) % 1000
            );
        }
        assert!(heard, "the effect's output is mixed");
        let seen = PCM8_SEEN.lock().unwrap().clone();
        let ahead = st.voice(0).fxw.as_ref().expect("window").frames() as u64;
        assert_eq!(
            seen.len() as u64,
            consumed + ahead,
            "each source frame once, plus the lookahead"
        );
        for (i, b) in seen.iter().enumerate() {
            assert_eq!(*b, pattern[i % 1000], "stream byte {i}");
        }
        assert!(PCM8_CALLS.load(Ordering::Relaxed) >= 40);
        // a position change starts a new stream at the new position
        PCM8_SEEN.lock().unwrap().clear();
        st.voice(0).set_pos(500);
        mix_to_primary(&mut st, &mut out);
        assert_eq!(PCM8_SEEN.lock().unwrap()[0], pattern[500]);
    }

    /// The own-format effects path allocates nothing on the mixer thread once warm (the window is
    /// made at SetFX), with periods longer than the window (several Process calls a period).
    #[test]
    fn own_format_effects_allocate_nothing_after_warm_up() {
        let mut st = DevState::new();
        st.fmt = wfx_ext(2, 48000, 32, 32, 3, SUBTYPE_FLOAT);
        // SAFETY: a 40-byte format.
        st.dw = unsafe { Wfx::read(st.fmt.as_ptr()) };
        for (rate, ch, bits) in [(22050, 1, 8), (48000, 2, 16), (96000, 2, 16)] {
            let buflen = 4096u32;
            let mem = BufMem::new(buflen as usize, 0x40).expect("buffer");
            let wfx = wfx_ext(ch, rate, bits, bits, 3, SUBTYPE_PCM);
            let mut v = new_voice(mem, wfx, DSBCAPS_CTRLFX, buflen, &st);
            v.state = STATE_PLAYING;
            v.playflags = DSBPLAY_LOOPING;
            let p = std::ptr::from_ref(&CNT).cast_mut().cast::<c_void>();
            v.filters.push(Filter {
                guid: GUID_NULL,
                obj: Com(p),
                inplace: Some(Com(p)),
            });
            v.fxw = Some(mix::fx::Window::new(v.mv.block, 0));
            st.voices.push(Some(v));
        }
        let mut out = vec![0f32; 1440 * 2];
        for _ in 0..8 {
            mix_to_primary(&mut st, &mut out);
        }
        let before = crate::test_alloc::count();
        let calls = CNT_CALLS.load(Ordering::Relaxed);
        for _ in 0..32 {
            mix_to_primary(&mut st, &mut out);
        }
        assert_eq!(crate::test_alloc::count() - before, 0);
        assert!(
            CNT_CALLS.load(Ordering::Relaxed) - calls > 32 * 3,
            "several Process calls a period"
        );
    }

    /// Wine 11.18 (its dsound tests' test_primary_independent): every
    /// DirectSoundCreate opens its own device, so two objects have independent primary buffers.
    /// Needs a playback endpoint (under Linux Wine: a PulseAudio server); skipped without one.
    #[test]
    fn every_open_is_its_own_device() {
        let (a, b) = match (Device::open(None), Device::open(None)) {
            (Ok(a), Ok(b)) => (a, b),
            (a, b) => {
                eprintln!("no playback device ({:?}, {:?}): skipped", a.err(), b.err());
                return;
            }
        };
        assert!(
            !Arc::ptr_eq(&a, &b),
            "a second open shares the first device"
        );
        a.release_user();
        b.release_user();
    }
}
