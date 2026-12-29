//! Shared textures between the devices of one process: D3D11_RESOURCE_MISC_SHARED and
//! SHARED_KEYEDMUTEX 2D textures, IDXGIResource::GetSharedHandle, OpenSharedResource on any
//! of our devices (ID3D11Device, and ID3D10Device1 through it) and IDXGIKeyedMutex.
//!
//! Why: Office draws its UI with Direct2D on a Direct3D 10.1 device into keyed-mutex textures
//! created on a Direct3D 11 device, then composes them on the D3D11 device. With a null shared
//! handle it drew none of them (backgrounds only). Wine's d3d11 has no shared resources either,
//! so `d3d11=wine` showed the same.
//!
//! How (prior art: DXVK maps D3D11 shared resources to Vulkan external memory and keyed
//! mutexes to D3DKMT sync objects, which needs kernel-side handles; Wine's wined3d has none):
//! every device's executor runs in this process on the one system Metal device, so the
//! opener's executor gets the sharer's own MTLTexture (protocol 1.22 ShareTexture /
//! OpenSharedTexture, vmmate-gpu `shared.rs`): no copy and no IOSurface (unified memory).
//! The keyed mutex orders the two devices' GPU work: ReleaseSync submits the releasing
//! device's work and keeps its fence; the next AcquireSync on another device waits for that
//! fence before returning, so nothing the acquirer records can run before the releaser's
//! writes are done. Same-device hand-offs need no wait (one queue). Cross-process sharing
//! (the handle in another process) is not supported: OpenSharedResource answers
//! E_INVALIDARG for a handle this process did not make.
//!
//! Handles are legacy (non-NT) shared handles: 32-bit values (WOW64 apps pass them as
//! such), never NT handles (CloseHandle on one fails harmlessly, as the documentation says
//! not to call it). Bit 30 set, bits 16..29 a per-process salt (non-zero, from the process
//! id and the start time), bits 2..15 a counter, low bits 0b10 ([`handle_value`]): a handle
//! from another process (another salt) misses the table and opens nothing, instead of
//! silently opening an unrelated texture of this process.

use super::*;
use std::collections::HashMap;
use std::sync::{Condvar, OnceLock, Weak};

/// HRESULTs AcquireSync returns besides S_OK (success codes: windows-rs carries them as
/// errors, the vtable shim returns the code).
const WAIT_TIMEOUT_HR: HRESULT = HRESULT(0x102);
const WAIT_ABANDONED_HR: HRESULT = HRESULT(0x80);

/// The work a ReleaseSync left behind: the releasing device's recorder (not owned) and the
/// fence after which everything it recorded before the release is done.
#[derive(Clone)]
pub(crate) struct After {
    gpu: Weak<Mutex<Recorder>>,
    fence: u64,
}

/// A keyed mutex's state (platform-free, host-tested).
#[derive(Default)]
pub(crate) struct KmState {
    /// The key of the last ReleaseSync (0 at creation: the creator acquires with 0).
    pub(crate) key: u64,
    pub(crate) held: bool,
    /// A holder went away without releasing: the next acquire gets WAIT_ABANDONED.
    pub(crate) abandoned: bool,
    pub(crate) after: Option<After>,
}

/// What an acquire attempt does.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Try {
    Acquired,
    Abandoned,
    Wait,
}

impl KmState {
    pub(crate) fn try_acquire(&mut self, key: u64) -> Try {
        if self.abandoned {
            self.abandoned = false;
            return Try::Abandoned;
        }
        if !self.held && self.key == key {
            self.held = true;
            Try::Acquired
        } else {
            Try::Wait
        }
    }
    /// False: not held (DXGI_ERROR_INVALID_CALL).
    pub(crate) fn release(&mut self, key: u64, after: Option<After>) -> bool {
        if !self.held {
            return false;
        }
        self.held = false;
        self.key = key;
        self.after = after;
        true
    }
    /// The holder is gone without a release.
    pub(crate) fn abandon(&mut self) {
        if self.held {
            self.held = false;
            self.abandoned = true;
        }
    }
}

#[derive(Default)]
pub(crate) struct KeyedMutex {
    st: Mutex<KmState>,
    cv: Condvar,
}

/// One shared texture: what every device's object over it has in common.
pub(crate) struct SharedTex {
    handle: usize,
    /// This share's serial in the process (never reused): an NT handle's record names it, so a
    /// stale record cannot open a later share that got the same legacy handle value.
    serial: u32,
    /// The executor key (protocol 1.22).
    key: u64,
    /// The creator's description (what OpenSharedResource gives the opener).
    desc: D3D11_TEXTURE2D_DESC,
    /// The creator's recorder: an opener submits its share first.
    sharer: Weak<Mutex<Recorder>>,
    /// The creator's texture object: an opener holds it until its open is done, so the
    /// executor-side texture cannot go between the lookup and the executor's open.
    creator: OnceLock<Weak<Texture2DData>>,
    km: Option<KeyedMutex>,
}

/// The process's shared textures by handle (weak: a texture is shared while some device's
/// object over it lives).
static TABLE: Mutex<Option<HashMap<usize, Weak<SharedTex>>>> = Mutex::new(None);

/// Live handles per process (the counter's 14 bits).
const HANDLE_SLOTS: u32 = 1 << 14;

/// The handle of counter value `n` (mod [`HANDLE_SLOTS`]) under `salt` (1..=0x3fff).
pub(crate) fn handle_value(salt: u32, n: u32) -> usize {
    let salt = salt.clamp(1, 0x3fff);
    (0x4000_0000u32 | (salt << 16) | ((n % HANDLE_SLOTS) << 2) | 2) as usize
}

