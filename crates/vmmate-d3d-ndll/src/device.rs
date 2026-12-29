//! Devices (W3b): creation, the device's children and their reference counts, destroy order.
//!
//! Reference counts (design item 3; the split today's com/refs.rs keeps):
//! - Every object has one public count word in the slab (what AddRef/Release return; the i686
//!   thunk changes it inline above 1) and native-only holds (bindings, a view's resource, a swap
//!   chain's buffers).
//! - A child the app can see holds one public count on its device, as today's COM children hold an
//!   ID3D11Device: the device's count is the app's own references plus its app-visible children.
//!   A child reaching public 0 gives that count back; a native AddRef from 0 (a Get* handing out a
//!   bound object) takes it again.
//! - An object is destroyed when its public count and its holds are both 0. The device is
//!   destroyed when its public count reaches 0; it then frees every object it still holds (what
//!   only bindings kept), in one pass, and its recorder with them.
//! - Release reaching 0 crosses ([release_zero]); the count is re-checked under the device lock,
//!   since a native Get* may have raised it from 0 meanwhile.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use vmmate_d3d_w64abi::LOCK_SPIN_NS;

use crate::call::{Res, hr};
use crate::ctx;
use crate::ctx::xfer::Xfer;
use crate::exec::Executor;
use crate::guest::Guest;
use crate::objects::{DeviceState, Obj, PrivateValue};
use crate::recorder::Recorder;
use crate::slab::Slab;
use crate::table::{DomainState, Faces, Guard, Handle, Kind, LockWord, Objs, Table};

/// D3D_FEATURE_LEVEL values.
pub mod level {
    pub const L9_1: u32 = 0x9100;
    pub const L10_0: u32 = 0xa000;
    pub const L11_0: u32 = 0xb000;
    pub const L11_1: u32 = 0xb100;
}

/// D3D11_CREATE_DEVICE flags the probe refuses for NULL-adapter creation (design item 2: falls
/// back to the i686 route): DEBUG, VIDEO_SUPPORT. With a native adapter there is no fallback,
/// so both are accepted (matching com.rs).
pub const REFUSED_FLAGS: u32 = 0x2 | 0x800;

/// The level a device is created at: the first requested level the core covers (up to 11_0, as
/// today's i686 device); none requested means 11_0. None: E_INVALIDARG.
pub fn pick_level(levels: &[u32]) -> Option<u32> {
    if levels.is_empty() {
        return Some(level::L11_0);
    }
    levels
        .iter()
        .copied()
        .find(|&l| (level::L9_1..=level::L11_0).contains(&l))
}

/// The spin budget of a domain lock in T1 (the contract's LOCK_SPIN_NS).
pub fn spin() -> Duration {
    Duration::from_nanos(u64::from(LOCK_SPIN_NS))
}

/// A device's state and objects from its lock (None: the device is destroyed).
pub fn parts<'g>(g: &'g mut Guard<'_>) -> Option<(&'g mut DeviceState, Objs<'g>)> {
    match g.split() {
        (DomainState::Device(d), o) => Some((d, o)),
        _ => None,
    }
}

/// Lock the device whose object h is (lock-free peek, then the lock; V1 re-checks under it).
pub fn lock_of<'t>(t: &'t Table, h: Handle) -> Res<Option<Guard<'t>>> {
    let Some(p) = t.peek(h) else {
        return Ok(None);
    };
    let g = t.try_lock(p.domain, spin())?;
    Ok(Some(g))
}

/// What a new device hands back.
#[derive(Clone, Copy, Debug)]
pub struct Created {
    pub device: Handle,
    pub device_face: u32,
    /// The immediate context, when asked for.
    pub context: Option<(Handle, u32)>,
    pub level: u32,
}

