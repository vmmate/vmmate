//! macOS and Wine-unix primitives the engine uses: os_unfair_lock, dispatch semaphores, the host
//! clock, dynamic loading, CoreAudio/AudioUnit (from Apple's SDK headers), and the ntdll.so
//! functions a Wine unix library may call on a Wine thread (resolved at run time, never linked).

#![allow(non_upper_case_globals, reason = "Apple's and Wine's constant names")]

use std::cell::UnsafeCell;
use std::ffi::{CStr, c_char, c_void};
use std::ops::{Deref, DerefMut};
use std::sync::OnceLock;

// ---- os_unfair_lock: a lock the CoreAudio I/O thread may take (priority-donating) ----

unsafe extern "C" {
    fn os_unfair_lock_lock(l: *mut u32);
    fn os_unfair_lock_unlock(l: *mut u32);
    fn os_unfair_lock_trylock(l: *mut u32) -> bool;
}

pub struct UnfairLock<T> {
    lock: UnsafeCell<u32>,
    data: UnsafeCell<T>,
}

// SAFETY: access to `data` is serialised by the lock
unsafe impl<T: Send> Sync for UnfairLock<T> {}
// SAFETY: as above
unsafe impl<T: Send> Send for UnfairLock<T> {}

pub struct Guard<'a, T> {
    l: &'a UnfairLock<T>,
}

impl<T> UnfairLock<T> {
    pub const fn new(v: T) -> Self {
        UnfairLock {
            lock: UnsafeCell::new(0),
            data: UnsafeCell::new(v),
        }
    }
    pub fn lock(&self) -> Guard<'_, T> {
        // SAFETY: the lock word lives as long as self; OS_UNFAIR_LOCK_INIT is 0
        unsafe { os_unfair_lock_lock(self.lock.get()) };
        Guard { l: self }
    }
    /// The lock if it is free now (never waits: the render callback's way in).
    pub fn try_lock(&self) -> Option<Guard<'_, T>> {
        // SAFETY: as in lock. The guard is made only when the lock was taken (a guard made and
        // dropped otherwise would unlock someone else's lock).
        if unsafe { os_unfair_lock_trylock(self.lock.get()) } {
            Some(Guard { l: self })
        } else {
            None
        }
    }
    /// The lock without ever parking on it: trylock and yield. The real-time thread's unlock only
    /// enters the kernel to wake a parked waiter, so with every other taker on this path it stays
    /// a plain atomic. For short critical sections (the holder is that thread, or a thread doing
    /// bounded work).
    pub fn lock_spin(&self) -> Guard<'_, T> {
        loop {
            if let Some(g) = self.try_lock() {
                return g;
            }
            std::thread::yield_now();
        }
    }
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard holds the lock
        unsafe { &*self.l.data.get() }
    }
}
impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard holds the lock
        unsafe { &mut *self.l.data.get() }
    }
}
impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        // SAFETY: locked by this guard
        unsafe { os_unfair_lock_unlock(self.l.lock.get()) };
    }
}

// ---- dispatch semaphores (signal is safe from the real-time I/O thread) ----

unsafe extern "C" {
    fn dispatch_semaphore_create(value: isize) -> *mut c_void;
    fn dispatch_semaphore_signal(s: *mut c_void) -> isize;
    fn dispatch_semaphore_wait(s: *mut c_void, timeout: u64) -> isize;
    fn dispatch_time(when: u64, delta: i64) -> u64;
    fn dispatch_release(o: *mut c_void);
}

pub struct Semaphore(*mut c_void);
// SAFETY: dispatch objects are thread-safe
unsafe impl Send for Semaphore {}
// SAFETY: as above
unsafe impl Sync for Semaphore {}