/// This process's salt: non-zero, from the process id and the start time.
fn salt() -> u32 {
    static SALT: OnceLock<u32> = OnceLock::new();
    *SALT.get_or_init(|| {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let x = std::process::id().wrapping_mul(0x9e37_79b9) ^ t.rotate_left(7);
        (x ^ (x >> 14) ^ (x >> 28)) % 0x3fff + 1
    })
}

/// The next free handle value (None: every slot is live).
fn next_handle(live: &HashMap<usize, Weak<SharedTex>>) -> Option<usize> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    (0..HANDLE_SLOTS)
        .map(|_| handle_value(salt(), NEXT.fetch_add(1, Ordering::Relaxed)))
        .find(|h| !live.contains_key(h))
}

/// The next share serial of this process (textures and fences; never reused, never 0).
fn next_serial() -> u32 {
    static SERIAL: AtomicU32 = AtomicU32::new(1);
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

/// D3D11_RESOURCE_MISC_SHARED_NTHANDLE.
const MISC_SHARED_NTHANDLE: u32 = 0x800;

/// The misc flags that make a texture shared.
pub(crate) const SHARED_MISC: u32 =
    D3D11_RESOURCE_MISC_SHARED.0 as u32 | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32;

/// Shares texture `id` of `gpu` (just created with `desc`): None when the executor cannot
/// (older consumer, no executor); the texture then stays unshared (a null handle, as before).
pub(crate) fn share(gpu: &Gpu, id: u32, desc: &D3D11_TEXTURE2D_DESC) -> Option<Arc<SharedTex>> {
    if desc.MiscFlags & SHARED_MISC == 0 || id == 0 {
        return None;
    }
    // Only GPU-only textures are shared: an opener's object has no CPU shadow, so a
    // mappable one would be mapped over nothing (D3D11 shares default-usage resources).
    if desc.Usage != D3D11_USAGE_DEFAULT || desc.CPUAccessFlags != 0 {
        log_line("shared texture: not default usage without CPU access, left unshared");
        return None;
    }
    let keyed = desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32 != 0;
    // the handle is taken and entered under the table lock (no two shares get one value)
    let Ok(mut t) = TABLE.lock() else {
        return None;
    };
    let m = t.get_or_insert_with(HashMap::new);
    m.retain(|_, w| w.strong_count() > 0);
    let Some(handle) = next_handle(m) else {
        log_line("shared texture: every handle of this process is in use, left unshared");
        return None;
    };
    // (the executor key is the handle's value: unique among live shares of this process)
    let key = handle as u64;
    let shared = rec(gpu, |r| {
        let ok = r.share_texture(id, key);
        if ok && !keyed {
            r.mark_plain_shared();
        }
        ok
    });
    if shared != Some(true) {
        log_line("shared texture: the executor cannot share textures (protocol < 1.22)");
        return None;
    }
    let s = Arc::new(SharedTex {
        handle,
        serial: next_serial(),
        key,
        desc: *desc,
        sharer: Arc::downgrade(gpu),
        creator: OnceLock::new(),
        km: keyed.then(KeyedMutex::default),
    });
    m.insert(handle, Arc::downgrade(&s));
    drop(t);
    calltrace::detail(|| {
        format!(
            "shared texture {handle:#x} id {id} misc {:#x}",
            desc.MiscFlags
        )
    });
    Some(s)
}

impl SharedTex {
    pub(crate) fn handle(&self) -> HANDLE {
        HANDLE(self.handle as *mut c_void)
    }
    pub(crate) fn keyed(&self) -> bool {
        self.km.is_some()
    }
    /// The creator's texture object (set once, right after it is made).
    pub(crate) fn set_creator(&self, d: &Arc<Texture2DData>) {
        let _ = self.creator.set(Arc::downgrade(d));
    }
}

fn lookup(h: HANDLE) -> Option<Arc<SharedTex>> {
    let t = TABLE.lock().ok()?;
    t.as_ref()?.get(&(h.0 as usize))?.upgrade()
}

impl Device_Impl {
    /// ID3D11Device::OpenSharedResource (and ID3D10Device1's, forwarded): a new texture
    /// object of this device over the shared texture `h` names, as interface `riid`.
    pub(super) fn open_shared_resource(
        &self,
        h: HANDLE,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if out.is_null() || riid.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: out pointer per OpenSharedResource.
        unsafe { *out = std::ptr::null_mut() };
        let Some(s) = lookup(h) else {
            log_line(&format!(
                "OpenSharedResource({:#x}): not a shared handle of this process",
                h.0 as usize
            ));
            return Err(E_INVALIDARG.into());
        };
        self.open_shared(s, h, riid, out)
    }

    /// A new texture object of this device over share `s` (looked up from handle `h`).
    fn open_shared(
        &self,
        s: Arc<SharedTex>,
        h: HANDLE,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if !self.executor {
            return Err(E_INVALIDARG.into());
        }
        // The creator's object keeps the executor's texture (and its table entry) alive
        // until this open has run; a creator already gone fails here, not with a dead id.
        let Some(keep) = s.creator.get().and_then(Weak::upgrade) else {
            return Err(E_INVALIDARG.into());
        };
        // The sharer's ShareTexture must have reached its executor before this device's
        // executor opens the key: submit it and wait (once per open).
        if let Some(g) = s.sharer.upgrade()
            && !Arc::ptr_eq(&g, &self.gpu)
        {
            rec(&g, |r| {
                let f = r.work_fence();
                r.wait_completed(f)
            });
        }
        let Some(id) = rec(&self.gpu, |r| {
            let id = r.open_shared_texture(s.key)?;
            if s.km.is_none() {
                r.mark_plain_shared();
            }
            let f = r.work_fence();
            r.wait_completed(f);
            Some(id)
        })
        .flatten() else {
            return Err(E_INVALIDARG.into());
        };
        drop(keep);
        let desc = s.desc;
        let tex = Texture2D::com(Arc::new(Texture2DData {
            device: WeakDev::new(&self.me()),
            gpu: self.gpu.clone(),
            id,
            chroma: 0,
            desc,
            pitch: row_pitch(desc.Format, desc.Width),
            // the CPU shadow serves only executor-less devices; an opener has an executor
            data: Mutex::new(Vec::new()),
            backbuffer: AtomicBool::new(false),
            dxgi_usage: AtomicU32::new(0),
            gdi: Mutex::new(None),
            private: Private::default(),
            shared: Some(s),
            km_held: AtomicBool::new(false),
            _mem: crate::retire2::Held::none(),
        }));
        calltrace::detail(|| format!("OpenSharedResource({:#x}) -> id {id}", h.0 as usize));
        // SAFETY: riid/out checked above; QueryInterface writes the interface or null.
        unsafe { tex.query(riid, out) }.ok()
    }
}

impl Texture2D_Impl {
    /// IDXGIResource::GetSharedHandle: the shared handle, null for an unshared texture.
    pub(super) fn shared_handle(&self) -> HANDLE {
        self.shared.as_ref().map(|s| s.handle()).unwrap_or_default()
    }
    /// IDXGIResource::GetSharedHandle: E_INVALIDARG for a SHARED_NTHANDLE texture, as
    /// Windows (those are shared through IDXGIResource1::CreateSharedHandle).
    pub(super) fn shared_handle_checked(&self) -> Result<HANDLE> {
        if self.desc.MiscFlags & MISC_SHARED_NTHANDLE != 0 {
            return Err(E_INVALIDARG.into());
        }
        Ok(self.shared_handle())
    }
    fn km(&self) -> Result<&KeyedMutex> {
        self.shared
            .as_ref()
            .and_then(|s| s.km.as_ref())
            .ok_or_else(|| Error::from(DXGI_ERROR_INVALID_CALL))
    }
}

impl IDXGIKeyedMutex_Impl for Texture2D_Impl {
    fn AcquireSync(&self, key: u64, ms: u32) -> Result<()> {
        calltrace::hit("IDXGIKeyedMutex::AcquireSync");
        let km = self.km()?;
        // this object already holds it (Windows: DXGI_ERROR_INVALID_CALL, no deadlock)
        if self.km_held.load(Ordering::Acquire) {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        let deadline = (ms != u32::MAX)
            .then(|| std::time::Instant::now() + std::time::Duration::from_millis(u64::from(ms)));
        let after = {
            let mut st = km.st.lock().map_err(|_| Error::from(E_FAIL))?;
            loop {
                match st.try_acquire(key) {
                    Try::Acquired => break st.after.take(),
                    Try::Abandoned => return Err(WAIT_ABANDONED_HR.into()),
                    Try::Wait => {}
                }
                st = match deadline {
                    None => km.cv.wait(st).map_err(|_| Error::from(E_FAIL))?,
                    Some(d) => {
                        let now = std::time::Instant::now();
                        if now >= d {
                            return Err(WAIT_TIMEOUT_HR.into());
                        }
                        km.cv
                            .wait_timeout(st, d - now)
                            .map_err(|_| Error::from(E_FAIL))?
                            .0
                    }
                };
            }
        };
        self.km_held.store(true, Ordering::Release);
        // Another device released it: its writes complete before anything this device
        // records from now on can run (no lock of ours is held here). The wait holds the
        // releaser's recorder lock: that device records nothing meanwhile. Accepted (the
        // fence was submitted at ReleaseSync, so the wait is the GPU's remaining work).
        if let Some(a) = after
            && let Some(g) = a.gpu.upgrade()
            && !Arc::ptr_eq(&g, &self.gpu)
        {
            rec(&g, |r| r.wait_completed(a.fence));
        }
        Ok(())
    }
    fn ReleaseSync(&self, key: u64) -> Result<()> {
        calltrace::hit("IDXGIKeyedMutex::ReleaseSync");
        let km = self.km()?;
        // one ReleaseSync per acquire, also when two threads race on this object
        if !self.km_held.swap(false, Ordering::AcqRel) {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        // what this device recorded so far goes to the GPU; the acquirer waits for it
        let fence = rec(&self.gpu, |r| {
            let f = r.work_fence();
            r.submit_through(f);
            f
        });
        let after = fence.map(|fence| After {
            gpu: Arc::downgrade(&self.gpu),
            fence,
        });
        let ok = km.st.lock().is_ok_and(|mut st| st.release(key, after));
        if !ok {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        km.cv.notify_all();
        Ok(())
    }
}

// ---- NT shared handles (D3D11_RESOURCE_MISC_SHARED_NTHANDLE: IDXGIResource1::CreateSharedHandle,
// ID3D11Device1::OpenSharedResource1 / OpenSharedResourceByName)
//
// Chromium's D3D shared images (GOG GALAXY's QtWebEngine, its GPU thread in the client process)
// create SHARED | SHARED_NTHANDLE textures and ask for IDXGIResource1: without it every shared
// image failed ("QueryInterface for IDXGIResource failed", context lost, a grey login window).
// An NT handle must be a real kernel handle (callers duplicate and close it), so each
// CreateSharedHandle makes a small anonymous (or named) section holding a record of the
// texture (or fence, below): `Record`. Opening reads the record; a texture or fence of another
// process is refused until cross-process sharing exists. Keep-alive: `keep` / `sweep`;
// design and prior art: docs/designs/d3d-shared-resources.md.

/// `VMMATE_D3D_SHARED_FENCE=1`: shared fences within the process (ID3D11Device5::CreateFence
/// with D3D11_FENCE_FLAG_SHARED, ID3D11Fence::CreateSharedHandle, OpenSharedFence and
/// ID3D12Device::CreateSharedHandle / OpenSharedHandle(ByName) for fences). Off: E_INVALIDARG and
/// the D3D12 nyi answers, as before.
pub(crate) fn shared_fence_on() -> bool {
    #[cfg(test)]
    if let Some(v) = test_switch::FENCE.with(std::cell::Cell::get) {
        return v;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D_SHARED_FENCE"))
}

/// `VMMATE_D3D_NT_KEEPALIVE=1`: an open NT handle keeps its texture or fence alive after the
/// last COM object over it is released, as on Windows ([`sweep`]).
pub(crate) fn nt_keepalive_on() -> bool {
    #[cfg(test)]
    if let Some(v) = test_switch::KEEPALIVE.with(std::cell::Cell::get) {
        return v;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D_NT_KEEPALIVE"))
}

/// Per-thread switch overrides for tests (each test runs on its own thread).
#[cfg(test)]
pub(crate) mod test_switch {
    thread_local! {
        pub(crate) static FENCE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
        pub(crate) static KEEPALIVE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
        /// NtQueryObject fails in this thread's sweeps.
        pub(crate) static QUERY_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
}

/// What a record names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Texture = 1,
    Fence = 2,
}

/// An NT handle's section record (layout VMMSHT03, 32 bytes, little-endian): magic, creator pid,
/// share serial, legacy handle (textures; 0 for fences), kind, 3 zero bytes, the creator's process
/// nonce. A new layout takes a new magic; cross-process sharing builds on this one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) pid: u32,
    pub(crate) serial: u32,
    pub(crate) legacy: usize,
    pub(crate) kind: Kind,
    pub(crate) nonce: u32,
}

const RECORD_MAGIC: [u8; 8] = *b"VMMSHT03";
pub(crate) const RECORD_LEN: usize = 32;

/// This process's nonce: with the pid it tells our records from those of an earlier process that
/// had our pid (a 32-bit value, where a legacy handle's salt has 14 bits). Never 0.
pub(crate) fn nonce() -> u32 {
    static NONCE: OnceLock<u32> = OnceLock::new();
    *NONCE.get_or_init(|| {
        let mut qpc = 0i64;
        // SAFETY: a valid out pointer.
        let _ = unsafe { windows::Win32::System::Performance::QueryPerformanceCounter(&mut qpc) };
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let here = &qpc as *const i64 as u64;
        let mut x = (qpc as u64)
            ^ t.rotate_left(17)
            ^ here.rotate_left(41)
            ^ u64::from(std::process::id()).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        // splitmix64 finaliser
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        (x as u32 ^ (x >> 32) as u32).max(1)
    })
}

impl Record {
    /// A record of this process.
    pub(crate) fn ours(kind: Kind, serial: u32, legacy: usize) -> Self {
        Record {
            pid: std::process::id(),
            serial,
            legacy,
            kind,
            nonce: nonce(),
        }
    }
    pub(crate) fn is_ours(&self) -> bool {
        self.pid == std::process::id() && self.nonce == nonce()
    }
    pub(crate) fn to_bytes(self) -> [u8; RECORD_LEN] {
        let mut r = [0u8; RECORD_LEN];
        r[..8].copy_from_slice(&RECORD_MAGIC);
        r[8..12].copy_from_slice(&self.pid.to_le_bytes());
        r[12..16].copy_from_slice(&self.serial.to_le_bytes());
        r[16..24].copy_from_slice(&(self.legacy as u64).to_le_bytes());
        r[24] = self.kind as u8;
        r[28..32].copy_from_slice(&self.nonce.to_le_bytes());
        r
    }
    /// None for anything but a well-formed record (another magic, an unknown kind, non-zero
    /// reserved bytes, a legacy value this process cannot hold).
    pub(crate) fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < RECORD_LEN || b[..8] != RECORD_MAGIC || b[25..28] != [0; 3] {
            return None;
        }
        let kind = match b[24] {
            1 => Kind::Texture,
            2 => Kind::Fence,
            _ => return None,
        };
        Some(Record {
            pid: u32::from_le_bytes(b[8..12].try_into().ok()?),
            serial: u32::from_le_bytes(b[12..16].try_into().ok()?),
            legacy: usize::try_from(u64::from_le_bytes(b[16..24].try_into().ok()?)).ok()?,
            kind,
            nonce: u32::from_le_bytes(b[28..32].try_into().ok()?),
        })
    }
}

/// The record in section `h` (None: not a section of ours, or not readable).
fn read_record(h: HANDLE) -> Option<Record> {
    use windows::Win32::System::Memory::{FILE_MAP_READ, MapViewOfFile, UnmapViewOfFile};
    // SAFETY: a read-only view of RECORD_LEN bytes; a handle that is not a section (or is
    // smaller) fails the map, and the view is unmapped before returning.
    unsafe {
        let v = MapViewOfFile(h, FILE_MAP_READ, 0, 0, RECORD_LEN);
        if v.Value.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(v.Value as *const u8, RECORD_LEN);
        let r = Record::parse(bytes);
        let _ = UnmapViewOfFile(v);
        r
    }
}

/// A new NT handle: an anonymous (or named) section of RECORD_LEN bytes holding `rec`.
/// A name already taken (by a section, or by another kind of object such as the app's event)
/// is DXGI_ERROR_NAME_ALREADY_EXISTS.
fn make_section(
    attributes: *const windows::Win32::Security::SECURITY_ATTRIBUTES,
    name: &PCWSTR,
    rec: Record,
) -> Result<HANDLE> {
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INVALID_HANDLE, GetLastError,
    };
    use windows::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
    };
    let attrs = (!attributes.is_null()).then_some(attributes);
    // SAFETY: an anonymous (paging-file) section of RECORD_LEN bytes; the caller's
    // attributes and name are passed through as CreateFileMapping takes them.
    let h = unsafe {
        CreateFileMappingW(
            windows::Win32::Foundation::INVALID_HANDLE_VALUE,
            attrs,
            PAGE_READWRITE,
            0,
            RECORD_LEN as u32,
            *name,
        )
    }
    .map_err(|e| {
        // the name belongs to an object of another type (Windows: ERROR_INVALID_HANDLE)
        if !name.is_null() && e.code() == HRESULT::from_win32(ERROR_INVALID_HANDLE.0) {
            Error::from(DXGI_ERROR_NAME_ALREADY_EXISTS)
        } else {
            e
        }
    })?;
    // SAFETY: argument-less, right after the call it reports on.
    if !name.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // SAFETY: the handle just returned.
        let _ = unsafe { CloseHandle(h) };
        return Err(DXGI_ERROR_NAME_ALREADY_EXISTS.into());
    }
    let bytes = rec.to_bytes();
    // SAFETY: a writable view of the RECORD_LEN-byte section just made, unmapped after
    // the copy.
    let ok = unsafe {
        let v = MapViewOfFile(h, FILE_MAP_WRITE, 0, 0, RECORD_LEN);
        if v.Value.is_null() {
            false
        } else {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), v.Value as *mut u8, RECORD_LEN);
            let _ = UnmapViewOfFile(v);
            true
        }
    };
    if !ok {
        // SAFETY: the handle just returned.
        let _ = unsafe { CloseHandle(h) };
        return Err(E_OUTOFMEMORY.into());
    }
    Ok(h)
}

