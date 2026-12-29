//! D9N §6f S1: dispatch of the native Direct3D 9 rows (docs/designs/d3d9-wow64-native.md). Rows are
//! keyed by (interface, method name) like crate::dispatch, so a contract revision that renumbers ids
//! changes nothing here; the contract's class column ([Class]) says which rows must have a handler
//! (Native and Setter) and which must never arrive as a crossing (Shim and I686Only, which the i686
//! side serves: such a call answers D3DERR_INVALIDCALL and bumps `d9_misrouted=`).
//!
//! Every handler runs under the device's lock (the domain's lock word, d9::LOCK in the d9 block)
//! inside [d9arena::run], so the per-domain drain ran first and the arena's tail protocol and FREE
//! drain apply. A call that destroyed the device ends with its final teardown (crate::d9dev).
//!
//! Private ids (d9::private) come through PRIVATE_CALL with the device's face at [esp + 4].

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use vmmate_d3d_w64abi::methods::{FIRST9, METHODS};
use vmmate_d3d_w64abi::{Class, Method, Ret, d9};

use crate::call::{Res, hr};
use crate::d9arena;
use crate::d9dev::{self, D3DERR_INVALIDCALL};
use crate::device::spin;
use crate::faces::{face_for, vtable_index};
use crate::guest::{Guest, Host};
use crate::table::{DomainState, Guard, Handle, Kind, Table};