impl Semaphore {
    pub fn new() -> Semaphore {
        // SAFETY: plain constructor
        Semaphore(unsafe { dispatch_semaphore_create(0) })
    }
    pub fn signal(&self) {
        // SAFETY: a live semaphore
        unsafe { dispatch_semaphore_signal(self.0) };
    }
    /// true when signalled, false on timeout
    pub fn wait_ns(&self, ns: i64) -> bool {
        // SAFETY: a live semaphore; DISPATCH_TIME_NOW = 0
        unsafe { dispatch_semaphore_wait(self.0, dispatch_time(0, ns)) == 0 }
    }
}
impl Default for Semaphore {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for Semaphore {
    fn drop(&mut self) {
        // SAFETY: the last reference (a semaphore is released at its initial value or above)
        unsafe {
            while dispatch_semaphore_wait(self.0, 0) == 0 {}
            dispatch_release(self.0);
        }
    }
}

// ---- host clock ----

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}
unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(t: *mut Timebase) -> i32;
    fn mach_wait_until(deadline: u64) -> i32;
    fn pthread_set_qos_class_self_np(qos: u32, relative: i32) -> i32;
}

/// QOS_CLASS_USER_INTERACTIVE
const QOS_USER_INTERACTIVE: u32 = 0x21;

/// Sleeps until host time `deadline`; a signal may end it early (callers re-check the time).
pub fn wait_until(deadline: u64) {
    // SAFETY: no pointers
    unsafe { mach_wait_until(deadline) };
}

/// The calling thread at user-interactive QoS. Best effort: refused once Wine set a pthread
/// priority on the thread.
pub fn set_interactive_qos() {
    // SAFETY: no pointers; acts on the calling thread
    unsafe { pthread_set_qos_class_self_np(QOS_USER_INTERACTIVE, 0) };
}

pub fn host_now() -> u64 {
    // SAFETY: no arguments
    unsafe { mach_absolute_time() }
}

/// host ticks -> nanoseconds
pub fn host_to_ns(t: u64) -> u64 {
    let (n, d) = timebase();
    (t as u128 * n as u128 / d as u128) as u64
}

/// nanoseconds -> host ticks
pub fn ns_to_host(ns: u64) -> u64 {
    let (n, d) = timebase();
    (ns as u128 * d as u128 / n as u128) as u64
}

fn timebase() -> (u64, u64) {
    static TB: OnceLock<(u64, u64)> = OnceLock::new();
    *TB.get_or_init(|| {
        let mut tb = Timebase { numer: 1, denom: 1 };
        // SAFETY: writes the struct
        unsafe { mach_timebase_info(&mut tb) };
        (tb.numer.max(1) as u64, tb.denom.max(1) as u64)
    })
}

// ---- dynamic loading ----

pub const RTLD_NOW: i32 = 0x2;
pub const RTLD_LOCAL: i32 = 0x4;
pub const RTLD_NOLOAD: i32 = 0x10;

#[repr(C)]
struct DlInfo {
    fname: *const c_char,
    fbase: *mut c_void,
    sname: *const c_char,
    saddr: *mut c_void,
}
unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
    fn dlsym(h: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dladdr(addr: *const c_void, info: *mut DlInfo) -> i32;
}

/// The directory this library was loaded from (lib/wine/aarch64-unix).
pub fn own_dir() -> Option<String> {
    let mut info = DlInfo {
        fname: std::ptr::null(),
        fbase: std::ptr::null_mut(),
        sname: std::ptr::null(),
        saddr: std::ptr::null_mut(),
    };
    // SAFETY: an address inside this library; dladdr fills `info`
    if unsafe { dladdr(own_dir as *const c_void, &mut info) } == 0 || info.fname.is_null() {
        return None;
    }
    // SAFETY: dladdr's file name is a NUL-terminated string owned by dyld
    let p = unsafe { CStr::from_ptr(info.fname) }
        .to_string_lossy()
        .into_owned();
    Some(
        p.rsplit_once('/')
            .map_or(".".into(), |(d, _)| d.to_string()),
    )
}

pub fn dl_open(path: &str, mode: i32) -> *mut c_void {
    let c = std::ffi::CString::new(path).unwrap_or_default();
    // SAFETY: a NUL-terminated path
    unsafe { dlopen(c.as_ptr(), mode) }
}

