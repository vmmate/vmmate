// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsound/LICENSE)
// Ported from Wine's dlls/dsound/dsound.c, buffer.c, primary.c and sound3d.c:
// Copyright 1998 Marcus Meissner
// Copyright 1998 Rob Riggs
// Copyright 2000-2002 TransGaming Technologies, Inc.
// Copyright 2002-2003 Rok Mandeljc <rok.mandeljc@gimb.org>
// Copyright 2004 Robert Reif
// Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors.
//! The COM objects: IDirectSound(8), the primary buffer (IDirectSoundBuffer,
//! IDirectSound3DListener, IKsPropertySet), secondary buffers (IDirectSoundBuffer8,
//! IDirectSoundNotify, IDirectSound3DBuffer, IKsPropertySet) and the class factory of
//! CLSID_DirectSound / CLSID_DirectSound8. Reference counting per interface with an "interfaces
//! in use" count, as Wine's dsound (dsound.c, buffer.c, primary.c, sound3d.c), whose conformance
//! tests check the counts.
//!
//! Every object is `#[repr(C)]`, its interface pointers (vtable words) first: an interface
//! pointer is the address of its vtable word, the object is found by subtracting the word's
//! index. Mutable state lives in the device (device.rs) behind its mutex.

use crate::device::*;
use crate::logic::*;
use crate::sys::*;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// Live objects of this DLL (DllCanUnloadNow).
pub static LIVE: AtomicUsize = AtomicUsize::new(0);

const W: usize = std::mem::size_of::<usize>();

#[repr(C)]
pub struct Vt<const N: usize>(pub [*const (); N]);
// SAFETY: vtables are immutable tables of function addresses.
unsafe impl<const N: usize> Sync for Vt<N> {}

type P = *mut c_void;

/// The object behind interface pointer `this`, whose vtable word is at index `k`.
///
/// # Safety
/// `this` is that interface of a live `T`.
unsafe fn obj<'a, T>(this: P, k: usize) -> &'a T {
    // SAFETY: the caller's contract.
    unsafe { &*((this as *mut u8).sub(k * W) as *const T) }
}

/// The object behind interface `k` as a raw pointer (its allocation's provenance, from the
/// interface pointer): what a last Release frees, with no reference to the object alive.
fn obj_ptr<T>(this: P, k: usize) -> *mut T {
    (this as *mut u8).wrapping_sub(k * W) as *mut T
}

fn iface<T>(o: &T, k: usize) -> P {
    (o as *const T as *mut u8).wrapping_add(k * W) as P
}

/// Wine's capped_refcount_dec: never below 0.
fn capped_dec(r: &AtomicI32) -> i32 {
    let mut cur = r.load(Ordering::Acquire);
    loop {
        if cur == 0 {
            return 0;
        }
        match r.compare_exchange(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return cur - 1,
            Err(c) => cur = c,
        }
    }
}

fn add_ref(r: &AtomicI32, num: &AtomicI32) -> u32 {
    let n = r.fetch_add(1, Ordering::AcqRel) + 1;
    if n == 1 {
        num.fetch_add(1, Ordering::AcqRel);
    }
    n as u32
}

/// Release of one interface's count; true when the object is to be destroyed.
fn release(r: &AtomicI32, num: &AtomicI32) -> (u32, bool) {
    let n = r.fetch_sub(1, Ordering::AcqRel) - 1;
    let gone = n == 0 && num.fetch_sub(1, Ordering::AcqRel) == 1;
    (n as u32, gone)
}

unsafe fn put<T>(p: *mut T, v: T) {
    // SAFETY: the caller checked p.
    unsafe { p.write_unaligned(v) };
}

