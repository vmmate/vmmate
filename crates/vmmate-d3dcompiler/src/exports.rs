//! The export table and its ABI glue. Every export serves Rust only when `VMMATE_D3DCOMPILER=1`
//! ([`crate::enabled`]) and declines to Wine's copy (`d3dcompiler_<n>_wine.dll`) otherwise.
//! Kill switch per export: `VMMATE_D3DCOMPILER_<n>_WINE` (vmmate-modrt). D3DCompile*, D3DAssemble,
//! D3DDisassemble* and the stubs this crate does not serve are not here: the front forwards
//! them to Wine's copy. The families share no hidden state: blobs and reflection objects are
//! plain COM objects either side can consume through their vtables.

#![allow(
    clippy::missing_safety_doc,
    reason = "each export's contract is its Win32 contract"
)]
#![allow(non_snake_case, reason = "Windows API names")]

use crate::com::Guid;
use core::ffi::{c_char, c_void};

macro_rules! d3dc_exports {
    ($name:literal; $($extra:tt)*) => {
        vmmate_modrt::exports! {
            module D3DCOMPILER = $name;
            fn D3DCreateBlob(size: usize, out: *mut *mut c_void) -> i32 => imp::create_blob;
            fn D3DGetBlobPart(data: *const c_void, size: usize, part: u32, flags: u32, out: *mut *mut c_void) -> i32
                => imp::get_blob_part;
            fn D3DGetDebugInfo(data: *const c_void, size: usize, out: *mut *mut c_void) -> i32 => imp::get_debug_info;
            fn D3DGetInputSignatureBlob(data: *const c_void, size: usize, out: *mut *mut c_void) -> i32
                => imp::get_input_signature;
            fn D3DGetOutputSignatureBlob(data: *const c_void, size: usize, out: *mut *mut c_void) -> i32
                => imp::get_output_signature;
            fn D3DGetInputAndOutputSignatureBlob(data: *const c_void, size: usize, out: *mut *mut c_void) -> i32
                => imp::get_input_and_output_signature;
            fn D3DStripShader(data: *const c_void, size: usize, flags: u32, out: *mut *mut c_void) -> i32
                => imp::strip_shader;
            fn D3DReflect(data: *const c_void, size: usize, riid: *const Guid, out: *mut *mut c_void) -> i32
                => imp::reflect;
            fn D3DPreprocess(data: *const c_void, size: usize, filename: *const c_char, defines: *const c_void,
                include: *mut c_void, out: *mut *mut c_void, errors: *mut *mut c_void) -> i32 => imp::preprocess;
            fn D3DCompressShaders(count: u32, shaders: *const c_void, flags: u32, out: *mut *mut c_void) -> i32
                => imp::compress_shaders;
            fn D3DDecompressShaders(data: *const c_void, size: usize, count: u32, start: u32, indices: *const u32,
                flags: u32, shaders: *mut *mut c_void, total: *mut u32) -> i32 => imp::decompress_shaders;
            fn D3DCompile(data: *const c_void, size: usize, name: *const c_char, defines: *const c_void,
                include: *mut c_void, entry: *const c_char, target: *const c_char, flags1: u32, flags2: u32,
                code: *mut *mut c_void, errors: *mut *mut c_void) -> i32 => imp::compile;
            fn D3DAssemble(data: *const c_void, size: usize, name: *const c_char, defines: *const c_void,
                include: *mut c_void, flags: u32, shader: *mut *mut c_void, errors: *mut *mut c_void) -> i32
                => imp::assemble;
            fn D3DDisassemble(data: *const c_void, size: usize, flags: u32, comments: *const c_char,
                out: *mut *mut c_void) -> i32 => imp::disassemble;
            $($extra)*
        }
    };
}

#[cfg(d3dc_module = "d3dcompiler_43")]
d3dc_exports!("d3dcompiler_43";);

#[allow(unused_macros, reason = "d3dcompiler_43 builds use only d3dc_exports")]
macro_rules! d3dc_exports_46 {
    ($name:literal) => {
        d3dc_exports!($name;
            fn D3DSetBlobPart(data: *const c_void, size: usize, part: u32, flags: u32, part_data: *const c_void,
                part_size: usize, out: *mut *mut c_void) -> i32 => imp::set_blob_part;
            fn D3DReadFileToBlob(path: *const u16, out: *mut *mut c_void) -> i32 => imp::read_file_to_blob;
            fn D3DWriteBlobToFile(blob: *mut c_void, path: *const u16, overwrite: i32) -> i32 => imp::write_blob_to_file;
            fn D3DCompile2(data: *const c_void, size: usize, name: *const c_char, defines: *const c_void,
                include: *mut c_void, entry: *const c_char, target: *const c_char, flags1: u32, flags2: u32,
                secondary_flags: u32, secondary: *const c_void, secondary_size: usize, code: *mut *mut c_void,
                errors: *mut *mut c_void) -> i32 => imp::compile2;
            fn D3DCompileFromFile(path: *const u16, defines: *const c_void, include: *mut c_void,
                entry: *const c_char, target: *const c_char, flags1: u32, flags2: u32, code: *mut *mut c_void,
                errors: *mut *mut c_void) -> i32 => imp::compile_from_file;
        );
    };
}

