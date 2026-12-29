// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - include/wine/svcctl.idl
//   Copyright 2007 Google (Mikolaj Zalewski)
// - programs/services/rpc.c
//   Copyright 2007 Google (Mikolaj Zalewski)
// - programs/services/utils.c
//   Copyright 2007 Google (Mikolaj Zalewski)
//! svcctl (`367abb81-9844-35f1-ad32-98f038001003` v2.0 on `\pipe\svcctl`): the wire side of
//! the service control manager, opnum by opnum as Wine's `include/wine/svcctl.idl` defines
//! them (the LGPL interface definition; sechost is the client). Only the W entry points
//! exist on the wire (sechost converts A calls). Opnums outside the pinned subset
//! (docs/designs/rust-services.md, "Phase 1 result") are refused as gaps.

use std::sync::Arc;

use crate::ndr::{Ctx, Reader, Result as NdrResult, Writer};
use crate::pdu::{IfaceId, NCA_S_OP_RNG_ERROR, Reply, uuid};
use crate::scm::{Config2, ConfigChange, Host, Scm, Status, W};

pub const IFACE: IfaceId = IfaceId {
    uuid: uuid("367abb81-9844-35f1-ad32-98f038001003"),
    major: 2,
    minor: 0,
};

/// Opnum names, for logs and gap reports.
pub fn name(op: u16) -> &'static str {
    const N: &[&str] = &[
        "CloseServiceHandle",
        "ControlService",
        "DeleteService",
        "LockServiceDatabase",
        "QueryServiceObjectSecurity",
        "SetServiceObjectSecurity",
        "QueryServiceStatus",
        "SetServiceStatus",
        "UnlockServiceDatabase",
        "NotifyBootConfigStatus",
        "SCSetServiceBitsW",
        "ChangeServiceConfigW",
        "CreateServiceW",
        "EnumDependentServicesW",
        "EnumServicesStatusW",
        "OpenSCManagerW",
        "OpenServiceW",
        "QueryServiceConfigW",
        "QueryServiceLockStatusW",
        "StartServiceW",
        "GetServiceDisplayNameW",
        "GetServiceKeyNameW",
        "SCSetServiceBitsA",
        "ChangeServiceConfigA",
        "CreateServiceA",
        "EnumDependentServicesA",
        "EnumServicesStatusA",
        "OpenSCManagerA",
        "OpenServiceA",
        "QueryServiceConfigA",
        "QueryServiceLockStatusA",
        "StartServiceA",
        "GetServiceDisplayNameA",
        "GetServiceKeyNameA",
        "GetCurrentGroupStateW",
        "EnumServiceGroupW",
        "ChangeServiceConfig2A",
        "ChangeServiceConfig2W",
        "QueryServiceConfig2A",
        "QueryServiceConfig2W",
        "QueryServiceStatusEx",
        "EnumServicesStatusExA",
        "EnumServicesStatusExW",
        "unknown43",
        "CreateServiceWOW64A",
        "CreateServiceWOW64W",
        "unknown46",
        "NotifyServiceStatusChange",
        "GetNotifyResults",
        "CloseNotifyHandle",
        "ControlServiceExA",
        "ControlServiceExW",
    ];
    N.get(op as usize).copied().unwrap_or("?")
}

/// Largest out buffer a client may ask for (a bigger size is a bad request, not an
/// allocation).
const MAX_OUT: u32 = 1 << 20;

fn status(wr: &mut Writer, s: &Status) {
    for v in s.words() {
        wr.u32(v);
    }
}

fn opt_wstr(r: &mut Reader) -> NdrResult<Option<W>> {
    r.unique_wstr()
}

/// `[in, unique, size_is(n)] const BYTE *` followed by its `[in] DWORD n`.
fn opt_bytes(r: &mut Reader) -> NdrResult<(Option<Vec<u8>>, u32)> {
    let present = r.ptr()?;
    let data = if present {
        Some(r.conformant_bytes()?.to_vec())
    } else {
        None
    };
    let n = r.u32()?;
    if data.as_ref().is_some_and(|d| d.len() != n as usize) {
        return Err(crate::ndr::BadStub);
    }
    Ok((data, n))
}

/// A REG_MULTI_SZ byte buffer as strings; None if malformed (Wine's check_multisz).
fn multisz(b: &[u8]) -> Option<Vec<W>> {
    if b.is_empty() {
        return Some(vec![]);
    }
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let u: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    if u.len() < 2 || u[u.len() - 1] != 0 || u[u.len() - 2] != 0 {
        // A single empty string ("\0") is also a valid empty list.
        return (u == [0]).then(Vec::new);
    }
    Some(
        u[..u.len() - 1]
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_vec())
            .collect(),
    )
}

/// Run one svcctl call; `alive` tells whether the caller is still connected (checked by
/// GetNotifyResults, which blocks until a service changes state).
pub fn call<H: Host>(
    scm: &Arc<Scm<H>>,
    assoc: u32,
    op: u16,
    stub: &[u8],
    alive: &dyn Fn() -> bool,
) -> Reply {
    match dispatch(scm, assoc, op, stub, alive) {
        Ok(Some(out)) => Reply::Ok(out),
        Ok(None) => {
            crate::log::gap("svcctl", name(op));
            Reply::Fault(NCA_S_OP_RNG_ERROR)
        }
        Err(e) => {
            crate::err!("svcctl", "{}: malformed request", name(op));
            e.into()
        }
    }
}