// ---- keep-alive (VMMATE_D3D_NT_KEEPALIVE=1)

/// What a kept NT handle keeps alive.
enum Hold {
    /// The creator's texture data (its executor texture and its share).
    Texture(#[allow(dead_code, reason = "held only for its reference count")] Arc<Texture2DData>),
    /// A shared fence.
    Fence(#[allow(dead_code, reason = "held only for its reference count")] Arc<d3d12::FenceInner>),
}

/// An NT handle we made: our own duplicate of its section, and what it keeps alive while the
/// app (or another process) still has a handle to that section.
struct Kept {
    section: usize,
    _hold: Hold,
}

struct Keeps {
    list: Vec<Kept>,
    last_sweep: Option<std::time::Instant>,
}

static KEEP: Mutex<Keeps> = Mutex::new(Keeps {
    list: Vec::new(),
    last_sweep: None,
});

/// Kept handles at most (the app's leak bound; past it a new handle keeps nothing alive).
const KEEP_MAX: usize = 4096;
/// A sweep outside device destruction runs at most this often.
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_millis(50);

/// The number of handles (in every process) open to the object `h` names; None: unknown.
fn handle_count(h: HANDLE) -> Option<u32> {
    windows_core::link!("ntdll.dll" "system" fn NtQueryObject(handle: HANDLE, class: i32, info: *mut c_void, len: u32, ret: *mut u32) -> windows::Win32::Foundation::NTSTATUS);
    // PUBLIC_OBJECT_BASIC_INFORMATION: Attributes, GrantedAccess, HandleCount, PointerCount,
    // Reserved[10]
    #[cfg(test)]
    if test_switch::QUERY_FAILS.with(std::cell::Cell::get) {
        return None;
    }
    let mut info = [0u32; 14];
    // SAFETY: ObjectBasicInformation (0) into a buffer of its size; a bad handle fails.
    let st = unsafe {
        NtQueryObject(
            h,
            0,
            info.as_mut_ptr().cast(),
            std::mem::size_of_val(&info) as u32,
            std::ptr::null_mut(),
        )
    };
    st.is_ok().then_some(info[2])
}

/// Keeps `hold` alive while a handle to section `h` other than our own duplicate is open.
fn keep(h: HANDLE, hold: Hold) {
    use windows::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut dup = HANDLE::default();
    // SAFETY: duplicating the section handle just made, within this process.
    let ok = unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(me, h, me, &mut dup, 0, false, DUPLICATE_SAME_ACCESS)
    }
    .is_ok();
    if !ok {
        log_line("NT handle keep-alive: DuplicateHandle failed, nothing kept");
        return;
    }
    let full = match KEEP.lock() {
        Ok(mut k) if k.list.len() < KEEP_MAX => {
            k.list.push(Kept {
                section: dup.0 as usize,
                _hold: hold,
            });
            false
        }
        _ => true,
    };
    if full {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            log_line(
                "NT handle keep-alive: too many open shared handles, a new one keeps nothing alive",
            );
        }
        // SAFETY: the duplicate made above, not entered anywhere.
        let _ = unsafe { CloseHandle(dup) };
    }
}

