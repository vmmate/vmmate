//! D3D11On12, step A (`VMMATE_D3D11ON12=1`): Unity 2021 creates an 11on12 device right
//! after its D3D12 device and drops to D3D11 when that fails, with E_NOTIMPL and with
//! DXGI_ERROR_UNSUPPORTED alike (Spaceship `-force-d3d12`, probe 1794305696230). Every D3D12
//! device here already executes on a D3D11 device of its own (`Core::d11`), so
//! D3D11On12CreateDevice hands out that device and its immediate context:
//!
//! - CreateWrappedResource returns the D3D11 resource a D3D12 texture or default-heap buffer
//!   already has (`ResInner::d11`). Upload and readback buffers have none until their first
//!   GPU use: refused (E_INVALIDARG), logged.
//! - Acquire/ReleaseWrappedResources order nothing: both APIs feed one stream already. Counted.
//! - GetD3D12Device: E_NOINTERFACE (the D3D11 device holding its D3D12 device would be a
//!   reference cycle); UnwrapUnderlyingResource / ReturnUnderlyingResource: E_NOTIMPL. Logged.
//!
//! The limit of step A: an app drawing through the 11on12 context shares the immediate context
//! the D3D12 replay uses (the queue thread's), so its state could interleave with a replay. The
//! first Flush the app makes on that context is logged ("the app draws through the 11on12
//! context"): that line is what decides step B, a context of its own that records and runs at
//! Flush as a queue-thread job.

use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D11on12::{
    D3D11_RESOURCE_FLAGS, ID3D11On12Device_Impl, ID3D11On12Device1_Impl, ID3D11On12Device2_Impl,
};

use super::*;
use crate::com::{Device, Device_Impl};

/// `VMMATE_D3D11ON12=1`: D3D11On12CreateDevice succeeds (step A); else E_NOTIMPL as before.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D11ON12"))
}

static WRAPPED: AtomicU64 = AtomicU64::new(0);
static ACQUIRED: AtomicU64 = AtomicU64::new(0);
static RELEASED: AtomicU64 = AtomicU64::new(0);
static FLUSHES: AtomicU64 = AtomicU64::new(0);

/// Counts `n` uses of `what` and logs the first.
fn note(what: &str, c: &AtomicU64, n: u64) {
    if c.fetch_add(n, Ordering::Relaxed) == 0 {
        crate::com::log_line(&format!("d3d11on12: first {what}"));
    }
}

/// The app flushed the immediate context of an 11on12 device.
pub(crate) fn app_flush() {
    note(
        "Flush of the 11on12 context: the app draws through it (step B: a context of its own)",
        &FLUSHES,
        1,
    );
}

/// D3D11On12CreateDevice for D3D12 device `d3d12`: its own D3D11 device, that device's
/// immediate context and feature level.
pub(crate) fn create(
    d3d12: &IUnknown,
) -> Result<(ID3D11Device, ID3D11DeviceContext, D3D_FEATURE_LEVEL)> {
    let dev: ID3D12Device = d3d12.cast()?;
    let core = dev
        .cast_object_ref::<D12Device>()
        .map_err(|_| Error::from(E_INVALIDARG))?
        .core
        .clone();
    let d11: ID3D11Device = core.d11.cast()?;
    d11.cast_object_ref::<Device>()?
        .on12
        .store(true, Ordering::Relaxed);
    let ctx: ID3D11DeviceContext = core.ctx.cast()?;
    // SAFETY: plain COM call on our own device.
    let level = unsafe { d11.GetFeatureLevel() };
    crate::com::log_line(
        "d3d11on12: device created (step A: the D3D12 device's own D3D11 device and context)",
    );
    Ok((d11, ctx, level))
}

impl ID3D11On12Device_Impl for Device_Impl {
    fn CreateWrappedResource(
        &self,
        presource12: Ref<IUnknown>,
        _pflags11: *const D3D11_RESOURCE_FLAGS,
        _instate: D3D12_RESOURCE_STATES,
        _outstate: D3D12_RESOURCE_STATES,
        riid: *const GUID,
        ppresource11: *mut *mut c_void,
    ) -> Result<()> {
        if riid.is_null() || ppresource11.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: a non-null out pointer (the API's contract: writable).
        unsafe { *ppresource11 = std::ptr::null_mut() };
        if !self.on12.load(Ordering::Relaxed) {
            return Err(E_INVALIDARG.into());
        }
        let r: ID3D12Resource = presource12.ok()?.cast()?;
        let d11 = r
            .cast_object_ref::<D12Resource>()
            .map_err(|_| Error::from(E_INVALIDARG))?
            .inner
            .d11
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| {
                once12("d3d11on12: CreateWrappedResource of a resource without a D3D11 resource (an upload or readback buffer): refused");
                Error::from(E_INVALIDARG)
            })?;
        note("CreateWrappedResource", &WRAPPED, 1);
        // SAFETY: riid and the out pointer checked above.
        unsafe { d11.query(riid, ppresource11).ok() }
    }

    fn ReleaseWrappedResources(&self, _ppresources: *const Option<ID3D11Resource>, n: u32) {
        note("ReleaseWrappedResources", &RELEASED, u64::from(n));
    }

    fn AcquireWrappedResources(&self, _ppresources: *const Option<ID3D11Resource>, n: u32) {
        note("AcquireWrappedResources", &ACQUIRED, u64::from(n));
    }
}

impl ID3D11On12Device1_Impl for Device_Impl {
    fn GetD3D12Device(&self, _riid: *const GUID, ppvdevice: *mut *mut c_void) -> Result<()> {
        if !ppvdevice.is_null() {
            // SAFETY: a writable out pointer (the API's contract).
            unsafe { *ppvdevice = std::ptr::null_mut() };
        }
        once12("d3d11on12: GetD3D12Device: E_NOINTERFACE (step A)");
        Err(E_NOINTERFACE.into())
    }
}

impl ID3D11On12Device2_Impl for Device_Impl {
    fn UnwrapUnderlyingResource(
        &self,
        _presource11: Ref<ID3D11Resource>,
        _pcommandqueue: Ref<ID3D12CommandQueue>,
        _riid: *const GUID,
        ppvresource12: *mut *mut c_void,
    ) -> Result<()> {
        if !ppvresource12.is_null() {
            // SAFETY: a writable out pointer (the API's contract).
            unsafe { *ppvresource12 = std::ptr::null_mut() };
        }
        once12("d3d11on12: UnwrapUnderlyingResource: E_NOTIMPL (step A)");
        Err(E_NOTIMPL.into())
    }

    fn ReturnUnderlyingResource(
        &self,
        _presource11: Ref<ID3D11Resource>,
        _numsync: u32,
        _psignalvalues: *const u64,
        _ppfences: *const Option<ID3D12Fence>,
    ) -> Result<()> {
        once12("d3d11on12: ReturnUnderlyingResource: E_NOTIMPL (step A)");
        Err(E_NOTIMPL.into())
    }
}
