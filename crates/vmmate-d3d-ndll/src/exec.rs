//! The executor interface: what a native device needs from the GPU side. On the Mac (rev 2.9)
//! [MacLib] resolves libvmmate_display's entry points from the image winemagic.so already
//! loaded, and each device's [MacDevice] adopts the ring and upload heap the i686 side initialized
//! and attached through winemagic on a Wine thread (so the executor's placement callback is
//! registered there). Every call it makes is a `_known` variant: the provider runs on the PE side,
//! outside any unix call, so a drain on this thread must never look a window's placement up.
//! A Present's placement kick goes back to the i686 side ([defer_kick], the
//! KICK slot of a WAKE tail). On Linux the tests use [Drain], the recorder's in-process drain, which
//! consumes every command at each kick (Presents included) and completes fences at submission.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use vmmate_d3d_w64abi::gpu_flags;

use crate::calltls::CallTls;
use crate::recorder::{Async, Mapping, Recorder};

pub trait Executor: Send + Sync {
    /// A recorder for a new device, its kick (and, with an asynchronous executor, its waits)
    /// attached. None: the device cannot be created (E_OUTOFMEMORY).
    fn recorder(&self) -> Option<Recorder>;

    /// Whether a real executor consumes the stream (the shadow policy, retire2::keeps_shadow).
    fn real(&self) -> bool;

    /// The handle FENCE and ROOM waits pass to magic_gpu_wait (WaitSlot.handle); 0 for an
    /// executor whose fences complete at submission (the drain).
    fn wait_handle(&self) -> u64 {
        0
    }

    /// Rev 2.9: the executor of one device from its probe's attachment. Ok(None): this executor
    /// serves every device itself (the drain); Err(Uncovered): it needs an attachment the probe
    /// lacks (the probe refuses UNCOVERED).
    fn bind(&self, _gpu: &Gpu) -> Result<Option<Box<dyn Executor>>, Uncovered> {
        Ok(None)
    }

    /// Rev 2.9: the attachment a bound device owns once the probe has told the i686 side so
    /// (gpu_owned = 1): dropping it detaches the executor and retires the regions.
    fn owned(&self) -> Option<Owned> {
        None
    }
}

/// Executor::bind's refusal: the executor needs an attachment the probe lacks.
#[derive(Debug)]
pub struct Uncovered;

/// The in-process drain (tests): host memory, every kick consumes the ring.
pub struct Drain;

impl Executor for Drain {
    fn recorder(&self) -> Option<Recorder> {
        let mut r = Recorder::new_host()?;
        r.disable_dyncb();
        let k = r.drain_kick()?;
        r.set_kick(k);
        Some(r)
    }

    fn real(&self) -> bool {
        false
    }
}

/// Rev 2.9: a device probe's executor attachment (Probe::gpu_*). Guest addresses for the retired
/// list, host addresses for the recorder (guest memory is host memory).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gpu {
    pub ring: u32,
    pub ring_len: u32,
    pub heap: u32,
    pub heap_len: u32,
    pub ring_host: u64,
    pub heap_host: u64,
    pub handle: u64,
    pub flags: u32,
}

/// libvmmate_display's entry points the native front calls (all safe off a Wine thread).
#[derive(Clone, Copy)]
pub struct Fns {
    /// vmm_gpu_kick_known(handle): consumes everything committed, known placements.
    pub kick: unsafe extern "C" fn(u64),
    /// vmm_gpu_kick_async_known(handle): wakes the executor thread, no Present window.
    pub kick_async: unsafe extern "C" fn(u64),
    /// vmm_gpu_wait(handle, value, timeout_ms) -> completed fence.
    pub wait: unsafe extern "C" fn(u64, u64, u32) -> u64,
    /// vmm_gpu_detach_known(handle): drains, waits for the GPU, forgets the mappings.
    pub detach: unsafe extern "C" fn(u64),
}

/// The Mac's executor library, resolved once (at provider init, else at the
/// first device probe).
pub struct MacLib(pub Fns);