/// Lets go of what kept NT handles keep alive once only our duplicate of the section is left
/// (the app closed every handle it had). `force`: now (device destruction, tests); otherwise
/// at most every [`SWEEP_EVERY`]. A handle count we cannot read drops its entry (logged once:
/// the object then lives as without keep-alive, never leaked until exit). Never called
/// with TABLE or FENCES held: what it lets go of is dropped after KEEP is released.
pub(crate) fn sweep(force: bool) {
    use windows::Win32::Foundation::CloseHandle;
    let dead: Vec<Kept> = {
        let Ok(mut k) = KEEP.lock() else { return };
        if k.list.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        if !force
            && k.last_sweep
                .is_some_and(|t| now.duration_since(t) < SWEEP_EVERY)
        {
            return;
        }
        k.last_sweep = Some(now);
        let (dead, live) =
            std::mem::take(&mut k.list).into_iter().partition(|e| {
                match handle_count(HANDLE(e.section as *mut c_void)) {
                    Some(n) => n <= 1,
                    None => {
                        static LOGGED: AtomicBool = AtomicBool::new(false);
                        if !LOGGED.swap(true, Ordering::Relaxed) {
                            log_line(
                                "NT handle keep-alive: NtQueryObject failed, the entry is let go",
                            );
                        }
                        true
                    }
                }
            });
        k.list = live;
        dead
    };
    for e in &dead {
        // SAFETY: our duplicate, closed once (the entry leaves the list here).
        let _ = unsafe { CloseHandle(HANDLE(e.section as *mut c_void)) };
    }
    drop(dead);
}