fn dispatch<H: Host>(
    scm: &Arc<Scm<H>>,
    assoc: u32,
    op: u16,
    stub: &[u8],
    alive: &dyn Fn() -> bool,
) -> NdrResult<Option<Vec<u8>>> {
    let mut r = Reader::new(stub);
    let mut wr = Writer::new();
    crate::trace!("svcctl", "{} ({} bytes)", name(op), stub.len());
    match op {
        // CloseServiceHandle([in,out] SC_RPC_HANDLE *)
        0 => {
            let h = r.ctx()?;
            let err = scm.close(assoc, &h);
            wr.ctx(&if err == 0 { Ctx::NULL } else { h });
            wr.u32(err);
        }
        // ControlService(handle, control, [out] SERVICE_STATUS *)
        1 => {
            let h = r.ctx()?;
            let control = r.u32()?;
            let (err, st) = scm.control(assoc, &h, control);
            status(&mut wr, &st.unwrap_or_default());
            wr.u32(err);
        }
        // LockServiceDatabase(mgr, [out] SC_RPC_LOCK *)
        3 => {
            let mgr = r.ctx()?;
            match scm.lock_database(assoc, &mgr) {
                Ok(l) => {
                    wr.ctx(&l);
                    wr.u32(0);
                }
                Err(e) => {
                    wr.ctx(&Ctx::NULL);
                    wr.u32(e);
                }
            }
        }
        // QueryServiceObjectSecurity(handle, info, [out,size_is(size)] descriptor, size,
        //   [out] needed) / SetServiceObjectSecurity(handle, info, [in,size_is(size)]
        //   descriptor, size): not implemented, as in Wine's server (sechost answers both
        //   itself and never calls them).
        4 => {
            let _h = r.ctx()?;
            let _info = r.u32()?;
            let size = r.u32()?;
            if size > MAX_OUT {
                return Err(crate::ndr::BadStub);
            }
            wr.conformant_bytes(&vec![0; size as usize]);
            wr.u32(0);
            wr.u32(crate::scm::ERROR_CALL_NOT_IMPLEMENTED);
        }
        5 => {
            let _h = r.ctx()?;
            let _info = r.u32()?;
            let _sd = r.conformant_bytes()?;
            let _size = r.u32()?;
            wr.u32(crate::scm::ERROR_CALL_NOT_IMPLEMENTED);
        }
        // UnlockServiceDatabase([in,out] SC_RPC_LOCK *)
        8 => {
            let lock = r.ctx()?;
            if scm.is_lock(&lock) {
                wr.ctx(&Ctx::NULL);
                wr.u32(0);
            } else {
                wr.ctx(&lock);
                wr.u32(crate::scm::ERROR_INVALID_SERVICE_LOCK);
            }
        }
        // EnumDependentServicesW(handle, state, [out,size_is(size)] buffer, size,
        //   [out] needed, [out] returned)
        13 => {
            let h = r.ctx()?;
            let state = r.u32()?;
            let size = r.u32()?;
            if size > MAX_OUT {
                return Err(crate::ndr::BadStub);
            }
            let (buf, needed, count, err) =
                entries_buffer(scm.dependents(assoc, &h, state), size, false);
            wr.conformant_bytes(&buf);
            wr.u32(needed);
            wr.u32(count);
            wr.u32(err);
        }
        // QueryServiceLockStatusW(mgr, [out] QUERY_SERVICE_LOCK_STATUSW *, size, [out] needed):
        // never locked, no owner, duration 0.
        18 => {
            let mgr = r.ctx()?;
            let size = r.u32()?;
            // Windows' size: the 64-bit structure and an empty owner string
            const NEEDED: u32 = 24 + 2;
            let err = match scm.lock_status(assoc, &mgr) {
                Err(e) => e,
                Ok(()) if size < NEEDED => crate::scm::ERROR_INSUFFICIENT_BUFFER,
                Ok(()) => 0,
            };
            wr.u32(0); // fIsLocked
            wr.ptr(err == 0); // lpLockOwner
            wr.u32(0); // dwLockDuration
            if err == 0 {
                wr.wstr(&[]);
            }
            wr.u32(NEEDED);
            wr.u32(err);
        }
        // DeleteService(handle)
        2 => {
            let h = r.ctx()?;
            wr.u32(scm.delete(assoc, &h));
        }
        // QueryServiceStatus(handle, [out] SERVICE_STATUS *)
        6 => {
            let h = r.ctx()?;
            let (st, err) = match scm.query_status(assoc, &h) {
                Ok(s) => (s, 0),
                Err(e) => (Status::default(), e),
            };
            status(&mut wr, &st);
            wr.u32(err);
        }
        // SetServiceStatus(handle, [in] SERVICE_STATUS *)
        7 => {
            let h = r.ctx()?;
            let mut v = [0u32; 7];
            for x in &mut v {
                *x = r.u32()?;
            }
            let st = Status {
                service_type: v[0],
                current_state: v[1],
                controls_accepted: v[2],
                win32_exit_code: v[3],
                specific_exit_code: v[4],
                checkpoint: v[5],
                wait_hint: v[6],
            };
            wr.u32(scm.set_status(assoc, &h, &st));
        }
        // ChangeServiceConfigW
        11 => {
            let h = r.ctx()?;
            let service_type = r.u32()?;
            let start_type = r.u32()?;
            let error_control = r.u32()?;
            let binary_path = opt_wstr(&mut r)?;
            let group = opt_wstr(&mut r)?;
            let tag_in = if r.ptr()? { Some(r.u32()?) } else { None };
            let (deps, _) = opt_bytes(&mut r)?;
            let start_name = opt_wstr(&mut r)?;
            let (_password, _) = opt_bytes(&mut r)?;
            let display_name = opt_wstr(&mut r)?;
            let err = match deps.as_deref().map(multisz) {
                Some(None) => crate::scm::ERROR_INVALID_PARAMETER,
                d => scm.change_config(
                    assoc,
                    &h,
                    ConfigChange {
                        service_type,
                        start_type,
                        error_control,
                        binary_path,
                        group,
                        dependencies: d.flatten(),
                        start_name,
                        display_name,
                        tag: None,
                    },
                ),
            };
            wr.ptr(tag_in.is_some());
            if let Some(t) = tag_in {
                wr.u32(t);
            }
            wr.u32(err);
        }
        // CreateServiceW / CreateServiceWOW64W (same wire shape)
        12 | 45 => {
            let mgr = r.ctx()?;
            let name = r.wstr()?;
            let display_name = opt_wstr(&mut r)?;
            let access = r.u32()?;
            let service_type = r.u32()?;
            let start_type = r.u32()?;
            let error_control = r.u32()?;
            let binary_path = r.wstr()?;
            let group = opt_wstr(&mut r)?;
            let tag_in = if r.ptr()? { Some(r.u32()?) } else { None };
            let (deps, _) = opt_bytes(&mut r)?;
            let start_name = opt_wstr(&mut r)?;
            let (password, _) = opt_bytes(&mut r)?;
            if password.is_some() {
                crate::trace!(
                    "svcctl",
                    "CreateServiceW: password ignored (services run as the environment's user)"
                );
            }
            let res = match deps.as_deref().map(multisz) {
                Some(None) => Err(crate::scm::ERROR_INVALID_PARAMETER),
                d => scm.create(
                    assoc,
                    &mgr,
                    &name,
                    access,
                    ConfigChange {
                        service_type,
                        start_type,
                        error_control,
                        binary_path: Some(binary_path),
                        group,
                        dependencies: d.flatten(),
                        start_name,
                        display_name,
                        tag: tag_in,
                    },
                    op == 45,
                ),
            };
            wr.ptr(tag_in.is_some());
            if let Some(t) = tag_in {
                wr.u32(t);
            }
            match res {
                Ok(h) => {
                    wr.ctx(&h);
                    wr.u32(0);
                }
                Err(e) => {
                    wr.ctx(&Ctx::NULL);
                    wr.u32(e);
                }
            }
        }
        // EnumServicesStatusW(mgr, type, state, [out,size_is(size)] buffer, size,
        //   [out] needed, [out] returned, [in,out,unique] resume)
        14 => {
            let mgr = r.ctx()?;
            let ty = r.u32()?;
            let state = r.u32()?;
            let size = r.u32()?;
            let resume = if r.ptr()? { Some(r.u32()?) } else { None };
            if size > MAX_OUT {
                return Err(crate::ndr::BadStub);
            }
            let (buf, needed, count, err) =
                enum_buffer(scm, assoc, &mgr, ty, state, size, None, false);
            wr.conformant_bytes(&buf);
            wr.u32(needed);
            wr.u32(count);
            wr.ptr(resume.is_some());
            if resume.is_some() {
                wr.u32(0);
            }
            wr.u32(err);
        }
        // OpenSCManagerW([in,unique] machine, [in,unique] database, access, [out] handle)
        15 => {
            let _machine = opt_wstr(&mut r)?;
            let database = opt_wstr(&mut r)?;
            let access = r.u32()?;
            match scm.open_manager(assoc, database.as_deref(), access) {
                Ok(h) => {
                    wr.ctx(&h);
                    wr.u32(0);
                }
                Err(e) => {
                    wr.ctx(&Ctx::NULL);
                    wr.u32(e);
                }
            }
        }
        // OpenServiceW(mgr, [in] name, access, [out] handle)
        16 => {
            let mgr = r.ctx()?;
            let name = r.wstr()?;
            let access = r.u32()?;
            crate::trace!(
                "svcctl",
                "OpenServiceW {} {access:#x}",
                crate::ndr::s(&name)
            );
            match scm.open_service(assoc, &mgr, &name, access) {
                Ok(h) => {
                    wr.ctx(&h);
                    wr.u32(0);
                }
                Err(e) => {
                    wr.ctx(&Ctx::NULL);
                    wr.u32(e);
                }
            }
        }
        // QueryServiceConfigW(handle, [out] QUERY_SERVICE_CONFIGW *, buf_size, [out] needed)
        17 => {
            let h = r.ctx()?;
            let _buf_size = r.u32()?;
            let (c, err) = match scm.query_config(assoc, &h) {
                Ok(c) => (Some(c), 0),
                Err(e) => (None, e),
            };
            let strs: [Option<&W>; 5] = match &c {
                Some(c) => [
                    c.binary_path.as_ref(),
                    c.group.as_ref(),
                    None, // dependencies: not reported (as Wine)
                    c.start_name.as_ref(),
                    c.display_name.as_ref(),
                ],
                None => [None; 5],
            };
            let c0 = c.as_ref();
            wr.u32(c0.map_or(0, |c| c.service_type));
            wr.u32(c0.map_or(0, |c| c.start_type));
            wr.u32(c0.map_or(0, |c| c.error_control));
            wr.ptr(strs[0].is_some());
            wr.ptr(strs[1].is_some());
            wr.u32(c0.map_or(0, |c| c.tag));
            wr.ptr(strs[2].is_some());
            wr.ptr(strs[3].is_some());
            wr.ptr(strs[4].is_some());
            for s in strs.into_iter().flatten() {
                wr.wstr(s);
            }
            wr.u32(0); // needed_size: the client computes it
            wr.u32(err);
        }
        // StartServiceW(handle, argc, [in,unique,size_is(argc)] LPCWSTR *argv)
        19 => {
            let h = r.ctx()?;
            let argc = r.u32()?;
            let mut args = Vec::new();
            if r.ptr()? {
                let n = r.u32()?;
                if n != argc || n as usize > r.remaining() / 4 {
                    return Err(crate::ndr::BadStub);
                }
                let mut present = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    present.push(r.ptr()?);
                }
                for p in present {
                    if p {
                        args.push(r.wstr()?);
                    } else {
                        args.push(vec![]);
                    }
                }
            }
            wr.u32(scm.rpc_start(assoc, &h, &args));
        }
        // GetServiceDisplayNameW / GetServiceKeyNameW(mgr, name, [out,string,size_is(*cch+1)]
        //   buffer, [in,out] cch)
        20 | 21 => {
            let mgr = r.ctx()?;
            let name = r.wstr()?;
            let cch = r.u32()?;
            let res = if op == 20 {
                scm.display_name(assoc, &mgr, &name)
            } else {
                scm.key_name(assoc, &mgr, &name)
            };
            let (text, cch_out, err) = match res {
                Ok(t) if t.len() as u32 <= cch => {
                    let n = t.len() as u32;
                    (t, n, 0)
                }
                Ok(t) => (
                    vec![],
                    t.len() as u32,
                    crate::scm::ERROR_INSUFFICIENT_BUFFER,
                ),
                Err(e) => (vec![], cch, e),
            };
            wr.wstr_max(&text, cch_out.saturating_add(1));
            wr.u32(cch_out);
            wr.u32(err);
        }
        // ChangeServiceConfig2W(handle, [in] SC_RPC_CONFIG_INFOW)
        37 => {
            let h = r.ctx()?;
            let level = r.u32()?;
            let arm = r.u32()?; // the union's discriminant, again
            if arm != level {
                return Err(crate::ndr::BadStub);
            }
            let present = r.ptr()?;
            let change = match level {
                1 => {
                    // SERVICE_DESCRIPTIONW { [unique] LPWSTR lpDescription }
                    if present && r.ptr()? {
                        Config2::Description(Some(r.wstr()?))
                    } else {
                        Config2::Description(None)
                    }
                }
                2 => Config2::FailureActions,
                3 => Config2::DelayedAutostart(if present { r.u32()? } else { 0 }),
                5 => Config2::SidInfo,
                7 => Config2::Preshutdown(if present { r.u32()? } else { 0 }),
                l => Config2::Other(l),
            };
            wr.u32(scm.change_config2(assoc, &h, change));
        }
        // QueryServiceConfig2W(handle, level, [out,size_is(size)] buffer, size, [out] needed)
        39 => {
            let h = r.ctx()?;
            let level = r.u32()?;
            let size = r.u32()?;
            if size > MAX_OUT {
                return Err(crate::ndr::BadStub);
            }
            let (buf, needed, err) = scm.query_config2(assoc, &h, level, size);
            wr.conformant_bytes(&buf);
            wr.u32(needed);
            wr.u32(err);
        }
        // QueryServiceStatusEx(handle, [in] SC_STATUS_TYPE (enum16), [out,size_is(size)]
        //   buffer, size, [out] needed)
        40 => {
            let h = r.ctx()?;
            let level = r.u16()?;
            let size = r.u32()?;
            if size > MAX_OUT {
                return Err(crate::ndr::BadStub);
            }
            let mut buf = vec![0u8; size as usize];
            let (needed, err) = if level != 0 {
                (0, crate::scm::ERROR_INVALID_LEVEL)
            } else {
                match scm.query_status_ex(assoc, &h) {
                    Err(e) => (0, e),
                    Ok(_) if size < 36 => (36, crate::scm::ERROR_INSUFFICIENT_BUFFER),
                    Ok((st, pid)) => {
                        for (i, v) in st.words().into_iter().chain([pid, 0]).enumerate() {
                            buf[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
                        }
                        (0, 0)
                    }
                }
            };
            wr.conformant_bytes(&buf);
            wr.u32(needed);
            wr.u32(err);
        }
        // EnumServicesStatusExW(mgr, [in] SC_ENUM_TYPE (enum16), type, state,
        //   [out,size_is(size)] buffer, size, [out] needed, [out] count,
        //   [in,out,unique] resume, [in,string,unique] group)
        42 => {
            let mgr = r.ctx()?;
            let level = r.u16()?;
            let ty = r.u32()?;
            let state = r.u32()?;
            let size = r.u32()?;
            let resume = if r.ptr()? { Some(r.u32()?) } else { None };
            let group = opt_wstr(&mut r)?;
            if size > MAX_OUT {
                return Err(crate::ndr::BadStub);
            }
            let (buf, needed, count, err) = if level != 0 {
                (
                    vec![0; size as usize],
                    0,
                    0,
                    crate::scm::ERROR_INVALID_LEVEL,
                )
            } else {
                enum_buffer(scm, assoc, &mgr, ty, state, size, group.as_deref(), true)
            };
            wr.conformant_bytes(&buf);
            wr.u32(needed);
            wr.u32(count);
            wr.ptr(resume.is_some());
            if resume.is_some() {
                wr.u32(0);
            }
            wr.u32(err);
        }
        // NotifyServiceStatusChange(handle, [in] SC_RPC_NOTIFY_PARAMS, [in] GUID *client,
        //   [out] GUID *scm, [out] BOOL *create_remote_queue, [out] SC_NOTIFY_RPC_HANDLE *)
        47 => {
            let h = r.ctx()?;
            let mask = notify_params_mask(&mut r)?;
            let _client = r.guid()?;
            let (ctx, err) = match mask {
                None => (Ctx::NULL, crate::scm::ERROR_INVALID_PARAMETER),
                Some(mask) => match scm.notify_register(assoc, &h, mask) {
                    Ok(c) => (c, 0),
                    Err(e) => (Ctx::NULL, e),
                },
            };
            wr.guid(&[0; 16]);
            wr.u32(0); // no remote queue: results come back through GetNotifyResults
            wr.ctx(&ctx);
            wr.u32(err);
        }
        // GetNotifyResults(notify, [out] SC_RPC_NOTIFY_PARAMS_LIST **): blocks until the
        // registration has a result.
        48 => {
            let h = r.ctx()?;
            match scm.notify_wait(assoc, &h, alive) {
                Ok(n) => {
                    wr.ptr(true);
                    // SC_RPC_NOTIFY_PARAMS_LIST: conformance, cElements, one
                    // SC_RPC_NOTIFY_PARAMS { level, [switch_is] arm pointer }, then the
                    // SERVICE_NOTIFY_STATUS_CHANGE_PARAMS_2 it points to.
                    wr.u32(1);
                    wr.u32(1);
                    wr.u32(2);
                    wr.u32(2);
                    wr.ptr(true);
                    notify_params2(&mut wr, &n);
                    wr.u32(0);
                }
                Err(e) => {
                    wr.ptr(false);
                    wr.u32(e);
                }
            }
        }
        // CloseNotifyHandle([in,out] notify, [out] BOOL *apc_fired)
        49 => {
            let h = r.ctx()?;
            let err = scm.notify_close(assoc, &h);
            wr.ctx(&if err == 0 { Ctx::NULL } else { h });
            wr.u32(0);
            wr.u32(err);
        }
        _ => return Ok(None),
    }
    Ok(Some(wr.buf))
}

