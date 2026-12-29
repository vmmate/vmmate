//! What a locked context call works on: the device's recorder and objects, borrowed apart from the
//! context's own state ([super::State], taken out of its table entry for the call).

use crate::objects::{Buffer, DeviceState, Obj, Shader, State, Texture, View};
use crate::recorder::Recorder;
use crate::table::{Faces, Handle, Kind, Objs};

/// Destroys an object the contexts held last (W3b's destroy path: its Destroy command, its own holds
/// given back, the table entry freed). Set once by the device code; unset, the object stays in the
/// table (tests of the contexts alone).
pub type DestroyFn = fn(&mut World<'_>, Handle);

static DESTROY: std::sync::OnceLock<DestroyFn> = std::sync::OnceLock::new();

pub fn set_destroy(f: DestroyFn) {
    let _ = DESTROY.set(f);
}

pub(crate) fn destroy(w: &mut World<'_>, h: Handle) {
    if let Some(f) = DESTROY.get() {
        f(w, h);
    }
}

pub struct World<'a> {
    pub rec: &'a mut Recorder,
    pub objs: Objs<'a>,
    pub dev: &'a mut super::DeviceCtx,
    /// The face slab of the device's objects (W3a: FinishCommandList creates its list under the
    /// call's lock, [World::add_child]).
    pub slab: &'a std::sync::Arc<std::sync::Mutex<crate::slab::Slab>>,
    /// Objects whose last hold this call gave back while the app holds none: the caller destroys
    /// them after the call, in order (the i686 front's releases after the recorder lock).
    pub dead: Vec<Handle>,
    /// The calling thread's TEB32 (a replayed End belongs to the thread executing the list).
    pub teb32: u32,
    /// The device's D3D_FEATURE_LEVEL.
    pub level: u32,
    /// A wait the call decided ([World::fence], [World::room]): [super::call::Cx::locked] writes
    /// its WaitSlot before the lock is dropped.
    pub wait: Option<(u32, u64)>,
}

impl<'a> World<'a> {
    /// The world of a device's domain: None before its recorder is attached.
    pub fn of(st: &'a mut DeviceState, objs: Objs<'a>) -> Option<World<'a>> {
        Some(World {
            rec: st.recorder.as_mut()?,
            objs,
            dev: &mut st.ctx,
            slab: &st.slab,
            dead: Vec::new(),
            teb32: 0,
            level: st.level,
            wait: None,
        })
    }

    /// The call waits for GPU fence value and retries: return the Stop from the body.
    pub fn fence(&mut self, value: u64) -> super::call::Stop {
        self.wait = Some((vmmate_d3d_w64abi::token_kind::FENCE, value));
        super::call::Stop::Fence(value)
    }

    /// The call waits for the room fence value frees and retries.
    pub fn room(&mut self, value: u64) -> super::call::Stop {
        self.wait = Some((vmmate_d3d_w64abi::token_kind::ROOM, value));
        super::call::Stop::Room(value)
    }

    pub fn kind(&self, h: Handle) -> Option<Kind> {
        self.objs.kind(h)
    }

    pub fn buffer(&self, h: Option<Handle>) -> Option<&Buffer> {
        match self.objs.get(h?, Kind::Buffer)? {
            Obj::Buffer(b) => Some(b),
            _ => None,
        }
    }

    pub fn texture(&self, h: Option<Handle>) -> Option<&Texture> {
        let h = h?;
        let k = self.objs.kind(h)?;
        match self.objs.get(h, k)? {
            Obj::Texture(t) => Some(t),
            _ => None,
        }
    }

    pub fn view(&self, h: Option<Handle>, kind: Kind) -> Option<&View> {
        match self.objs.get(h?, kind)? {
            Obj::View(v) => Some(v),
            _ => None,
        }
    }

    pub fn shader(&self, h: Option<Handle>, kind: Kind) -> Option<&Shader> {
        match self.objs.get(h?, kind)? {
            Obj::Shader(s) => Some(s),
            _ => None,
        }
    }

    pub fn state(&self, h: Option<Handle>, kind: Kind) -> Option<&State> {
        match self.objs.get(h?, kind)? {
            Obj::State(s) => Some(s),
            _ => None,
        }
    }

    /// The recorder id of h when it is a live object of kind in this device (0 otherwise: the
    /// i686 front's id_of! for a null or foreign pointer).
    pub fn id(&self, h: Option<Handle>, kind: Kind) -> u32 {
        let Some(h) = h else { return 0 };
        match self.objs.get(h, kind) {
            Some(Obj::Buffer(b)) => b.id,
            Some(Obj::Texture(t)) => t.id,
            Some(Obj::View(v)) => v.id,
            Some(Obj::Shader(s)) => s.id,
            Some(Obj::State(s)) => s.id,
            Some(Obj::InputLayout(l)) => l.id,
            _ => 0,
        }
    }

    /// Adds a context hold on h (false: dead or foreign, nothing held).
    pub fn hold(&mut self, h: Handle) -> bool {
        self.objs.hold(h)
    }

    /// Gives back a context hold; an object left with no holds and no public references is
    /// queued in [World::dead].
    pub fn release(&mut self, h: Handle) {
        if self.objs.unhold(h) == Some(0) && self.objs.public(h).unwrap_or(0) == 0 {
            self.dead.push(h);
        }
    }

    /// A new child of the device (crate::device::add_child under the lock this call holds): faces
    /// in the slab, public count 1, one public count on the device. Err: the HRESULT (obj dropped).
    pub fn add_child(
        &mut self,
        g: &impl crate::guest::Guest,
        kind: Kind,
        obj: Obj,
    ) -> Result<(Handle, Faces), u32> {
        let oom = crate::call::hr::E_OUTOFMEMORY;
        let dev = self.objs.domain_handle();
        let mut s = self.slab.lock().unwrap_or_else(|e| e.into_inner());
        for f in self.objs.take_buried() {
            s.release(g, &f);
        }
        let faces = s.reserve(g, kind).ok_or(oom)?;
        let Some(h) = self.objs.alloc(kind, obj, faces) else {
            s.release(g, &faces);
            return Err(oom);
        };
        if s.write(g, &faces, kind, h, 1).is_err() {
            self.objs.free(h);
            s.release(g, &faces);
            return Err(oom);
        }
        self.objs.add_ref(dev);
        Ok((h, faces))
    }

    /// Hands out h's face for interface vtable (a VTABLES index), with a public reference for the
    /// app (a Get*'s out pointer); 0 for none. From 0 it takes back the device's public count that
    /// h gave up at 0 (device::expose).
    pub fn face_out(&mut self, h: Option<Handle>, vtable: u16) -> u32 {
        let Some(h) = h else { return 0 };
        match self.objs.face(h, vtable) {
            Some(f) => {
                let dev = self.objs.domain_handle();
                crate::device::expose(&mut self.objs, h, dev);
                f
            }
            None => 0,
        }
    }
}