/// # Safety
/// `h` is null or a handle from dlopen.
pub unsafe fn dl_sym(h: *mut c_void, name: &CStr) -> *mut c_void {
    if h.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: a handle from dlopen, a NUL-terminated name
    unsafe { dlsym(h, name.as_ptr()) }
}

// ---- ntdll.so (Wine's unix side), on Wine threads only ----

pub type NtStatus = u32;

pub type SetEventFn = unsafe extern "C" fn(usize, *mut i32) -> NtStatus;
pub type AllocFn =
    unsafe extern "C" fn(usize, *mut *mut c_void, usize, *mut usize, u32, u32) -> NtStatus;
pub type FreeFn = unsafe extern "C" fn(usize, *mut *mut c_void, *mut usize, u32) -> NtStatus;
pub type QpcFn = unsafe extern "C" fn(*mut i64, *mut i64) -> NtStatus;
pub type WaitFn = unsafe extern "C" fn(usize, u8, *const i64) -> NtStatus;
pub type CloseFn = unsafe extern "C" fn(usize) -> NtStatus;

pub struct Ntdll {
    pub set_event: SetEventFn,
    pub alloc: AllocFn,
    pub free: FreeFn,
    pub qpc: QpcFn,
    pub wait: WaitFn,
    pub close: CloseFn,
}

pub const CURRENT_PROCESS: usize = usize::MAX;
pub const MEM_COMMIT: u32 = 0x1000;
pub const MEM_RELEASE: u32 = 0x8000;
pub const PAGE_READWRITE: u32 = 0x04;

/// ntdll.so's exports, found in the already loaded library beside this one.
pub fn ntdll() -> Option<&'static Ntdll> {
    static NT: OnceLock<Option<Ntdll>> = OnceLock::new();
    NT.get_or_init(|| {
        let dir = own_dir()?;
        let mut h = dl_open(&format!("{dir}/ntdll.so"), RTLD_NOW | RTLD_NOLOAD);
        if h.is_null() {
            // RTLD_DEFAULT: the process's global symbols
            h = -2isize as *mut c_void;
        }
        let f = |n: &CStr| {
            // SAFETY: plain lookup
            let p = unsafe { dlsym(h, n.as_ptr()) };
            (!p.is_null()).then_some(p)
        };
        // SAFETY: the signatures of ntdll's Nt* functions (winternl.h) on an arm64 host
        unsafe {
            Some(Ntdll {
                set_event: std::mem::transmute::<*mut c_void, SetEventFn>(f(c"NtSetEvent")?),
                alloc: std::mem::transmute::<*mut c_void, AllocFn>(f(c"NtAllocateVirtualMemory")?),
                free: std::mem::transmute::<*mut c_void, FreeFn>(f(c"NtFreeVirtualMemory")?),
                qpc: std::mem::transmute::<*mut c_void, QpcFn>(f(c"NtQueryPerformanceCounter")?),
                wait: std::mem::transmute::<*mut c_void, WaitFn>(f(c"NtWaitForSingleObject")?),
                close: std::mem::transmute::<*mut c_void, CloseFn>(f(c"NtClose")?),
            })
        }
    })
    .as_ref()
}

// ---- CoreAudio / AudioUnit / CoreFoundation (Apple SDK headers) ----

pub type OsStatus = i32;
pub type AudioObjectId = u32;
pub type AudioUnit = *mut c_void;

const fn fourcc(s: &[u8; 4]) -> u32 {
    ((s[0] as u32) << 24) | ((s[1] as u32) << 16) | ((s[2] as u32) << 8) | s[3] as u32
}