/// Create a device at level with flags, its objects' faces in slab, its recorder from exec.
/// with_context also creates the immediate context's object (ppImmediateContext). Errors are
/// HRESULTs; nothing is left behind on one.
pub fn create_device(
    t: &'static Table,
    g: &impl Guest,
    slab: &Arc<Mutex<Slab>>,
    exec: &dyn Executor,
    level: u32,
    flags: u32,
    with_context: bool,
) -> Result<Created, u32> {
    create_device_owning(t, g, slab, exec, level, flags, with_context, None, None)
}

/// Drops a pre-taken cross-domain adapter hold if device creation fails before the device domain
/// takes ownership of it (always called with no device lock held).
struct AdapterHold<'a, G: Guest> {
    t: &'a Table,
    g: &'a G,
    pair: Option<(Handle, u64)>,
}

impl<G: Guest> AdapterHold<'_, G> {
    fn take(&mut self) -> Option<(Handle, u64)> {
        self.pair.take()
    }
}

impl<G: Guest> Drop for AdapterHold<'_, G> {
    fn drop(&mut self) {
        if let Some((h, count)) = self.pair.take() {
            crate::dxgi::give_back(h, count);
            crate::dxgi::run_deferred(crate::calltls::CallTls::here(), self.t, self.g);
        }
    }
}

/// create_device for a device that owns its executor attachment (rev 2.9) and optionally holds a
/// native adapter: gpu is stored in the DeviceState before the device is published, so it drops
/// (detaching the executor) only after the recorder, on an error here as on the device's
/// destruction (880 row 199 M4). When adapter is Some, one public count is held on it from
/// creation until destruction (and given back on any failure here).
#[allow(
    clippy::too_many_arguments,
    reason = "create_device's seven, plus the attachment and native adapter"
)]
pub fn create_device_owning(
    t: &'static Table,
    g: &impl Guest,
    slab: &Arc<Mutex<Slab>>,
    exec: &dyn Executor,
    level: u32,
    flags: u32,
    with_context: bool,
    gpu: Option<crate::exec::Owned>,
    adapter: Option<Handle>,
) -> Result<Created, u32> {
    ctx::world::set_destroy(destroy_from_ctx);
    let mut hold = match adapter {
        Some(a) => {
            let pair = crate::dxgi::hold_adapter(t, a).ok_or(hr::E_INVALIDARG)?;
            AdapterHold {
                t,
                g,
                pair: Some(pair),
            }
        }
        None => AdapterHold { t, g, pair: None },
    };
    let recorder = exec.recorder().ok_or(hr::E_OUTOFMEMORY)?;
    crate::budget::note(&recorder);
    let (faces, word) = {
        let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
        let faces = s.reserve(g, Kind::Device).ok_or(hr::E_OUTOFMEMORY)?;
        let Some((_, host)) = s.lock_word(g) else {
            s.release(g, &faces);
            return Err(hr::E_OUTOFMEMORY);
        };
        (faces, host)
    };
    // SAFETY: the slab handed out this cell as a lock word, for the life of the process.
    let word = unsafe { LockWord::at(word) }.ok_or(hr::E_OUTOFMEMORY)?;
    let mut st = DeviceState::new(level, flags, slab.clone());
    st.recorder = Some(recorder);
    st.gpu = gpu;
    st.executor = exec.real();
    st.ctx.wait_handle = exec.wait_handle();
    st.ctx.fence_wait = exec.real();
    st.pool = crate::dynpool::enabled().then(crate::dynpool::Pool::default);
    let Some((h, mut guard)) = t.create_domain(
        word,
        Kind::Device,
        DomainState::Device(Box::new(st)),
        Obj::Device,
        faces,
    ) else {
        slab.lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(g, &faces);
        return Err(hr::E_OUTOFMEMORY);
    };
    if let Some((a, count)) = hold.take()
        && let Some((st, _)) = parts(&mut guard)
    {
        st.adapter = a;
        st.adapter_count = count;
    }
    if slab
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .write(g, &faces, Kind::Device, h, 1)
        .is_err()
    {
        destroy_device(g, &mut guard);
        drop(guard);
        crate::dxgi::run_deferred(crate::calltls::CallTls::here(), t, g);
        return Err(hr::E_OUTOFMEMORY);
    }
    let context = if with_context {
        match immediate(g, &mut guard) {
            Ok(c) => Some(c),
            Err(e) => {
                destroy_device(g, &mut guard);
                drop(guard);
                crate::dxgi::run_deferred(crate::calltls::CallTls::here(), t, g);
                return Err(e);
            }
        }
    } else {
        None
    };
    Ok(Created {
        device: h,
        device_face: faces.first,
        context,
        level,
    })
}