/// Writes an app's out value: DSERR_INVALIDPARAM for null (Windows' answer; Wine does not
/// check and faults), else the value and DS_OK.
///
/// # Safety
/// `p` is null or valid for a (possibly unaligned) write of a `T`.
unsafe fn put_out<T>(p: *mut T, v: T) -> HRESULT {
    if p.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: p is non-null and valid (the caller's contract).
    unsafe { put(p, v) };
    DS_OK
}

// =============================================================================================
// IDirectSound(8)

#[repr(C)]
pub struct DSound {
    unk: *const Vt<3>,
    ds: *const Vt<12>,
    r#ref: AtomicI32,
    refds: AtomicI32,
    num: AtomicI32,
    dev: Mutex<Option<Arc<Device>>>,
    has8: bool,
}

static DS_UNK_VT: Vt<3> = Vt([
    ds_unk_qi as *const (),
    ds_unk_addref as *const (),
    ds_unk_release as *const (),
]);
static DS_VT: Vt<12> = Vt([
    ds_qi as *const (),
    ds_addref as *const (),
    ds_release as *const (),
    ds_create_buffer as *const (),
    ds_get_caps as *const (),
    ds_duplicate as *const (),
    ds_set_coop as *const (),
    ds_compact as *const (),
    ds_get_speaker as *const (),
    ds_set_speaker as *const (),
    ds_initialize as *const (),
    ds_verify as *const (),
]);

/// Frees a DSound whose last interface reference is gone.
///
/// # Safety
/// `p` is the object (Box::into_raw in ds_create, reached through [`obj_ptr`]); no reference to
/// it is used after this call.
unsafe fn ds_destroy(p: *mut DSound) {
    {
        // SAFETY: live until the drop below.
        let d = unsafe { &*p };
        if let Some(dev) = lock(&d.dev).take() {
            dev.release_user();
        }
    }
    // SAFETY: the caller's contract; the reference above is gone.
    drop(unsafe { Box::from_raw(p) });
    LIVE.fetch_sub(1, Ordering::AcqRel);
}

/// IDirectSoundImpl_Create: an uninitialised IDirectSound(8) queried for `riid`.
pub fn ds_create(riid: &GUID, out: *mut P, has8: bool) -> HRESULT {
    // SAFETY: the caller checked out.
    unsafe { *out = null_mut() };
    let b = Box::new(DSound {
        unk: &DS_UNK_VT,
        ds: &DS_VT,
        r#ref: AtomicI32::new(1),
        refds: AtomicI32::new(0),
        num: AtomicI32::new(1),
        dev: Mutex::new(None),
        has8,
    });
    LIVE.fetch_add(1, Ordering::AcqRel);
    let p = Box::into_raw(b);
    // SAFETY: p is live; slot 0 is the inner IUnknown.
    unsafe {
        let hr = ds_unk_qi(p as P, riid, out);
        ds_unk_release(p as P);
        hr
    }
}

unsafe extern "system" fn ds_unk_qi(this: P, riid: *const GUID, out: *mut P) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: this is the inner IUnknown of a live DSound.
    let d: &DSound = unsafe { obj(this, 0) };
    // SAFETY: out checked; riid from the caller.
    unsafe {
        *out = null_mut();
        let Some(r) = riid.as_ref() else {
            return E_INVALIDARG;
        };
        if *r == IID_IUNKNOWN {
            *out = iface(d, 0);
            ds_unk_addref(*out);
        } else if *r == IID_IDIRECTSOUND || (*r == IID_IDIRECTSOUND8 && d.has8) {
            *out = iface(d, 1);
            ds_addref(*out);
        } else {
            return E_NOINTERFACE;
        }
    }
    DS_OK
}
unsafe extern "system" fn ds_unk_addref(this: P) -> u32 {
    // SAFETY: as ds_unk_qi.
    let d: &DSound = unsafe { obj(this, 0) };
    add_ref(&d.r#ref, &d.num)
}
unsafe extern "system" fn ds_unk_release(this: P) -> u32 {
    // SAFETY: as ds_unk_qi.
    let d: &DSound = unsafe { obj(this, 0) };
    let (n, gone) = release(&d.r#ref, &d.num);
    if gone {
        // SAFETY: the last reference; `d` is not used again.
        unsafe { ds_destroy(obj_ptr(this, 0)) };
    }
    n
}
unsafe fn ds<'a>(this: P) -> &'a DSound {
    // SAFETY: this is the IDirectSound8 of a live DSound.
    unsafe { obj(this, 1) }
}
unsafe extern "system" fn ds_qi(this: P, riid: *const GUID, out: *mut P) -> HRESULT {
    // SAFETY: no aggregation: the outer unknown is the inner one.
    unsafe { ds_unk_qi(iface(ds(this), 0), riid, out) }
}
unsafe extern "system" fn ds_addref(this: P) -> u32 {
    // SAFETY: a live DSound.
    let d = unsafe { ds(this) };
    add_ref(&d.refds, &d.num)
}
unsafe extern "system" fn ds_release(this: P) -> u32 {
    // SAFETY: a live DSound.
    let d = unsafe { ds(this) };
    let (n, gone) = release(&d.refds, &d.num);
    if gone {
        // SAFETY: the last reference; `d` is not used again.
        unsafe { ds_destroy(obj_ptr(this, 1)) };
    }
    n
}
fn dev_of(d: &DSound) -> Option<Arc<Device>> {
    lock(&d.dev).clone()
}

#[repr(C)]
struct Dsbd {
    size: u32,
    flags: u32,
    bytes: u32,
    reserved: u32,
    wfx: *const u8,
    alg: GUID,
}
const DSBD1_SIZE: usize = std::mem::offset_of!(Dsbd, alg);

unsafe extern "system" fn ds_create_buffer(
    this: P,
    desc: *const Dsbd,
    out: *mut P,
    _unk: P,
) -> HRESULT {
    // SAFETY: a live DSound.
    let d = unsafe { ds(this) };
    let Some(dev) = dev_of(d) else {
        return DSERR_UNINITIALIZED;
    };
    if desc.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: desc is the app's DSBUFFERDESC (its size checked before the rest is read).
    let sz = unsafe { (*desc).size } as usize;
    if sz != std::mem::size_of::<Dsbd>() && sz != DSBD1_SIZE {
        return DSERR_INVALIDPARAM;
    }
    if out.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: checked.
    unsafe { *out = null_mut() };
    // SAFETY: at least DSBUFFERDESC1.
    let (flags, bytes, wfx) = unsafe { ((*desc).flags, (*desc).bytes, (*desc).wfx) };
    if flags & DSBCAPS_PRIMARYBUFFER == 0 && flags & DSBCAPS_LOCHARDWARE != 0 {
        return DSERR_UNSUPPORTED;
    }
    if flags & DSBCAPS_PRIMARYBUFFER != 0 {
        if !wfx.is_null() || flags & DSBCAPS_CTRLFX != 0 {
            return DSERR_INVALIDPARAM;
        }
        let p = primary_get(&dev, flags);
        // SAFETY: out checked.
        unsafe { *out = p };
        return DS_OK;
    }
    if wfx.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: the app's WAVEFORMATEX (cbSize more bytes for non-PCM, as on Windows).
    let w = unsafe { Wfx::read(wfx) };
    let hr = check_secondary(&w, flags, d.has8);
    if hr != DS_OK {
        return hr;
    }
    if !(DSBSIZE_MIN..=DSBSIZE_MAX).contains(&bytes) {
        return DSERR_INVALIDPARAM;
    }
    let block = u32::from(w.block).max(1);
    let buflen = if bytes % block != 0 {
        bytes + (block - bytes % block)
    } else {
        bytes
    };
    let Some(mem) = BufMem::new(buflen as usize, if w.bits == 8 { 128 } else { 0 }) else {
        return DSERR_OUTOFMEMORY;
    };
    // SAFETY: as above.
    let copy = unsafe { copy_format(wfx) };
    let mut st = lock(&dev.st);
    let v = new_voice(mem.clone(), copy, flags, buflen, &st);
    let id = st.add_voice(v);
    drop(st);
    let b = buffer_new(dev, id, flags, buflen, mem, 1);
    // SAFETY: out checked.
    unsafe { *out = b };
    DS_OK
}

#[repr(C)]
struct DsCaps {
    size: u32,
    v: [u32; 21],
    reserved: [u32; 2],
}

fn caps_flags() -> u32 {
    DSCAPS_PRIMARY8BIT
        | DSCAPS_PRIMARY16BIT
        | DSCAPS_PRIMARYMONO
        | DSCAPS_PRIMARYSTEREO
        | DSCAPS_SECONDARY8BIT
        | DSCAPS_SECONDARY16BIT
        | DSCAPS_SECONDARYMONO
        | DSCAPS_SECONDARYSTEREO
        | DSCAPS_CONTINUOUSRATE
        | DSCAPS_CERTIFIED
}

unsafe extern "system" fn ds_get_caps(this: P, caps: *mut DsCaps) -> HRESULT {
    // SAFETY: a live DSound.
    let d = unsafe { ds(this) };
    if dev_of(d).is_none() {
        return DSERR_UNINITIALIZED;
    }
    // SAFETY: caps is the app's DSCAPS (size checked first).
    unsafe {
        if caps.is_null() || ((*caps).size as usize) < std::mem::size_of::<DsCaps>() {
            return DSERR_INVALIDPARAM;
        }
        let mut v = [0u32; 21];
        v[0] = caps_flags();
        v[1] = DSBFREQUENCY_MIN;
        v[2] = DSBFREQUENCY_MAX;
        v[3] = 1;
        v[4] = 1;
        v[5] = 1;
        v[6] = 1;
        (*caps).v = v;
    }
    DS_OK
}
unsafe extern "system" fn ds_duplicate(this: P, src: P, out: *mut P) -> HRESULT {
    // SAFETY: a live DSound.
    let d = unsafe { ds(this) };
    let Some(dev) = dev_of(d) else {
        return DSERR_UNINITIALIZED;
    };
    if src.is_null() || out.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: src is a dsound buffer interface: its first word is its vtable.
    let vt = unsafe { *(src as *const *const ()) };
    if vt == (&PRIM_VT as *const Vt<21>).cast() {
        // SAFETY: out checked.
        unsafe { *out = null_mut() };
        return DSERR_INVALIDCALL;
    }
    if vt != (&BUF_VT as *const Vt<24>).cast() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: src is a secondary buffer of this DLL (its vtable).
    let s: &Buffer = unsafe { obj(src, 0) };
    let copy = {
        let mut sst = lock(&s.dev.st);
        let v = sst.voice(s.id);
        Voice {
            mem: v.mem.clone(),
            wfx: v.wfx.clone(),
            w: v.w,
            flags: v.flags,
            buflen: v.buflen,
            state: STATE_STOPPED,
            playflags: 0,
            mv: mix_voice_reset(v.mv),
            freq: v.freq,
            volpan: v.volpan,
            b3d: v.b3d,
            vol3d: v.vol3d,
            freq3d: v.freq3d,
            need_recalc: v.need_recalc,
            notifies: Vec::new(),
            notify_from: None,
            writelead: v.writelead,
            filters: Vec::new(),
            fxw: None,
        }
    };
    let mut st = lock(&dev.st);
    let mut v = copy;
    let (r, c) = (st.dev_rate(), st.dev_ch());
    v.recalc(r, c);
    let (flags, buflen, mem) = (v.flags, v.buflen, v.mem.clone());
    let id = st.add_voice(v);
    drop(st);
    let b = buffer_new(dev, id, flags, buflen, mem, 1);
    // SAFETY: out checked.
    unsafe { *out = b };
    DS_OK
}
fn mix_voice_reset(mut v: vmmate_dsmix::Voice) -> vmmate_dsmix::Voice {
    v.frame = 0;
    v.frac = 0;
    v.ended = 0;
    v
}
unsafe extern "system" fn ds_set_coop(this: P, _hwnd: P, level: u32) -> HRESULT {
    // SAFETY: a live DSound.
    let d = unsafe { ds(this) };
    let Some(dev) = dev_of(d) else {
        return DSERR_UNINITIALIZED;
    };
    let mut st = lock(&dev.st);
    let mut hr = DS_OK;
    if (level == DSSCL_WRITEPRIMARY) != (st.prio == DSSCL_WRITEPRIMARY) {
        hr = dev.reopen(&mut st, level == DSSCL_WRITEPRIMARY);
    }
    if hr >= 0 {
        st.prio = level;
    }
    hr
}
unsafe extern "system" fn ds_compact(this: P) -> HRESULT {
    // SAFETY: a live DSound.
    let d = unsafe { ds(this) };
    let Some(dev) = dev_of(d) else {
        return DSERR_UNINITIALIZED;
    };
    if lock(&dev.st).prio < DSSCL_PRIORITY {
        return DSERR_PRIOLEVELNEEDED;
    }
    DS_OK
}
unsafe extern "system" fn ds_get_speaker(this: P, cfg: *mut u32) -> HRESULT {
    // SAFETY: a live DSound.
    let d = unsafe { ds(this) };
    let Some(dev) = dev_of(d) else {
        return DSERR_UNINITIALIZED;
    };
    if cfg.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: checked.
    unsafe { put(cfg, lock(&dev.st).speakers.config) };
    DS_OK
}
unsafe extern "system" fn ds_set_speaker(this: P, _cfg: u32) -> HRESULT {
    // SAFETY: a live DSound.
    if dev_of(unsafe { ds(this) }).is_none() {
        return DSERR_UNINITIALIZED;
    }
    DS_OK
}
unsafe extern "system" fn ds_initialize(this: P, guid: *const GUID) -> HRESULT {
    // SAFETY: a live DSound.
    let d = unsafe { ds(this) };
    let mut slot = lock(&d.dev);
    if slot.is_some() {
        return DSERR_ALREADYINITIALIZED;
    }
    // SAFETY: guid is null or the app's GUID.
    let g = (!guid.is_null()).then(|| unsafe { *guid });
    match Device::open(g) {
        Ok(dev) => {
            *slot = Some(dev);
            DS_OK
        }
        Err(hr) => hr,
    }
}
unsafe extern "system" fn ds_verify(this: P, cert: *mut u32) -> HRESULT {
    // SAFETY: a live DSound.
    if dev_of(unsafe { ds(this) }).is_none() {
        return DSERR_UNINITIALIZED;
    }
    if !cert.is_null() {
        // SAFETY: checked; DS_CERTIFIED (the caps say certified).
        unsafe { put(cert, 0) };
    }
    DS_OK
}

/// DirectSoundCreate / DirectSoundCreate8.
pub fn direct_sound_create(guid: *const GUID, out: *mut P, outer: P, has8: bool) -> HRESULT {
    if out.is_null() {
        return DSERR_INVALIDPARAM;
    }
    if !outer.is_null() {
        // SAFETY: checked.
        unsafe { *out = null_mut() };
        return DSERR_INVALIDPARAM;
    }
    let iid = if has8 {
        IID_IDIRECTSOUND8
    } else {
        IID_IDIRECTSOUND
    };
    let mut p = null_mut();
    let mut hr = ds_create(&iid, &mut p, has8);
    if hr == DS_OK {
        // SAFETY: p is the new object's IDirectSound(8).
        hr = unsafe { ds_initialize(p, guid) };
        if hr != DS_OK {
            if hr != DSERR_ALREADYINITIALIZED {
                // SAFETY: as above.
                unsafe { ds_release(p) };
                p = null_mut();
            } else {
                hr = DS_OK;
            }
        }
    }
    // SAFETY: checked.
    unsafe { *out = p };
    hr
}

// =============================================================================================
// Secondary buffers

#[repr(C)]
pub struct Buffer {
    dsb: *const Vt<24>,
    notify: *const Vt<4>,
    b3d: *const Vt<21>,
    iks: *const Vt<6>,
    r#ref: AtomicI32,
    refn: AtomicI32,
    ref3d: AtomicI32,
    refiks: AtomicI32,
    num: AtomicI32,
    dev: Arc<Device>,
    id: usize,
    flags: u32,
    buflen: u32,
    mem: Arc<BufMem>,
}

static BUF_VT: Vt<24> = Vt([
    b_qi as *const (),
    b_addref as *const (),
    b_release as *const (),
    b_get_caps as *const (),
    b_get_pos as *const (),
    b_get_format as *const (),
    b_get_volume as *const (),
    b_get_pan as *const (),
    b_get_freq as *const (),
    b_get_status as *const (),
    b_initialize as *const (),
    b_lock as *const (),
    b_play as *const (),
    b_set_pos as *const (),
    b_set_format as *const (),
    b_set_volume as *const (),
    b_set_pan as *const (),
    b_set_freq as *const (),
    b_stop as *const (),
    b_unlock as *const (),
    b_restore as *const (),
    b_set_fx as *const (),
    b_acquire as *const (),
    b_get_object as *const (),
]);
static NOTIFY_VT: Vt<4> = Vt([
    n_qi as *const (),
    n_addref as *const (),
    n_release as *const (),
    n_set as *const (),
]);
static B3D_VT: Vt<21> = Vt([
    d3_qi as *const (),
    d3_addref as *const (),
    d3_release as *const (),
    d3_get_all as *const (),
    d3_get_cone_angles as *const (),
    d3_get_cone_orient as *const (),
    d3_get_cone_vol as *const (),
    d3_get_max as *const (),
    d3_get_min as *const (),
    d3_get_mode as *const (),
    d3_get_pos as *const (),
    d3_get_vel as *const (),
    d3_set_all as *const (),
    d3_set_cone_angles as *const (),
    d3_set_cone_orient as *const (),
    d3_set_cone_vol as *const (),
    d3_set_max as *const (),
    d3_set_min as *const (),
    d3_set_mode as *const (),
    d3_set_pos as *const (),
    d3_set_vel as *const (),
]);
static BIKS_VT: Vt<6> = Vt([
    bk_qi as *const (),
    bk_addref as *const (),
    bk_release as *const (),
    iks_get as *const (),
    iks_set as *const (),
    iks_query as *const (),
]);

/// A new secondary buffer object holding `refs` references on its IDirectSoundBuffer8.
fn buffer_new(
    dev: Arc<Device>,
    id: usize,
    flags: u32,
    buflen: u32,
    mem: Arc<BufMem>,
    refs: i32,
) -> P {
    let b = Box::new(Buffer {
        dsb: &BUF_VT,
        notify: &NOTIFY_VT,
        b3d: &B3D_VT,
        iks: &BIKS_VT,
        r#ref: AtomicI32::new(refs),
        refn: AtomicI32::new(0),
        ref3d: AtomicI32::new(0),
        refiks: AtomicI32::new(0),
        num: AtomicI32::new(1),
        dev,
        id,
        flags,
        buflen,
        mem,
    });
    LIVE.fetch_add(1, Ordering::AcqRel);
    Box::into_raw(b) as P
}

/// Frees a secondary buffer whose last interface reference is gone.
///
/// # Safety
/// `p` is the object (Box::into_raw in buffer_new, reached through [`obj_ptr`]); no reference to
/// it is used after this call.
unsafe fn buffer_destroy(p: *mut Buffer) {
    {
        // SAFETY: live until the drop below.
        let b = unsafe { &*p };
        let mut st = lock(&b.dev.st);
        st.voices[b.id] = None;
    }
    // SAFETY: the caller's contract; the reference above is gone.
    drop(unsafe { Box::from_raw(p) });
    LIVE.fetch_sub(1, Ordering::AcqRel);
}

unsafe fn buf<'a>(this: P) -> &'a Buffer {
    // SAFETY: this is the IDirectSoundBuffer8 of a live Buffer.
    unsafe { obj(this, 0) }
}

unsafe extern "system" fn b_qi(this: P, riid: *const GUID, out: *mut P) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a live Buffer; out checked; riid from the caller.
    unsafe {
        let b = buf(this);
        *out = null_mut();
        let Some(r) = riid.as_ref() else {
            return E_INVALIDARG;
        };
        if *r == IID_IUNKNOWN || *r == IID_IDIRECTSOUNDBUFFER || *r == IID_IDIRECTSOUNDBUFFER8 {
            b_addref(this);
            *out = this;
            return DS_OK;
        }
        if *r == IID_IDIRECTSOUNDNOTIFY {
            if b.flags & DSBCAPS_CTRLPOSITIONNOTIFY != 0 {
                *out = iface(b, 1);
                n_addref(*out);
                return DS_OK;
            }
            return E_NOINTERFACE;
        }
        if *r == IID_IDIRECTSOUND3DBUFFER {
            if b.flags & DSBCAPS_CTRL3D != 0 {
                *out = iface(b, 2);
                d3_addref(*out);
                return DS_OK;
            }
            return E_NOINTERFACE;
        }
        if *r == IID_IKSPROPERTYSET {
            *out = iface(b, 3);
            bk_addref(*out);
            return DS_OK;
        }
    }
    E_NOINTERFACE
}
unsafe extern "system" fn b_addref(this: P) -> u32 {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    add_ref(&b.r#ref, &b.num)
}
unsafe extern "system" fn b_release(this: P) -> u32 {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    let (n, gone) = release(&b.r#ref, &b.num);
    if gone {
        // SAFETY: the last reference; `b` is not used again.
        unsafe { buffer_destroy(obj_ptr(this, 0)) };
    }
    n
}

#[repr(C)]
struct DsbCaps {
    size: u32,
    flags: u32,
    bytes: u32,
    rate: u32,
    cpu: u32,
}

unsafe extern "system" fn b_get_caps(this: P, caps: *mut DsbCaps) -> HRESULT {
    // SAFETY: a live Buffer; caps checked before use.
    unsafe {
        let b = buf(this);
        if caps.is_null() || ((*caps).size as usize) < std::mem::size_of::<DsbCaps>() {
            return DSERR_INVALIDPARAM;
        }
        (*caps).flags = b.flags | DSBCAPS_LOCSOFTWARE;
        (*caps).bytes = b.buflen;
        (*caps).rate = 0;
        (*caps).cpu = 0;
    }
    DS_OK
}
unsafe extern "system" fn b_get_pos(this: P, play: *mut u32, write: *mut u32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    let mut st = lock(&b.dev.st);
    let v = st.voice(b.id);
    let mut pos = v.pos();
    if pos >= v.buflen {
        pos %= v.buflen;
    }
    // SAFETY: the app's out pointers, each optional.
    unsafe {
        if !play.is_null() {
            put(play, pos);
        }
        if !write.is_null() {
            let mut w = pos;
            if v.state != STATE_STOPPED {
                w = (w + v.writelead) % v.buflen;
            }
            put(write, w);
        }
    }
    DS_OK
}
unsafe fn get_format(
    fmt: &[u8],
    wf: *mut u8,
    size: u32,
    written: *mut u32,
    primary: bool,
) -> HRESULT {
    let need = (18 + u16::from_le_bytes([fmt[16], fmt[17]]) as usize).min(fmt.len()) as u32;
    // SAFETY: the app's buffer of `size` bytes and optional out pointer.
    unsafe {
        if !wf.is_null() {
            if size >= need {
                std::ptr::copy_nonoverlapping(fmt.as_ptr(), wf, need as usize);
                if !written.is_null() {
                    put(written, need);
                }
            } else {
                if primary {
                    if !written.is_null() {
                        put(written, 0);
                    }
                } else {
                    std::ptr::copy_nonoverlapping(fmt.as_ptr(), wf, (size as usize).min(fmt.len()));
                    if !written.is_null() {
                        put(written, size);
                    }
                }
                return DSERR_INVALIDPARAM;
            }
        } else if !written.is_null() {
            put(written, need);
        } else {
            return DSERR_INVALIDPARAM;
        }
    }
    DS_OK
}
unsafe extern "system" fn b_get_format(
    this: P,
    wf: *mut u8,
    size: u32,
    written: *mut u32,
) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    let fmt = lock(&b.dev.st).voice(b.id).wfx.clone();
    // SAFETY: forwarded app pointers.
    unsafe { get_format(&fmt, wf, size, written, false) }
}
unsafe extern "system" fn b_get_volume(this: P, vol: *mut i32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    if b.flags & DSBCAPS_CTRLVOLUME == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if vol.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let v = lock(&b.dev.st).voice(b.id).volpan.vol;
    // SAFETY: checked.
    unsafe { put(vol, v) };
    DS_OK
}
unsafe extern "system" fn b_get_pan(this: P, pan: *mut i32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    if b.flags & DSBCAPS_CTRLPAN == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if pan.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let v = lock(&b.dev.st).voice(b.id).volpan.pan;
    // SAFETY: checked.
    unsafe { put(pan, v) };
    DS_OK
}
unsafe extern "system" fn b_get_freq(this: P, freq: *mut u32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    if freq.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let mut st = lock(&b.dev.st);
    let v = st.voice(b.id);
    let f = if b.flags & DSBCAPS_CTRL3D != 0 {
        v.freq3d
    } else {
        v.freq
    };
    // SAFETY: checked.
    unsafe { put(freq, f) };
    DS_OK
}
unsafe extern "system" fn b_get_status(this: P, status: *mut u32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    if status.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let mut st = lock(&b.dev.st);
    let v = st.voice(b.id);
    let mut s = 0;
    if v.state == STATE_STARTING || v.state == STATE_PLAYING {
        s |= DSBSTATUS_PLAYING;
        if v.playflags & DSBPLAY_LOOPING != 0 {
            s |= DSBSTATUS_LOOPING;
        }
    }
    if v.flags & DSBCAPS_LOCDEFER != 0 {
        s |= DSBSTATUS_LOCSOFTWARE;
    }
    // SAFETY: checked.
    unsafe { put(status, s) };
    DS_OK
}
unsafe extern "system" fn b_initialize(_this: P, _ds: P, _desc: P) -> HRESULT {
    DSERR_ALREADYINITIALIZED
}
#[allow(clippy::too_many_arguments, reason = "IDirectSoundBuffer::Lock")]
unsafe extern "system" fn b_lock(
    this: P,
    mut cursor: u32,
    mut bytes: u32,
    p1: *mut *mut u8,
    n1: *mut u32,
    p2: *mut *mut u8,
    n2: *mut u32,
    flags: u32,
) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    if n1.is_null() || p1.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: the app's out pointers (p2/n2 optional).
    unsafe {
        put(p1, null_mut());
        put(n1, 0);
        if !p2.is_null() {
            put(p2, null_mut());
        }
        if !n2.is_null() {
            put(n2, 0);
        }
    }
    if flags & DSBLOCK_FROMWRITECURSOR != 0 {
        // SAFETY: as GetCurrentPosition.
        unsafe { b_get_pos(this, null_mut(), &mut cursor) };
    }
    if flags & DSBLOCK_ENTIREBUFFER != 0 {
        bytes = b.buflen;
    }
    if cursor >= b.buflen || bytes > b.buflen {
        return DSERR_INVALIDPARAM;
    }
    let mem = b.mem.ptr();
    // SAFETY: the app's out pointers; offsets within the buffer.
    unsafe {
        if cursor + bytes <= b.buflen {
            put(p1, mem.add(cursor as usize));
            put(n1, bytes);
            b.mem.locked.fetch_add(i64::from(bytes), Ordering::AcqRel);
        } else {
            put(p1, mem.add(cursor as usize));
            put(n1, b.buflen - cursor);
            b.mem
                .locked
                .fetch_add(i64::from(b.buflen - cursor), Ordering::AcqRel);
            if !p2.is_null() {
                put(p2, mem);
            }
            if !n2.is_null() {
                let rest = bytes - (b.buflen - cursor);
                put(n2, rest);
                b.mem.locked.fetch_add(i64::from(rest), Ordering::AcqRel);
            }
        }
    }
    DS_OK
}
unsafe extern "system" fn b_play(this: P, _r1: u32, _r2: u32, flags: u32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    let mut st = lock(&b.dev.st);
    let v = st.voice(b.id);
    v.playflags = flags;
    if v.state == STATE_STOPPED {
        v.state = STATE_STARTING;
        if let Some(w) = &mut v.fxw {
            w.invalidate();
        }
        v.notify_from = None;
    }
    type FnDisc = unsafe extern "system" fn(P, u32) -> HRESULT;
    for f in &v.filters {
        // SAFETY: IMediaObject::Discontinuity (slot 17).
        unsafe { f.obj.call::<FnDisc>(17)(f.obj.raw(), 0) };
    }
    DS_OK
}
unsafe extern "system" fn b_set_pos(this: P, pos: u32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    if pos >= b.buflen {
        return E_INVALIDARG;
    }
    let mut st = lock(&b.dev.st);
    let v = st.voice(b.id);
    let blk = v.block();
    v.set_pos(pos - pos % blk);
    DS_OK
}
unsafe extern "system" fn b_set_format(_this: P, _wfx: *const u8) -> HRESULT {
    DSERR_INVALIDCALL
}
unsafe extern "system" fn b_set_volume(this: P, vol: i32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    if b.flags & DSBCAPS_CTRLVOLUME == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if !(DSBVOLUME_MIN..=DSBVOLUME_MAX).contains(&vol) {
        return DSERR_INVALIDPARAM;
    }
    let mut g = lock(&b.dev.st);
    let st = &mut *g;
    let (r, c, l, sp) = (st.dev_rate(), st.dev_ch(), st.listener, st.speakers);
    let v = st.voice(b.id);
    if b.flags & DSBCAPS_CTRL3D != 0 {
        if v.vol3d != vol {
            v.vol3d = vol;
            v.calc3d(&l, &sp, r, c);
        }
    } else if v.volpan.vol != vol {
        v.volpan.vol = vol;
        v.volpan.recalc();
        v.recalc(r, c);
    }
    DS_OK
}
unsafe extern "system" fn b_set_pan(this: P, pan: i32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    if !(DSBPAN_LEFT..=DSBPAN_RIGHT).contains(&pan) {
        return DSERR_INVALIDPARAM;
    }
    if b.flags & DSBCAPS_CTRLPAN == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    let mut st = lock(&b.dev.st);
    let (r, c) = (st.dev_rate(), st.dev_ch());
    let v = st.voice(b.id);
    if v.volpan.pan != pan {
        v.volpan.pan = pan;
        v.volpan.recalc();
        v.recalc(r, c);
    }
    DS_OK
}
unsafe extern "system" fn b_set_freq(this: P, mut freq: u32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    if b.flags & DSBCAPS_CTRLFREQUENCY == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    let mut g = lock(&b.dev.st);
    let st = &mut *g;
    let (r, c, l, sp) = (st.dev_rate(), st.dev_ch(), st.listener, st.speakers);
    let v = st.voice(b.id);
    if freq == 0 {
        freq = v.w.rate;
    }
    if !(DSBFREQUENCY_MIN..=DSBFREQUENCY_MAX).contains(&freq) {
        return DSERR_INVALIDPARAM;
    }
    if b.flags & DSBCAPS_CTRL3D != 0 {
        if v.freq3d != freq {
            v.freq3d = freq;
            v.calc3d(&l, &sp, r, c);
        }
    } else if v.freq != freq {
        v.freq = freq;
        v.recalc(r, c);
    }
    DS_OK
}
unsafe extern "system" fn b_stop(this: P) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    let mut st = lock(&b.dev.st);
    let v = st.voice(b.id);
    if v.state == STATE_PLAYING || v.state == STATE_STARTING {
        v.state = STATE_STOPPED;
        let held = v.notify_from.take().map(|from| (from, v.pos()));
        let n = &v.notifies;
        if let Some((from, pos)) = held.filter(|&(from, pos)| pos > from) {
            notify_events(
                n.len(),
                |j| n[j].0,
                from,
                pos - from,
                v.buflen,
                false,
                |j| {
                    // SAFETY: an event handle the app registered.
                    unsafe { SetEvent(n[j].1 as HANDLE) };
                },
            );
        }
        notify_events(
            n.len(),
            |j| n[j].0,
            0,
            0,
            v.buflen,
            true,
            |j| {
                // SAFETY: an event handle the app registered.
                unsafe { SetEvent(n[j].1 as HANDLE) };
            },
        );
    }
    DS_OK
}
unsafe extern "system" fn b_unlock(this: P, p1: *mut u8, n1: u32, p2: *mut u8, n2: u32) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    let n2 = if p2.is_null() { 0 } else { n2 };
    let mem = b.mem.ptr() as usize;
    let end = mem + b.buflen as usize;
    let inside = |p: *mut u8| p.is_null() || ((p as usize) >= mem && (p as usize) < end);
    if !inside(p1) || !inside(p2) {
        return DSERR_INVALIDPARAM;
    }
    let mut hr = DS_OK;
    for (p, n) in [(p1, n1), (p2, n2)] {
        if n == 0 {
            continue;
        }
        if (n as usize).wrapping_add(p as usize).wrapping_sub(mem) > b.buflen as usize {
            hr = DSERR_INVALIDPARAM;
        } else {
            b.mem.locked.fetch_sub(i64::from(n), Ordering::AcqRel);
        }
    }
    hr
}
unsafe extern "system" fn b_restore(_this: P) -> HRESULT {
    DS_OK
}

