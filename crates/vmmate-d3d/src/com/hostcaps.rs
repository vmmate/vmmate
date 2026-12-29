//! The app side's capability inputs for D3D12 and DXGI (docs/designs/b3-dx12-ue5.md §5): the
//! `VMMATE_D3D12_CAPS` mode, the executor's GPU hello (protocol 1.22) and the host RAM, fed to
//! `vmmate_d3d12::caps`, which computes every answer. This side never touches Metal.
//!
//! The hello is process-wide (one GPU per Mac): the first device whose executor sent one keeps
//! it, and DXGI (which answers before any device exists) reads it from here. A D3D12 device
//! computes its shader answers once, at creation (`Core::caps`). The live words (memory
//! pressure, bytes allocated) come from the last such device's ring, read through a
//! `try_lock` so a QueryVideoMemoryInfo never waits for a busy recorder.

use super::Gpu;
use std::sync::{Mutex, OnceLock, Weak};
use vmmate_d3d12::caps::{self, Answers, Host, Mode, Pressure};
use vmmate_gpucmd::GpuHello;

struct Seen {
    hello: Option<GpuHello>,
    /// The device whose live words QueryVideoMemoryInfo reads.
    gpu: Option<Weak<Mutex<crate::recorder::Recorder>>>,
    /// Its last live words (pressure, allocated), kept while its recorder is busy or gone.
    live: (u32, u64),
}

static SEEN: Mutex<Seen> = Mutex::new(Seen {
    hello: None,
    gpu: None,
    live: (0, 0),
});

/// `VMMATE_D3D12_CAPS` (read once; logged once when it is not the default).
pub(crate) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let m = Mode::parse_or_next(vmmate_brand::var("VMMATE_D3D12_CAPS").ok().as_deref());
        if m != Mode::Next {
            super::log_line(&format!("d3d12caps: mode {} (VMMATE_D3D12_CAPS)", m.name()));
        }
        m
    })
}

/// `VMMATE_D3D11_CAPS` (read once; logged once when it is not the default): D3D11's own
/// answers and the methods behind them (docs/designs/d3d11-caps.md, crate::d3d11caps).
pub(crate) fn d3d11_mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let m = Mode::parse_or_next(vmmate_brand::var("VMMATE_D3D11_CAPS").ok().as_deref());
        if m != Mode::Next {
            super::log_line(&format!("d3d11caps: mode {} (VMMATE_D3D11_CAPS)", m.name()));
        }
        m
    })
}

/// `VMMATE_D3D12_RASTER=1` (read once; logged once when on): the D3D12 raster answers
/// (depth bounds, ROVs, PS stencil ref, VS array index; docs/designs/d3d12-raster.md) may be
/// raised under `VMMATE_D3D12_CAPS=next`, and the replay honours depth bounds.
pub(crate) fn raster() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::allon::on_value(vmmate_brand::var("VMMATE_D3D12_RASTER").ok().as_deref());
        if on {
            super::log_line("d3d12caps: raster answers on (VMMATE_D3D12_RASTER)");
        }
        on
    })
}

/// D3D11's OPTIONS2.PSSpecifiedStencilRefSupported: `next` with the raster switch. No hello
/// needed: vmmate-dxbc has emitted [[stencil]] since before protocol 1.22.
pub(crate) fn d3d11_raster() -> bool {
    mode() == Mode::Next && raster()
}

/// D3D11's OPTIONS3.VPAndRTArrayIndexFromAnyShaderFeedingRasterizer: [`d3d11_raster`] and a
/// GPU process that keeps viewports past the first (`hello`: its flags carry RASTER_ORDER).
pub(crate) fn d3d11_vp_rt_index(hello: Option<vmmate_gpucmd::GpuHello>) -> bool {
    d3d11_raster() && hello.is_some_and(|h| h.flags & vmmate_gpucmd::hello_flags::RASTER_ORDER != 0)
}

