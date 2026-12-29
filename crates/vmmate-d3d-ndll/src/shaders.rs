//! Shader creation (W3b helper): ID3D11Device::Create{Vertex,Pixel,Compute,Hull,Domain,Geometry}
//! Shader and CreateGeometryShaderWithStreamOutput from their 32-bit guest arguments, in the call
//! phases of design item 6 (resource.rs's pattern). Validate copies the bytecode (and a stream-
//! output declaration) in with no lock held and probes the out pointer; decide and commit run under
//! the device lock: shaderck's acceptance at the device's feature level, the recorder calls com.rs
//! makes in the same order, then the object and its faces. The ClassLinkage argument is ignored, as
//! com.rs ignores it. The behaviour reference is com.rs's create_*_shader, geometry_shader,
//! tess_shader and so_info.

use vmmate_gpucmd::cmd::ShaderStage;

use crate::call::{Res, hr};
use crate::device::{add_child, lock_of, parts};
use crate::guest::{Fault, Guest};
use crate::objects::{Obj, Shader};
use crate::pipestats::StageShape;
use crate::recorder::Recorder;
use crate::resource::{probe_out, put_out};
use crate::shaderck::{self, Stage};
use crate::sodecl;
use crate::table::{Guard, Handle, Kind, Table};

/// D3D11_SO_STREAM_COUNT * D3D11_SO_OUTPUT_COMPONENT_COUNT and D3D11_SO_BUFFER_SLOT_COUNT.
const SO_MAX_ENTRIES: u32 = 512;
const SO_MAX_STRIDES: u32 = 4;
/// The longest SemanticName copied in (D3D's are short; a longer one is E_INVALIDARG).
const SEMANTIC_MAX: usize = 4096;

/// Whether len bytes at at stay inside the 32-bit guest space.
fn fits(at: u32, len: u64) -> bool {
    u64::from(at) + len <= 1 << 32
}

/// The bytecode at code (len bytes), copied in. Null or empty code gives no bytes, as com.rs's
/// bytecode() does (shaderck refuses them). Bytes that are no DXBC container shaderck could take
/// (magic, total size within len) are not copied either: the answer is the same E_INVALIDARG.
fn read_code(g: &impl Guest, code: u32, len: u32) -> Result<Result<Vec<u8>, u32>, Fault> {
    if code == 0 || len == 0 {
        return Ok(Ok(Vec::new()));
    }
    if !fits(code, u64::from(len)) {
        return Ok(Err(hr::E_INVALIDARG));
    }
    if len >= 32 {
        let h = g.read_words::<8>(code)?;
        if h[0] != u32::from_le_bytes(*b"DXBC") || h[6] > len {
            return Ok(Ok(Vec::new()));
        }
    }
    let mut v = Vec::new();
    if v.try_reserve_exact(len as usize).is_err() {
        return Ok(Err(hr::E_OUTOFMEMORY));
    }
    v.resize(len as usize, 0);
    g.read(code, &mut v)?;
    Ok(Ok(v))
}

/// The shaderck and wire stages of a shader kind.
fn stages(kind: Kind) -> Option<(Stage, ShaderStage)> {
    Some(match kind {
        Kind::VertexShader => (Stage::Vertex, ShaderStage::Vertex),
        Kind::PixelShader => (Stage::Pixel, ShaderStage::Pixel),
        Kind::ComputeShader => (Stage::Compute, ShaderStage::Compute),
        Kind::HullShader => (Stage::Hull, ShaderStage::Hull),
        Kind::DomainShader => (Stage::Domain, ShaderStage::Domain),
        Kind::GeometryShader => (Stage::Geometry, ShaderStage::Geometry),
        _ => return None,
    })
}

/// The container's program is a geometry shader (com.rs's geometry; a native device is never
/// under a D3D12 device, so DXIL never counts).
fn is_geometry(code: &[u8]) -> bool {
    vmmate_dxbc::Container::parse(code)
        .ok()
        .and_then(|c| c.program().and_then(vmmate_dxbc::program_header))
        .is_some_and(|h| h.kind == vmmate_dxbc::ShaderKind::Geometry)
}

/// com.rs's tess_shader: DXIL from protocol 1.20, DXBC (SM5) from 1.21; else id 0 (draws with
/// the stage bound are skipped).
fn tess_shader(r: &mut Recorder, stage: ShaderStage, code: &[u8]) -> u32 {
    let dxil = shaderck::dxil_program(code).is_some();
    if (dxil && r.executes_tessellation()) || (!dxil && r.executes_dxbc_tessellation()) {
        r.create_shader(stage, code)
    } else {
        0
    }
}

