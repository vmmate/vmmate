//! Devices and capability-only probes with no GPU executor attached are refused
//! (`VMMATE_D3D11_REQUIRE_EXECUTOR`); the kill switch, the NULL driver and the tests' stand-in
//! keep them. Run under Wine with scripts/d3d-wine-tests.sh: deterministic without a GPU, since
//! `NO_EXECUTOR` skips the attach on the Mac too.

use super::*;

/// This thread's devices as in a release build without an executor: no attach (`NO_EXECUTOR`),
/// the refusal on or off (`REQUIRE_EXECUTOR`), the stand-in on or off, and on i386 today's
/// i686 creation (the WoW64 native probe off, so a provider's own executor never answers);
/// all restored when the guard drops.
struct Release {
    prev: (bool, bool, bool),
    #[cfg(all(windows, target_arch = "x86"))]
    wow64: Option<bool>,
}

fn release(require: bool, stand_in: bool) -> Release {
    let prev = (
        NO_EXECUTOR.replace(true),
        REQUIRE_EXECUTOR.replace(require),
        STAND_IN.replace(stand_in),
    );
    Release {
        prev,
        #[cfg(all(windows, target_arch = "x86"))]
        wow64: crate::wow64face::rt::TEST_SWITCH.replace(Some(false)),
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        NO_EXECUTOR.set(self.prev.0);
        REQUIRE_EXECUTOR.set(self.prev.1);
        STAND_IN.set(self.prev.2);
        #[cfg(all(windows, target_arch = "x86"))]
        crate::wow64face::rt::TEST_SWITCH.set(self.wow64);
    }
}

fn create(driver: D3D_DRIVER_TYPE) -> (HRESULT, *mut c_void, *mut c_void) {
    let mut d = std::ptr::dangling_mut::<c_void>();
    let mut c = std::ptr::dangling_mut::<c_void>();
    // SAFETY: valid out pointers; null adapter, levels and feature-level out pointer.
    let hr = unsafe {
        D3D11CreateDevice(
            std::ptr::null_mut(),
            driver,
            HMODULE::default(),
            0,
            std::ptr::null(),
            0,
            7,
            &mut d,
            std::ptr::null_mut(),
            &mut c,
        )
    };
    (hr, d, c)
}

#[test]
fn refusal_rule() {
    for driver in [
        D3D_DRIVER_TYPE_HARDWARE,
        D3D_DRIVER_TYPE_UNKNOWN,
        D3D_DRIVER_TYPE_WARP,
        D3D_DRIVER_TYPE_SOFTWARE,
        D3D_DRIVER_TYPE_REFERENCE,
    ] {
        assert!(
            refuses_without_executor(true, false, driver),
            "driver {}",
            driver.0
        );
    }
    assert!(!refuses_without_executor(true, false, D3D_DRIVER_TYPE_NULL));
    assert!(!refuses_without_executor(
        true,
        true,
        D3D_DRIVER_TYPE_HARDWARE
    ));
    assert!(!refuses_without_executor(
        false,
        false,
        D3D_DRIVER_TYPE_HARDWARE
    ));
}

#[test]
fn kill_switch_values() {
    assert!(crate::allon::on_value(None));
    assert!(crate::allon::on_value(Some("1")));
    assert!(!crate::allon::on_value(Some("0")));
    assert!(
        include_str!("../com.rs").contains("crate::allon::on(\"VMMATE_D3D11_REQUIRE_EXECUTOR\")")
    );
}

#[test]
fn a_device_without_an_executor_is_refused() {
    let _devices = test_devices::shared();
    let _g = release(true, false);
    LOG_CAPTURE.replace(Some(Vec::new()));
    let results: Vec<_> = [
        D3D_DRIVER_TYPE_HARDWARE,
        D3D_DRIVER_TYPE_UNKNOWN,
        D3D_DRIVER_TYPE_WARP,
    ]
    .into_iter()
    .map(|driver| (driver, create(driver)))
    .collect();
    let logs = LOG_CAPTURE.take().unwrap_or_default();
    for (driver, (hr, d, c)) in results {
        assert_eq!(hr, DXGI_ERROR_UNSUPPORTED, "driver {}", driver.0);
        assert!(d.is_null() && c.is_null(), "driver {}", driver.0);
    }
    assert!(
        logs.iter()
            .any(|l| l.contains("VMMATE_D3D11_REQUIRE_EXECUTOR=0")),
        "{logs:?}"
    );
}

#[test]
fn the_null_driver_keeps_its_device() {
    let _devices = test_devices::shared();
    let _g = release(true, false);
    let (hr, d, c) = create(D3D_DRIVER_TYPE_NULL);
    assert_eq!(hr, S_OK);
    assert!(!d.is_null() && !c.is_null());
    // SAFETY: references returned by D3D11CreateDevice.
    let (dev, _ctx) = unsafe { (ID3D11Device::from_raw(d), ID3D11DeviceContext::from_raw(c)) };
    assert_eq!(device_gpu(&dev).map(|g| g.1).ok(), Some(false));
}

