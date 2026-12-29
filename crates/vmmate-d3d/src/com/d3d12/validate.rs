//! Pipeline-state and root-signature validation as the D3D12 runtime makes it
//! (`VMMATE_D3D12_VALIDATE=1`, default off: off accepts what it accepted before;
//! docs/designs/d3d12-validate.md). The rules are vmmate-d3d12's (`psocheck`,
//! `RootSignature::validate`); this side fills their plain descriptions from the app's D3D12
//! structures and logs each refusal through refused12 with the rule's id.

use super::*;
use vmmate_d3d12::psocheck::{self, Root, RtBlend};

#[cfg(test)]
thread_local! {
    /// A test's own switch (tests share one process environment).
    static FORCE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Whether the device validates (`VMMATE_D3D12_VALIDATE=1`).
pub(crate) fn on() -> bool {
    #[cfg(test)]
    if let Some(v) = FORCE.with(|f| f.get()) {
        return v;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D12_VALIDATE").is_ok_and(|v| v == "1"))
}

fn refuse(what: &str, reason: &str, id: &str) -> Error {
    refused12(&format!("{what}: {reason} (VD1 {id})"));
    E_INVALIDARG.into()
}

/// A stage's bytecode: non-null and non-empty, else the stage is absent.
fn stage(b: &D3D12_SHADER_BYTECODE) -> Option<&[u8]> {
    if b.pShaderBytecode.is_null()
        || b.BytecodeLength == 0
        || b.BytecodeLength > isize::MAX as usize
    {
        return None;
    }
    // SAFETY: the app passes `BytecodeLength` readable bytes.
    Some(unsafe { std::slice::from_raw_parts(b.pShaderBytecode.cast::<u8>(), b.BytecodeLength) })
}

/// The pipeline's root signature: None when null, Some(Some) ours (its model kept alive by
/// the Arc), Some(None) another implementation's.
fn root_sig(r: &Option<ID3D12RootSignature>) -> Option<Option<Arc<RootSigInner>>> {
    r.as_ref().map(|r| {
        r.cast_object_ref::<D12RootSig>()
            .ok()
            .map(|r| r.inner.clone())
    })
}

fn root(r: &Option<Option<Arc<RootSigInner>>>) -> Root<'_> {
    match r {
        None => Root::None,
        Some(Some(s)) => Root::Model(&s.model),
        Some(None) => Root::Foreign,
    }
}

/// CreateRootSignature's checks on a parsed root signature.
pub(crate) fn root_signature(m: &RootSignature) -> Result<()> {
    if !on() {
        return Ok(());
    }
    m.validate()
        .map_err(|e| refuse("root signature", e.reason(), e.id()))
}

/// CreateRootSignature's answer for a blob that does not parse: E_FAIL for a DXBC container
/// without a root signature (vkd3d-proton d3d12_root_signature.c test_root_signature_empty_blob,
/// "has to be E_FAIL"), E_INVALIDARG otherwise and with the switch off.
pub(crate) fn parse_refusal(blob: &[u8], e: rs::Error) -> HRESULT {
    if on() && e == rs::Error::NoRootSignature && blob.starts_with(b"DXBC") {
        refused12("root signature: a shader container without one (VD1 RS7)");
        return E_FAIL;
    }
    E_INVALIDARG
}

/// A graphics pipeline description's checks (direct, or a stream folded into one).
pub(crate) fn graphics(d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC) -> Result<()> {
    if !on() {
        return Ok(());
    }
    let sig = root_sig(&d.pRootSignature);
    let b = &d.BlendState;
    let rt = b.RenderTarget.map(|t| RtBlend {
        blend: t.BlendEnable.as_bool(),
        logic_op: t.LogicOpEnable.as_bool(),
        factors: [t.SrcBlend, t.DestBlend, t.SrcBlendAlpha, t.DestBlendAlpha].map(|f| f.0 as u32),
    });
    let g = psocheck::Graphics {
        vs: stage(&d.VS),
        ps: stage(&d.PS),
        gs: stage(&d.GS),
        hs: stage(&d.HS),
        ds: stage(&d.DS),
        root: root(&sig),
        independent_blend: b.IndependentBlendEnable.as_bool(),
        rt,
        rtv_formats: d.RTVFormats.map(|f| f.0 as u32),
        num_render_targets: d.NumRenderTargets,
        stream_output: d.StreamOutput.NumEntries != 0,
    };
    psocheck::graphics(&g).map_err(|r| refuse("pipeline state", r.reason(), r.id()))
}

/// A compute pipeline description's checks.
pub(crate) fn compute(d: &D3D12_COMPUTE_PIPELINE_STATE_DESC) -> Result<()> {
    if !on() {
        return Ok(());
    }
    let sig = root_sig(&d.pRootSignature);
    let c = psocheck::Compute {
        cs: stage(&d.CS),
        root: root(&sig),
    };
    psocheck::compute(&c).map_err(|r| refuse("pipeline state", r.reason(), r.id()))
}

#[cfg(test)]
mod tests;
