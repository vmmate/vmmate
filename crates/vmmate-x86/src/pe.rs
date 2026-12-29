//! Map an x86-64 PE image into guest memory for the emulator (phase-1 milestone and tests).
//!
//! Parsing, layout and relocation come from `vmmate-pe`; this module only places the image in
//! (identity-mapped) guest memory, binds imports through a caller-supplied resolver (in the
//! product the resolved addresses are native thunks registered as emulator exits) and looks
//! up exports. The real loader is Wine's (lane A); this is the same contract in miniature.

use vmmate_pe::exports::{Export, Exports};
use vmmate_pe::image::machine;
use vmmate_pe::imports::{ImportRef, Imports};
use vmmate_pe::{Pe, map, reloc};

/// An image mapped read/write at `base` (unmapped on drop).
pub struct Image {
    pub base: u64,
    pub size: usize,
    pub entry: u64,
    exports: Vec<(Vec<u8>, u64)>,
}

/// One import to bind: (DLL name, symbol).
#[derive(Debug)]
pub enum Import<'a> {
    Name(&'a [u8], &'a [u8]),
    Ordinal(&'a [u8], u16),
}

const MAX_IMAGE: u32 = 256 << 20;

impl Image {
    /// Load `file` (an x86-64 PE). `resolve` returns the address an import binds to.
    pub fn load(
        file: &[u8],
        mut resolve: impl FnMut(Import) -> Option<u64>,
    ) -> Result<Image, String> {
        let pe = Pe::parse(file).map_err(|e| format!("{e:?}"))?;
        if pe.machine != machine::AMD64 {
            return Err(format!("machine {:#x} is not AMD64", pe.machine));
        }
        let mut img = map::map_image(&pe, MAX_IMAGE).map_err(|e| format!("{e:?}"))?;
        let size = img.len().next_multiple_of(0x4000);
        // SAFETY: fresh anonymous mapping, owned by the returned Image.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err("mmap failed".into());
        }
        let base = p as u64;
        // Owns the mapping from here on: early returns unmap it.
        let mut image = Image {
            base,
            size,
            entry: 0,
            exports: Vec::new(),
        };
        reloc::relocate(&pe, &mut img, base).map_err(|e| format!("{e:?}"))?;
        // Imports: IAT slots get the resolver's addresses.
        for dll in Imports::new(&pe) {
            let dll = dll.map_err(|e| format!("{e:?}"))?;
            for t in dll.thunks(&pe) {
                let t = t.map_err(|e| format!("{e:?}"))?;
                let what = match t.what {
                    ImportRef::Name { name, .. } => Import::Name(dll.dll, name),
                    ImportRef::Ordinal(o) => Import::Ordinal(dll.dll, o),
                };
                let desc = format!("{what:?}");
                let addr = resolve(what).ok_or_else(|| format!("unresolved import {desc}"))?;
                let at = t.iat_rva as usize;
                img.get_mut(at..at + 8)
                    .ok_or("IAT out of range")?
                    .copy_from_slice(&addr.to_le_bytes());
            }
        }
        // SAFETY: `img` fits in our mapping.
        unsafe { std::ptr::copy_nonoverlapping(img.as_ptr(), base as *mut u8, img.len()) };
        let mut exports = Vec::new();
        if let Some(ex) = Exports::new(&pe).map_err(|e| format!("{e:?}"))? {
            for e in ex.iter_named() {
                let (name, export) = e.map_err(|e| format!("{e:?}"))?;
                if let Some(Export::Rva(rva)) = export {
                    exports.push((name.to_vec(), base + rva as u64));
                }
            }
        }
        image.entry = base + pe.entry_point as u64;
        image.exports = exports;
        Ok(image)
    }

    /// Address of the export `name`.
    pub fn export(&self, name: &str) -> Option<u64> {
        self.exports
            .iter()
            .find(|(n, _)| n == name.as_bytes())
            .map(|e| e.1)
    }

    pub fn exports(&self) -> impl Iterator<Item = (&[u8], u64)> {
        self.exports.iter().map(|(n, a)| (n.as_slice(), *a))
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: unmapping the image's own mapping.
        unsafe { libc::munmap(self.base as *mut libc::c_void, self.size) };
    }
}