impl Texture2D_Impl {
    pub(super) fn dxgi_resource1_create_shared_handle(
        &self,
        attributes: *const windows::Win32::Security::SECURITY_ATTRIBUTES,
        _access: u32,
        name: &PCWSTR,
    ) -> Result<HANDLE> {
        // dwAccess (DXGI_SHARED_RESOURCE_READ / WRITE) is not enforced: D3D11 has no read-only
        // texture object, and the app already holds the writable creator in this process
        if self.desc.MiscFlags & MISC_SHARED_NTHANDLE == 0 {
            return Err(E_INVALIDARG.into());
        }
        let Some(s) = self.shared.as_ref() else {
            // created shareable but left unshared (no executor sharing): nothing to hand out
            return Err(E_INVALIDARG.into());
        };
        // a name the app closed must be free again at once (our duplicate keeps it alive)
        sweep(!name.is_null());
        let h = make_section(
            attributes,
            name,
            Record::ours(Kind::Texture, s.serial, s.handle),
        )?;
        if nt_keepalive_on()
            && let Some(creator) = s.creator.get().and_then(Weak::upgrade)
        {
            keep(h, Hold::Texture(creator));
        }
        calltrace::detail(|| format!("CreateSharedHandle {:#x} -> {:#x}", s.handle, h.0 as usize));
        Ok(h)
    }
}

