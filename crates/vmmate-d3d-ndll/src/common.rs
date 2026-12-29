//! Methods every native object shares (W3b): QueryInterface, the Release crossing, GetDevice,
//! private data; and ID3D11Resource's and IDXGIResource's small getters.

use crate::call::{Res, hr};
use crate::device::{destroy, expose, lock_of, release_zero};
use crate::faces::{face_for, vtable_index};
use crate::guest::Guest;
use crate::iids::IIDS;
use crate::objects::{Obj, PrivateValue};
use crate::resource::{probe_out, put_out};
use crate::table::{Handle, Kind, Table};

/// A GUID in guest memory (Data1 u32, Data2 u16, Data3 u16 little-endian, Data4 8 bytes) as the
/// u128 windows-rs writes.
pub fn guid(b: &[u8; 16]) -> u128 {
    let d1 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let d2 = u16::from_le_bytes([b[4], b[5]]);
    let d3 = u16::from_le_bytes([b[6], b[7]]);
    let mut d4 = [0u8; 8];
    d4.copy_from_slice(&b[8..]);
    u128::from(d1) << 96
        | u128::from(d2) << 80
        | u128::from(d3) << 64
        | u128::from(u64::from_be_bytes(d4))
}

pub fn read_guid(g: &impl Guest, at: u32) -> Result<[u8; 16], crate::guest::Fault> {
    let mut b = [0u8; 16];
    g.read(at, &mut b)?;
    Ok(b)
}

/// The interface name of an IID, None for one the native core does not answer.
pub fn iface_of(iid: u128) -> Option<&'static str> {
    IIDS.iter().find(|(_, v)| *v == iid).map(|(n, _)| *n)
}

/// Log an unanswered QueryInterface once per IID (W4's census reads these lines).
fn note_unanswered(kind: Kind, iid: u128) {
    use std::sync::Mutex;
    static SEEN: Mutex<Vec<u128>> = Mutex::new(Vec::new());
    let mut s = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !s.contains(&iid) {
        s.push(iid);
        eprintln!("vmmate-d3d-ndll: QueryInterface {kind:?} {iid:032x}: E_NOINTERFACE");
    }
}

/// IUnknown::QueryInterface(riid, ppv): the face of this object that answers riid, with a native
/// AddRef; IUnknown is face 0 (the identity).
pub fn query_interface(t: &Table, g: &impl Guest, this: Handle, riid: u32, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    probe_out(g, out)?;
    if riid == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let iid = guid(&read_guid(g, riid)?);
    let Some(mut guard) = lock_of(t, this)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let dom = guard.handle();
    let mut objs = guard.objs();
    let Some(kind) = objs.kind(this) else {
        return Ok(hr::E_INVALIDARG);
    };
    let face = match iface_of(iid) {
        Some("IUnknown") => objs.body(this).and_then(|(_, b)| b.faces.face(0)),
        Some(name) => vtable_index(name)
            .filter(|&v| face_for(kind, v).is_some())
            .and_then(|v| objs.face(this, v)),
        None => None,
    };
    let Some(face) = face else {
        note_unanswered(kind, iid);
        return Ok(hr::E_NOINTERFACE);
    };
    expose(&mut objs, this, dom);
    put_out(g, out, face);
    Ok(hr::S_OK)
}

/// IUnknown::Release reaching 0 (the crossing through vmm_w64_call), and a native AddRef (the
/// thunk does both inline; these rows serve the private-call path).
pub fn release(t: &Table, g: &impl Guest, this: Handle) -> Res {
    release_zero(t, g, this)
}

pub fn add_ref(t: &Table, this: Handle) -> Res {
    let Some(mut guard) = lock_of(t, this)? else {
        return Ok(0);
    };
    let dom = guard.handle();
    let mut objs = guard.objs();
    Ok(expose(&mut objs, this, dom))
}

/// The face of the device (ID3D11Device) or factory, from a child, with a native AddRef.
fn domain_face(t: &Table, this: Handle, iface: &str) -> Res<Option<u32>> {
    let Some(mut guard) = lock_of(t, this)? else {
        return Ok(None);
    };
    let dom = guard.handle();
    let mut objs = guard.objs();
    if objs.kind(this).is_none() {
        return Ok(None);
    }
    let Some(face) = vtable_index(iface).and_then(|v| objs.face(dom, v)) else {
        return Ok(None);
    };
    objs.add_ref(dom);
    Ok(Some(face))
}