pub const kAudioObjectSystemObject: AudioObjectId = 1;
pub const kAudioObjectUnknown: AudioObjectId = 0;
pub const kScopeGlobal: u32 = fourcc(b"glob");
pub const kScopeInput: u32 = fourcc(b"inpt");
pub const kScopeOutput: u32 = fourcc(b"outp");
pub const kDefaultOutputDevice: u32 = fourcc(b"dOut");
pub const kTranslateUIDToDevice: u32 = fourcc(b"uidd");
pub const kDeviceStreams: u32 = fourcc(b"stm#");
pub const kNominalSampleRate: u32 = fourcc(b"nsrt");
pub const kStreamConfiguration: u32 = fourcc(b"slay");
pub const kLatency: u32 = fourcc(b"ltnc");
pub const kSafetyOffset: u32 = fourcc(b"saft");
pub const kBufferFrameSize: u32 = fourcc(b"fsiz");
pub const kBufferFrameSizeRange: u32 = fourcc(b"fsz#");
pub const kDeviceIsAlive: u32 = fourcc(b"livn");

pub const kAudioUnitType_Output: u32 = fourcc(b"auou");
pub const kAudioUnitSubType_HALOutput: u32 = fourcc(b"ahal");
pub const kAudioUnitManufacturer_Apple: u32 = fourcc(b"appl");
pub const kAudioOutputUnitProperty_CurrentDevice: u32 = 2000;
pub const kAudioUnitProperty_StreamFormat: u32 = 8;
pub const kAudioUnitProperty_SetRenderCallback: u32 = 23;
pub const kAudioUnitProperty_MaximumFramesPerSlice: u32 = 14;
pub const kAudioUnitScope_Global: u32 = 0;
pub const kAudioUnitScope_Input: u32 = 1;
pub const kAudioFormatLinearPCM: u32 = fourcc(b"lpcm");
pub const kAudioFormatFlagIsFloat: u32 = 1;
pub const kAudioFormatFlagIsPacked: u32 = 8;

#[repr(C)]
pub struct PropAddr {
    pub selector: u32,
    pub scope: u32,
    pub element: u32,
}

#[repr(C)]
#[derive(Default)]
pub struct Asbd {
    pub sample_rate: f64,
    pub format_id: u32,
    pub format_flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub bytes_per_frame: u32,
    pub channels_per_frame: u32,
    pub bits_per_channel: u32,
    pub reserved: u32,
}

#[repr(C)]
pub struct ComponentDesc {
    pub kind: u32,
    pub sub_type: u32,
    pub manufacturer: u32,
    pub flags: u32,
    pub flags_mask: u32,
}