impl Device_Impl {
    pub(super) fn open_shared_resource1(
        &self,
        h: HANDLE,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if out.is_null() || riid.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked non-null; the caller's out pointer.
        unsafe { *out = std::ptr::null_mut() };
        sweep(false);
        match read_record(h) {
            Some(r) if r.kind == Kind::Texture && r.is_ours() => {
                let legacy = HANDLE(r.legacy as *mut c_void);
                match lookup(legacy) {
                    Some(s) if s.serial == r.serial => self.open_shared(s, legacy, riid, out),
                    _ => {
                        log_line(&format!(
                            "OpenSharedResource1({:#x}): its texture is gone",
                            h.0 as usize
                        ));
                        Err(E_INVALIDARG.into())
                    }
                }
            }
            Some(r) if r.kind == Kind::Texture => {
                log_line(&format!(
                    "OpenSharedResource1({:#x}): a texture of process {:#x} (cross-process sharing is not supported)",
                    h.0 as usize, r.pid
                ));
                Err(E_INVALIDARG.into())
            }
            _ => Err(E_INVALIDARG.into()),
        }
    }
    pub(super) fn open_shared_resource_by_name(
        &self,
        name: &PCWSTR,
        _access: u32,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Memory::{FILE_MAP_READ, OpenFileMappingW};
        if name.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: the caller's name, read by OpenFileMapping; the handle is closed after use.
        let h = unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, *name) }
            .map_err(|_| Error::from(E_INVALIDARG))?;
        let r = self.open_shared_resource1(h, riid, out);
        // SAFETY: the handle opened above.
        let _ = unsafe { CloseHandle(h) };
        r
    }
}

// ---- shared fences (VMMATE_D3D_SHARED_FENCE=1): every device's fence object over one
// d3d12::FenceInner (D3D11 and D3D12 fences already share it)

/// The process's shared fences by serial (weak: a fence is shared while some object over it,
/// or a kept NT handle, lives).
static FENCES: Mutex<Option<HashMap<u32, Weak<d3d12::FenceInner>>>> = Mutex::new(None);

/// A new NT handle to fence `f` (ID3D11Fence::CreateSharedHandle and
/// ID3D12Device::CreateSharedHandle of a fence created shared).
pub(crate) fn share_fence(
    f: &Arc<d3d12::FenceInner>,
    attributes: *const windows::Win32::Security::SECURITY_ATTRIBUTES,
    name: &PCWSTR,
) -> Result<HANDLE> {
    // a name the app closed must be free again at once (our duplicate keeps it alive)
    sweep(!name.is_null());
    let serial = *f.share_serial.get_or_init(|| {
        let s = next_serial();
        if let Ok(mut t) = FENCES.lock() {
            let m = t.get_or_insert_with(HashMap::new);
            m.retain(|_, w| w.strong_count() > 0);
            m.insert(s, Arc::downgrade(f));
        }
        s
    });
    let h = make_section(attributes, name, Record::ours(Kind::Fence, serial, 0))?;
    if nt_keepalive_on() {
        keep(h, Hold::Fence(f.clone()));
    }
    calltrace::detail(|| format!("shared fence {serial} -> {:#x}", h.0 as usize));
    Ok(h)
}