/// A native D3D9 method: (table, guest, the device's lock, this, the arguments after this).
pub type Handler9<G> = fn(&Table, &G, &mut Guard<'_>, Handle, &[u32]) -> Res;

/// IUnknown for every D3D9 object and GetDevice on the children (S1), then S2's groups.
pub fn handler<G: Guest>(iface: &str, name: &str) -> Option<Handler9<G>> {
    let h: Handler9<G> = match (iface, name) {
        ("IUnknown", "QueryInterface") => {
            |_, g, guard, h, a| d9dev::query_interface(g, guard, h, a[0], a[1])
        }
        ("IUnknown", "AddRef") => |_, _, guard, h, _| Ok(d9dev::add_ref(guard, h)),
        ("IUnknown", "Release") => |_, g, guard, h, _| Ok(d9dev::release_locked(g, guard, h)),
        (
            "IDirect3DSwapChain9"
            | "IDirect3DResource9"
            | "IDirect3DVolume9"
            | "IDirect3DVertexShader9"
            | "IDirect3DPixelShader9"
            | "IDirect3DVertexDeclaration9"
            | "IDirect3DQuery9"
            | "IDirect3DStateBlock9",
            "GetDevice",
        ) => |_, g, guard, h, a| d9dev::get_device(g, guard, h, a[0]),
        _ => {
            return crate::d9state::handler::<G>(iface, name)
                .or_else(|| crate::d9draw::handler::<G>(iface, name))
                .or_else(|| crate::d9copy::handler::<G>(iface, name))
                .or_else(|| crate::d9create::handler::<G>(iface, name))
                .or_else(|| crate::d9res::handler::<G>(iface, name))
                .or_else(|| crate::d9misc::handler::<G>(iface, name));
        }
    };
    Some(h)
}

/// The native halves of Shim rows, which their i686 shims forward through PRIVATE_CALL under the
/// row's own id (S3): SetGammaRamp keeps the ramp GetGammaRamp answers.
pub fn shim_half<G: Guest>(iface: &str, name: &str) -> Option<Handler9<G>> {
    let h: Handler9<G> = match (iface, name) {
        ("IDirect3DDevice9", "SetGammaRamp") => {
            |_, g, guard, _, a| crate::d9misc::set_gamma_ramp(g, guard, a)
        }
        ("IDirect3DDevice9", "CreateAdditionalSwapChain") => {
            |_, g, guard, _, a| crate::d9present::create_additional_swap_chain(g, guard, a)
        }
        _ => return None,
    };
    Some(h)
}

/// The private ids' handlers (d9::private); None for one S2 or S3 serves.
pub fn private_handler<G: Guest>(id: u16) -> Option<Handler9<G>> {
    match id {
        d9::private::DRAIN => Some(|_, _, _, _, _| Ok(hr::S_OK)),
        d9::private::RESET_PREPARE => Some(|_, g, guard, _, _| crate::d9reset::prepare(g, guard)),
        d9::private::RESET_REBUILD => {
            Some(|_, g, guard, _, a| crate::d9reset::rebuild(g, guard, a))
        }
        d9::private::RESET_SETTLE => Some(|_, g, guard, _, _| crate::d9reset::settle(g, guard)),
        d9::private::RESET_FAILED => Some(|_, g, guard, _, _| crate::d9reset::failed(g, guard)),
        d9::private::PRESENT_COMMIT => {
            Some(|t, g, guard, _, a| crate::d9present::present_commit(t, g, guard, a))
        }
        d9::private::CREATE_CONVERTED_DECL => {
            Some(|_, g, guard, _, a| crate::d9create::create_converted_decl(g, guard, a))
        }
        _ => None,
    }
}

/// The Native and Setter rows with no handler yet, and the IUnknown rows if any had none.
pub fn uncovered() -> Vec<&'static Method> {
    METHODS
        .iter()
        .filter(|m| {
            let needed = match m.class() {
                Some(c) => matches!(c, Class::Native | Class::Setter),
                None => m.iface == "IUnknown",
            };
            needed && handler::<Host>(m.iface, m.name).is_none()
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    /// Tests: this thread's probes see every row covered and the acceptance gate open.
    pub(crate) static COVER_ALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The Shim rows whose i686 shims forward a native half the provider must serve.
const SHIM_HALVES: [(&str, &str); 2] = [
    ("IDirect3DDevice9", "SetGammaRamp"),
    ("IDirect3DDevice9", "CreateAdditionalSwapChain"),
];

/// The private steps (d9::private) and forwarded native halves with no handler yet.
pub fn uncovered_steps() -> Vec<String> {
    let ids = (d9::private::FIRST..=d9::private::LAST)
        .filter(|&id| private_handler::<Host>(id).is_none())
        .map(|id| format!("{id:#x}"));
    let halves = SHIM_HALVES
        .iter()
        .filter(|(i, n)| shim_half::<Host>(i, n).is_none())
        .map(|(i, n)| format!("{i}::{n}"));
    ids.chain(halves).collect()
}

/// Whether every row, private step and forwarded native half a native D3D9 device needs has
/// its handler: until then the probe refuses UNCOVERED and every device stays i686 (§6f: the
/// default-on switch is inert until S2 lands).
pub fn covered() -> bool {
    #[cfg(test)]
    if COVER_ALL.get() {
        return true;
    }
    static C: OnceLock<bool> = OnceLock::new();
    *C.get_or_init(|| uncovered().is_empty() && uncovered_steps().is_empty())
}

/// Shim and I686Only rows that arrived as crossings (`d9_misrouted=`, expected 0).
static MISROUTED: AtomicU64 = AtomicU64::new(0);

pub fn misrouted() -> u64 {
    MISROUTED.load(Ordering::Relaxed)
}

/// What m returns for a this that is not one of its live objects: D3DERR_INVALIDCALL, or 0 for a
/// void or count method.
fn answer(m: &Method, code: u32) -> u32 {
    match m.ret {
        Ret::Hresult => code,
        _ => 0,
    }
}

/// Whether kind answers m's interface (IUnknown: every kind). A forged vtable calling another
/// interface's row on an object is refused, never served.
fn answers(kind: Kind, m: &Method) -> bool {
    static VT: OnceLock<Vec<Option<u16>>> = OnceLock::new();
    m.iface == "IUnknown"
        || VT.get_or_init(|| METHODS.iter().map(|m| vtable_index(m.iface)).collect())
            [usize::from(m.id)]
        .is_some_and(|v| face_for(kind, v).is_some())
}

/// Run method m (an IUnknown row on a D3D9 object, or a D3D9 row) on this, a live object of kind
/// (crate::dispatch's validate resolved it). args: the stack words after this.
/// via_private: it came through PRIVATE_CALL under its own id, as an i686 shim forwards its
/// row's native half ([shim_half]); only a Shim or I686Only row through its method export is
/// misrouted.
pub fn call<G: Guest>(
    t: &Table,
    g: &G,
    m: &Method,
    this: Handle,
    kind: Kind,
    args: &[u32],
    via_private: bool,
) -> Res {
    if !kind.is_d9() || (m.id >= 3 && m.id < FIRST9) || !answers(kind, m) {
        return Ok(answer(m, D3DERR_INVALIDCALL));
    }
    if matches!(m.class(), Some(Class::Shim | Class::I686Only)) {
        let Some(h) = via_private
            .then(|| shim_half::<G>(m.iface, m.name))
            .flatten()
        else {
            if !via_private {
                MISROUTED.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(answer(m, D3DERR_INVALIDCALL));
        };
        return locked(t, g, this, answer(m, D3DERR_INVALIDCALL), |guard| {
            h(t, g, guard, this, args)
        });
    }
    let Some(h) = handler::<G>(m.iface, m.name) else {
        return Ok(answer(m, hr::E_NOTIMPL));
    };
    locked(t, g, this, answer(m, D3DERR_INVALIDCALL), |guard| {
        h(t, g, guard, this, args)
    })
}

/// A private id through PRIVATE_CALL: [esp + 4] is the device's face.
pub fn private<G: Guest>(t: &Table, g: &G, id: u16, esp: u32) -> Res {
    let Some(h) = private_handler::<G>(id) else {
        return Ok(hr::E_NOTIMPL);
    };
    let face = g.read_u32(esp.wrapping_add(4))?;
    let Some((dev, p)) = t.resolve(g, face) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if p.kind != Kind::Device9 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let args = [g.read_u32(esp.wrapping_add(8)).unwrap_or(0)];
    locked(t, g, dev, D3DERR_INVALIDCALL, |guard| {
        h(t, g, guard, dev, &args)
    })
}

/// f under this's device lock, inside the arena's run. dead: the answer when the device is gone.
/// A call that destroyed the device moves its lock word off the block, queues the DEVICE entry
/// after the FREE entries the run drained, unlocks, waits until no other lock take still uses the
/// block's word (Domain::quiesce), and ends with the block's WAKE TEARDOWN.
fn locked<G: Guest>(
    t: &Table,
    g: &G,
    this: Handle,
    dead: u32,
    f: impl FnOnce(&mut Guard<'_>) -> Res,
) -> Res {
    let Some(p) = t.peek(this) else {
        return Ok(dead);
    };
    let mut guard = t.try_lock(p.domain, spin())?;
    let Some(dev) = guard.device9() else {
        return Ok(dead);
    };
    if let Some(word) = crate::d9reset::waits(g, dev) {
        return Err(crate::table::Contended { word }.into());
    }
    if dev.recorder.as_ref().is_some_and(|r| r.gpu_removed()) {
        d9dev::mark_removed(g, dev.block);
    }
    let (block, companion, slab) = (dev.block, dev.companion, dev.slab.clone());
    let r = d9arena::run(g, block, || f(&mut guard));
    if matches!(guard.state(), DomainState::Dead) {
        d9dev::retire(g, &mut guard, &slab);
        d9arena::push_device(g, block, companion);
        d9arena::final_teardown(block);
        let d = guard.domain();
        drop(guard);
        d.quiesce();
    }
    r
}

#[cfg(test)]
#[path = "d9dispatch_tests.rs"]
mod tests;
