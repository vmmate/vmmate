//! HDR1 DXGI glue (docs/designs/hdr-edr.md; the rules are in [`crate::hdr`]): the swap chain's
//! colour space and HDR10 metadata, which its Presents hand to the recorder. Without
//! `VMMATE_HDR=1` every method answers as before.

use super::*;
use crate::hdr::{self as rules, MetaCall};
use vmmate_gpucmd::hdr::{Hdr10, Output, Space};

/// What the app set with SetColorSpace1 (None: never) and SetHDRMetaData.
#[derive(Default)]
pub(super) struct HdrState {
    space: Option<Space>,
    meta: Option<Hdr10>,
}

/// The HDR output's headroom ([`rules::output_headroom`]) where a route can show EDR at all:
/// winemac's window layers (`display: "desktop"` on winemac) or PR1's in-process layer. The
/// presenter's frames (the default desktop route) are 8-bit, so it answers SDR there.
pub(super) fn hdr_output() -> Option<f32> {
    rules::output_headroom().filter(|_| desktop_display() || rules::inproc())
}

impl SwapChain_Impl {
    /// The swap chain's format and whether it uses the flip model.
    fn format_flip(&self) -> (u32, bool) {
        self.desc.lock().map_or((0, false), |d| {
            (d.Format.0 as u32, rules::flip_model(d.SwapEffect.0))
        })
    }

    /// Whether this swap chain's Presents can be shown in EDR: the output is HDR on a layer
    /// route, it is a window swap chain whose window layer is not known to be missing (never
    /// created here: a title asks before its first Present), and its executor speaks
    /// [`vmmate_gpucmd::hdr::MINOR`].
    fn hdr_capable(&self) -> bool {
        if hdr_output().is_none() || self.comp.is_some() || self.layer.get() == Some(&false) {
            return false;
        }
        let Ok(tex) = self.back_buffer() else {
            return false;
        };
        let Ok(t) = tex.cast_object_ref::<Texture2D>() else {
            return false;
        };
        rec(&t.gpu, |r| r.consumer_minor()).is_some_and(|m| m >= vmmate_gpucmd::hdr::MINOR)
    }

    /// CheckColorSpaceSupport with the switch on.
    pub(super) fn hdr_support(&self, color_space: i32) -> u32 {
        let Some(space) = rules::space_of(color_space) else {
            return 0;
        };
        let (format, flip) = self.format_flip();
        if space == Space::Sdr || rules::supported(space, format, flip, self.hdr_capable()) {
            DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32
        } else {
            0
        }
    }

    /// SetColorSpace1 with the switch on: what the check accepts, else E_INVALIDARG.
    pub(super) fn hdr_set_color_space(&self, color_space: i32) -> Result<()> {
        let Some(space) =
            rules::space_of(color_space).filter(|_| self.hdr_support(color_space) != 0)
        else {
            return Err(E_INVALIDARG.into());
        };
        let mut st = self.hdr.lock().map_err(|_| Error::from(E_FAIL))?;
        if st.space != Some(space) {
            log_line(&format!("hdr: swap chain colour space {}", space.name()));
        }
        st.space = Some(space);
        Ok(())
    }

    /// SetHDRMetaData with the switch on.
    pub(super) fn hdr_set_meta(&self, ty: i32, size: u32, data: *const c_void) -> Result<()> {
        let bytes = (!data.is_null() && size as usize == Hdr10::BYTES).then(|| {
            // SAFETY: the app passes `size` (checked: 28) readable bytes at `data`.
            unsafe { std::slice::from_raw_parts(data.cast::<u8>(), Hdr10::BYTES) }
        });
        match rules::meta_call(ty, size, bytes) {
            MetaCall::Set(m) => {
                self.hdr.lock().map_err(|_| Error::from(E_FAIL))?.meta = m;
                Ok(())
            }
            MetaCall::Ignore => Ok(()),
            MetaCall::Invalid => Err(E_INVALIDARG.into()),
        }
    }

    /// The output state this swap chain's next Present goes out in, for
    /// [`Recorder::set_hdr`]: None without `VMMATE_HDR=1` (nothing to send).
    pub(super) fn hdr_for_present(&self) -> Option<Output> {
        if !rules::enabled() {
            return None;
        }
        let (format, flip) = self.format_flip();
        let hdr = hdr_output().is_some() && self.comp.is_none();
        let st = self.hdr.lock().ok()?;
        let space = rules::effective(st.space, format, flip, hdr);
        Some(Output {
            space,
            meta: if space == Space::Sdr { None } else { st.meta },
        })
    }
}