/// Physical memory in bytes (GlobalMemoryStatusEx: Wine reports the Mac's), 0 if unknown.
fn ram() -> u64 {
    static RAM: OnceLock<u64> = OnceLock::new();
    *RAM.get_or_init(|| {
        use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut m = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: a MEMORYSTATUSEX with dwLength set, as the API requires.
        match unsafe { GlobalMemoryStatusEx(&mut m) } {
            Ok(()) => m.ullTotalPhys,
            Err(_) => 0,
        }
    })
}

/// Takes the hello of `gpu` (whose recorder the caller holds as `r`) if the process has none
/// yet, and makes it the live-word source. Called once per D3D12 device, at creation, with
/// the recorder locked (blocking: the hello never changes once the executor attached), so a
/// device answers the same caps on every CheckFeatureSupport (engines cache the first).
pub(crate) fn note_gpu(gpu: &Gpu, r: &crate::recorder::Recorder) {
    let Some(hello) = r.gpu_hello() else { return };
    let live = r.gpu_live();
    if let Ok(mut s) = SEEN.lock() {
        if s.hello.is_none() {
            super::log_line(&format!(
                "d3d12caps: GPU hello: Apple{} flags {:#x}, working set {} MiB, max buffer {} MiB",
                hello.apple_family,
                hello.flags,
                hello.working_set >> 20,
                hello.max_buffer >> 20
            ));
            s.hello = Some(hello);
        }
        s.gpu = Some(std::sync::Arc::downgrade(gpu));
        s.live = live;
    }
}

/// G24: makes gpu (a D3D11 device's) the live-word source while no live device is one, so the
/// QueryVideoMemoryInfo budget and its change events follow the pressure without a D3D12 device;
/// a D3D12 device's [note_gpu] still takes it over. The hello stays a D3D12 device's.
pub(crate) fn note_live_source(gpu: &Gpu) {
    if let Ok(mut s) = SEEN.lock()
        && s.gpu.as_ref().and_then(Weak::upgrade).is_none()
    {
        s.gpu = Some(std::sync::Arc::downgrade(gpu));
    }
}

/// What the app side knows of the GPU and the host now.
pub(crate) fn host() -> Host {
    let Ok(mut s) = SEEN.lock() else {
        return Host {
            ram: ram(),
            raster: raster(),
            ..Host::default()
        };
    };
    if let Some(g) = s.gpu.as_ref().and_then(Weak::upgrade)
        && let Ok(r) = g.try_lock()
    {
        s.live = r.gpu_live();
    }
    let h = s.hello.unwrap_or_default();
    Host {
        apple_family: h.apple_family,
        working_set: h.working_set,
        max_buffer: h.max_buffer,
        allocated: s.live.1,
        ram: ram(),
        pressure: Pressure::from_wire(s.live.0),
        atomic64: h.flags & vmmate_gpucmd::hello_flags::ATOMIC64 != 0,
        depth_bounds: h.flags & vmmate_gpucmd::hello_flags::DEPTH_BOUNDS != 0,
        raster_order: h.flags & vmmate_gpucmd::hello_flags::RASTER_ORDER != 0,
        raster: raster(),
    }
}

/// The answers for this process's mode and host.
pub(crate) fn answers() -> (Answers, Host) {
    let h = host();
    (caps::answers(mode(), Some(&h)), h)
}

/// DXGI's (DedicatedVideoMemory, SharedSystemMemory): computed once per process, so an engine
/// that reads them at adapter enumeration (before any device, so before any hello: estimated
/// from RAM) and again later sees the same numbers. Only the QueryVideoMemoryInfo budget moves.
pub(crate) fn video_memory() -> (u64, u64) {
    static MEM: OnceLock<(u64, u64)> = OnceLock::new();
    *MEM.get_or_init(|| {
        let (a, h) = answers();
        caps::video_memory(&a, &h)
    })
}

/// DXGI's DeviceId (computed once per process; `vmmate_d3d12::caps::device_id`).
pub(crate) fn device_id() -> u32 {
    static ID: OnceLock<u32> = OnceLock::new();
    *ID.get_or_init(|| caps::device_id(mode(), vmmate_brand::var("VMMATE_GPU").ok().as_deref()))
}
