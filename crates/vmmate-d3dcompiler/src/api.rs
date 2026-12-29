//! The exports' behaviour, independent of the ABI glue (host-testable): argument checks and
//! HRESULTs per d3dcompiler version, as Wine's tests state Windows' answers.

use crate::blob::Blob;
use crate::com::{D3DERR_INVALIDCALL, E_FAIL, E_INVALIDARG, E_NOINTERFACE, Guid};
use crate::com::{
    IID_ID3D11SHADERREFLECTION, IID_ID3D11SHADERREFLECTION_43, IID_ID3D12SHADERREFLECTION,
};
use crate::container::HEADER;
use crate::parts;
use crate::reflect::{self, ReflectError, com::Reflection};

/// D3DReflect: a new reflection object (one reference) for `iid`, or the HRESULT.
pub fn reflect(ver: u32, data: Option<&[u8]>, iid: Option<Guid>) -> Result<*mut Reflection, i32> {
    let data = data.ok_or(D3DERR_INVALIDCALL)?;
    if data.len() < HEADER {
        return Err(D3DERR_INVALIDCALL);
    }
    if crate::container::parse(data).is_none() {
        return Err(parts::bad_container(ver));
    }
    let d3d12 = match iid {
        Some(i) if i == IID_ID3D11SHADERREFLECTION || i == IID_ID3D11SHADERREFLECTION_43 => false,
        Some(i) if i == IID_ID3D12SHADERREFLECTION && ver >= 47 => true,
        // d3dcompiler_46 knows the interface but cannot create it; 43 knows nothing but D3D11
        _ if ver >= 46 => return Err(E_INVALIDARG),
        _ => return Err(E_NOINTERFACE),
    };
    let model = reflect::parse(data).map_err(|e| match e {
        ReflectError::Malformed => parts::bad_container(ver),
        ReflectError::Unsupported => E_INVALIDARG,
    })?;
    // SM5.1 register spaces came with d3dcompiler_47 (reflection.c: E_INVALIDARG before, but
    // only for a shader that binds resources)
    if ver < 47 && model.sm51_bindings {
        return Err(E_INVALIDARG);
    }
    Ok(Reflection::create(ver, model, d3d12))
}

/// A blob of `bytes`, or E_OUTOFMEMORY.
pub fn blob(bytes: &[u8]) -> Result<*mut Blob, i32> {
    Blob::from_bytes(bytes).ok_or(crate::com::E_OUTOFMEMORY)
}

/// HRESULT_FROM_WIN32 of an I/O error (E_FAIL when it carries no Windows code).
#[must_use]
pub fn io_hresult(e: &std::io::Error) -> i32 {
    match e.raw_os_error() {
        Some(c) if c > 0 => (0x8007_0000 | (c as u32 & 0xffff)) as i32,
        _ => E_FAIL,
    }
}

/// D3DReadFileToBlob's work: the file's bytes.
pub fn read_file(path: &std::path::Path) -> Result<Vec<u8>, i32> {
    std::fs::read(path).map_err(|e| io_hresult(&e))
}

/// D3DWriteBlobToFile's work: `overwrite` false fails with ERROR_FILE_EXISTS on an existing file.
pub fn write_file(path: &std::path::Path, bytes: &[u8], overwrite: bool) -> Result<(), i32> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true);
    if overwrite {
        o.create(true).truncate(true);
    } else {
        o.create_new(true);
    }
    let mut f = o.open(path).map_err(|e| io_hresult(&e))?;
    f.write_all(bytes).map_err(|e| io_hresult(&e))
}