#[repr(C)]
struct EffectDesc {
    size: u32,
    flags: u32,
    guid: GUID,
    r1: usize,
    r2: usize,
}

#[repr(C)]
struct DmoType {
    major: GUID,
    sub: GUID,
    fixed: i32,
    temporal: i32,
    sample_size: u32,
    format_type: GUID,
    unk: P,
    cb: u32,
    pb: *const u8,
}

unsafe extern "system" fn b_set_fx(
    this: P,
    count: u32,
    desc: *const EffectDesc,
    codes: *mut u32,
) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    // SAFETY: the app's arrays of `count` entries (when not null).
    unsafe {
        if !codes.is_null() {
            for u in 0..count as usize {
                put(codes.add(u), DSFXR_UNKNOWN);
            }
        }
    }
    if (count > 0 && desc.is_null()) || (count == 0 && (!desc.is_null() || !codes.is_null())) {
        return E_INVALIDARG;
    }
    if b.flags & DSBCAPS_CTRLFX == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    let mut st = lock(&b.dev.st);
    let v = st.voice(b.id);
    if v.state != STATE_STOPPED || b.mem.locked.load(Ordering::Acquire) > 0 {
        return DSERR_INVALIDCALL;
    }
    if count == 0 {
        v.filters.clear();
        v.fxw = None;
        return DS_OK;
    }
    // VMMATE_DSOUND_FX=1: the effects process the buffer's own frames before conversion, as Wine's
    // (the DMOs get the buffer's format: subtype PCM, whatever the tag, as buffer.c:741-749).
    // Otherwise they process the voice as mixed (float in the device's channels and rate).
    let own = fx_own();
    let frag = st.frag_frames;
    let (wfx, float_size) = fx_stream_format(st.dw.channels.max(1), st.dw.rate);
    let v = st.voice(b.id);
    let (own_size, own_cb) = fx_buffer_type(&v.w);
    let dmt = if own {
        DmoType {
            major: KSDATAFORMAT_TYPE_AUDIO,
            sub: KSDATAFORMAT_SUBTYPE_PCM,
            fixed: 1,
            temporal: 0,
            sample_size: own_size,
            format_type: FORMAT_WAVEFORMATEX,
            unk: null_mut(),
            cb: own_cb.min(v.wfx.len() as u32),
            pb: v.wfx.as_ptr(),
        }
    } else {
        DmoType {
            major: KSDATAFORMAT_TYPE_AUDIO,
            sub: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            fixed: 1,
            temporal: 0,
            sample_size: float_size,
            format_type: FORMAT_WAVEFORMATEX,
            unk: null_mut(),
            cb: 18,
            pb: wfx.as_ptr(),
        }
    };
    // made first, as Wine allocates its filter array before creating any DMO
    let win = if own {
        let Some(w) = fx_window(v, frag) else {
            return DSERR_OUTOFMEMORY;
        };
        Some(w)
    } else {
        None
    };
    type FnType = unsafe extern "system" fn(P, u32, *const DmoType, u32) -> HRESULT;
    let mut hr = DS_OK;
    let mut made: Vec<Option<Com>> = Vec::new();
    for u in 0..count as usize {
        // SAFETY: desc holds count entries.
        let g = unsafe { (*desc.add(u)).guid };
        let mut p = null_mut();
        // SAFETY: plain CoCreateInstance.
        let mut hr2 = unsafe {
            CoCreateInstance(
                &g,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_IMEDIAOBJECT,
                &mut p,
            )
        };
        let o = (hr2 >= 0 && !p.is_null()).then(|| Com(p));
        if let Some(o) = &o {
            // SAFETY: IMediaObject::SetInputType (8) / SetOutputType (9).
            hr2 = unsafe { o.call::<FnType>(8)(o.raw(), 0, &dmt, 0) };
            if hr2 >= 0 {
                // SAFETY: as above.
                hr2 = unsafe { o.call::<FnType>(9)(o.raw(), 0, &dmt, 0) };
            }
        }
        if hr2 < 0 {
            if hr == DS_OK {
                hr = hr2;
            }
            if !codes.is_null() {
                // SAFETY: codes holds count entries.
                unsafe {
                    put(
                        codes.add(u),
                        if hr2 == REGDB_E_CLASSNOTREG {
                            DSFXR_UNKNOWN
                        } else {
                            DSFXR_FAILED
                        },
                    )
                };
            }
        } else if !codes.is_null() {
            // SAFETY: as above.
            unsafe { put(codes.add(u), DSFXR_LOCSOFTWARE) };
        }
        made.push(o);
    }
    if hr < 0 {
        if !codes.is_null() {
            for u in 0..count as usize {
                // SAFETY: as above.
                unsafe {
                    let c = codes.add(u);
                    let cur = c.read_unaligned();
                    put(
                        c,
                        if cur != DSFXR_UNKNOWN {
                            DSFXR_PRESENT
                        } else {
                            DSFXR_UNKNOWN
                        },
                    );
                }
            }
        }
        return hr;
    }
    v.fxw = win;
    v.filters.clear();
    for (u, o) in made.into_iter().enumerate() {
        let Some(o) = o else { continue };
        // SAFETY: desc holds count entries.
        let g = unsafe { (*desc.add(u)).guid };
        let inplace = o.qi(&IID_IMEDIAOBJECTINPLACE).ok();
        v.filters.push(Filter {
            guid: g,
            obj: o,
            inplace,
        });
    }
    hr
}
unsafe extern "system" fn b_acquire(_this: P, _flags: u32, count: u32, codes: *mut u32) -> HRESULT {
    if !codes.is_null() {
        for u in 0..count as usize {
            // SAFETY: the app's array of count entries.
            unsafe { put(codes.add(u), DSFXR_UNKNOWN) };
        }
    }
    DS_OK
}
unsafe extern "system" fn b_get_object(
    this: P,
    clsid: *const GUID,
    index: u32,
    iid: *const GUID,
    out: *mut P,
) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { buf(this) };
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the caller's GUIDs, checked non-null (Windows: DSERR_INVALIDPARAM).
    let Some(c) = (unsafe { clsid.as_ref() })
        .copied()
        .filter(|_| !iid.is_null())
    else {
        // SAFETY: checked non-null.
        unsafe { *out = null_mut() };
        return DSERR_INVALIDPARAM;
    };
    let mut st = lock(&b.dev.st);
    let v = st.voice(b.id);
    let mut n = 0;
    for f in &v.filters {
        if c == f.guid || c == GUID_ALL_OBJECTS {
            if n == index {
                type FnQi = unsafe extern "system" fn(P, *const GUID, *mut P) -> HRESULT;
                // SAFETY: IUnknown::QueryInterface on the DMO.
                return unsafe { f.obj.call::<FnQi>(0)(f.obj.raw(), iid, out) };
            }
            n += 1;
        }
    }
    DSERR_OBJECTNOTFOUND
}

