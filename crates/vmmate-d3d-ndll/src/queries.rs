//! Queries, predicates, counters, deferred contexts and context state objects (W3b helper):
//! ID3D11Device::CreateQuery / CreatePredicate / CreateCounter / CheckCounterInfo / CheckCounter,
//! ID3D11Device3::CreateQuery1, CreateDeferredContext{,1,2,3}, ID3D11Device1::
//! CreateDeviceContextState, and ID3D11Query::GetDesc / GetDesc1 / ID3D11Asynchronous::
//! GetDataSize. Begin/End/GetData and the contexts' state are W3a's (ctx). Call phases as in
//! resource.rs. The behaviour reference is com.rs's create_query, create_predicate,
//! new_deferred, create_device_context_state, QueryCore::data_size and dev11x.rs's create_query1.

use crate::call::{Res, Stop, hr};
use crate::ctx;
use crate::device::{add_child, lock_of, parts};
use crate::guest::Guest;
use crate::objects::{ContextState, DeviceState, Obj, Query};
use crate::resource::{probe_out, put_out};
use crate::table::{Handle, Kind, Table};

/// D3D11_QUERY values.
pub mod query {
    pub const EVENT: u32 = 0;
    pub const OCCLUSION: u32 = 1;
    pub const TIMESTAMP: u32 = 2;
    pub const TIMESTAMP_DISJOINT: u32 = 3;
    pub const PIPELINE_STATISTICS: u32 = 4;
    pub const OCCLUSION_PREDICATE: u32 = 5;
    pub const SO_STATISTICS: u32 = 6;
    pub const SO_OVERFLOW_PREDICATE: u32 = 7;
    pub const LAST: u32 = 15;
}

/// D3D11_QUERY_MISC_PREDICATEHINT, the only misc flag.
const MISC_PREDICATEHINT: u32 = 1;
/// D3D11_CONTEXT_TYPE_VIDEO, the last D3D11_CONTEXT_TYPE.
const CONTEXT_TYPE_LAST: u32 = 4;
/// D3D_FEATURE_LEVEL_9_1.
const LEVEL_9_1: u32 = 0x9100;

/// A predicate type (the object is an ID3D11Predicate as well as an ID3D11Query): the occlusion
/// and SO overflow predicates, SO_OVERFLOW_PREDICATE_STREAMn included.
pub fn is_predicate(q: u32) -> bool {
    matches!(q, query::OCCLUSION_PREDICATE | query::SO_OVERFLOW_PREDICATE)
        || ((9..=query::LAST).contains(&q) && q % 2 == 1)
}

/// ID3D11Asynchronous::GetDataSize of a D3D11_QUERY (com.rs's QueryCore::data_size).
pub fn data_size(q: u32) -> u32 {
    match q {
        query::EVENT => 4,
        query::TIMESTAMP_DISJOINT => 16,
        query::PIPELINE_STATISTICS => 88,
        query::OCCLUSION_PREDICATE | query::SO_OVERFLOW_PREDICATE => 4,
        q if (9..=15).contains(&q) && q % 2 == 1 => 4,
        q if (8..=14).contains(&q) => 16,
        query::SO_STATISTICS => 16,
        _ => 8,
    }
}