/// ID3D11DeviceChild::GetDevice(ppDevice) (void: a stale this writes NULL).
pub fn get_device(t: &Table, g: &impl Guest, this: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(0);
    }
    probe_out(g, out)?;
    if let Some(f) = domain_face(t, this, "ID3D11Device")? {
        put_out(g, out, f);
    }
    Ok(0)
}

/// IDXGIDeviceSubObject::GetDevice(riid, ppDevice): QueryInterface on the device.
pub fn sub_object_get_device(t: &Table, g: &impl Guest, this: Handle, riid: u32, out: u32) -> Res {
    let dev = match t.peek(this) {
        Some(p) => p.domain.handle(),
        None => return Ok(hr::E_INVALIDARG),
    };
    query_interface(t, g, dev, riid, out)
}

/// Drop a private-data hold on h, destroying it when that was its last reference.
fn drop_hold(g: &impl Guest, guard: &mut crate::table::Guard<'_>, h: Handle) {
    let mut objs = guard.objs();
    if objs.unhold(h) == Some(0) && objs.unused(h) {
        destroy(g, guard, h);
    }
}

/// WKPDID_D3DDebugObjectName and friends are plain data; nothing is special-cased.
/// SetPrivateData(guid, size, data): size 0 or a null data removes the entry.
pub fn set_private_data(
    t: &Table,
    g: &impl Guest,
    this: Handle,
    key: u32,
    size: u32,
    data: u32,
) -> Res {
    if key == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let k = read_guid(g, key)?;
    let bytes = if size != 0 && data != 0 {
        if u64::from(data) + u64::from(size) > 1 << 32 {
            return Ok(hr::E_INVALIDARG);
        }
        let mut b = vec![0u8; size as usize];
        g.read(data, &mut b)?;
        Some(b)
    } else {
        None
    };
    let Some(mut guard) = lock_of(t, this)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let mut objs = guard.objs();
    let old = {
        let Some((_, b)) = objs.body_mut(this) else {
            return Ok(hr::E_INVALIDARG);
        };
        let pos = b.private.0.iter().position(|(g, _)| *g == k);
        let old = pos.map(|p| b.private.0.remove(p).1);
        if let Some(bytes) = bytes {
            b.private
                .0
                .push((k, PrivateValue::Bytes(bytes.into_boxed_slice())));
        }
        old
    };
    if let Some(PrivateValue::Native(h)) = old {
        drop_hold(g, &mut guard, h);
    }
    Ok(hr::S_OK)
}

/// SetPrivateDataInterface(guid, iface): a native interface is held; a foreign one (an i686 or
/// app object, whose Release native code cannot call) is refused with E_INVALIDARG, logged once.
pub fn set_private_data_interface(
    t: &Table,
    g: &impl Guest,
    this: Handle,
    key: u32,
    iface: u32,
) -> Res {
    if key == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let k = read_guid(g, key)?;
    let other = if iface == 0 {
        None
    } else {
        match t.resolve(g, iface) {
            Some((h, p))
                if p.domain.handle() == t.peek(this).map_or(Handle(0), |q| q.domain.handle()) =>
            {
                Some(h)
            }
            _ => {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("vmmate-d3d-ndll: SetPrivateDataInterface with a foreign object: E_INVALIDARG"));
                return Ok(hr::E_INVALIDARG);
            }
        }
    };
    let Some(mut guard) = lock_of(t, this)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let mut objs = guard.objs();
    if let Some(h) = other
        && !objs.hold(h)
    {
        return Ok(hr::E_INVALIDARG);
    }
    let old = {
        let Some((_, b)) = objs.body_mut(this) else {
            if let Some(h) = other {
                objs.unhold(h);
            }
            return Ok(hr::E_INVALIDARG);
        };
        let pos = b.private.0.iter().position(|(g, _)| *g == k);
        let old = pos.map(|p| b.private.0.remove(p).1);
        if let Some(h) = other {
            b.private.0.push((k, PrivateValue::Native(h)));
        }
        old
    };
    if let Some(PrivateValue::Native(h)) = old {
        drop_hold(g, &mut guard, h);
    }
    Ok(hr::S_OK)
}