// --- IDirectSoundNotify

unsafe fn nbuf<'a>(this: P) -> &'a Buffer {
    // SAFETY: the IDirectSoundNotify of a live Buffer.
    unsafe { obj(this, 1) }
}
unsafe extern "system" fn n_qi(this: P, riid: *const GUID, out: *mut P) -> HRESULT {
    // SAFETY: forwarded to the buffer's QueryInterface.
    unsafe { b_qi(iface(nbuf(this), 0), riid, out) }
}
unsafe extern "system" fn n_addref(this: P) -> u32 {
    // SAFETY: a live Buffer.
    let b = unsafe { nbuf(this) };
    add_ref(&b.refn, &b.num)
}
unsafe extern "system" fn n_release(this: P) -> u32 {
    // SAFETY: a live Buffer.
    let b = unsafe { nbuf(this) };
    let (n, gone) = release(&b.refn, &b.num);
    if gone {
        // SAFETY: the last reference; `b` is not used again.
        unsafe { buffer_destroy(obj_ptr(this, 1)) };
    }
    n
}
#[repr(C)]
struct PosNotify {
    offset: u32,
    event: HANDLE,
}
unsafe extern "system" fn n_set(this: P, count: u32, n: *const PosNotify) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { nbuf(this) };
    if count > 0 && n.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let mut list: Vec<(u32, usize)> = (0..count as usize)
        // SAFETY: n holds count entries.
        .map(|i| unsafe { ((*n.add(i)).offset, (*n.add(i)).event as usize) })
        .collect();
    sort_notifies(&mut list);
    let mut st = lock(&b.dev.st);
    let v = st.voice(b.id);
    v.notifies = list;
    // positions a low-latency pass held back were passed before this list existed
    v.notify_from = None;
    DS_OK
}

