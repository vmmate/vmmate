//! Blob parts: D3DGetBlobPart, D3DStripShader, D3DSetBlobPart and the signature and debug-info
//! getters built on them. Behaviour reference: Microsoft's D3D_BLOB_PART and D3DCOMPILER_STRIP_FLAGS
//! documentation and Wine's dlls/d3dcompiler_43/tests/blob.c (Windows' answers, per version).

use crate::com::{D3DERR_INVALIDCALL, E_FAIL, E_NOTIMPL};
use crate::container::{self, Chunk, HEADER};

pub const INPUT_SIGNATURE: u32 = 0;
pub const OUTPUT_SIGNATURE: u32 = 1;
pub const INPUT_AND_OUTPUT_SIGNATURE: u32 = 2;
pub const PATCH_CONSTANT_SIGNATURE: u32 = 3;
pub const ALL_SIGNATURE: u32 = 4;
pub const DEBUG_INFO: u32 = 5;
pub const LEGACY_SHADER: u32 = 6;
pub const XNA_PREPASS_SHADER: u32 = 7;
pub const XNA_SHADER: u32 = 8;
pub const PDB: u32 = 9;
pub const PRIVATE_DATA: u32 = 10;
pub const ROOT_SIGNATURE: u32 = 11;
pub const DEBUG_NAME: u32 = 12;
pub const TEST_ALTERNATE_SHADER: u32 = 0x8000;
pub const TEST_COMPILE_REPORT: u32 = 0x8003;

pub const STRIP_REFLECTION_DATA: u32 = 1;
pub const STRIP_DEBUG_INFO: u32 = 2;
pub const STRIP_TEST_BLOBS: u32 = 4;
pub const STRIP_PRIVATE_DATA: u32 = 8;
pub const STRIP_ROOT_SIGNATURE: u32 = 0x10;

const INPUT_TAGS: &[&[u8; 4]] = &[b"ISGN", b"ISG1"];
const OUTPUT_TAGS: &[&[u8; 4]] = &[b"OSGN", b"OSG1", b"OSG5"];
const PATCH_TAGS: &[&[u8; 4]] = &[b"PCSG", b"PSG1"];

/// What a container that does not parse returns: d3dcompiler_46 and later say
/// D3DERR_INVALIDCALL, d3dcompiler_43 E_FAIL (blob.c and reflection.c).
#[must_use]
pub fn bad_container(ver: u32) -> i32 {
    if ver >= 46 {
        D3DERR_INVALIDCALL
    } else {
        E_FAIL
    }
}

/// The container of `data` after the common argument checks (null or shorter than a header:
/// D3DERR_INVALIDCALL in every version), or the HRESULT to return.
pub fn chunks(ver: u32, data: Option<&[u8]>) -> Result<Vec<Chunk<'_>>, i32> {
    let data = data.ok_or(D3DERR_INVALIDCALL)?;
    if data.len() < HEADER {
        return Err(D3DERR_INVALIDCALL);
    }
    container::parse(data).ok_or(bad_container(ver))
}

fn valid_part(ver: u32, part: u32) -> bool {
    match part {
        INPUT_SIGNATURE..=XNA_SHADER => true,
        // PDB, private data, root signature and debug name came with d3dcompiler_44+
        PDB..=DEBUG_NAME => ver >= 46,
        TEST_ALTERNATE_SHADER..=TEST_COMPILE_REPORT => true,
        _ => false,
    }
}

/// D3DGetBlobPart: a signature part is a new container of its chunks, any other part the raw
/// chunk payload.
pub fn get_part(ver: u32, data: Option<&[u8]>, part: u32, flags: u32) -> Result<Vec<u8>, i32> {
    if data.is_none_or(|d| d.len() < HEADER) || flags != 0 || !valid_part(ver, part) {
        return Err(D3DERR_INVALIDCALL);
    }
    let chunks = chunks(ver, data)?;
    let sig = |sets: &[&[&[u8; 4]]]| -> Result<Vec<u8>, i32> {
        let found: Option<Vec<Chunk<'_>>> = sets
            .iter()
            .map(|tags| container::find(&chunks, tags))
            .collect();
        found.map(|f| container::build(&f)).ok_or(E_FAIL)
    };
    let raw = |tag: &[u8; 4]| -> Result<Vec<u8>, i32> {
        container::find(&chunks, &[tag])
            .map(|c| c.data.to_vec())
            .ok_or(E_FAIL)
    };
    match part {
        INPUT_SIGNATURE => sig(&[INPUT_TAGS]),
        OUTPUT_SIGNATURE => sig(&[OUTPUT_TAGS]),
        INPUT_AND_OUTPUT_SIGNATURE => sig(&[INPUT_TAGS, OUTPUT_TAGS]),
        PATCH_CONSTANT_SIGNATURE => sig(&[PATCH_TAGS]),
        ALL_SIGNATURE => sig(&[INPUT_TAGS, OUTPUT_TAGS, PATCH_TAGS]),
        DEBUG_INFO => raw(b"SDBG"),
        LEGACY_SHADER => raw(b"Aon9"),
        XNA_PREPASS_SHADER => raw(b"XNAP"),
        XNA_SHADER => raw(b"XNAS"),
        PDB => raw(b"SPDB"),
        PRIVATE_DATA => raw(b"PRIV"),
        ROOT_SIGNATURE => raw(b"RTS0"),
        DEBUG_NAME => raw(b"ILDN"),
        // the test parts' chunks are internal to Microsoft's test builds: never present
        _ => Err(E_FAIL),
    }
}

/// D3DStripShader: the container without the chunks `flags` names (unknown flags ignored).
pub fn strip(ver: u32, data: Option<&[u8]>, flags: u32) -> Result<Vec<u8>, i32> {
    let chunks = chunks(ver, data)?;
    let drop = |tag: &[u8; 4]| -> bool {
        (flags & STRIP_REFLECTION_DATA != 0 && matches!(tag, b"RDEF" | b"STAT"))
            || (flags & STRIP_DEBUG_INFO != 0 && matches!(tag, b"SDBG" | b"SPDB"))
            || (flags & STRIP_PRIVATE_DATA != 0 && tag == b"PRIV")
            || (flags & STRIP_ROOT_SIGNATURE != 0 && tag == b"RTS0")
    };
    let kept: Vec<Chunk<'_>> = chunks.into_iter().filter(|c| !drop(&c.tag)).collect();
    Ok(container::build(&kept))
}

/// D3DSetBlobPart: only private data can be set (Microsoft's documentation); it replaces any
/// PRIV chunk and goes last.
pub fn set_part(
    ver: u32,
    data: Option<&[u8]>,
    part: u32,
    flags: u32,
    part_data: Option<&[u8]>,
) -> Result<Vec<u8>, i32> {
    if flags != 0 {
        return Err(D3DERR_INVALIDCALL);
    }
    let chunks = chunks(ver, data)?;
    if part != PRIVATE_DATA {
        return Err(E_NOTIMPL);
    }
    let part_data = part_data.ok_or(D3DERR_INVALIDCALL)?;
    let mut kept: Vec<Chunk<'_>> = chunks.into_iter().filter(|c| &c.tag != b"PRIV").collect();
    kept.push(Chunk {
        tag: *b"PRIV",
        data: part_data,
    });
    Ok(container::build(&kept))
}

#[cfg(test)]
mod tests;