#[cfg(d3dc_module = "d3dcompiler_46")]
d3dc_exports_46!("d3dcompiler_46");
#[cfg(d3dc_module = "d3dcompiler_47")]
d3dc_exports_46!("d3dcompiler_47");

#[allow(clippy::too_many_arguments, reason = "the exports' Win32 signatures")]
mod imp {
    use crate::blob::ForeignBlob;
    use crate::cache::key::Kind;
    use crate::com::{D3DERR_INVALIDCALL, E_FAIL, Guid, S_OK};
    use crate::compile::Call;
    use crate::{VERSION, api, enabled, parts};
    use core::ffi::{c_char, c_void};

    /// `size` bytes at `p`, or None for a null pointer.
    ///
    /// # Safety
    /// `p` is null or points to `size` readable bytes (the caller's contract).
    unsafe fn bytes<'a>(p: *const c_void, size: usize) -> Option<&'a [u8]> {
        match (p.is_null(), size) {
            (true, _) => None,
            (false, 0) => Some(&[]),
            // SAFETY: by contract.
            (false, n) => Some(unsafe { core::slice::from_raw_parts(p.cast::<u8>(), n) }),
        }
    }

    /// Stores a new blob of `r`'s bytes in `*out`, or returns the error (`*out` untouched).
    ///
    /// # Safety
    /// `out` is writable.
    unsafe fn give(out: *mut *mut c_void, r: Result<Vec<u8>, i32>) -> i32 {
        match r.and_then(|b| api::blob(&b)) {
            Ok(b) => {
                // SAFETY: by contract.
                unsafe { *out = b.cast() };
                S_OK
            }
            Err(hr) => hr,
        }
    }

    pub unsafe fn create_blob(size: usize, out: *mut *mut c_void) -> Option<i32> {
        if !enabled() {
            return None;
        }
        if out.is_null() {
            return Some(D3DERR_INVALIDCALL);
        }
        // straight into the blob: a huge size is E_OUTOFMEMORY, never an aborting allocation
        Some(match crate::blob::Blob::new(size) {
            Some(b) => {
                // SAFETY: out checked non-null; the caller's out pointer.
                unsafe { *out = b.cast() };
                S_OK
            }
            None => crate::com::E_OUTOFMEMORY,
        })
    }

    pub unsafe fn get_blob_part(
        data: *const c_void,
        size: usize,
        part: u32,
        flags: u32,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        if !enabled() {
            return None;
        }
        if out.is_null() {
            return Some(D3DERR_INVALIDCALL);
        }
        // SAFETY: the caller's data of size bytes; out checked.
        Some(unsafe {
            give(
                out,
                parts::get_part(VERSION, bytes(data, size), part, flags),
            )
        })
    }

    unsafe fn part_getter(
        data: *const c_void,
        size: usize,
        part: u32,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        // SAFETY: as get_blob_part.
        unsafe { get_blob_part(data, size, part, 0, out) }
    }

    pub unsafe fn get_debug_info(
        data: *const c_void,
        size: usize,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        // SAFETY: as get_blob_part.
        unsafe { part_getter(data, size, parts::DEBUG_INFO, out) }
    }

    pub unsafe fn get_input_signature(
        data: *const c_void,
        size: usize,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        // SAFETY: as get_blob_part.
        unsafe { part_getter(data, size, parts::INPUT_SIGNATURE, out) }
    }

    pub unsafe fn get_output_signature(
        data: *const c_void,
        size: usize,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        // SAFETY: as get_blob_part.
        unsafe { part_getter(data, size, parts::OUTPUT_SIGNATURE, out) }
    }

    pub unsafe fn get_input_and_output_signature(
        data: *const c_void,
        size: usize,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        // SAFETY: as get_blob_part.
        unsafe { part_getter(data, size, parts::INPUT_AND_OUTPUT_SIGNATURE, out) }
    }

    pub unsafe fn strip_shader(
        data: *const c_void,
        size: usize,
        flags: u32,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        if !enabled() {
            return None;
        }
        if out.is_null() {
            return Some(E_FAIL);
        }
        // SAFETY: the caller's data; out checked.
        Some(unsafe { give(out, parts::strip(VERSION, bytes(data, size), flags)) })
    }