#[cfg(target_os = "macos")]
impl MacLib {
    /// libvmmate_display as winemagic.so loaded it (never a second copy): its image by name, then
    /// dlopen(RTLD_NOLOAD) and dlsym. None when it is not loaded or lacks an entry point.
    pub fn open() -> Option<MacLib> {
        use std::ffi::{CStr, c_char, c_int, c_void};
        unsafe extern "C" {
            fn _dyld_image_count() -> u32;
            fn _dyld_get_image_name(i: u32) -> *const c_char;
            fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
            fn dlsym(h: *mut c_void, name: *const c_char) -> *mut c_void;
        }
        const RTLD_LAZY: c_int = 0x1;
        const RTLD_NOLOAD: c_int = 0x10;
        // SAFETY: dyld's image list; names are NUL-terminated strings dyld owns while the image is
        // loaded (libvmmate_display is never unloaded).
        let name = unsafe {
            (0.._dyld_image_count())
                .map(|i| _dyld_get_image_name(i))
                .find(|&n| {
                    !n.is_null()
                        && CStr::from_ptr(n)
                            .to_bytes()
                            .ends_with(b"/libvmmate_display.dylib")
                })?
        };
        // SAFETY: an image already loaded; NOLOAD only takes a reference.
        let h = unsafe { dlopen(name, RTLD_LAZY | RTLD_NOLOAD) };
        if h.is_null() {
            return None;
        }
        // SAFETY: symbol lookups in a live handle.
        let sym = |n: &CStr| unsafe { dlsym(h, n.as_ptr()) };
        let p = [
            sym(c"vmm_gpu_kick_known"),
            sym(c"vmm_gpu_kick_async_known"),
            sym(c"vmm_gpu_wait"),
            sym(c"vmm_gpu_detach_known"),
        ];
        if p.iter().any(|p| p.is_null()) {
            eprintln!(
                "vmmate-d3d-ndll: libvmmate_display lacks the _known entry points: native mode off"
            );
            return None;
        }
        // SAFETY: the signatures of vmmate-display gpu.rs's exports.
        unsafe {
            Some(MacLib(Fns {
                kick: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(u64)>(p[0]),
                kick_async: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(u64)>(p[1]),
                wait: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(u64, u64, u32) -> u64>(
                    p[2],
                ),
                detach: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(u64)>(p[3]),
            }))
        }
    }
}

impl Executor for MacLib {
    fn recorder(&self) -> Option<Recorder> {
        None
    }

    fn real(&self) -> bool {
        true
    }

    /// A device needs the i686 side's attachment, and an asynchronous executor: with a synchronous
    /// one a Present's kick would drain on this thread (rev 2.9, 880 row 191 L3).
    fn bind(&self, gpu: &Gpu) -> Result<Option<Box<dyn Executor>>, Uncovered> {
        if gpu.handle == 0
            || gpu.flags & gpu_flags::ASYNC == 0
            || gpu.ring == 0
            || gpu.heap == 0
            || gpu.ring_len == 0
            || gpu.heap_len == 0
        {
            return Err(Uncovered);
        }
        Ok(Some(Box::new(MacDevice {
            f: self.0,
            gpu: *gpu,
        })))
    }
}

/// One native device's executor: the probe's attachment, adopted.
pub struct MacDevice {
    pub f: Fns,
    pub gpu: Gpu,
}

impl Executor for MacDevice {
    fn recorder(&self) -> Option<Recorder> {
        let g = self.gpu;
        // SAFETY: the i686 side reserved both regions committed read/write and initialized the
        // ring before it attached it (Probe::gpu_*); the provider owns them from gpu_owned = 1 until
        // Owned's drop detaches the executor, which happens after this recorder is dropped (the
        // device state's field order), and only then does the i686 side free them (retired).
        let mut r = unsafe {
            let ring = Mapping::borrowed(g.ring_host as *mut u8, g.ring_len as usize);
            let heap = Mapping::borrowed(g.heap_host as *mut u8, g.heap_len as usize);
            Recorder::adopt(ring, heap).ok()?
        };
        r.disable_dyncb();
        r.set_a8_r8(crate::format::a8_as_r8());
        let (h, f) = (g.handle, self.f);
        // SAFETY: a live handle; the recorder and with it this closure are dropped before Owned
        // detaches it.
        r.set_kick(Box::new(move || unsafe { (f.kick)(h) }));
        r.set_async(Async {
            kick: Box::new(move |hwnd| {
                if hwnd != 0 {
                    defer_kick(h, hwnd as u32, f.kick_async);
                } else {
                    // SAFETY: as set_kick's: the handle outlives the recorder.
                    unsafe { (f.kick_async)(h) }
                }
            }),
            // SAFETY: as set_kick's: the handle outlives the recorder.
            wait: Box::new(move |value, ms| unsafe { (f.wait)(h, value, ms) }),
        });
        r.set_kick_async(crate::allon::on("VMMATE_GPU_KICK_ASYNC"));
        if crate::allon::on("VMMATE_RING_SPACE_WAIT") {
            r.set_ring_space_wait(true);
            // SAFETY: as set_kick's: the handle outlives the recorder.
            r.set_ring_reserve(std::sync::Arc::new(move |value, ms| unsafe {
                (f.wait)(h, value, ms)
            }));
        }
        Some(r)
    }