/// The fence NT handle `h` names (OpenSharedFence, ID3D12Device::OpenSharedHandle). Err: not a
/// fence record of this process, or its fence is gone.
pub(crate) fn open_fence(h: HANDLE) -> Result<Arc<d3d12::FenceInner>> {
    sweep(false);
    let Some(r) = read_record(h).filter(|r| r.kind == Kind::Fence) else {
        return Err(E_INVALIDARG.into());
    };
    if !r.is_ours() {
        log_line(&format!(
            "open shared fence {:#x}: a fence of process {:#x} (cross-process sharing is not supported)",
            h.0 as usize, r.pid
        ));
        return Err(E_INVALIDARG.into());
    }
    let f = FENCES
        .lock()
        .ok()
        .and_then(|t| t.as_ref()?.get(&r.serial)?.upgrade());
    f.ok_or_else(|| {
        log_line(&format!(
            "open shared fence {:#x}: its fence is gone",
            h.0 as usize
        ));
        Error::from(E_INVALIDARG)
    })
}

/// Whether NT handle `h` names a fence (ID3D12Device::OpenSharedHandle answers resources and
/// heaps as before).
pub(crate) fn is_fence_handle(h: HANDLE) -> bool {
    read_record(h).is_some_and(|r| r.kind == Kind::Fence)
}

/// A texture object that held its keyed mutex is going away: the mutex is abandoned.
pub(crate) fn drop_holder(d: &Texture2DData) {
    if d.km_held.load(Ordering::Acquire)
        && let Some(km) = d.shared.as_ref().and_then(|s| s.km.as_ref())
    {
        if let Ok(mut st) = km.st.lock() {
            st.abandon();
        }
        km.cv.notify_all();
    }
}

// ---------------------------------------------------------------- QueryInterface

/// QueryInterface of a 2D texture: IDXGIKeyedMutex only for a keyed-mutex shared one
/// (Windows answers E_NOINTERFACE for every other texture; ANGLE and Chromium decide
/// whether to synchronise by that answer).
unsafe fn tex_qi(
    this: *mut c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
    orig: &AtomicUsize,
) -> HRESULT {
    // SAFETY: the saved original slot.
    let orig = unsafe { std::mem::transmute::<usize, QiFn>(saved_slot(orig)) };
    // SAFETY: the caller's GUID pointer (or null).
    let iid = unsafe { riid.as_ref() };
    // a released texture's shell (`refs::bury`) answers only IUnknown (and the dynamic cast):
    // its contents are gone
    if iid.is_some_and(|g| *g != IUnknown::IID && *g != windows_core::DYNAMIC_CAST_IID)
        && fastcast::object::<Texture2D>(this as usize)
            .is_some_and(|t| refs::count_word(t).load(Ordering::Acquire) == 0)
    {
        if !out.is_null() {
            // SAFETY: out pointer per QueryInterface.
            unsafe { *out = std::ptr::null_mut() };
        }
        return E_NOINTERFACE;
    }
    if iid.is_some_and(|g| *g == IDXGIKeyedMutex::IID) {
        // SAFETY: called through one of our texture's vtables.
        let keyed = unsafe { IUnknown::from_raw_borrowed(&this) }
            .and_then(|u| u.cast_object_ref::<Texture2D>().ok())
            .is_some_and(|t| t.shared.as_ref().is_some_and(|s| s.keyed()));
        if !keyed {
            if !out.is_null() {
                // SAFETY: out pointer per QueryInterface.
                unsafe { *out = std::ptr::null_mut() };
            }
            return E_NOINTERFACE;
        }
    }
    // SAFETY: the original QueryInterface.
    unsafe { orig(this, riid, out) }
}

macro_rules! tex_qi_hook {
    ($($name:ident, $orig:ident;)*) => {$(
        static $orig: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "system" fn $name(
            this: *mut c_void,
            riid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            // SAFETY: forwarded QueryInterface arguments.
            unsafe { tex_qi(this, riid, out, &$orig) }
        }
    )*};
}

tex_qi_hook! {
    tex_qi_d3d11, ORIG_TEX_QI_D3D11;
    tex_qi_resource, ORIG_TEX_QI_RESOURCE;
    tex_qi_surface, ORIG_TEX_QI_SURFACE;
    tex_qi_d3d10, ORIG_TEX_QI_D3D10;
    tex_qi_km, ORIG_TEX_QI_KM;
    tex_qi_unknown, ORIG_TEX_QI_UNKNOWN;
}