// --- IDirectSound3DBuffer

unsafe fn b3<'a>(this: P) -> &'a Buffer {
    // SAFETY: the IDirectSound3DBuffer of a live Buffer.
    unsafe { obj(this, 2) }
}
unsafe extern "system" fn d3_qi(this: P, riid: *const GUID, out: *mut P) -> HRESULT {
    // SAFETY: forwarded.
    unsafe { b_qi(iface(b3(this), 0), riid, out) }
}
unsafe extern "system" fn d3_addref(this: P) -> u32 {
    // SAFETY: a live Buffer.
    let b = unsafe { b3(this) };
    add_ref(&b.ref3d, &b.num)
}
unsafe extern "system" fn d3_release(this: P) -> u32 {
    // SAFETY: a live Buffer.
    let b = unsafe { b3(this) };
    let (n, gone) = release(&b.ref3d, &b.num);
    if gone {
        // SAFETY: the last reference; `b` is not used again.
        unsafe { buffer_destroy(obj_ptr(this, 2)) };
    }
    n
}
fn with3d<R>(this: P, f: impl FnOnce(&mut Voice) -> R) -> R {
    // SAFETY: a live Buffer (the method's contract).
    let b = unsafe { b3(this) };
    let mut st = lock(&b.dev.st);
    f(st.voice(b.id))
}
/// A 3D parameter change: applied now (DS3D_IMMEDIATE) or at the listener's commit.
fn set3d(this: P, apply: u32, f: impl FnOnce(&mut Buffer3d)) -> HRESULT {
    // SAFETY: a live Buffer.
    let b = unsafe { b3(this) };
    let mut g = lock(&b.dev.st);
    let st = &mut *g;
    let (r, c, l, sp) = (st.dev_rate(), st.dev_ch(), st.listener, st.speakers);
    let v = st.voice(b.id);
    f(&mut v.b3d);
    if apply == DS3D_IMMEDIATE {
        v.calc3d(&l, &sp, r, c);
    }
    v.need_recalc = true;
    DS_OK
}
unsafe extern "system" fn d3_get_all(this: P, p: *mut Buffer3d) -> HRESULT {
    // SAFETY: the app's DS3DBUFFER, size checked first.
    unsafe {
        if p.is_null() || ((*p).size as usize) < std::mem::size_of::<Buffer3d>() {
            return DSERR_INVALIDPARAM;
        }
        put(p, with3d(this, |v| v.b3d));
    }
    DS_OK
}
unsafe extern "system" fn d3_get_cone_angles(this: P, a: *mut u32, b: *mut u32) -> HRESULT {
    if a.is_null() || b.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let (x, y) = with3d(this, |v| (v.b3d.inside_cone, v.b3d.outside_cone));
    // SAFETY: the app's out pointers, non-null (checked above).
    unsafe {
        put(a, x);
        put(b, y);
    }
    DS_OK
}
unsafe extern "system" fn d3_get_cone_orient(this: P, o: *mut Vec3) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with3d(this, |v| v.b3d.cone_orientation)) }
}
unsafe extern "system" fn d3_get_cone_vol(this: P, o: *mut i32) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with3d(this, |v| v.b3d.cone_outside_volume)) }
}
unsafe extern "system" fn d3_get_max(this: P, o: *mut f32) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with3d(this, |v| v.b3d.max_distance)) }
}
unsafe extern "system" fn d3_get_min(this: P, o: *mut f32) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with3d(this, |v| v.b3d.min_distance)) }
}
unsafe extern "system" fn d3_get_mode(this: P, o: *mut u32) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with3d(this, |v| v.b3d.mode)) }
}
unsafe extern "system" fn d3_get_pos(this: P, o: *mut Vec3) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with3d(this, |v| v.b3d.position)) }
}
unsafe extern "system" fn d3_get_vel(this: P, o: *mut Vec3) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with3d(this, |v| v.b3d.velocity)) }
}
unsafe extern "system" fn d3_set_all(this: P, p: *const Buffer3d, apply: u32) -> HRESULT {
    // SAFETY: the app's DS3DBUFFER, size checked first.
    unsafe {
        if p.is_null() || (*p).size as usize != std::mem::size_of::<Buffer3d>() {
            return DSERR_INVALIDPARAM;
        }
        let n = p.read_unaligned();
        set3d(this, apply, |b| *b = n)
    }
}
unsafe extern "system" fn d3_set_cone_angles(this: P, i: u32, o: u32, apply: u32) -> HRESULT {
    set3d(this, apply, |b| {
        b.inside_cone = i;
        b.outside_cone = o;
    })
}
unsafe extern "system" fn d3_set_cone_orient(
    this: P,
    x: f32,
    y: f32,
    z: f32,
    apply: u32,
) -> HRESULT {
    set3d(this, apply, |b| b.cone_orientation = Vec3::new(x, y, z))
}
unsafe extern "system" fn d3_set_cone_vol(this: P, v: i32, apply: u32) -> HRESULT {
    set3d(this, apply, |b| b.cone_outside_volume = v)
}
unsafe extern "system" fn d3_set_max(this: P, v: f32, apply: u32) -> HRESULT {
    set3d(this, apply, |b| b.max_distance = v)
}
unsafe extern "system" fn d3_set_min(this: P, v: f32, apply: u32) -> HRESULT {
    set3d(this, apply, |b| b.min_distance = v)
}
unsafe extern "system" fn d3_set_mode(this: P, v: u32, apply: u32) -> HRESULT {
    set3d(this, apply, |b| b.mode = v)
}
unsafe extern "system" fn d3_set_pos(this: P, x: f32, y: f32, z: f32, apply: u32) -> HRESULT {
    set3d(this, apply, |b| b.position = Vec3::new(x, y, z))
}
unsafe extern "system" fn d3_set_vel(this: P, x: f32, y: f32, z: f32, apply: u32) -> HRESULT {
    set3d(this, apply, |b| b.velocity = Vec3::new(x, y, z))
}