    fn real(&self) -> bool {
        true
    }

    fn wait_handle(&self) -> u64 {
        self.gpu.handle
    }

    fn owned(&self) -> Option<Owned> {
        Some(Owned {
            handle: self.gpu.handle,
            ring: self.gpu.ring,
            heap: self.gpu.heap,
            detach: self.f.detach,
        })
    }
}

/// A native device's executor attachment (rev 2.9). Kept in the device state after its recorder,
/// so it drops after the recorder (nothing writes the ring once detach returns, 880 row 191 M2);
/// dropping it detaches the executor, then queues the regions for the i686 side to free.
pub struct Owned {
    pub handle: u64,
    pub ring: u32,
    pub heap: u32,
    pub detach: unsafe extern "C" fn(u64),
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the attachment this device owned; detaching an unknown or detached handle is a
        // no-op (handles are never reused).
        unsafe { (self.detach)(self.handle) };
        retire(self.ring, self.heap);
    }
}

/// (ring, heap) guest regions whose executor was detached, for Probe::retired.
static RETIRED: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

fn retire(ring: u32, heap: u32) {
    RETIRED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((ring, heap));
}

/// Takes up to two retired pairs (under the lock, so no two probes hand out the same one).
pub fn take_retired() -> Vec<(u32, u32)> {
    let mut q = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
    let n = q.len().min(2);
    q.drain(..n).collect()
}

/// Puts pairs back (their copy_out to the probe failed).
pub fn unretire(pairs: &[(u32, u32)]) {
    let mut q = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
    for (i, p) in pairs.iter().enumerate() {
        q.insert(i, *p);
    }
}

/// A Present's placement kick waiting for the end of its call (the KICK slot of a WAKE tail).
#[derive(Clone, Copy)]
pub struct PendingKick {
    pub handle: u64,
    pub hwnd: u32,
    /// The native fallback: vmm_gpu_kick_async_known (the window keeps its last placement).
    pub native: unsafe extern "C" fn(u64),
}

impl PendingKick {
    /// Kicks without the placement lookup (no wake slot, or a call that ended another way).
    pub fn native(self) {
        note_unplaced();
        // SAFETY: a live handle: the recorder that deferred this kick is still alive in this call.
        unsafe { (self.native)(self.handle) }
    }
}

/// Present kicks that went out without a placement lookup.
static UNPLACED: AtomicU64 = AtomicU64::new(0);

/// Counts a Present kick that went out without its placement lookup.
pub fn note_unplaced() {
    UNPLACED.fetch_add(1, Ordering::Relaxed);
}

pub fn kicks_unplaced() -> u64 {
    UNPLACED.load(Ordering::Relaxed)
}

/// Holds a Present's kick for this call's end; an older one still held kicks natively first.
pub fn defer_kick(handle: u64, hwnd: u32, native: unsafe extern "C" fn(u64)) {
    if let Some(old) = CallTls::here().kick.replace(Some(PendingKick {
        handle,
        hwnd,
        native,
    })) {
        old.native();
    }
}

/// The kick this call deferred, if any.
pub fn take_kick(th: &CallTls) -> Option<PendingKick> {
    th.kick.take()
}

#[cfg(test)]
#[path = "exec_tests.rs"]
mod tests;