/// GetPrivateData(guid, pDataSize, pData): the size alone with a null pData; DXGI_ERROR_MORE_DATA
/// when the buffer is too small; an interface entry is returned with a native AddRef.
pub fn get_private_data(
    t: &Table,
    g: &impl Guest,
    this: Handle,
    key: u32,
    size_ptr: u32,
    data: u32,
) -> Res {
    if key == 0 || size_ptr == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let k = read_guid(g, key)?;
    let cap = g.read_u32(size_ptr)?;
    probe_out(g, size_ptr)?;
    g.write_u32(size_ptr, cap)?;
    let Some(mut guard) = lock_of(t, this)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let dom = guard.handle();
    let mut objs = guard.objs();
    let found = match objs.body(this) {
        None => return Ok(hr::E_INVALIDARG),
        Some((_, b)) => b
            .private
            .0
            .iter()
            .find(|(g, _)| *g == k)
            .map(|(_, v)| match v {
                PrivateValue::Bytes(b) => Ok(b.to_vec()),
                PrivateValue::Native(h) => Err(*h),
            }),
    };
    let (bytes, hold) = match found {
        None => {
            let _ = g.write_u32(size_ptr, 0);
            return Ok(hr::DXGI_ERROR_NOT_FOUND);
        }
        Some(Ok(b)) => (b, None),
        Some(Err(h)) => {
            let face = objs.body(h).and_then(|(_, b)| b.faces.face(0)).unwrap_or(0);
            (face.to_le_bytes().to_vec(), Some(h))
        }
    };
    let n = bytes.len() as u32;
    if data == 0 {
        let _ = g.write_u32(size_ptr, n);
        return Ok(hr::S_OK);
    }
    if cap < n {
        let _ = g.write_u32(size_ptr, n);
        return Ok(hr::DXGI_ERROR_MORE_DATA);
    }
    if let Some(h) = hold {
        expose(&mut objs, h, dom);
    }
    let _ = g.write(data, &bytes);
    let _ = g.write_u32(size_ptr, n);
    Ok(hr::S_OK)
}

/// ID3D11Resource::GetType(pResourceDimension): 1 buffer, 2-4 textures.
pub fn resource_type(t: &Table, g: &impl Guest, this: Handle, out: u32) -> Res {
    let dim = match t.peek(this).map(|p| p.kind) {
        Some(Kind::Buffer) => 1,
        Some(Kind::Texture1D) => 2,
        Some(Kind::Texture2D) => 3,
        Some(Kind::Texture3D) => 4,
        _ => 0,
    };
    if out != 0 {
        g.write_u32(out, dim)?;
    }
    Ok(0)
}

/// IDXGIResource::GetUsage(pUsage): DXGI_USAGE from the bind flags (as com.rs's dxgi_usage).
pub fn dxgi_usage(t: &Table, g: &impl Guest, this: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    probe_out(g, out)?;
    let Some(mut guard) = lock_of(t, this)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let objs = guard.objs();
    let (bind, backbuffer) = match objs.body(this).map(|(_, b)| &b.obj) {
        Some(Obj::Buffer(b)) => (b.desc.bind, false),
        Some(Obj::Texture(x)) => (x.desc.bind, x.backbuffer),
        _ => return Ok(hr::E_INVALIDARG),
    };
    let mut u = 0;
    if bind & crate::resdesc::BIND_SRV != 0 {
        u |= 0x10;
    }
    if bind & crate::resdesc::BIND_RTV != 0 {
        u |= 0x20;
    }
    if bind & crate::resdesc::BIND_UAV != 0 {
        u |= 0x400;
    }
    if backbuffer {
        u |= 0x40;
    }
    put_out(g, out, u);
    Ok(hr::S_OK)
}

/// DXGI_RESOURCE_PRIORITY_NORMAL.
pub const DXGI_RESOURCE_PRIORITY_NORMAL: u32 = 0x7800_0000;

/// IDXGIResource::SetEvictionPriority(priority): accepted and ignored, as com.rs.
pub fn dxgi_set_eviction_priority(t: &Table, this: Handle) -> Res {
    let Some(mut guard) = lock_of(t, this)? else {
        return Ok(hr::E_INVALIDARG);
    };
    if !guard.objs().kind(this).is_some_and(Kind::is_resource) {
        return Ok(hr::E_INVALIDARG);
    }
    Ok(hr::S_OK)
}

/// IDXGIResource::GetEvictionPriority(out): DXGI_RESOURCE_PRIORITY_NORMAL, as com.rs; null out is
/// DXGI_ERROR_INVALID_CALL (com/retval_guards.rs).
pub fn dxgi_get_eviction_priority(t: &Table, g: &impl Guest, this: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    let Some(mut guard) = lock_of(t, this)? else {
        return Ok(hr::E_INVALIDARG);
    };
    if !guard.objs().kind(this).is_some_and(Kind::is_resource) {
        return Ok(hr::E_INVALIDARG);
    }
    drop(guard);
    g.write_u32(out, DXGI_RESOURCE_PRIORITY_NORMAL)?;
    Ok(hr::S_OK)
}

#[cfg(test)]
#[path = "common_tests.rs"]
mod tests;
