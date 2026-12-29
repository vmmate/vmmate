//! 32-bit top-down BMP writer, shared by vmmate-helper and vmmate-capture.dll.

/// BMP file: 14-byte file header + 40-byte info header + 32-bit top-down BGRA pixels.
pub fn bmp(w: i32, h: i32, bgra: &[u8]) -> Vec<u8> {
    let data_off = 14 + 40;
    let size = data_off + bgra.len();
    let mut v = Vec::with_capacity(size);
    v.extend_from_slice(b"BM");
    v.extend_from_slice(&(size as u32).to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&(data_off as u32).to_le_bytes());
    v.extend_from_slice(&40u32.to_le_bytes());
    v.extend_from_slice(&w.to_le_bytes());
    v.extend_from_slice(&(-h).to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&32u16.to_le_bytes());
    v.extend_from_slice(&[0u8; 24]);
    v.extend_from_slice(bgra);
    v
}