/// SC_RPC_NOTIFY_PARAMS (by value): the info level, the union's discriminant again, its arm
/// pointer and the SERVICE_NOTIFY_STATUS_CHANGE_PARAMS_1/2 behind it. Returns the notify mask
/// (None: no parameters or an unknown level).
fn notify_params_mask(r: &mut Reader) -> NdrResult<Option<u32>> {
    let level = r.u32()?;
    if r.u32()? != level {
        return Err(crate::ndr::BadStub);
    }
    if !(1..=2).contains(&level) {
        return Err(crate::ndr::BadStub);
    }
    if !r.ptr()? {
        return Ok(None);
    }
    let _thread_id = r.u64()?;
    let mask = r.u32()?;
    r.bytes(32)?; // callback and parameter addresses
    for _ in 0..9 + 2 {
        r.u32()?; // SERVICE_STATUS_PROCESS, dwNotificationStatus, dwSequence
    }
    if level == 2 {
        let _triggered = r.u32()?;
        let _names = r.unique_wstr()?;
    }
    Ok(Some(mask))
}

/// SERVICE_NOTIFY_STATUS_CHANGE_PARAMS_2 as GetNotifyResults returns it (Wine's fill_notify).
fn notify_params2(wr: &mut Writer, n: &crate::scm::NotifyResult) {
    wr.u64(0); // ullThreadId
    wr.u32(n.mask);
    wr.bytes(&[0; 32]); // callback and parameter addresses: the client keeps its own
    status(wr, &n.status);
    wr.u32(n.pid);
    wr.u32(0); // dwServiceFlags
    wr.u32(0); // dwNotificationStatus: ERROR_SUCCESS
    wr.u32(0); // dwSequence
    wr.u32(n.triggered);
    wr.ptr(false); // pszServiceNames
}

