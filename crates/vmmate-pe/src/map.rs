//! Host-side image mapping: lay a PE file out by RVA, as the NT image mapper does.
//!
//! This is the "Map" step of a load plan done in memory (tests, the validator/prelinker in
//! phase 2). The runtime's own mapper will use file-backed views; the layout rules are the same.

use crate::error::{Error, Result};
use crate::image::{Layout, Pe};

/// Map `pe` (a [`Layout::File`] image) into a zeroed buffer of `SizeOfImage` bytes:
/// headers, then each section's file-backed bytes at its RVA (the rest stays zero-filled).
/// `max_size` bounds the allocation (untrusted `SizeOfImage`).
pub fn map_image(pe: &Pe<'_>, max_size: u32) -> Result<Vec<u8>> {
    if pe.layout() != Layout::File {
        return Err(Error::Malformed("map_image wants a file layout"));
    }
    if pe.size_of_image > max_size {
        return Err(Error::Limit("SizeOfImage"));
    }
    let data = pe.data();
    let mut img = vec![0u8; pe.size_of_image as usize];
    if pe.section_alignment < 0x1000 {
        // Low-alignment images map the file 1:1.
        let n = data.len().min(img.len());
        img[..n].copy_from_slice(&data[..n]);
        return Ok(img);
    }
    let hdr = (pe.size_of_headers as usize).min(data.len()).min(img.len());
    img[..hdr].copy_from_slice(&data[..hdr]);
    for s in pe.sections() {
        let (ptr, avail) = pe.raw_extent(s);
        let va = s.virtual_address as usize;
        let n = avail.min(img.len().saturating_sub(va));
        let src = data
            .get(ptr..ptr + n)
            .ok_or(Error::Truncated("section raw data"))?;
        img[va..va + n].copy_from_slice(src);
    }
    Ok(img)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::testpe;

    #[test]
    fn maps_sections_by_rva() {
        let b = testpe::build(true, true, &[], b"abc");
        let pe = Pe::parse(&b).unwrap();
        let img = map_image(&pe, 1 << 20).unwrap();
        assert_eq!(img.len(), pe.size_of_image as usize);
        assert_eq!(&img[0x1000..0x1003], b"abc");
        let m = Pe::parse_mapped(&img).unwrap();
        assert_eq!(m.cstr_at(0x1000, 8, "t"), Ok(&b"abc"[..]));
        assert_eq!(
            map_image(&pe, 0x100).unwrap_err(),
            Error::Limit("SizeOfImage")
        );
    }
}
