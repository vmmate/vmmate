//! GR1 DXGI gamma control and output ownership (docs/designs/gamma-ramps.md; the rules are
//! in [`crate::gamma`]), and map7's IDXGISwapChain1::GetFullscreenDesc. One output (the
//! virtual display), so one process-wide state, which SetFullscreenState updates. Without
//! `VMMATE_GAMMA=1` every method answers as before (E_NOTIMPL).

use super::*;
use crate::gamma;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_GAMMA_CONTROL, DXGI_GAMMA_CONTROL_CAPABILITIES};

/// The output's state and SetGammaControl's control as the app gave it (for GetGammaControl).
#[derive(Default)]
struct OutputState {
    rules: gamma::Output,
    control: Option<Box<DXGI_GAMMA_CONTROL>>,
}

static OUTPUT: Mutex<Option<OutputState>> = Mutex::new(None);

fn with_output<R>(f: impl FnOnce(&mut OutputState) -> R) -> Option<R> {
    let mut g = OUTPUT.lock().ok()?;
    Some(f(g.get_or_insert_with(OutputState::default)))
}

/// A swap chain entered (`true`) or left fullscreen on the output.
pub(super) fn fullscreen_changed(on: bool) {
    if !gamma::enabled() {
        return;
    }
    with_output(|o| {
        o.rules.fullscreen(on);
        if !o.rules.in_fullscreen() {
            o.control = None;
        }
    });
}

impl SwapChain {
    /// The gamma ramp this swap chain's next Present is shown through, for
    /// [`Recorder::set_gamma`]: None without `VMMATE_GAMMA=1` (nothing to send), else the
    /// output's ramp while this swap chain is fullscreen.
    pub(super) fn gamma_for_present(&self) -> Option<Option<gamma::Ramp>> {
        if !gamma::enabled() {
            return None;
        }
        let on = self.is_fullscreen();
        Some(with_output(|o| gamma::applied(o.rules.ramp.as_deref(), on).copied()).flatten())
    }
}

impl SwapChain_Impl {
    /// The creation's fullscreen description with `Windowed` as it is now (Wine's
    /// d3d11_swapchain_GetFullscreenDesc); a null pointer is answered by the retval guard.
    pub(super) fn get_fullscreen_desc(&self) -> Result<DXGI_SWAP_CHAIN_FULLSCREEN_DESC> {
        if !gamma::enabled() {
            nyi("IDXGISwapChain1::GetFullscreenDesc");
            return Err(E_NOTIMPL.into());
        }
        let on = self.is_fullscreen();
        Ok(DXGI_SWAP_CHAIN_FULLSCREEN_DESC {
            Windowed: (!on).into(),
            ..self.full_desc
        })
    }
}

fn refused(r: gamma::Refused) -> Error {
    match r {
        gamma::Refused::NoDevice => DXGI_ERROR_INVALID_CALL.into(),
        gamma::Refused::Owned => E_INVALIDARG.into(),
        gamma::Refused::NotAvailable => DXGI_ERROR_NOT_CURRENTLY_AVAILABLE.into(),
    }
}

impl Output_Impl {
    pub(super) fn take_ownership(&self, device: Ref<IUnknown>, exclusive: BOOL) -> Result<()> {
        if !gamma::enabled() {
            nyi("IDXGIOutput::TakeOwnership");
            return Err(E_NOTIMPL.into());
        }
        with_output(|o| o.rules.take(!device.is_null(), exclusive.as_bool()))
            .ok_or_else(|| Error::from(E_FAIL))?
            .map_err(refused)
    }

    pub(super) fn release_ownership(&self) {
        if !gamma::enabled() {
            nyi("IDXGIOutput::ReleaseOwnership");
            return;
        }
        with_output(|o| o.rules.release());
    }

    /// Wine's numbers; DXGI_ERROR_INVALID_CALL unless a fullscreen swap chain is on the output
    /// (Windows, Wine's test_gamma_control).
    pub(super) fn get_gamma_control_capabilities(
        &self,
        caps: *mut DXGI_GAMMA_CONTROL_CAPABILITIES,
    ) -> Result<()> {
        if !gamma::enabled() {
            nyi("IDXGIOutput::GetGammaControlCapabilities");
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: app-provided out pointer.
        let caps = unsafe { caps.as_mut() }.ok_or_else(|| Error::from(E_INVALIDARG))?;
        if !with_output(|o| o.rules.in_fullscreen()).unwrap_or(false) {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        caps.ScaleAndOffsetSupported = false.into();
        caps.MaxConvertedValue = gamma::MAX_CONVERTED;
        caps.MinConvertedValue = gamma::MIN_CONVERTED;
        caps.NumGammaControlPoints = gamma::CONTROL_POINTS;
        for (i, p) in caps.ControlPointPositions.iter_mut().enumerate() {
            *p = if (i as u32) < gamma::CONTROL_POINTS {
                gamma::control_point(i as u32)
            } else {
                0.0
            };
        }
        Ok(())
    }

    /// Stored as given; the ramp is the curve's first 256 points (scale and offset not
    /// supported, as Wine). Valid only while a fullscreen swap chain is on the output.
    pub(super) fn set_gamma_control(&self, control: *const DXGI_GAMMA_CONTROL) -> Result<()> {
        if !gamma::enabled() {
            nyi("IDXGIOutput::SetGammaControl");
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: app-provided control.
        let c = unsafe { control.as_ref() }.ok_or_else(|| Error::from(E_INVALIDARG))?;
        let curve: Vec<[f32; 3]> = c
            .GammaCurve
            .iter()
            .map(|p| [p.Red, p.Green, p.Blue])
            .collect();
        let ramp = gamma::ramp_from_curve(&curve);
        with_output(|o| {
            if !o.rules.in_fullscreen() {
                return Err(DXGI_ERROR_INVALID_CALL.into());
            }
            o.rules.ramp = Some(Box::new(ramp));
            o.control = Some(Box::new(*c));
            Ok(())
        })
        .unwrap_or_else(|| Err(E_FAIL.into()))
    }

    /// The control SetGammaControl stored; DXGI_ERROR_INVALID_CALL before one (Windows,
    /// Wine's test_gamma_control).
    pub(super) fn get_gamma_control(&self, control: *mut DXGI_GAMMA_CONTROL) -> Result<()> {
        if !gamma::enabled() {
            nyi("IDXGIOutput::GetGammaControl");
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: app-provided out pointer.
        let out = unsafe { control.as_mut() }.ok_or_else(|| Error::from(E_INVALIDARG))?;
        let c = with_output(|o| o.control.as_deref().copied())
            .flatten()
            .ok_or_else(|| Error::from(DXGI_ERROR_INVALID_CALL))?;
        *out = c;
        Ok(())
    }
}