/// A new child of the device made by make under its lock (Err: the call's HRESULT, nothing made),
/// its first face into out.
fn new_child(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    out: u32,
    make: impl FnOnce(&mut DeviceState) -> Result<(Kind, Obj), u32>,
) -> Res {
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some((st, objs)) = parts(&mut guard) else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    if objs.kind(dev) != Some(Kind::Device) {
        return Ok(hr::E_INVALIDARG);
    }
    let (kind, obj) = match make(st) {
        Ok(k) => k,
        Err(e) => return Ok(e),
    };
    match add_child(g, &mut guard, kind, obj, 0) {
        Ok((_, faces)) => {
            put_out(g, out, faces.first);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

fn query_obj(q: u32, misc: u32) -> Obj {
    Obj::Query(Query {
        query: q,
        misc,
        ctx: ctx::QueryState::default(),
    })
}

/// ID3D11Device::CreateQuery(desc, out). Predicate types make a Kind::Predicate.
pub fn create_query(t: &Table, g: &impl Guest, dev: Handle, desc: u32, out: u32) -> Res {
    if desc == 0 {
        probe_out(g, out)?;
        return Ok(hr::E_INVALIDARG);
    }
    let [q, misc] = g.read_words::<2>(desc)?;
    probe_out(g, out)?;
    if q > query::LAST || misc & !MISC_PREDICATEHINT != 0 {
        return Ok(hr::E_INVALIDARG);
    }
    if out == 0 {
        return Ok(hr::S_FALSE);
    }
    let kind = if is_predicate(q) {
        Kind::Predicate
    } else {
        Kind::Query
    };
    new_child(t, g, dev, out, |_| Ok((kind, query_obj(q, misc))))
}

/// ID3D11Device3::CreateQuery1(desc1, out): D3D11_QUERY_DESC1 (Query, MiscFlags, ContextType).
/// A predicate type is no ID3D11Query1: E_NOINTERFACE with nothing created (com.rs creates the
/// predicate and its cast fails).
pub fn create_query1(t: &Table, g: &impl Guest, dev: Handle, desc: u32, out: u32) -> Res {
    if desc == 0 {
        probe_out(g, out)?;
        return Ok(hr::E_INVALIDARG);
    }
    let [q, misc, context_type] = g.read_words::<3>(desc)?;
    probe_out(g, out)?;
    if context_type > CONTEXT_TYPE_LAST || q > query::LAST || misc & !MISC_PREDICATEHINT != 0 {
        return Ok(hr::E_INVALIDARG);
    }
    if out == 0 {
        return Ok(hr::S_FALSE);
    }
    if is_predicate(q) {
        return Ok(hr::E_NOINTERFACE);
    }
    new_child(t, g, dev, out, |_| Ok((Kind::Query, query_obj(q, misc))))
}

/// ID3D11Device::CreatePredicate(desc, out): OCCLUSION_PREDICATE or SO_OVERFLOW_PREDICATE only.
pub fn create_predicate(t: &Table, g: &impl Guest, dev: Handle, desc: u32, out: u32) -> Res {
    if desc == 0 {
        probe_out(g, out)?;
        return Ok(hr::E_INVALIDARG);
    }
    let [q, misc] = g.read_words::<2>(desc)?;
    probe_out(g, out)?;
    if !matches!(q, query::OCCLUSION_PREDICATE | query::SO_OVERFLOW_PREDICATE)
        || misc & !MISC_PREDICATEHINT != 0
    {
        return Ok(hr::E_INVALIDARG);
    }
    if out == 0 {
        return Ok(hr::S_FALSE);
    }
    new_child(t, g, dev, out, |_| {
        Ok((Kind::Predicate, query_obj(q, misc)))
    })
}

/// ID3D11Device::CreateCounter: not implemented (E_NOTIMPL, the out pointer untouched), as
/// com.rs answers.
pub fn create_counter() -> u32 {
    hr::E_NOTIMPL
}

/// ID3D11Device::CheckCounterInfo: com.rs writes nothing.
pub fn check_counter_info() {}

/// ID3D11Device::CheckCounter: E_NOTIMPL, as com.rs answers.
pub fn check_counter() -> u32 {
    hr::E_NOTIMPL
}

/// The (D3D11_QUERY, MiscFlags) of query or predicate h; None for anything else.
fn query_of(t: &Table, h: Handle) -> Res<Option<(u32, u32)>> {
    let Some(mut guard) = lock_of(t, h)? else {
        return Ok(None);
    };
    let objs = guard.objs();
    Ok(match objs.body(h) {
        Some((Kind::Query | Kind::Predicate, b)) => match &b.obj {
            Obj::Query(q) => Some((q.query, q.misc)),
            _ => None,
        },
        _ => None,
    })
}

fn write_words(g: &impl Guest, out: u32, w: &[u32]) -> Result<(), Stop> {
    let bytes: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    g.write(out, &bytes)?;
    Ok(())
}

/// ID3D11Query::GetDesc (queries and predicates) into the guest's D3D11_QUERY_DESC.
pub fn get_desc(t: &Table, g: &impl Guest, h: Handle, out: u32) -> Result<(), Stop> {
    if out == 0 {
        return Ok(());
    }
    match query_of(t, h)? {
        Some((q, misc)) => write_words(g, out, &[q, misc]),
        None => Ok(()),
    }
}

/// ID3D11Query1::GetDesc1: ContextType is D3D11_CONTEXT_TYPE_ALL (one queue does all).
pub fn get_desc1(t: &Table, g: &impl Guest, h: Handle, out: u32) -> Result<(), Stop> {
    if out == 0 {
        return Ok(());
    }
    match query_of(t, h)? {
        Some((q, misc)) => write_words(g, out, &[q, misc, 0]),
        None => Ok(()),
    }
}

/// ID3D11Asynchronous::GetDataSize (0 for anything that is no query).
pub fn get_data_size(t: &Table, h: Handle) -> Res<u32> {
    Ok(query_of(t, h)?.map_or(0, |(q, _)| data_size(q)))
}

/// ID3D11Device::CreateDeferredContext(flags, out) and CreateDeferredContext1/2/3 (the deferred
/// context answers every context interface). Flags must be 0. A null out is E_POINTER, as
/// com.rs's out.write answers after it made the context (here nothing is made).
pub fn create_deferred_context(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    flags: u32,
    out: u32,
) -> Res {
    probe_out(g, out)?;
    if flags != 0 {
        return Ok(hr::E_INVALIDARG);
    }
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    new_child(t, g, dev, out, |_| {
        Ok((
            Kind::Deferred,
            Obj::Context(Box::new(ctx::Context::deferred())),
        ))
    })
}

/// ID3D11Device1::CreateDeviceContextState(flags, levels, n, sdk, iid, chosen, out). The first
/// requested level in [9_1, the device's level] is chosen (into chosen, also when out is null);
/// none: E_INVALIDARG with chosen 0. The emulated interface is kept, not enforced.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors ID3D11Device1::CreateDeviceContextState's parameter list"
)]
pub fn create_device_context_state(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    _flags: u32,
    levels: u32,
    n: u32,
    _sdk: u32,
    iid: u32,
    chosen: u32,
    out: u32,
) -> Res {
    if levels == 0 || n == 0 {
        probe_out(g, chosen)?;
        probe_out(g, out)?;
        return Ok(hr::E_INVALIDARG);
    }
    if u64::from(levels) + 4 * u64::from(n) > 1 << 32 {
        return Ok(hr::E_INVALIDARG);
    }
    let mut raw = Vec::new();
    if raw.try_reserve_exact(4 * n as usize).is_err() {
        return Ok(hr::E_OUTOFMEMORY);
    }
    raw.resize(4 * n as usize, 0);
    g.read(levels, &mut raw)?;
    let list: Vec<u32> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    let mut guid = [0u8; 16];
    if iid != 0 {
        g.read(iid, &mut guid)?;
    }
    probe_out(g, chosen)?;
    probe_out(g, out)?;
    new_child(t, g, dev, out, |st| {
        let Some(&level) = list.iter().find(|&&l| l <= st.level && l >= LEVEL_9_1) else {
            return Err(hr::E_INVALIDARG);
        };
        put_out(g, chosen, level);
        if out == 0 {
            return Err(hr::S_FALSE);
        }
        Ok((
            Kind::ContextState,
            Obj::ContextState(ContextState {
                level,
                iid: guid,
                parked: None,
            }),
        ))
    })
}

#[cfg(test)]
#[path = "queries_tests.rs"]
mod tests;