/// com.rs's geometry_shader once validated: a geometry shader object when stream 0 is rasterized
/// and the executor runs geometry shaders, else id 0 (draws with it bound are skipped).
fn geometry_shader(
    r: &mut Recorder,
    code: &[u8],
    geometry: bool,
    rasterize: bool,
    shape: Option<StageShape>,
) -> u32 {
    if rasterize && geometry && r.executes_geometry() {
        let id = r.create_shader(ShaderStage::Geometry, code);
        r.note_shape(id, shape);
        id
    } else {
        0
    }
}

/// The new shader object of the locked device into out.
fn commit(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    kind: Kind,
    stage: ShaderStage,
    id: u32,
    code: &[u8],
    out: u32,
) -> Res {
    let obj = Obj::Shader(Shader {
        id,
        stage,
        key: crate::recorder::dump_hash(code),
    });
    match add_child(g, guard, kind, obj, id) {
        Ok((_, faces)) => {
            put_out(g, out, faces.first);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

/// ID3D11Device::Create{Vertex,Pixel,Compute,Hull,Domain,Geometry}Shader(code, len, linkage, out);
/// kind is the shader's Kind.
pub fn create_shader(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    kind: Kind,
    code: u32,
    len: u32,
    out: u32,
) -> Res {
    let Some((stage, wire)) = stages(kind) else {
        return Ok(hr::E_INVALIDARG);
    };
    let read = read_code(g, code, len)?;
    probe_out(g, out)?;
    let code = match read {
        Ok(c) => c,
        Err(e) => return Ok(e),
    };
    // parsed before the lock, as com.rs does
    let shape = matches!(kind, Kind::ComputeShader | Kind::GeometryShader)
        .then(|| crate::pipestats::shape_of(&code))
        .flatten();
    let geometry = kind == Kind::GeometryShader && is_geometry(&code);
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some((st, objs)) = parts(&mut guard) else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    if objs.kind(dev) != Some(Kind::Device) {
        return Ok(hr::E_INVALIDARG);
    }
    if !shaderck::shader_ok(&code, stage, st.level) {
        return Ok(hr::E_INVALIDARG);
    }
    if out == 0 {
        return Ok(hr::S_FALSE);
    }
    let Some(r) = st.recorder.as_mut() else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let id = match kind {
        Kind::HullShader | Kind::DomainShader => tess_shader(r, wire, &code),
        Kind::GeometryShader => geometry_shader(r, &code, geometry, true, shape),
        _ => {
            let id = r.create_shader(wire, &code);
            if kind == Kind::ComputeShader {
                r.note_shape(id, shape);
            }
            id
        }
    };
    commit(g, &mut guard, kind, wire, id, &code, out)
}

/// The device's feature level (Err: the HRESULT for a stale, foreign or destroyed device).
fn level_of(t: &Table, dev: Handle) -> Res<Result<u32, u32>> {
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(Err(hr::E_INVALIDARG));
    };
    let Some((st, objs)) = parts(&mut guard) else {
        return Ok(Err(hr::DXGI_ERROR_DEVICE_REMOVED));
    };
    if objs.kind(dev) != Some(Kind::Device) {
        return Ok(Err(hr::E_INVALIDARG));
    }
    Ok(Ok(st.level))
}

/// n D3D11_SO_DECLARATION_ENTRYs (i686: Stream, SemanticName, SemanticIndex, then the
/// StartComponent, ComponentCount and OutputSlot bytes; 16 bytes each). Err: E_INVALIDARG for an
/// array off the 32-bit space or a SemanticName without a NUL within SEMANTIC_MAX.
fn read_decl(g: &impl Guest, decl: u32, n: u32) -> Result<Result<Vec<sodecl::Entry>, u32>, Fault> {
    if !fits(decl, 16 * u64::from(n)) {
        return Ok(Err(hr::E_INVALIDARG));
    }
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let [stream, name, index, bytes] = g.read_words::<4>(decl + 16 * i)?;
        let semantic = if name == 0 {
            None
        } else {
            match g.read_cstr(name, SEMANTIC_MAX)? {
                Some(s) => Some(String::from_utf8_lossy(&s).into_owned()),
                None => return Ok(Err(hr::E_INVALIDARG)),
            }
        };
        out.push(sodecl::Entry {
            stream,
            semantic,
            index,
            start: bytes as u8,
            count: (bytes >> 8) as u8,
            slot: (bytes >> 16) as u8,
        });
    }
    Ok(Ok(out))
}

/// com.rs's so_info: the recorder's view of a stream-output object (statistics).
fn so_info(dxbc: &[u8], geometry: bool, r: &sodecl::Resolved) -> crate::recorder::SoInfo {
    let mut bytes = [0u32; 4];
    let mut used = 0u8;
    for e in &r.entries {
        let s = usize::from(e.slot & 3);
        bytes[s] += 4 * u32::from(e.count);
        if e.register != 0xff {
            used |= 1 << s;
        }
    }
    let strides = std::array::from_fn(|s| {
        if r.strides[s] != 0 {
            r.strides[s]
        } else {
            bytes[s]
        }
    });
    let (fixed, vpp, instances) = if geometry {
        let info = vmmate_dxbc::msl::gs::gs_info(dxbc).ok();
        (
            vmmate_dxbc::msl::gs::fixed_primitives(dxbc).ok().flatten(),
            info.map_or(1, |i| i.output_class),
            info.map_or(1, |i| i.instances.max(1)),
        )
    } else {
        (Some(1), 0, 1)
    };
    crate::recorder::SoInfo {
        fixed,
        vpp,
        instances,
        strides,
        used,
    }
}

/// ID3D11Device::CreateGeometryShaderWithStreamOutput(code, len, decl, n, strides, n_strides,
/// rasterized, linkage, out). The declaration is validated and resolved against the shader's
/// output signature (sodecl); without entries, or with an executor that does not run stream
/// output, it is a plain geometry shader (stream 0 rasterized when rasterized is 0). The device's
/// level is read under a short lock first: com.rs refuses bad bytecode before it reads the
/// declaration, so a bad declaration pointer with bad bytecode is E_INVALIDARG, not an AV.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors ID3D11Device::CreateGeometryShaderWithStreamOutput's parameter list"
)]
pub fn create_geometry_shader_with_stream_output(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    code: u32,
    len: u32,
    decl: u32,
    n: u32,
    strides: u32,
    n_strides: u32,
    rasterized: u32,
    out: u32,
) -> Res {
    let read = read_code(g, code, len)?;
    probe_out(g, out)?;
    let code = match read {
        Ok(c) => c,
        Err(e) => return Ok(e),
    };
    let geometry = is_geometry(&code);
    let level = match level_of(t, dev)? {
        Ok(l) => l,
        Err(e) => return Ok(e),
    };
    let code_ok = if geometry {
        shaderck::shader_ok(&code, Stage::Geometry, level)
    } else {
        shaderck::shader_ok(&code, Stage::Vertex, level) && level >= 0xa000
    };
    if !code_ok || n > SO_MAX_ENTRIES || n_strides > SO_MAX_STRIDES {
        return Ok(hr::E_INVALIDARG);
    }
    let entries = if decl == 0 {
        Vec::new()
    } else {
        match read_decl(g, decl, n)? {
            Ok(e) => e,
            Err(e) => return Ok(e),
        }
    };
    let mut so_strides = Vec::new();
    if strides != 0 {
        if !fits(strides, 4 * u64::from(n_strides)) {
            return Ok(hr::E_INVALIDARG);
        }
        for i in 0..n_strides {
            so_strides.push(g.read_u32(strides + 4 * i)?);
        }
    }
    let outputs = vmmate_dxbc::Container::parse(&code)
        .ok()
        .and_then(|c| c.output_signature().ok())
        .unwrap_or_default();
    let request = sodecl::Request {
        declared: decl != 0,
        entries: &entries,
        strides: &so_strides,
        rasterized,
        level,
        geometry,
    };
    let resolved = match sodecl::resolve(&request, &outputs) {
        Ok(r) => r,
        Err(why) => {
            static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                eprintln!(
                    "vmmate-d3d-ndll: CreateGeometryShaderWithStreamOutput: E_INVALIDARG ({why})"
                );
            }
            return Ok(hr::E_INVALIDARG);
        }
    };
    if out == 0 {
        return Ok(hr::S_FALSE);
    }
    let shape = crate::pipestats::shape_of(&code);
    let info = (!resolved.entries.is_empty()).then(|| so_info(&code, geometry, &resolved));
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some((st, objs)) = parts(&mut guard) else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    if objs.kind(dev) != Some(Kind::Device) {
        return Ok(hr::E_INVALIDARG);
    }
    let Some(r) = st.recorder.as_mut() else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let mut id = 0;
    if let Some(info) = info
        && r.executes_stream_output()
    {
        let stage = if geometry {
            ShaderStage::Geometry
        } else {
            ShaderStage::Vertex
        };
        let shader = r.create_shader(stage, &code);
        r.note_shape(shader, shape);
        id = r.create_stream_output(
            shader,
            resolved.rasterize,
            resolved.strides,
            &resolved.entries,
            info,
        );
        // the stream-output object keeps the shader
        r.destroy(shader);
    }
    if id == 0 {
        let ok = shaderck::shader_ok(&code, Stage::Geometry, level)
            || (shaderck::shader_ok(&code, Stage::Vertex, level) && level >= 0xa000);
        if !ok {
            return Ok(hr::E_INVALIDARG);
        }
        id = geometry_shader(r, &code, geometry, rasterized == 0, shape);
    }
    commit(
        g,
        &mut guard,
        Kind::GeometryShader,
        ShaderStage::Geometry,
        id,
        &code,
        out,
    )
}

#[cfg(test)]
#[path = "shaders_tests.rs"]
mod tests;