/// Patches the QueryInterface slot of every vtable of the 2D texture class (once).
pub(crate) fn install_qi(o: &ID3D11Texture2D) {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.load(Ordering::Acquire) {
        return;
    }
    let slot = |raw: *mut c_void, f: usize, orig: &AtomicUsize| {
        // every vtable starts with IUnknown's QueryInterface
        patch_slots(raw, &[(0, f, orig)]);
    };
    slot(
        o.as_raw(),
        tex_qi_d3d11 as *const () as usize,
        &ORIG_TEX_QI_D3D11,
    );
    if let Ok(i) = o.cast::<IDXGIResource>() {
        slot(
            i.as_raw(),
            tex_qi_resource as *const () as usize,
            &ORIG_TEX_QI_RESOURCE,
        );
    }
    if let Ok(i) = o.cast::<IDXGISurface1>() {
        slot(
            i.as_raw(),
            tex_qi_surface as *const () as usize,
            &ORIG_TEX_QI_SURFACE,
        );
    }
    if let Ok(i) = o.cast::<ID3D10Texture2D>() {
        slot(
            i.as_raw(),
            tex_qi_d3d10 as *const () as usize,
            &ORIG_TEX_QI_D3D10,
        );
    }
    // the identity vtable: a released texture's shell answers only IUnknown through it too
    if let Ok(i) = o.cast::<IUnknown>() {
        slot(
            i.as_raw(),
            tex_qi_unknown as *const () as usize,
            &ORIG_TEX_QI_UNKNOWN,
        );
    }
    // the keyed mutex's own vtable: reached only through a keyed texture, but patched so
    // every QueryInterface of the class answers alike
    if let Ok(t) = o.cast_object_ref::<Texture2D>() {
        let km: IDXGIKeyedMutex = t.to_interface();
        slot(
            km.as_raw(),
            tex_qi_km as *const () as usize,
            &ORIG_TEX_QI_KM,
        );
    }
    DONE.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_are_32_bit_salted_and_never_nt_like() {
        for (salt, n) in [
            (1, 0),
            (0x3fff, HANDLE_SLOTS - 1),
            (0, 5),
            (u32::MAX, u32::MAX),
        ] {
            let h = handle_value(salt, n);
            assert!(
                h <= u32::MAX as usize && h & 3 == 2 && h & 0x4000_0000 != 0,
                "{h:#x}"
            );
            assert_ne!((h >> 16) & 0x3fff, 0, "salt part non-zero");
        }
        assert_ne!(
            handle_value(1, 7),
            handle_value(2, 7),
            "another process misses"
        );
        assert_eq!(
            handle_value(9, 3),
            handle_value(9, 3 + HANDLE_SLOTS),
            "counter wraps"
        );
        assert!((1..=0x3fff).contains(&salt()));
        let live = HashMap::new();
        assert!(next_handle(&live).is_some_and(|h| (h >> 16) & 0x3fff == salt() as usize));
    }

    #[test]
    fn keys_hand_the_mutex_over_in_order() {
        let mut s = KmState::default();
        assert_eq!(s.try_acquire(1), Try::Wait, "released with 0 at creation");
        assert_eq!(s.try_acquire(0), Try::Acquired);
        assert_eq!(s.try_acquire(0), Try::Wait, "held");
        assert!(s.release(1, None));
        assert!(!s.release(1, None), "not held");
        assert_eq!(s.try_acquire(0), Try::Wait);
        assert_eq!(s.try_acquire(1), Try::Acquired);
    }

    #[test]
    fn a_holder_gone_abandons_the_mutex_once() {
        let mut s = KmState::default();
        assert_eq!(s.try_acquire(0), Try::Acquired);
        s.abandon();
        assert_eq!(s.try_acquire(0), Try::Abandoned);
        assert_eq!(s.try_acquire(0), Try::Acquired, "then usable again");
        let mut free = KmState::default();
        free.abandon();
        assert_eq!(
            free.try_acquire(0),
            Try::Acquired,
            "nothing held: not abandoned"
        );
    }
}

#[cfg(test)]
mod record_wrap_tests {
    //! d3d-i686 (D3 block): VMMSHT03 records on every pointer width, and a random-input pass over
    //! Record::parse (RECORD_FUZZ_SECS, default a short count) for the i686 build under wine32.
    use super::*;

    #[test]
    fn records_round_trip_and_wide_legacy_values_are_refused_on_32_bit() {
        for legacy in [0usize, 1, 0x7fff_fffc, usize::MAX] {
            let r = Record::ours(Kind::Texture, 7, legacy);
            assert_eq!(Record::parse(&r.to_bytes()), Some(r));
        }
        let mut b = Record::ours(Kind::Fence, 1, 0).to_bytes();
        b[16..24].copy_from_slice(&0x1_0000_0000u64.to_le_bytes());
        assert_eq!(
            Record::parse(&b).is_some(),
            cfg!(target_pointer_width = "64")
        );
        b[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(
            Record::parse(&b).is_some(),
            cfg!(target_pointer_width = "64")
        );
        assert_eq!(Record::parse(&b[..RECORD_LEN - 1]), None);
    }

    #[test]
    fn record_parse_random_inputs() {
        let secs: u64 = std::env::var("RECORD_FUZZ_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let start = std::time::Instant::now();
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let (mut runs, mut ok) = (0u64, 0u64);
        while if secs > 0 {
            start.elapsed().as_secs() < secs
        } else {
            runs < 200_000
        } {
            let mut b = Record::ours(
                if rnd() % 2 == 0 {
                    Kind::Texture
                } else {
                    Kind::Fence
                },
                rnd() as u32,
                rnd() as usize,
            )
            .to_bytes()
            .to_vec();
            for _ in 0..rnd() % 3 {
                if b.is_empty() {
                    break;
                }
                let at = (rnd() as usize) % b.len();
                match rnd() % 4 {
                    0 => b[at] = rnd() as u8,
                    1 => b.truncate(at),
                    2 => b.extend_from_slice(&(rnd() as u32).to_le_bytes()),
                    _ if b.len() >= 24 => {
                        let at = at.min(16);
                        b[at..at + 8].copy_from_slice(&(u64::MAX - rnd() % 4).to_le_bytes())
                    }
                    _ => {}
                }
            }
            if let Some(r) = Record::parse(&b) {
                ok += 1;
                assert_eq!(r.to_bytes()[..], b[..RECORD_LEN]);
            }
            runs += 1;
        }
        println!("record_parse_random_inputs: {runs} inputs, {ok} parsed");
        assert!(ok > 0);
    }
}