// --- IKsPropertySet (both buffer kinds)

unsafe fn bk<'a>(this: P) -> &'a Buffer {
    // SAFETY: the IKsPropertySet of a live Buffer.
    unsafe { obj(this, 3) }
}
unsafe extern "system" fn bk_qi(this: P, riid: *const GUID, out: *mut P) -> HRESULT {
    // SAFETY: forwarded.
    unsafe { b_qi(iface(bk(this), 0), riid, out) }
}
unsafe extern "system" fn bk_addref(this: P) -> u32 {
    // SAFETY: a live Buffer.
    let b = unsafe { bk(this) };
    add_ref(&b.refiks, &b.num)
}
unsafe extern "system" fn bk_release(this: P) -> u32 {
    // SAFETY: a live Buffer.
    let b = unsafe { bk(this) };
    let (n, gone) = release(&b.refiks, &b.num);
    if gone {
        // SAFETY: the last reference; `b` is not used again.
        unsafe { buffer_destroy(obj_ptr(this, 3)) };
    }
    n
}
#[allow(clippy::too_many_arguments, reason = "IKsPropertySet::Get")]
unsafe extern "system" fn iks_get(
    _t: P,
    _g: *const GUID,
    _id: u32,
    _i: P,
    _ic: u32,
    _d: P,
    _dc: u32,
    _r: *mut u32,
) -> HRESULT {
    E_PROP_ID_UNSUPPORTED
}
unsafe extern "system" fn iks_set(
    _t: P,
    _g: *const GUID,
    _id: u32,
    _i: P,
    _ic: u32,
    _d: P,
    _dc: u32,
) -> HRESULT {
    E_PROP_ID_UNSUPPORTED
}
unsafe extern "system" fn iks_query(_t: P, _g: *const GUID, _id: u32, _s: *mut u32) -> HRESULT {
    E_PROP_ID_UNSUPPORTED
}

// =============================================================================================
// The primary buffer

#[repr(C)]
pub struct Primary {
    dsb: *const Vt<21>,
    l3d: *const Vt<18>,
    iks: *const Vt<6>,
    r#ref: AtomicI32,
    ref3d: AtomicI32,
    refiks: AtomicI32,
    num: AtomicI32,
    dev: Weak<Device>,
    flags: u32,
}

static PRIM_VT: Vt<21> = Vt([
    p_qi as *const (),
    p_addref as *const (),
    p_release as *const (),
    p_get_caps as *const (),
    p_get_pos as *const (),
    p_get_format as *const (),
    p_get_volume as *const (),
    p_get_pan as *const (),
    p_get_freq as *const (),
    p_get_status as *const (),
    b_initialize as *const (),
    p_lock as *const (),
    p_play as *const (),
    p_set_pos as *const (),
    p_set_format as *const (),
    p_set_volume as *const (),
    p_set_pan as *const (),
    p_set_freq as *const (),
    p_stop as *const (),
    p_unlock as *const (),
    b_restore as *const (),
]);
static L3D_VT: Vt<18> = Vt([
    l_qi as *const (),
    l_addref as *const (),
    l_release as *const (),
    l_get_all as *const (),
    l_get_distance as *const (),
    l_get_doppler as *const (),
    l_get_orient as *const (),
    l_get_pos as *const (),
    l_get_rolloff as *const (),
    l_get_vel as *const (),
    l_set_all as *const (),
    l_set_distance as *const (),
    l_set_doppler as *const (),
    l_set_orient as *const (),
    l_set_pos as *const (),
    l_set_rolloff as *const (),
    l_set_vel as *const (),
    l_commit as *const (),
]);
static PIKS_VT: Vt<6> = Vt([
    pk_qi as *const (),
    pk_addref as *const (),
    pk_release as *const (),
    iks_get as *const (),
    iks_set as *const (),
    iks_query as *const (),
]);

/// The device's primary buffer (made on first request, one more reference each time).
fn primary_get(dev: &Arc<Device>, flags: u32) -> P {
    let mut p = dev.primary.load(Ordering::Acquire);
    if p.is_null() {
        let b = Box::new(Primary {
            dsb: &PRIM_VT,
            l3d: &L3D_VT,
            iks: &PIKS_VT,
            r#ref: AtomicI32::new(0),
            ref3d: AtomicI32::new(0),
            refiks: AtomicI32::new(0),
            num: AtomicI32::new(0),
            dev: Arc::downgrade(dev),
            flags: (flags & !(DSBCAPS_LOCHARDWARE | DSBCAPS_LOCSOFTWARE)) | DSBCAPS_LOCSOFTWARE,
        });
        let n = Box::into_raw(b) as P;
        match dev
            .primary
            .compare_exchange(null_mut(), n, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                LIVE.fetch_add(1, Ordering::AcqRel);
                p = n;
                let mut st = lock(&dev.st);
                st.listener = Listener::default();
                st.listener_recalc = true;
            }
            Err(cur) => {
                // SAFETY: n was never published.
                drop(unsafe { Box::from_raw(n as *mut Primary) });
                p = cur;
            }
        }
    }
    // SAFETY: p is the device's live primary.
    unsafe { p_addref(p) };
    p
}