    #[allow(dead_code, reason = "exported by d3dcompiler_46 and _47 only")]
    pub unsafe fn set_blob_part(
        data: *const c_void,
        size: usize,
        part: u32,
        flags: u32,
        part_data: *const c_void,
        part_size: usize,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        if !enabled() {
            return None;
        }
        if out.is_null() {
            return Some(D3DERR_INVALIDCALL);
        }
        // SAFETY: the caller's buffers; out checked.
        Some(unsafe {
            give(
                out,
                parts::set_part(
                    VERSION,
                    bytes(data, size),
                    part,
                    flags,
                    bytes(part_data, part_size),
                ),
            )
        })
    }

    pub unsafe fn reflect(
        data: *const c_void,
        size: usize,
        riid: *const Guid,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        if !enabled() {
            return None;
        }
        // SAFETY: the caller's data and IID.
        let r = api::reflect(VERSION, unsafe { bytes(data, size) }, unsafe {
            crate::com::guid(riid)
        });
        Some(match r {
            Ok(obj) if out.is_null() => {
                // SAFETY: the object D3DReflect just made, never handed out (it leaked)
                drop(unsafe { Box::from_raw(obj) });
                D3DERR_INVALIDCALL
            }
            Ok(obj) => {
                // SAFETY: out checked non-null.
                unsafe { *out = obj.cast() };
                S_OK
            }
            Err(hr) => hr,
        })
    }

    pub unsafe fn preprocess(
        data: *const c_void,
        size: usize,
        filename: *const c_char,
        defines: *const c_void,
        include: *mut c_void,
        out: *mut *mut c_void,
        errors: *mut *mut c_void,
    ) -> Option<i32> {
        if !enabled() {
            return None;
        }
        // SAFETY: the caller's arguments under D3DPreprocess's contract.
        unsafe { crate::preprocess::export(data, size, filename, defines, include, out, errors) }
    }

    pub unsafe fn compress_shaders(
        count: u32,
        shaders: *const c_void,
        flags: u32,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        if !enabled() {
            return None;
        }
        // SAFETY: the caller's arguments under D3DCompressShaders's contract.
        unsafe { crate::compress::export_compress(count, shaders, flags, out) }
    }

    pub unsafe fn decompress_shaders(
        data: *const c_void,
        size: usize,
        count: u32,
        start: u32,
        indices: *const u32,
        flags: u32,
        shaders: *mut *mut c_void,
        total: *mut u32,
    ) -> Option<i32> {
        if !enabled() {
            return None;
        }
        // SAFETY: the caller's arguments under D3DDecompressShaders's contract.
        unsafe {
            crate::compress::export_decompress(
                bytes(data, size),
                count,
                start,
                indices,
                flags,
                shaders,
                total,
            )
        }
    }

    pub unsafe fn compile(
        data: *const c_void,
        size: usize,
        name: *const c_char,
        defines: *const c_void,
        include: *mut c_void,
        entry: *const c_char,
        target: *const c_char,
        flags1: u32,
        flags2: u32,
        code: *mut *mut c_void,
        errors: *mut *mut c_void,
    ) -> Option<i32> {
        if !crate::cache::enabled() {
            return None;
        }
        let c = Call {
            kind: Kind::Compile,
            data,
            size,
            name,
            defines,
            include,
            entry,
            target,
            flags1,
            flags2,
            secondary_flags: 0,
            secondary: None,
            code,
            errors,
            file: None,
        };
        // SAFETY: D3DCompile's arguments.
        unsafe { crate::compile::serve(&c) }
    }

    #[allow(dead_code, reason = "exported by d3dcompiler_46 and _47 only")]
    pub unsafe fn compile2(
        data: *const c_void,
        size: usize,
        name: *const c_char,
        defines: *const c_void,
        include: *mut c_void,
        entry: *const c_char,
        target: *const c_char,
        flags1: u32,
        flags2: u32,
        secondary_flags: u32,
        secondary: *const c_void,
        secondary_size: usize,
        code: *mut *mut c_void,
        errors: *mut *mut c_void,
    ) -> Option<i32> {
        if !crate::cache::enabled() {
            return None;
        }
        if secondary.is_null() && secondary_size != 0 {
            return None;
        }
        let c = Call {
            kind: Kind::Compile,
            data,
            size,
            name,
            defines,
            include,
            entry,
            target,
            flags1,
            flags2,
            secondary_flags,
            // SAFETY: `secondary_size` bytes at `secondary` by contract.
            secondary: unsafe { bytes(secondary, secondary_size) },
            code,
            errors,
            file: None,
        };
        // SAFETY: D3DCompile2's arguments.
        unsafe { crate::compile::serve(&c) }
    }