#[test]
fn the_kill_switch_keeps_the_drain_device() {
    let _devices = test_devices::shared();
    let _g = release(false, false);
    let (hr, d, c) = create(D3D_DRIVER_TYPE_HARDWARE);
    assert_eq!(hr, S_OK);
    assert!(!d.is_null() && !c.is_null());
    // SAFETY: references returned by D3D11CreateDevice.
    let (dev, _ctx) = unsafe { (ID3D11Device::from_raw(d), ID3D11DeviceContext::from_raw(c)) };
    assert_eq!(device_gpu(&dev).map(|g| g.1).ok(), Some(false));
}

#[test]
fn the_stand_in_is_not_refused() {
    let _devices = test_devices::shared();
    let _g = release(true, true);
    let (hr, d, c) = create(D3D_DRIVER_TYPE_HARDWARE);
    assert_eq!(hr, S_OK);
    assert!(!d.is_null() && !c.is_null());
    // SAFETY: references returned by D3D11CreateDevice.
    let (dev, _ctx) = unsafe { (ID3D11Device::from_raw(d), ID3D11DeviceContext::from_raw(c)) };
    assert_eq!(device_gpu(&dev).map(|g| g.1).ok(), Some(true));
}

#[test]
fn and_swap_chain_clears_its_outputs() {
    let _devices = test_devices::shared();
    let _g = release(true, false);
    let mut sc = std::ptr::dangling_mut::<c_void>();
    let mut d = std::ptr::dangling_mut::<c_void>();
    let mut c = std::ptr::dangling_mut::<c_void>();
    // SAFETY: valid out pointers; null adapter, levels and swap-chain description.
    let hr = unsafe {
        D3D11CreateDeviceAndSwapChain(
            std::ptr::null_mut(),
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            0,
            std::ptr::null(),
            0,
            7,
            std::ptr::null(),
            &mut sc,
            &mut d,
            std::ptr::null_mut(),
            &mut c,
        )
    };
    assert_eq!(hr, DXGI_ERROR_UNSUPPORTED);
    assert!(sc.is_null() && d.is_null() && c.is_null());
}