/// The device went away: free its primary unless the app still holds it (then it stays,
/// answering DSERR_UNINITIALIZED; Wine frees it regardless).
pub fn primary_orphaned(p: *mut c_void) {
    // SAFETY: the device's primary, still allocated.
    let pr: &Primary = unsafe { obj(p, 0) };
    if pr.num.load(Ordering::Acquire) == 0 {
        // SAFETY: made by Box::into_raw in primary_get; no interface reference is held.
        drop(unsafe { Box::from_raw(p as *mut Primary) });
        LIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

unsafe fn prim<'a>(this: P) -> &'a Primary {
    // SAFETY: the IDirectSoundBuffer of a live Primary.
    unsafe { obj(this, 0) }
}
fn pdev(p: &Primary) -> Result<Arc<Device>, HRESULT> {
    p.dev.upgrade().ok_or(DSERR_UNINITIALIZED)
}

unsafe extern "system" fn p_qi(this: P, riid: *const GUID, out: *mut P) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a live Primary; out checked.
    unsafe {
        let p = prim(this);
        *out = null_mut();
        let Some(r) = riid.as_ref() else {
            return E_INVALIDARG;
        };
        if *r == IID_IUNKNOWN || *r == IID_IDIRECTSOUNDBUFFER {
            p_addref(this);
            *out = this;
            return DS_OK;
        }
        if *r == IID_IDIRECTSOUND3DLISTENER {
            *out = iface(p, 1);
            l_addref(*out);
            return DS_OK;
        }
        if *r == IID_IKSPROPERTYSET {
            *out = iface(p, 2);
            pk_addref(*out);
            return DS_OK;
        }
    }
    E_NOINTERFACE
}
unsafe extern "system" fn p_addref(this: P) -> u32 {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    add_ref(&p.r#ref, &p.num)
}
unsafe extern "system" fn p_release(this: P) -> u32 {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    let n = capped_dec(&p.r#ref);
    if n == 0 {
        capped_dec(&p.num);
    }
    n as u32
}
unsafe extern "system" fn p_get_caps(this: P, caps: *mut DsbCaps) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    // SAFETY: the app's DSBCAPS, size checked first.
    unsafe {
        if caps.is_null() || ((*caps).size as usize) < std::mem::size_of::<DsbCaps>() {
            return DSERR_INVALIDPARAM;
        }
        (*caps).flags = p.flags;
        (*caps).bytes = lock(&dev.st).buflen;
        (*caps).rate = 0;
        (*caps).cpu = 0;
    }
    DS_OK
}
unsafe extern "system" fn p_get_pos(this: P, play: *mut u32, write: *mut u32) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let st = lock(&dev.st);
    let pad = match Device::padding(&st) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let mixpos = (st.playpos + pad * u32::from(st.dw.block)) % st.buflen;
    // SAFETY: the app's optional out pointers.
    unsafe {
        if !play.is_null() {
            put(play, mixpos);
        }
        if !write.is_null() {
            let mut w = mixpos;
            if !st.stopped {
                w = (w + st.writelead) % st.buflen;
            }
            put(write, w);
        }
    }
    DS_OK
}
unsafe extern "system" fn p_get_format(
    this: P,
    wf: *mut u8,
    size: u32,
    written: *mut u32,
) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let fmt = lock(&dev.st).primary_fmt.clone();
    // SAFETY: forwarded app pointers.
    unsafe { get_format(&fmt, wf, size, written, true) }
}
/// The primary's volume/pan through the stream's channel volumes (primary.c).
fn primary_volpan(st: &mut DevState) -> HRESULT {
    let Some(cl) = st.cl.as_ref() else {
        return DS_OK;
    };
    type FnGetV = unsafe extern "system" fn(P, u32, *mut f32) -> HRESULT;
    for i in 0..6usize {
        let mut f = 1.0f32;
        if usize::from(st.dw.channels) > i {
            // SAFETY: IAudioStreamVolume::GetChannelVolume (slot 5).
            let hr = unsafe { cl.volume.call::<FnGetV>(5)(cl.volume.raw(), i as u32, &mut f) };
            if hr < 0 {
                return hr;
            }
        }
        st.volpan.amp[i] = u32::from((f * 65535.0) as u16);
    }
    st.volpan.from_amp();
    DS_OK
}
fn primary_apply(st: &mut DevState) -> HRESULT {
    st.volpan.recalc();
    let Some(cl) = st.cl.as_ref() else {
        return DS_OK;
    };
    type FnSetV = unsafe extern "system" fn(P, u32, f32) -> HRESULT;
    for i in 0..usize::from(st.dw.channels).min(6) {
        let f = (st.volpan.amp[i] & 0xffff) as f32 / 65535.0;
        // SAFETY: IAudioStreamVolume::SetChannelVolume (slot 4).
        let hr = unsafe { cl.volume.call::<FnSetV>(4)(cl.volume.raw(), i as u32, f) };
        if hr < 0 {
            return hr;
        }
    }
    DS_OK
}
unsafe extern "system" fn p_get_volume(this: P, vol: *mut i32) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    if p.flags & DSBCAPS_CTRLVOLUME == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if vol.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let mut st = lock(&dev.st);
    let hr = primary_volpan(&mut st);
    if hr < 0 {
        return hr;
    }
    // SAFETY: checked.
    unsafe { put(vol, st.volpan.vol) };
    DS_OK
}
unsafe extern "system" fn p_get_pan(this: P, pan: *mut i32) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    if p.flags & DSBCAPS_CTRLPAN == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if pan.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let mut st = lock(&dev.st);
    let hr = primary_volpan(&mut st);
    if hr < 0 {
        return hr;
    }
    // SAFETY: checked.
    unsafe { put(pan, st.volpan.pan) };
    DS_OK
}
unsafe extern "system" fn p_set_volume(this: P, vol: i32) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    if p.flags & DSBCAPS_CTRLVOLUME == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if !(DSBVOLUME_MIN..=DSBVOLUME_MAX).contains(&vol) {
        return DSERR_INVALIDPARAM;
    }
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let mut st = lock(&dev.st);
    let hr = primary_volpan(&mut st);
    if hr < 0 {
        return hr;
    }
    if vol != st.volpan.vol {
        st.volpan.vol = vol;
        return primary_apply(&mut st);
    }
    DS_OK
}
unsafe extern "system" fn p_set_pan(this: P, pan: i32) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    if p.flags & DSBCAPS_CTRLPAN == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if !(DSBPAN_LEFT..=DSBPAN_RIGHT).contains(&pan) {
        return DSERR_INVALIDPARAM;
    }
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let mut st = lock(&dev.st);
    let hr = primary_volpan(&mut st);
    if hr < 0 {
        return hr;
    }
    if pan != st.volpan.pan {
        st.volpan.pan = pan;
        return primary_apply(&mut st);
    }
    DS_OK
}
unsafe extern "system" fn p_get_freq(this: P, freq: *mut u32) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    if freq.is_null() {
        return DSERR_INVALIDPARAM;
    }
    if p.flags & DSBCAPS_CTRLFREQUENCY == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    // SAFETY: checked.
    unsafe { put(freq, device_rate(&lock(&dev.st))) };
    DS_OK
}
unsafe extern "system" fn p_get_status(this: P, status: *mut u32) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    if status.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let s = if lock(&dev.st).stopped {
        0
    } else {
        DSBSTATUS_PLAYING | DSBSTATUS_LOOPING
    };
    // SAFETY: checked.
    unsafe { put(status, s) };
    DS_OK
}
#[allow(clippy::too_many_arguments, reason = "IDirectSoundBuffer::Lock")]
unsafe extern "system" fn p_lock(
    this: P,
    mut cursor: u32,
    mut bytes: u32,
    p1: *mut *mut u8,
    n1: *mut u32,
    p2: *mut *mut u8,
    n2: *mut u32,
    flags: u32,
) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    if n1.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    if lock(&dev.st).prio != DSSCL_WRITEPRIMARY {
        return DSERR_PRIOLEVELNEEDED;
    }
    if flags & DSBLOCK_FROMWRITECURSOR != 0 {
        // SAFETY: as GetCurrentPosition.
        let hr = unsafe { p_get_pos(this, null_mut(), &mut cursor) };
        if hr != DS_OK {
            return hr;
        }
    }
    let mut st = lock(&dev.st);
    if flags & DSBLOCK_ENTIREBUFFER != 0 {
        bytes = st.buflen;
    }
    if cursor >= st.buflen || bytes > st.buflen || st.buffer.is_empty() {
        return DSERR_INVALIDPARAM;
    }
    let base = st.buffer.as_mut_ptr();
    // SAFETY: the app's out pointers; offsets within the primary's memory (which lives as long
    // as the device's WRITEPRIMARY format, as in Wine).
    unsafe {
        if p1.is_null() {
            return DSERR_INVALIDPARAM;
        }
        put(p1, base.add(cursor as usize));
        if cursor + bytes <= st.buflen {
            put(n1, bytes);
            if !p2.is_null() {
                put(p2, null_mut());
            }
            if !n2.is_null() {
                put(n2, 0);
            }
        } else {
            put(n1, st.buflen - cursor);
            if !p2.is_null() {
                put(p2, base);
            }
            if !n2.is_null() {
                put(n2, bytes - (st.buflen - cursor));
            }
        }
    }
    DS_OK
}
unsafe extern "system" fn p_play(this: P, _r1: u32, _r2: u32, flags: u32) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    if flags & DSBPLAY_LOOPING == 0 {
        return DSERR_INVALIDPARAM;
    }
    if let Ok(dev) = pdev(p) {
        lock(&dev.st).stopped = false;
    }
    DS_OK
}
unsafe extern "system" fn p_stop(this: P) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    if let Ok(dev) = pdev(p) {
        lock(&dev.st).stopped = true;
    }
    DS_OK
}
unsafe extern "system" fn p_set_pos(_this: P, _pos: u32) -> HRESULT {
    DSERR_INVALIDCALL
}
unsafe extern "system" fn p_set_freq(_this: P, _f: u32) -> HRESULT {
    DSERR_CONTROLUNAVAIL
}
unsafe extern "system" fn p_set_format(this: P, wfx: *const u8) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let mut st = lock(&dev.st);
    if st.prio == DSSCL_NORMAL {
        return DSERR_PRIOLEVELNEEDED;
    }
    if wfx.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: the app's WAVEFORMATEX.
    let w = unsafe { Wfx::read(wfx) };
    let hr = check_primary_format(&w);
    if hr != DS_OK {
        return hr;
    }
    // SAFETY: as above.
    let mut copy = unsafe { copy_format(wfx) };
    if st.prio == DSSCL_WRITEPRIMARY {
        if w.tag == WAVE_FORMAT_EXTENSIBLE
            && copy.len() >= 20
            && u16::from_le_bytes([copy[18], copy[19]]) == 0
        {
            let b = w.bits.to_le_bytes();
            copy[18..20].copy_from_slice(&b);
        }
        let old = std::mem::replace(&mut st.primary_fmt, copy);
        let hr = dev.reopen(&mut st, true);
        if hr < 0 {
            st.primary_fmt = old;
        }
        return hr;
    }
    st.primary_fmt = copy;
    DS_OK
}
unsafe extern "system" fn p_unlock(
    this: P,
    p1: *mut u8,
    _n1: u32,
    p2: *mut u8,
    _n2: u32,
) -> HRESULT {
    // SAFETY: a live Primary.
    let p = unsafe { prim(this) };
    let dev = match pdev(p) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let st = lock(&dev.st);
    if st.prio != DSSCL_WRITEPRIMARY {
        return DSERR_PRIOLEVELNEEDED;
    }
    let base = st.buffer.as_ptr() as usize;
    let end = base + st.buflen as usize;
    let inside = |q: *mut u8| q.is_null() || ((q as usize) >= base && (q as usize) < end);
    if !inside(p1) || !inside(p2) {
        return DSERR_INVALIDPARAM;
    }
    DS_OK
}