/// The ENUM_SERVICE_STATUS(_PROCESS) buffer Wine's server builds: fixed entries with
/// string offsets relative to the buffer, then the strings.
#[allow(
    clippy::too_many_arguments,
    reason = "the EnumServicesStatus(Ex) request fields passed through as they are"
)]
fn enum_buffer<H: Host>(
    scm: &Arc<Scm<H>>,
    assoc: u32,
    mgr: &Ctx,
    ty: u32,
    state: u32,
    size: u32,
    group: Option<&[u16]>,
    ex: bool,
) -> (Vec<u8>, u32, u32, u32) {
    entries_buffer(scm.enumerate(assoc, mgr, ty, state, group), size, ex)
}

/// Entries as an ENUM_SERVICE_STATUS(_PROCESS)W buffer of `size` bytes: (buffer, needed,
/// count, error).
fn entries_buffer(
    entries: Result<Vec<crate::scm::EnumEntry>, u32>,
    size: u32,
    ex: bool,
) -> (Vec<u8>, u32, u32, u32) {
    let mut buf = vec![0u8; size as usize];
    let entries = match entries {
        Ok(e) => e,
        Err(e) => return (buf, 0, 0, e),
    };
    let fixed = if ex { 8 + 36 } else { 8 + 28 };
    let total: usize = entries
        .iter()
        .map(|e| {
            fixed + 2 * (e.name.len() + 1) + e.display.as_ref().map_or(0, |d| 2 * (d.len() + 1))
        })
        .sum();
    if total > size as usize {
        return (buf, total as u32, 0, crate::scm::ERROR_MORE_DATA);
    }
    let mut off = entries.len() * fixed;
    let put_str = |buf: &mut Vec<u8>, off: &mut usize, s: &[u16]| -> u32 {
        let at = *off;
        for (i, c) in s.iter().enumerate() {
            buf[at + 2 * i..at + 2 * i + 2].copy_from_slice(&c.to_le_bytes());
        }
        *off += 2 * (s.len() + 1);
        at as u32
    };
    for (i, e) in entries.iter().enumerate() {
        let name_off = put_str(&mut buf, &mut off, &e.name);
        let disp_off = e
            .display
            .as_ref()
            .map_or(0, |d| put_str(&mut buf, &mut off, d));
        let mut words = vec![name_off, disp_off];
        words.extend(e.status.words());
        if ex {
            words.extend([e.pid, 0]);
        }
        for (j, v) in words.iter().enumerate() {
            let at = i * fixed + 4 * j;
            buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
    (buf, 0, entries.len() as u32, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ndr::w;
    use crate::scm::tests::{prefix, scm_with};

    fn ok(r: Reply) -> Vec<u8> {
        match r {
            Reply::Ok(b) => b,
            Reply::Fault(f) => panic!("fault {f:#x}"),
        }
    }

    /// OpenSCManagerW + OpenServiceW as sechost marshals them.
    fn open(scm: &Arc<Scm<crate::scm::tests::Fake>>, svc: &str, access: u32) -> (Ctx, Ctx, u32) {
        let mut wr = Writer::new();
        wr.ptr(false); // machine
        wr.ptr(false); // database
        wr.u32(0xf003f);
        let out = ok(call(scm, 9, 15, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        let mgr = r.ctx().unwrap();
        assert_eq!(r.u32(), Ok(0));
        assert_eq!(r.remaining(), 0);
        let mut wr = Writer::new();
        wr.ctx(&mgr);
        wr.wstr(&w(svc));
        wr.u32(access);
        let out = ok(call(scm, 9, 16, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        let h = r.ctx().unwrap();
        (mgr, h, r.u32().unwrap())
    }

    #[test]
    fn open_query_config_and_close() {
        let scm = scm_with(prefix(), 1000);
        let (mgr, h, err) = open(&scm, "MountMgr", 0x8001);
        assert_eq!(err, 0);
        assert!(!h.is_null());
        // QueryServiceConfigW: struct with deferred strings, then needed, then result.
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(0);
        let out = ok(call(&scm, 9, 17, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert_eq!(r.u32(), Ok(1)); // kernel driver
        assert_eq!(r.u32(), Ok(0)); // boot start
        assert_eq!(r.u32(), Ok(0));
        assert_eq!(r.ptr(), Ok(true)); // binary path
        assert_eq!(r.ptr(), Ok(true)); // group
        assert_eq!(r.u32(), Ok(0)); // tag
        assert_eq!(r.ptr(), Ok(false)); // dependencies
        assert_eq!(r.ptr(), Ok(true)); // start name
        assert_eq!(r.ptr(), Ok(false)); // display name (none in this prefix)
        assert_eq!(
            r.wstr(),
            Ok(w("C:\\windows\\system32\\drivers\\MountMgr.sys"))
        );
        assert_eq!(r.wstr(), Ok(w("System Bus Extender")));
        assert_eq!(r.wstr(), Ok(w("LocalSystem")));
        assert_eq!(r.u32(), Ok(0));
        assert_eq!(r.u32(), Ok(0));
        assert_eq!(r.remaining(), 0);
        // A missing service: NULL handle and the error.
        let (_, h2, err) = open(&scm, "FBNetFilter", 1);
        assert!(h2.is_null());
        assert_eq!(err, crate::scm::ERROR_SERVICE_DOES_NOT_EXIST);
        // CloseServiceHandle returns a NULL context.
        let mut wr = Writer::new();
        wr.ctx(&mgr);
        let out = ok(call(&scm, 9, 0, &wr.buf, &|| true));
        assert_eq!(out, [0u8; 24]);
        let out = ok(call(&scm, 9, 0, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert_eq!(r.ctx().unwrap(), mgr);
        assert_eq!(r.u32(), Ok(crate::scm::ERROR_INVALID_HANDLE));
    }

    #[test]
    fn status_ex_start_and_set_status() {
        let scm = scm_with(prefix(), 1000);
        let (_, h, _) = open(&scm, "RpcSs", 0x14);
        // StartServiceW(argc 0, NULL argv) on a hosted service.
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(0);
        wr.ptr(false);
        assert_eq!(
            ok(call(&scm, 9, 19, &wr.buf, &|| true)),
            crate::scm::ERROR_SERVICE_ALREADY_RUNNING.to_le_bytes()
        );
        // QueryServiceStatusEx: enum16 level, buffer size 36.
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u16(0);
        wr.u32(36);
        let out = ok(call(&scm, 9, 40, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        let buf = r.conformant_bytes().unwrap().to_vec();
        assert_eq!(buf.len(), 36);
        assert_eq!(u32::from_le_bytes(buf[4..8].try_into().unwrap()), 4); // RUNNING
        assert_eq!(u32::from_le_bytes(buf[28..32].try_into().unwrap()), 42); // our pid
        assert_eq!((r.u32(), r.u32()), (Ok(0), Ok(0)));
        // Too small a buffer.
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u16(0);
        wr.u32(8);
        let out = ok(call(&scm, 9, 40, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert_eq!(r.conformant_bytes().unwrap(), [0u8; 8]);
        assert_eq!(
            (r.u32(), r.u32()),
            (Ok(36), Ok(crate::scm::ERROR_INSUFFICIENT_BUFFER))
        );
        // StartServiceW with arguments on an own-process service.
        let (_, h, _) = open(&scm, "Schedule", 0xf01ff);
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(2);
        wr.ptr(true);
        wr.u32(2);
        wr.ptr(true);
        wr.ptr(true);
        wr.wstr(&w("-a"));
        wr.wstr(&w("b"));
        assert_eq!(ok(call(&scm, 9, 19, &wr.buf, &|| true)), 0u32.to_le_bytes());
        // SetServiceStatus needs SERVICE_SET_STATUS (0x8000).
        let mut wr = Writer::new();
        wr.ctx(&h);
        for v in [0x10, 4, 1, 0, 0, 0, 0] {
            wr.u32(v);
        }
        assert_eq!(
            ok(call(&scm, 9, 7, &wr.buf, &|| true)),
            crate::scm::ERROR_ACCESS_DENIED.to_le_bytes()
        );
        // QueryServiceStatus
        let mut wr = Writer::new();
        wr.ctx(&h);
        let out = ok(call(&scm, 9, 6, &wr.buf, &|| true));
        assert_eq!(out.len(), 32);
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), 4);
    }

    #[test]
    fn create_change2_and_names() {
        let scm = scm_with(prefix(), 1000);
        let (mgr, _, _) = open(&scm, "RpcSs", 1);
        let mut wr = Writer::new();
        wr.ctx(&mgr);
        wr.wstr(&w("MozillaMaintenance"));
        wr.ptr(true);
        wr.wstr(&w("Mozilla Maintenance Service"));
        wr.u32(0xf01ff);
        wr.u32(0x10);
        wr.u32(3);
        wr.u32(1);
        wr.wstr(&w("\"C:\\Program Files\\Mozilla\\maintenanceservice.exe\""));
        wr.ptr(false); // group
        wr.ptr(false); // tag
        wr.ptr(true); // dependencies: "\0\0"
        wr.conformant_bytes(&[0, 0, 0, 0]);
        wr.u32(4);
        wr.ptr(false); // start name
        wr.ptr(false); // password
        wr.u32(0);
        let out = ok(call(&scm, 9, 12, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert_eq!(r.ptr(), Ok(false));
        let h = r.ctx().unwrap();
        assert!(!h.is_null());
        assert_eq!(r.u32(), Ok(0));
        // ChangeServiceConfig2W(SERVICE_CONFIG_DESCRIPTION)
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(1);
        wr.u32(1);
        wr.ptr(true);
        wr.ptr(true);
        wr.wstr(&w("The Mozilla Maintenance Service"));
        assert_eq!(ok(call(&scm, 9, 37, &wr.buf, &|| true)), 0u32.to_le_bytes());
        // ... and back through QueryServiceConfig2W
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(1);
        wr.u32(128);
        let out = ok(call(&scm, 9, 39, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        let buf = r.conformant_bytes().unwrap();
        assert_eq!(u16::from_le_bytes([buf[0], buf[1]]) as usize, 2 * 31 + 2);
        // GetServiceDisplayNameW with a big enough and a too small buffer.
        for (cch, expect_err, expect_text) in
            [(64u32, 0u32, "Mozilla Maintenance Service"), (3, 122, "")]
        {
            let mut wr = Writer::new();
            wr.ctx(&mgr);
            wr.wstr(&w("MozillaMaintenance"));
            wr.u32(cch);
            let out = ok(call(&scm, 9, 20, &wr.buf, &|| true));
            let mut r = Reader::new(&out);
            let max = r.u32().unwrap();
            let _ = r.u32();
            let actual = r.u32().unwrap();
            assert_eq!((max, actual as usize), (28, expect_text.len() + 1));
            let text: Vec<u16> = r
                .bytes(2 * actual as usize)
                .unwrap()
                .chunks(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            assert_eq!(&text[..text.len() - 1], w(expect_text).as_slice());
            assert_eq!(r.u32(), Ok(27));
            assert_eq!(r.u32(), Ok(expect_err));
        }
    }

    #[test]
    fn enumerate_layout_and_unknown_opnums() {
        let scm = scm_with(prefix(), 1000);
        let (mgr, _, _) = open(&scm, "RpcSs", 1);
        let mut wr = Writer::new();
        wr.ctx(&mgr);
        wr.u16(0);
        wr.u32(0x30);
        wr.u32(1); // active
        wr.u32(0); // size 0: ask for the size
        wr.ptr(false);
        wr.ptr(false);
        let out = ok(call(&scm, 9, 42, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert_eq!(r.conformant_bytes(), Ok(&[][..]));
        let needed = r.u32().unwrap();
        assert_eq!(
            (r.u32(), r.u32(), r.u32()),
            (Ok(0), Ok(0), Ok(crate::scm::ERROR_MORE_DATA))
        );
        // Eventlog, PlugPlay, RpcSs with display names "<name> display".
        let strings: u32 = ["Eventlog", "PlugPlay", "RpcSs"]
            .iter()
            .map(|n| 2 * (n.len() as u32 + 1) + 2 * (n.len() as u32 + 9))
            .sum();
        assert_eq!(needed, 3 * 44 + strings);
        let mut wr = Writer::new();
        wr.ctx(&mgr);
        wr.u16(0);
        wr.u32(0x30);
        wr.u32(1);
        wr.u32(needed);
        wr.ptr(false);
        wr.ptr(false);
        let out = ok(call(&scm, 9, 42, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        let buf = r.conformant_bytes().unwrap().to_vec();
        assert_eq!((r.u32(), r.u32(), r.u32()), (Ok(0), Ok(3), Ok(0)));
        let name_off = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
        assert_eq!(name_off, 3 * 44);
        assert_eq!(&buf[name_off..name_off + 4], &[b'E', 0, b'v', 0]);
        // pid of the first entry (hosted)
        assert_eq!(u32::from_le_bytes(buf[36..40].try_into().unwrap()), 42);
        // Unknown opnum: a gap and RPC_S_PROCNUM_OUT_OF_RANGE; truncated request: bad stub.
        assert_eq!(
            call(&scm, 9, 50, &[], &|| true),
            Reply::Fault(NCA_S_OP_RNG_ERROR)
        );
        assert_eq!(
            call(&scm, 9, 16, &[0; 10], &|| true),
            Reply::Fault(crate::pdu::RPC_X_BAD_STUB_DATA)
        );
    }

    /// NotifyServiceStatusChange, GetNotifyResults and CloseNotifyHandle as sechost's
    /// NotifyServiceStatusChangeW and its notify thread marshal them.
    #[test]
    fn notify_status_change_wire() {
        let scm = scm_with(prefix(), 1000);
        let (_mgr, h, err) = open(&scm, "Schedule", 0xf01ff);
        assert_eq!(err, 0);
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(2); // dwInfoLevel
        wr.u32(2); // the union's discriminant
        wr.ptr(true);
        wr.u64(0); // ullThreadId
        wr.u32(0x1 | 0x8); // SERVICE_NOTIFY_STOPPED | SERVICE_NOTIFY_RUNNING
        wr.bytes(&[0; 32]);
        for _ in 0..12 {
            wr.u32(0);
        }
        wr.ptr(false); // pszServiceNames
        wr.guid(&[0; 16]); // client process guid
        let out = ok(call(&scm, 9, 47, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert_eq!(r.guid(), Ok([0; 16]));
        assert_eq!(r.u32(), Ok(0));
        let n = r.ctx().unwrap();
        assert!(!n.is_null());
        assert_eq!(r.u32(), Ok(0));
        assert_eq!(r.remaining(), 0);
        // the service is stopped: the result is there at once
        let mut wr = Writer::new();
        wr.ctx(&n);
        let out = ok(call(&scm, 9, 48, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert_eq!(r.ptr(), Ok(true));
        assert_eq!((r.u32(), r.u32()), (Ok(1), Ok(1))); // conformance, cElements
        assert_eq!((r.u32(), r.u32(), r.ptr()), (Ok(2), Ok(2), Ok(true)));
        assert_eq!(r.u64(), Ok(0));
        assert_eq!(r.u32(), Ok(0x9));
        r.bytes(32).unwrap();
        assert_eq!((r.u32(), r.u32()), (Ok(0x10), Ok(1))); // own process, stopped
        for _ in 0..9 {
            r.u32().unwrap();
        }
        assert_eq!(r.u32(), Ok(1)); // dwNotificationTriggered: SERVICE_NOTIFY_STOPPED
        assert_eq!(r.ptr(), Ok(false));
        assert_eq!(r.u32(), Ok(0));
        assert_eq!(r.remaining(), 0);
        // CloseNotifyHandle: the handle comes back NULL; twice: invalid
        let mut wr = Writer::new();
        wr.ctx(&n);
        let out = ok(call(&scm, 9, 49, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert!(r.ctx().unwrap().is_null());
        assert_eq!((r.u32(), r.u32()), (Ok(0), Ok(0)));
        let out = ok(call(&scm, 9, 49, &wr.buf, &|| true));
        assert_eq!(&out[out.len() - 4..], &6u32.to_le_bytes());
        // GetNotifyResults on a closed registration: NULL list, ERROR_INVALID_HANDLE
        let out = ok(call(&scm, 9, 48, &wr.buf, &|| true));
        assert_eq!(out, [0, 0, 0, 0, 6, 0, 0, 0]);
        // a level-1 registration on the same (already notified) handle waits
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(1);
        wr.u32(1);
        wr.ptr(true);
        wr.u64(0);
        wr.u32(0x1);
        wr.bytes(&[0; 32]);
        for _ in 0..11 {
            wr.u32(0);
        }
        wr.guid(&[0; 16]);
        let out = ok(call(&scm, 9, 47, &wr.buf, &|| true));
        assert_eq!(&out[out.len() - 4..], &0u32.to_le_bytes());
        // a mismatched discriminant is a bad stub
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(2);
        wr.u32(1);
        assert_eq!(
            call(&scm, 9, 47, &wr.buf, &|| true),
            Reply::Fault(crate::pdu::RPC_X_BAD_STUB_DATA)
        );
    }

    /// Lock/unlock, lock status, dependents and the object-security stubs on the wire.
    #[test]
    fn locks_dependents_and_security_wire() {
        let scm = scm_with(prefix(), 1000);
        let (mgr, h, _) = open(&scm, "RpcSs", 0xf01ff);
        let mut wr = Writer::new();
        wr.ctx(&mgr);
        let out = ok(call(&scm, 9, 3, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        let lock = r.ctx().unwrap();
        assert!(!lock.is_null());
        assert_eq!(r.u32(), Ok(0));
        let mut wr = Writer::new();
        wr.ctx(&lock);
        let out = ok(call(&scm, 9, 8, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert!(r.ctx().unwrap().is_null());
        assert_eq!(r.u32(), Ok(0));
        // a manager handle is not a lock
        let mut wr = Writer::new();
        wr.ctx(&mgr);
        let out = ok(call(&scm, 9, 8, &wr.buf, &|| true));
        assert_eq!(&out[out.len() - 4..], &1071u32.to_le_bytes());
        // lock status: not locked, empty owner, needed 26
        let mut wr = Writer::new();
        wr.ctx(&mgr);
        wr.u32(64);
        let out = ok(call(&scm, 9, 18, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert_eq!((r.u32(), r.ptr(), r.u32()), (Ok(0), Ok(true), Ok(0)));
        assert_eq!(r.wstr(), Ok(vec![]));
        assert_eq!((r.u32(), r.u32()), (Ok(26), Ok(0)));
        assert_eq!(r.remaining(), 0);
        let mut wr = Writer::new();
        wr.ctx(&mgr);
        wr.u32(4);
        let out = ok(call(&scm, 9, 18, &wr.buf, &|| true));
        assert_eq!(&out[out.len() - 8..], &[26, 0, 0, 0, 122, 0, 0, 0]);
        // no dependents in a plain prefix
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(3);
        wr.u32(16);
        let out = ok(call(&scm, 9, 13, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert_eq!(r.conformant_bytes().unwrap().len(), 16);
        assert_eq!((r.u32(), r.u32(), r.u32()), (Ok(0), Ok(0), Ok(0)));
        // object security: not implemented (sechost answers it itself)
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(4);
        wr.u32(8);
        let out = ok(call(&scm, 9, 4, &wr.buf, &|| true));
        let mut r = Reader::new(&out);
        assert_eq!(r.conformant_bytes().unwrap(), &[0; 8]);
        assert_eq!((r.u32(), r.u32()), (Ok(0), Ok(120)));
        let mut wr = Writer::new();
        wr.ctx(&h);
        wr.u32(4);
        wr.conformant_bytes(&[1, 2]);
        wr.u32(2);
        assert_eq!(
            ok(call(&scm, 9, 5, &wr.buf, &|| true)),
            120u32.to_le_bytes()
        );
    }

    #[test]
    fn multisz_rules() {
        assert_eq!(multisz(&[]), Some(vec![]));
        assert_eq!(multisz(&[0, 0]), Some(vec![]));
        assert_eq!(multisz(&[b'a', 0, 0, 0, 0, 0]), Some(vec![w("a")]));
        assert_eq!(
            multisz(&[b'a', 0, 0, 0, b'b', 0, 0, 0, 0, 0]),
            Some(vec![w("a"), w("b")])
        );
        assert_eq!(multisz(&[b'a', 0]), None);
        assert_eq!(multisz(b"a"), None);
    }
}