#[test]
fn d3d10_devices_are_refused() {
    let _devices = test_devices::shared();
    let _g = release(true, false);
    let mut d = std::ptr::dangling_mut::<c_void>();
    // SAFETY: valid out pointer; null factory, adapter and levels.
    let hr = unsafe {
        DXGID3D10CreateDevice(
            HMODULE::default(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            0,
            &mut d,
        )
    };
    assert_eq!(hr, DXGI_ERROR_UNSUPPORTED);
    assert!(d.is_null());
}

#[test]
fn d3d12_devices_are_refused() {
    let _devices = test_devices::shared();
    let _g = release(true, false);
    assert_eq!(
        super::d3d12::D12Device::create(None)
            .err()
            .map(|e| e.code()),
        Some(DXGI_ERROR_UNSUPPORTED)
    );
}

#[test]
fn the_d3d9_probe_is_unchanged() {
    let _devices = test_devices::shared();
    let _g = release(true, false);
    assert_eq!(new_gpu().map(|g| g.1), Some(false));
}

#[test]
fn capability_probe_table() {
    let _devices = test_devices::exclusive();
    let before = LIVE_DEVICES.load(Ordering::SeqCst);
    for (require, stand_in, require_async, want, want_reason) in [
        (false, false, false, S_FALSE, None),
        (false, false, true, S_FALSE, None),
        (
            true,
            false,
            false,
            DXGI_ERROR_UNSUPPORTED,
            Some("no GPU executor"),
        ),
        (
            true,
            false,
            true,
            DXGI_ERROR_UNSUPPORTED,
            Some("no GPU executor"),
        ),
        (true, true, false, S_FALSE, None),
        (
            true,
            true,
            true,
            DXGI_ERROR_UNSUPPORTED,
            Some("synchronous"),
        ),
    ] {
        let _g = release(require, stand_in);
        LOG_CAPTURE.replace(Some(Vec::new()));
        let what = if require_async {
            "D3D11CreateDevice"
        } else {
            "D3D12CreateDevice"
        };
        let hr = probe_executor_capability(what, require_async);
        let logs = LOG_CAPTURE.take().unwrap_or_default();
        assert_eq!(hr, want, "({require}, {stand_in}, {require_async})");
        assert_eq!(LIVE_DEVICES.load(Ordering::SeqCst), before);
        if let Some(reason) = want_reason {
            assert!(
                logs.iter()
                    .any(|l| l.contains("VMMATE_D3D11_REQUIRE_EXECUTOR=0") && l.contains(reason)),
                "{logs:?}"
            );
        } else {
            assert!(
                logs.iter()
                    .all(|l| !l.contains("VMMATE_D3D11_REQUIRE_EXECUTOR")),
                "{logs:?}"
            );
        }
    }
}

#[test]
fn null_ppdevice_ordinary_d3d11_respects_require_executor() {
    let _devices = test_devices::exclusive();
    let before = LIVE_DEVICES.load(Ordering::SeqCst);
    for (require, driver, want_hr, want_level) in [
        (
            true,
            D3D_DRIVER_TYPE_HARDWARE,
            DXGI_ERROR_UNSUPPORTED,
            D3D_FEATURE_LEVEL(0x1234),
        ),
        (true, D3D_DRIVER_TYPE_NULL, S_OK, D3D_FEATURE_LEVEL_11_0),
        (
            false,
            D3D_DRIVER_TYPE_HARDWARE,
            S_OK,
            D3D_FEATURE_LEVEL_11_0,
        ),
    ] {
        let _g = release(require, false);
        let mut level = D3D_FEATURE_LEVEL(0x1234);
        let mut ctx = std::ptr::dangling_mut::<c_void>();
        let ctx_out: *mut *mut c_void = if want_hr.is_err() {
            &mut ctx
        } else {
            std::ptr::null_mut()
        };
        // SAFETY: null ppDevice with valid optional out pointers; null adapter and levels.
        let hr = unsafe {
            D3D11CreateDevice(
                std::ptr::null_mut(),
                driver,
                HMODULE::default(),
                0,
                std::ptr::null(),
                0,
                7,
                std::ptr::null_mut(),
                &mut level,
                ctx_out,
            )
        };
        assert_eq!(hr, want_hr, "({require}, {})", driver.0);
        assert_eq!(level, want_level, "({require}, {})", driver.0);
        if want_hr.is_err() {
            assert!(ctx.is_null());
        }
        assert_eq!(LIVE_DEVICES.load(Ordering::SeqCst), before);
    }
}

#[cfg(target_arch = "x86")]
#[test]
fn i386_native_null_validation_checks_executor() {
    let _devices = test_devices::shared();
    let _env = crate::wow64face::tests686::Env::new();
    let mut raw_factory = std::ptr::null_mut();
    // SAFETY: valid IID and out pointer; the mock returns an owned native IDXGIFactory1.
    assert_eq!(
        unsafe { CreateDXGIFactory1(&IDXGIFactory1::IID, &mut raw_factory) },
        S_OK
    );
    assert!(!raw_factory.is_null());
    // SAFETY: owned reference just returned by CreateDXGIFactory1.
    let factory = unsafe { IDXGIFactory1::from_raw(raw_factory) };
    // SAFETY: COM call on the live native mock factory.
    let adapter = unsafe { factory.EnumAdapters1(0) }.expect("native adapter");
    for (native_adapter, driver, require, stand_in, want_hr) in [
        (
            false,
            D3D_DRIVER_TYPE_HARDWARE,
            true,
            false,
            DXGI_ERROR_UNSUPPORTED,
        ),
        (false, D3D_DRIVER_TYPE_HARDWARE, false, false, S_FALSE),
        (false, D3D_DRIVER_TYPE_HARDWARE, true, true, S_FALSE),
        (false, D3D_DRIVER_TYPE_NULL, true, false, S_FALSE),
        (
            true,
            D3D_DRIVER_TYPE_UNKNOWN,
            true,
            false,
            DXGI_ERROR_UNSUPPORTED,
        ),
        (
            true,
            D3D_DRIVER_TYPE_UNKNOWN,
            true,
            true,
            DXGI_ERROR_UNSUPPORTED,
        ),
        (true, D3D_DRIVER_TYPE_UNKNOWN, false, false, S_FALSE),
    ] {
        let _g = release(require, stand_in);
        crate::wow64face::rt::TEST_SWITCH.set(Some(true));
        let mut level = D3D_FEATURE_LEVEL(0x1234);
        let mut ctx = std::ptr::dangling_mut::<c_void>();
        let adapter_ptr = if native_adapter {
            adapter.as_raw()
        } else {
            std::ptr::null_mut()
        };
        LOG_CAPTURE.replace(Some(Vec::new()));
        // SAFETY: null ppDevice with valid optional out pointers; adapter is null or live.
        let hr = unsafe {
            D3D11CreateDevice(
                adapter_ptr,
                driver,
                HMODULE::default(),
                0,
                std::ptr::null(),
                0,
                7,
                std::ptr::null_mut(),
                &mut level,
                &mut ctx,
            )
        };
        let logs = LOG_CAPTURE.take().unwrap_or_default();
        assert_eq!(
            hr, want_hr,
            "({native_adapter}, {}, {require}, {stand_in})",
            driver.0
        );
        if want_hr.is_err() {
            assert_eq!(level, D3D_FEATURE_LEVEL(0));
            assert!(ctx.is_null());
            assert!(
                logs.iter()
                    .any(|l| l.contains("VMMATE_D3D11_REQUIRE_EXECUTOR=0")),
                "{logs:?}"
            );
        } else {
            assert_eq!(level, D3D_FEATURE_LEVEL_11_0);
        }
    }
    drop(adapter);
    drop(factory);
}