// --- IKsPropertySet of the primary

unsafe fn pk<'a>(this: P) -> &'a Primary {
    // SAFETY: the IKsPropertySet of a live Primary.
    unsafe { obj(this, 2) }
}
unsafe extern "system" fn pk_qi(this: P, riid: *const GUID, out: *mut P) -> HRESULT {
    // SAFETY: forwarded.
    unsafe { p_qi(iface(pk(this), 0), riid, out) }
}
unsafe extern "system" fn pk_addref(this: P) -> u32 {
    // SAFETY: a live Primary.
    let p = unsafe { pk(this) };
    add_ref(&p.refiks, &p.num)
}
unsafe extern "system" fn pk_release(this: P) -> u32 {
    // SAFETY: a live Primary.
    let p = unsafe { pk(this) };
    let n = capped_dec(&p.refiks);
    if n == 0 {
        capped_dec(&p.num);
    }
    n as u32
}

// --- IDirectSound3DListener

unsafe fn lp<'a>(this: P) -> &'a Primary {
    // SAFETY: the IDirectSound3DListener of a live Primary.
    unsafe { obj(this, 1) }
}
unsafe extern "system" fn l_qi(this: P, riid: *const GUID, out: *mut P) -> HRESULT {
    // SAFETY: forwarded.
    unsafe { p_qi(iface(lp(this), 0), riid, out) }
}
unsafe extern "system" fn l_addref(this: P) -> u32 {
    // SAFETY: a live Primary.
    let p = unsafe { lp(this) };
    add_ref(&p.ref3d, &p.num)
}
unsafe extern "system" fn l_release(this: P) -> u32 {
    // SAFETY: a live Primary.
    let p = unsafe { lp(this) };
    let n = capped_dec(&p.ref3d);
    if n == 0 {
        capped_dec(&p.num);
    }
    n as u32
}
fn with_l<R: Default>(this: P, f: impl FnOnce(&mut DevState) -> R) -> R {
    // SAFETY: a live Primary (the method's contract).
    let p = unsafe { lp(this) };
    match pdev(p) {
        Ok(dev) => f(&mut lock(&dev.st)),
        Err(_) => R::default(),
    }
}
/// DSOUND_ChangeListener: every buffer waiting for a recalculation gets one.
fn change_listener(st: &mut DevState) {
    let (r, c, l, sp) = (st.dev_rate(), st.dev_ch(), st.listener, st.speakers);
    for v in st.voices.iter_mut().flatten() {
        if v.need_recalc {
            v.calc3d(&l, &sp, r, c);
        }
    }
}
fn set_l(this: P, apply: u32, f: impl FnOnce(&mut Listener)) -> HRESULT {
    with_l(this, |st| {
        f(&mut st.listener);
        if apply == DS3D_IMMEDIATE {
            st.listener_recalc = false;
            change_listener(st);
        }
        st.listener_recalc = true;
    });
    DS_OK
}
unsafe extern "system" fn l_get_all(this: P, out: *mut Listener) -> HRESULT {
    // SAFETY: the app's DS3DLISTENER, size checked first.
    unsafe {
        if out.is_null() || ((*out).size as usize) < std::mem::size_of::<Listener>() {
            return DSERR_INVALIDPARAM;
        }
        put(out, with_l(this, |st| st.listener));
    }
    DS_OK
}
unsafe extern "system" fn l_get_distance(this: P, o: *mut f32) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with_l(this, |st| st.listener.distance_factor)) }
}
unsafe extern "system" fn l_get_doppler(this: P, o: *mut f32) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with_l(this, |st| st.listener.doppler_factor)) }
}
unsafe extern "system" fn l_get_orient(this: P, f: *mut Vec3, t: *mut Vec3) -> HRESULT {
    if f.is_null() || t.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let (a, b) = with_l(this, |st| (st.listener.front, st.listener.top));
    // SAFETY: the app's out pointers, non-null (checked above).
    unsafe {
        put(f, a);
        put(t, b);
    }
    DS_OK
}
unsafe extern "system" fn l_get_pos(this: P, o: *mut Vec3) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with_l(this, |st| st.listener.position)) }
}
unsafe extern "system" fn l_get_rolloff(this: P, o: *mut f32) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with_l(this, |st| st.listener.rolloff_factor)) }
}
unsafe extern "system" fn l_get_vel(this: P, o: *mut Vec3) -> HRESULT {
    // the app's out pointer: null is DSERR_INVALIDPARAM, never written through
    // SAFETY: o is null or the app's out value.
    unsafe { put_out(o, with_l(this, |st| st.listener.velocity)) }
}
unsafe extern "system" fn l_set_all(this: P, p: *const Listener, apply: u32) -> HRESULT {
    if p.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: the app's DS3DLISTENER.
    let n = unsafe { p.read_unaligned() };
    set_l(this, apply, |l| *l = n)
}
unsafe extern "system" fn l_set_distance(this: P, v: f32, apply: u32) -> HRESULT {
    set_l(this, apply, |l| l.distance_factor = v)
}
unsafe extern "system" fn l_set_doppler(this: P, v: f32, apply: u32) -> HRESULT {
    set_l(this, apply, |l| l.doppler_factor = v)
}
#[allow(
    clippy::too_many_arguments,
    reason = "IDirectSound3DListener::SetOrientation"
)]
unsafe extern "system" fn l_set_orient(
    this: P,
    xf: f32,
    yf: f32,
    zf: f32,
    xt: f32,
    yt: f32,
    zt: f32,
    apply: u32,
) -> HRESULT {
    let front = Vec3::new(xf, yf, zf);
    let top = Vec3::new(xt, yt, zt);
    if angle_deg(front, top) == 0.0 {
        return DSERR_INVALIDPARAM;
    }
    set_l(this, apply, |l| {
        l.front = front;
        l.top = top;
    })
}
unsafe extern "system" fn l_set_pos(this: P, x: f32, y: f32, z: f32, apply: u32) -> HRESULT {
    set_l(this, apply, |l| l.position = Vec3::new(x, y, z))
}
unsafe extern "system" fn l_set_rolloff(this: P, v: f32, apply: u32) -> HRESULT {
    set_l(this, apply, |l| l.rolloff_factor = v)
}
unsafe extern "system" fn l_set_vel(this: P, x: f32, y: f32, z: f32, apply: u32) -> HRESULT {
    set_l(this, apply, |l| l.velocity = Vec3::new(x, y, z))
}
unsafe extern "system" fn l_commit(this: P) -> HRESULT {
    with_l(this, change_listener);
    DS_OK
}

// =============================================================================================
// Class factory

#[repr(C)]
pub struct Factory {
    vt: *const Vt<5>,
    has8: bool,
}
// SAFETY: immutable statics.
unsafe impl Sync for Factory {}

static CF_VT: Vt<5> = Vt([
    cf_qi as *const (),
    cf_addref as *const (),
    cf_release as *const (),
    cf_create as *const (),
    cf_lock as *const (),
]);
pub static CF_DS: Factory = Factory {
    vt: &CF_VT,
    has8: false,
};
pub static CF_DS8: Factory = Factory {
    vt: &CF_VT,
    has8: true,
};

unsafe extern "system" fn cf_qi(this: P, riid: *const GUID, out: *mut P) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: out checked; riid checked non-null.
    unsafe {
        *out = null_mut();
        let Some(r) = riid.as_ref() else {
            return E_INVALIDARG;
        };
        if *r == IID_IUNKNOWN || *r == IID_ICLASSFACTORY {
            *out = this;
            return DS_OK;
        }
    }
    E_NOINTERFACE
}
unsafe extern "system" fn cf_addref(_this: P) -> u32 {
    2
}
unsafe extern "system" fn cf_release(_this: P) -> u32 {
    1
}
unsafe extern "system" fn cf_create(this: P, outer: P, riid: *const GUID, out: *mut P) -> HRESULT {
    if !outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    if out.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // SAFETY: this is one of the static factories; out checked; riid checked non-null.
    unsafe {
        let Some(riid) = riid.as_ref() else {
            *out = null_mut();
            return DSERR_INVALIDPARAM;
        };
        let f: &Factory = obj(this, 0);
        ds_create(riid, out, f.has8)
    }
}
unsafe extern "system" fn cf_lock(_this: P, _l: i32) -> HRESULT {
    DS_OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null;

    fn factory() -> P {
        std::ptr::from_ref(&CF_DS8).cast_mut().cast()
    }

    #[test]
    fn null_riid_is_an_error_not_a_crash() {
        let mut out: P = std::ptr::dangling_mut();
        // SAFETY: the static factory and a DirectSound object it makes (no device yet); a null
        // riid is what is being tested.
        unsafe {
            assert_eq!(cf_qi(factory(), null(), &mut out), E_INVALIDARG);
            assert!(out.is_null());
            out = std::ptr::dangling_mut();
            assert_eq!(
                cf_create(factory(), null_mut(), null(), &mut out),
                DSERR_INVALIDPARAM
            );
            assert!(out.is_null());
            assert_eq!(
                cf_create(factory(), null_mut(), &IID_IDIRECTSOUND8, &mut out),
                DS_OK
            );
            assert!(!out.is_null());
            let ds = out;
            let mut q: P = std::ptr::dangling_mut();
            assert_eq!(ds_qi(ds, null(), &mut q), E_INVALIDARG);
            assert!(q.is_null());
            assert_eq!(ds_qi(ds, &IID_IUNKNOWN, &mut q), DS_OK);
            ds_unk_release(q);
            ds_release(ds);
        }
    }
}