/// A new child of the locked device: faces in the slab, public count 1, one public count on the
/// device. On an error the payload is dropped and its recorder object (id, when not 0) destroyed.
pub fn add_child(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    kind: Kind,
    obj: Obj,
    id: u32,
) -> Result<(Handle, Faces), u32> {
    let dev = guard.handle();
    let Some((st, mut objs)) = parts(guard) else {
        return Err(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let fail = |st: &mut DeviceState| {
        if id != 0
            && let Some(r) = st.recorder.as_mut()
        {
            r.destroy(id);
        }
        hr::E_OUTOFMEMORY
    };
    let slab = st.slab.clone();
    let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
    for f in objs.take_buried() {
        s.release(g, &f);
    }
    let Some(faces) = s.reserve(g, kind) else {
        return Err(fail(st));
    };
    let Some(h) = objs.alloc(kind, obj, faces) else {
        s.release(g, &faces);
        return Err(fail(st));
    };
    if s.write(g, &faces, kind, h, 1).is_err() {
        objs.free(h);
        s.release(g, &faces);
        return Err(fail(st));
    }
    objs.add_ref(dev);
    Ok((h, faces))
}

/// The immediate context: the live one with a native AddRef, or a new object (its state is the
/// device's, kept in DeviceCtx, so a context the app released and asks for again is the same
/// context). Returns (handle, face 0).
pub fn immediate(g: &impl Guest, guard: &mut Guard<'_>) -> Result<(Handle, u32), u32> {
    let Some((st, mut objs)) = parts(guard) else {
        return Err(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let cur = st.immediate;
    if objs.kind(cur) == Some(Kind::Context) {
        let dev = objs.domain_handle();
        expose(&mut objs, cur, dev);
        let face = objs.body(cur).map_or(0, |(_, b)| b.faces.first);
        return Ok((cur, face));
    }
    let (h, faces) = add_child(
        g,
        guard,
        Kind::Context,
        Obj::Context(Box::new(ctx::Context::immediate())),
        0,
    )?;
    if let Some((st, _)) = parts(guard) {
        st.immediate = h;
    }
    Ok((h, faces.first))
}

/// The device's immediate context handle without changing any public reference count: returns the
/// live one if present, or creates it with public count 0 and `dom_ref = false` (so it holds no
/// count on the device until [immediate] exposes it via [expose]).
pub fn ensure_immediate(g: &impl Guest, guard: &mut Guard<'_>) -> Result<Handle, u32> {
    let Some((st, mut objs)) = parts(guard) else {
        return Err(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let cur = st.immediate;
    if objs.kind(cur) == Some(Kind::Context) {
        return Ok(cur);
    }
    let slab = st.slab.clone();
    let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
    for f in objs.take_buried() {
        s.release(g, &f);
    }
    let Some(faces) = s.reserve(g, Kind::Context) else {
        return Err(hr::E_OUTOFMEMORY);
    };
    let Some(h) = objs.alloc(
        Kind::Context,
        Obj::Context(Box::new(ctx::Context::immediate())),
        faces,
    ) else {
        s.release(g, &faces);
        return Err(hr::E_OUTOFMEMORY);
    };
    if s.write(g, &faces, Kind::Context, h, 0).is_err() {
        objs.free(h);
        s.release(g, &faces);
        return Err(hr::E_OUTOFMEMORY);
    }
    if let Some((_, b)) = objs.body_mut(h) {
        b.dom_ref = false;
    }
    st.immediate = h;
    Ok(h)
}

/// A native AddRef handing h out (Get*, QueryInterface): from 0 it takes back the public count
/// on the device that h gave up at 0 (unless the crossing that gives it up has not run yet:
/// dom_ref is still set then). Returns h's new count.
pub fn expose(objs: &mut Objs<'_>, h: Handle, dev: Handle) -> u32 {
    let n = objs.add_ref(h).unwrap_or(0);
    if n == 1
        && h != dev
        && objs
            .body_mut(h)
            .is_some_and(|(_, b)| !std::mem::replace(&mut b.dom_ref, true))
    {
        objs.add_ref(dev);
    }
    n
}

/// The crossing for a Release that took h's public count to 0 in the thunk. Returns the count
/// Release reports (0, or the count a racing native AddRef left).
pub fn release_zero(t: &Table, g: &impl Guest, h: Handle) -> Res<u32> {
    let Some(mut guard) = lock_of(t, h)? else {
        return Ok(0);
    };
    let n = release_locked(g, &mut guard, h);
    drop(guard);
    crate::dxgi::run_deferred(crate::calltls::CallTls::here(), t, g);
    Ok(n)
}

/// [release_zero] under the lock (the device's lock, or a factory's for its objects).
pub fn release_locked(g: &impl Guest, guard: &mut Guard<'_>, h: Handle) -> u32 {
    if matches!(guard.state(), DomainState::Factory(_)) {
        return crate::dxgi::release_locked(g, guard, h);
    }
    let dom = guard.handle();
    let (kind, public, holds) = {
        let objs = guard.objs();
        let Some((k, b)) = objs.body(h) else {
            return 0;
        };
        (k, objs.public(h).unwrap_or(0), b.holds)
    };
    if public != 0 {
        return public;
    }
    if kind == Kind::Device {
        destroy_device(g, guard);
        return 0;
    }
    if kind.is_domain() {
        // a factory: its own module (dxgi) destroys it
        return 0;
    }
    let dev_left = {
        let mut objs = guard.objs();
        let gave = objs
            .body_mut(h)
            .is_some_and(|(_, b)| std::mem::replace(&mut b.dom_ref, false));
        let left = if gave { objs.release(dom) } else { None };
        if holds == 0 {
            destroy(g, guard, h);
        }
        left
    };
    if dev_left == Some(0) && guard.objs().kind(dom) == Some(Kind::Device) {
        destroy_device(g, guard);
    }
    0
}

/// Destroy h and, in turn, what only h kept (a view's resource, a swap chain's buffers, native
/// private data): each when its public count and holds are 0.
pub fn destroy(g: &impl Guest, guard: &mut Guard<'_>, h: Handle) {
    let Some((st, mut objs)) = parts(guard) else {
        return;
    };
    let mut slab = st.slab.lock().unwrap_or_else(|e| e.into_inner());
    for f in objs.take_buried() {
        slab.release(g, &f);
    }
    let freed = free_cascade(
        &mut objs,
        st.recorder.as_mut(),
        Some(&mut st.ctx.xfer),
        h,
        |f| slab.release(g, f),
    );
    if freed.contains(&st.immediate) {
        st.immediate = Handle(0);
    }
}

/// The contexts' destroy hook (ctx::world::set_destroy): an object whose last hold a context gave
/// back. No guest is at hand, so its faces are buried and the slab takes them on the device's next
/// creation, release or destroy.
fn destroy_from_ctx(w: &mut crate::ctx::world::World<'_>, h: Handle) {
    if !w.objs.unused(h) {
        return;
    }
    let mut faces = Vec::new();
    free_cascade(
        &mut w.objs,
        Some(&mut *w.rec),
        Some(&mut w.dev.xfer),
        h,
        |f| faces.push(*f),
    );
    for f in faces {
        w.objs.bury(f);
    }
}

/// Free h and what only it kept; each freed object's faces go to faces, its recorder object is
/// destroyed and its transfer state retired. Returns the freed handles.
fn free_cascade(
    objs: &mut Objs<'_>,
    mut rec: Option<&mut Recorder>,
    mut xfer: Option<&mut Xfer>,
    h: Handle,
    mut faces: impl FnMut(&Faces),
) -> Vec<Handle> {
    let mut work = vec![h];
    let mut freed = Vec::new();
    while let Some(h) = work.pop() {
        let Some(mut body) = objs.free(h) else {
            continue;
        };
        faces(&body.faces);
        freed.push(h);
        if let (Some(r), Some(x)) = (rec.as_deref_mut(), xfer.as_deref_mut()) {
            retire_transfer(&mut body.obj, x, r);
        }
        let mut held: Vec<Handle> = body
            .private
            .0
            .iter()
            .filter_map(|(_, v)| match v {
                PrivateValue::Native(n) => Some(*n),
                PrivateValue::Bytes(_) => None,
            })
            .collect();
        let id = match &body.obj {
            Obj::Buffer(b) => b.id,
            Obj::Texture(x) => x.id,
            Obj::View(v) => {
                held.push(v.resource);
                v.id
            }
            Obj::Shader(s) => s.id,
            Obj::InputLayout(l) => l.id,
            Obj::State(s) => s.id,
            Obj::Fence(f) => f.id,
            Obj::SwapChain(sc) => {
                crate::swapchain::give_back_factory(sc);
                held.extend(&sc.buffers);
                0
            }
            Obj::Context(c) => {
                held.extend(c.held());
                0
            }
            Obj::CommandList(l) => {
                held.extend(l.held());
                0
            }
            Obj::ContextState(s) => {
                held.extend(s.parked.iter().flat_map(|p| p.held()));
                0
            }
            _ => 0,
        };
        if id != 0
            && let Some(r) = rec.as_deref_mut()
        {
            r.destroy(id);
        }
        for o in held {
            if objs.unhold(o) == Some(0) && objs.unused(o) {
                work.push(o);
            }
        }
    }
    freed
}

/// What the contexts keep per object goes back as it is destroyed: a buffer's or texture's
/// dynamic regions, a query's occlusion cell and open pipeline-statistics count.
fn retire_transfer(obj: &mut Obj, x: &mut Xfer, r: &mut Recorder) {
    match obj {
        Obj::Buffer(b) => b.ctx.retire(x, r),
        Obj::Texture(t) => t.ctx.retire(x, r),
        Obj::Query(q) => q.ctx.release(r),
        _ => {}
    }
}

/// Destroy the device and everything it still holds; the domain is dead afterwards (later calls
/// on its objects get E_INVALIDARG; its handles are stale). Callers must run [crate::dxgi::run_deferred]
/// once the device lock is dropped so any factory or adapter count that reached 0 finishes.
pub fn destroy_device(g: &impl Guest, guard: &mut Guard<'_>) {
    let dev = guard.handle();
    let Some((st, mut objs)) = parts(guard) else {
        return;
    };
    let adapter = (st.adapter, st.adapter_count);
    st.adapter = Handle(0);
    st.adapter_count = 0;
    let slab = st.slab.clone();
    let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
    for f in objs.take_buried() {
        s.release(g, &f);
    }
    for (h, _) in objs.handles() {
        if h != dev
            && let Some(mut b) = objs.free(h)
        {
            if let Some(r) = st.recorder.as_mut() {
                retire_transfer(&mut b.obj, &mut st.ctx.xfer, r);
            }
            if let Obj::SwapChain(sc) = &b.obj {
                crate::swapchain::give_back_factory(sc);
            }
            s.release(g, &b.faces);
        }
    }
    if let Some(r) = st.recorder.as_mut() {
        st.ctx.xfer.retire(r);
    }
    if let Some(b) = objs.free(dev) {
        s.release(g, &b.faces);
    }
    drop(s);
    crate::dxgi::give_back(adapter.0, adapter.1);
    drop(guard.kill());
}

#[cfg(test)]
#[path = "device_tests.rs"]
pub(crate) mod tests;