    #[allow(dead_code, reason = "exported by d3dcompiler_46 and _47 only")]
    pub unsafe fn compile_from_file(
        path: *const u16,
        defines: *const c_void,
        include: *mut c_void,
        entry: *const c_char,
        target: *const c_char,
        flags1: u32,
        flags2: u32,
        code: *mut *mut c_void,
        errors: *mut *mut c_void,
    ) -> Option<i32> {
        if !crate::cache::enabled() {
            return None;
        }
        // SAFETY: the caller's path.
        let path = unsafe { wpath(path) }?;
        // a name the backend would see differently (CP_ACP) or a file we cannot read: the
        // backend's own D3DCompileFromFile answers
        let name = path.to_str().filter(|s| s.is_ascii())?;
        let mut cname = name.as_bytes().to_vec();
        cname.push(0);
        let data = std::fs::read(&path).ok()?;
        let c = Call {
            kind: Kind::Compile,
            data: data.as_ptr().cast(),
            size: data.len(),
            name: cname.as_ptr().cast(),
            defines,
            include,
            entry,
            target,
            flags1,
            flags2,
            secondary_flags: 0,
            secondary: None,
            code,
            errors,
            file: Some(&path),
        };
        // SAFETY: D3DCompileFromFile's arguments, with the file's bytes as the source.
        unsafe { crate::compile::serve(&c) }
    }

    pub unsafe fn assemble(
        data: *const c_void,
        size: usize,
        name: *const c_char,
        defines: *const c_void,
        include: *mut c_void,
        flags: u32,
        shader: *mut *mut c_void,
        errors: *mut *mut c_void,
    ) -> Option<i32> {
        if !crate::cache::enabled() {
            return None;
        }
        let c = Call {
            kind: Kind::Assemble,
            data,
            size,
            name,
            defines,
            include,
            entry: core::ptr::null(),
            target: core::ptr::null(),
            flags1: flags,
            flags2: 0,
            secondary_flags: 0,
            secondary: None,
            code: shader,
            errors,
            file: None,
        };
        // SAFETY: D3DAssemble's arguments.
        unsafe { crate::compile::serve(&c) }
    }

    pub unsafe fn disassemble(
        data: *const c_void,
        size: usize,
        flags: u32,
        comments: *const c_char,
        out: *mut *mut c_void,
    ) -> Option<i32> {
        if !crate::cache::enabled() || out.is_null() || flags != 0 || !comments.is_null() {
            return None;
        }
        if !crate::compile::backend::get()
            .is_some_and(|(b, _)| b.which == crate::compile::backend::Which::Wine)
        {
            return None;
        }
        // SAFETY: `size` bytes at `data` by contract.
        let text = crate::disasm::disassemble(unsafe { bytes(data, size) }?)?;
        // SAFETY: out checked.
        let hr = unsafe { give(out, Ok(text)) };
        crate::cache::Stats::report();
        Some(hr)
    }

    /// A NUL-terminated wide path as a PathBuf (Windows only; None for null).
    #[allow(dead_code, reason = "exported by d3dcompiler_46 and _47 only")]
    unsafe fn wpath(p: *const u16) -> Option<std::path::PathBuf> {
        if p.is_null() {
            return None;
        }
        let mut n = 0;
        // SAFETY: a NUL-terminated wide string by contract.
        while unsafe { *p.add(n) } != 0 {
            n += 1;
        }
        // SAFETY: n units read above.
        let w = unsafe { core::slice::from_raw_parts(p, n) };
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            Some(std::ffi::OsString::from_wide(w).into())
        }
        #[cfg(not(windows))]
        Some(String::from_utf16_lossy(w).into())
    }

    #[allow(dead_code, reason = "exported by d3dcompiler_46 and _47 only")]
    pub unsafe fn read_file_to_blob(path: *const u16, out: *mut *mut c_void) -> Option<i32> {
        if !enabled() {
            return None;
        }
        // SAFETY: the caller's path.
        let Some(path) = (unsafe { wpath(path) }) else {
            return Some(crate::com::E_INVALIDARG);
        };
        let data = match api::read_file(&path) {
            Ok(d) => d,
            Err(hr) => return Some(hr),
        };
        if out.is_null() {
            return Some(crate::com::E_INVALIDARG);
        }
        // SAFETY: out checked.
        Some(unsafe { give(out, Ok(data)) })
    }

    #[allow(dead_code, reason = "exported by d3dcompiler_46 and _47 only")]
    pub unsafe fn write_blob_to_file(
        blob: *mut c_void,
        path: *const u16,
        overwrite: i32,
    ) -> Option<i32> {
        if !enabled() {
            return None;
        }
        // SAFETY: the caller's blob (an ID3DBlob or null) and path.
        let (Some(b), Some(path)) = (
            unsafe { crate::blob::foreign_bytes(blob.cast::<ForeignBlob>()) },
            unsafe { wpath(path) },
        ) else {
            return Some(crate::com::E_INVALIDARG);
        };
        Some(api::write_file(&path, b, overwrite != 0).map_or_else(|hr| hr, |()| S_OK))
    }
}