#[repr(C)]
pub struct AudioBuffer {
    pub channels: u32,
    pub size: u32,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct AudioBufferList {
    pub count: u32,
    pub buffers: [AudioBuffer; 1],
}

/// AudioTimeStamp: only the leading members are read
#[repr(C)]
pub struct AudioTimeStamp {
    pub sample_time: f64,
    pub host_time: u64,
}

pub type RenderProc = unsafe extern "C" fn(
    *mut c_void,
    *mut u32,
    *const AudioTimeStamp,
    u32,
    u32,
    *mut AudioBufferList,
) -> OsStatus;

#[repr(C)]
pub struct RenderCallback {
    pub proc_: RenderProc,
    pub refcon: *mut c_void,
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    pub fn AudioObjectGetPropertyDataSize(
        obj: AudioObjectId,
        addr: *const PropAddr,
        qsize: u32,
        qdata: *const c_void,
        size: *mut u32,
    ) -> OsStatus;
    pub fn AudioObjectGetPropertyData(
        obj: AudioObjectId,
        addr: *const PropAddr,
        qsize: u32,
        qdata: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> OsStatus;
    pub fn AudioObjectSetPropertyData(
        obj: AudioObjectId,
        addr: *const PropAddr,
        qsize: u32,
        qdata: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> OsStatus;
    pub fn AudioObjectAddPropertyListener(
        obj: AudioObjectId,
        addr: *const PropAddr,
        listener: PropListener,
        client: *mut c_void,
    ) -> OsStatus;
    pub fn AudioObjectRemovePropertyListener(
        obj: AudioObjectId,
        addr: *const PropAddr,
        listener: PropListener,
        client: *mut c_void,
    ) -> OsStatus;
}

/// AudioObjectPropertyListenerProc
pub type PropListener =
    unsafe extern "C" fn(AudioObjectId, u32, *const PropAddr, *mut c_void) -> OsStatus;

/// Whether `dev` still exists (kAudioDevicePropertyDeviceIsAlive; an unanswered query is "gone").
pub fn device_alive(dev: AudioObjectId) -> bool {
    get_prop::<u32>(dev, kDeviceIsAlive, kScopeGlobal).is_some_and(|v| v != 0)
}

#[link(name = "AudioUnit", kind = "framework")]
unsafe extern "C" {}
#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    pub fn AudioComponentFindNext(after: *mut c_void, desc: *const ComponentDesc) -> *mut c_void;
    pub fn AudioComponentInstanceNew(comp: *mut c_void, out: *mut AudioUnit) -> OsStatus;
    pub fn AudioComponentInstanceDispose(unit: AudioUnit) -> OsStatus;
    pub fn AudioUnitSetProperty(
        unit: AudioUnit,
        id: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        size: u32,
    ) -> OsStatus;
    pub fn AudioUnitInitialize(unit: AudioUnit) -> OsStatus;
    pub fn AudioUnitUninitialize(unit: AudioUnit) -> OsStatus;
    pub fn AudioOutputUnitStart(unit: AudioUnit) -> OsStatus;
    pub fn AudioOutputUnitStop(unit: AudioUnit) -> OsStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, enc: u32)
    -> *const c_void;
    fn CFRelease(o: *const c_void);
}

fn get_prop<T: Default>(obj: AudioObjectId, sel: u32, scope: u32) -> Option<T> {
    let addr = PropAddr {
        selector: sel,
        scope,
        element: 0,
    };
    let mut v = T::default();
    let mut size = std::mem::size_of::<T>() as u32;
    // SAFETY: `v` holds `size` bytes
    let sc = unsafe {
        AudioObjectGetPropertyData(
            obj,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            &mut v as *mut T as *mut c_void,
        )
    };
    (sc == 0).then_some(v)
}

pub fn default_output_device() -> AudioObjectId {
    get_prop::<u32>(kAudioObjectSystemObject, kDefaultOutputDevice, kScopeGlobal)
        .unwrap_or(kAudioObjectUnknown)
}

/// Unknown or unreadable counts as having input (Wine's rule, patch 0155: refuse rather than
/// guess).
pub fn device_has_input(dev: AudioObjectId) -> bool {
    if dev == kAudioObjectUnknown {
        return true;
    }
    let addr = PropAddr {
        selector: kDeviceStreams,
        scope: kScopeInput,
        element: 0,
    };
    let mut size = 0u32;
    // SAFETY: a size query
    let sc = unsafe { AudioObjectGetPropertyDataSize(dev, &addr, 0, std::ptr::null(), &mut size) };
    sc != 0 || size != 0
}

/// Whether an output unit may be made for `dev` without macOS asking for the microphone: neither
/// the device nor the default output device (which the unit's constructor binds first) has input
/// streams. Unlike Wine's driver this has no microphone-grant exception.
pub fn output_unit_allowed(dev: AudioObjectId) -> bool {
    dev != kAudioObjectUnknown
        && !device_has_input(dev)
        && !device_has_input(default_output_device())
}

/// An endpoint's UID (from get_endpoint_ids) -> the CoreAudio device.
pub fn device_from_uid(uid: &CStr) -> AudioObjectId {
    // SAFETY: a NUL-terminated UTF-8 string; the CFString is released below
    unsafe {
        let s = CFStringCreateWithCString(std::ptr::null(), uid.as_ptr(), 0x0800_0100);
        if s.is_null() {
            return kAudioObjectUnknown;
        }
        let addr = PropAddr {
            selector: kTranslateUIDToDevice,
            scope: kScopeGlobal,
            element: 0,
        };
        let mut id: u32 = kAudioObjectUnknown;
        let mut size = 4u32;
        let sc = AudioObjectGetPropertyData(
            kAudioObjectSystemObject,
            &addr,
            8,
            &s as *const _ as *const c_void,
            &mut size,
            &mut id as *mut u32 as *mut c_void,
        );
        CFRelease(s);
        if sc != 0 { kAudioObjectUnknown } else { id }
    }
}

/// The device's current I/O buffer size in frames.
pub fn buffer_frame_size(dev: AudioObjectId) -> Option<u32> {
    get_prop::<u32>(dev, kBufferFrameSize, kScopeGlobal)
}

/// AudioValueRange
#[repr(C)]
#[derive(Default)]
struct ValueRange {
    min: f64,
    max: f64,
}

/// The sizes the device's I/O buffer can take, in frames.
pub fn buffer_frame_range(dev: AudioObjectId) -> Option<(u32, u32)> {
    let r = get_prop::<ValueRange>(dev, kBufferFrameSizeRange, kScopeGlobal)?;
    (r.min >= 1.0 && r.max >= r.min).then_some((r.min as u32, r.max as u32))
}

/// Asks for the device's I/O buffer size. The device serves its clients' smallest. May block on
/// coreaudiod: off the application's threads, bounded (host.rs).
pub fn set_buffer_frame_size(dev: AudioObjectId, frames: u32) -> bool {
    let addr = PropAddr {
        selector: kBufferFrameSize,
        scope: kScopeGlobal,
        element: 0,
    };
    // SAFETY: a u32 property, its size passed
    unsafe {
        AudioObjectSetPropertyData(
            dev,
            &addr,
            0,
            std::ptr::null(),
            4,
            &frames as *const u32 as *const c_void,
        ) == 0
    }
}

pub fn nominal_rate(dev: AudioObjectId) -> Option<f64> {
    get_prop::<f64>(dev, kNominalSampleRate, kScopeGlobal)
}

pub fn output_channels(dev: AudioObjectId) -> Option<u32> {
    let addr = PropAddr {
        selector: kStreamConfiguration,
        scope: kScopeOutput,
        element: 0,
    };
    let mut size = 0u32;
    // SAFETY: size query, then a buffer of that size (u64-aligned)
    unsafe {
        if AudioObjectGetPropertyDataSize(dev, &addr, 0, std::ptr::null(), &mut size) != 0
            || size < 8
        {
            return None;
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        if AudioObjectGetPropertyData(
            dev,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            buf.as_mut_ptr() as *mut c_void,
        ) != 0
        {
            return None;
        }
        let base = buf.as_ptr() as *const u8;
        let n = *(base as *const u32);
        let mut ch = 0;
        for i in 0..n as usize {
            // AudioBufferList: u32 count, then 16-byte AudioBuffers starting at offset 8
            let off = 8 + i * 16;
            if off + 4 > size as usize {
                break;
            }
            ch += *(base.add(off) as *const u32);
        }
        (ch > 0).then_some(ch)
    }
}

/// Output latency of the device in frames: its latency, its safety offset, and the largest of its
/// output streams' latencies.
pub fn output_latency_frames(dev: AudioObjectId) -> u32 {
    let lat = get_prop::<u32>(dev, kLatency, kScopeOutput).unwrap_or(0);
    let safety = get_prop::<u32>(dev, kSafetyOffset, kScopeOutput).unwrap_or(0);
    let addr = PropAddr {
        selector: kDeviceStreams,
        scope: kScopeOutput,
        element: 0,
    };
    let mut size = 0u32;
    let mut stream_lat = 0;
    // SAFETY: size query, then the stream id array
    unsafe {
        if AudioObjectGetPropertyDataSize(dev, &addr, 0, std::ptr::null(), &mut size) == 0
            && size >= 4
        {
            let mut ids = vec![0u32; size as usize / 4];
            if AudioObjectGetPropertyData(
                dev,
                &addr,
                0,
                std::ptr::null(),
                &mut size,
                ids.as_mut_ptr() as *mut c_void,
            ) == 0
            {
                for id in ids {
                    stream_lat =
                        stream_lat.max(get_prop::<u32>(id, kLatency, kScopeGlobal).unwrap_or(0));
                }
            }
        }
    }
    lat + safety + stream_lat
}
