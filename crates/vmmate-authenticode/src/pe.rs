//! The PE side of Authenticode: where the certificate table is, that nothing follows it, and
//! the image digest (the file without its checksum, its certificate-table entry and the table).
//!
//! The digest covers every other byte of the file in order. Windows hashes the headers, then
//! the sections in file order, then the data after the last section; for a file whose sections
//! leave no gaps (every linker's and signtool's output, SteamSetup.exe included) that is the same
//! byte string, and for one with gaps this digest also covers the gaps, so it is never weaker.

use crate::Error;

/// `WIN_CERTIFICATE` revision 2.0 and type PKCS#7 SignedData.
const WIN_CERT_REVISION_2_0: u16 = 0x0200;
const WIN_CERT_TYPE_PKCS_SIGNED_DATA: u16 = 0x0002;
/// The certificate table is data directory entry 4.
const SECURITY_DIRECTORY: usize = 4;

/// Where the signature sits in a PE file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// File offset of the optional header's CheckSum field (4 bytes).
    pub checksum: usize,
    /// File offset of the certificate table's data directory entry (8 bytes).
    pub security_entry: usize,
    /// File offset and size of the certificate table (the file's last bytes).
    pub table: usize,
    pub table_len: usize,
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// The layout of a signed PE file. Refused: not a PE file, no certificate table, a table that is
/// not exactly the file's tail (data after it, or before its end), more than one certificate, a
/// certificate that is not PKCS#7 SignedData.
pub fn layout(file: &[u8]) -> Result<Layout, Error> {
    let not_pe = || Error::NotPe;
    if file.get(..2) != Some(b"MZ") {
        return Err(not_pe());
    }
    let pe = u32_at(file, 0x3c).ok_or_else(not_pe)? as usize;
    if file.get(pe..pe.checked_add(4).ok_or_else(not_pe)?) != Some(b"PE\0\0") {
        return Err(not_pe());
    }
    let coff = pe + 4;
    let opt_size = usize::from(u16_at(file, coff + 16).ok_or_else(not_pe)?);
    let opt = coff + 20;
    let (rva_count_at, dirs) = match u16_at(file, opt).ok_or_else(not_pe)? {
        0x10b => (opt + 92, opt + 96),
        0x20b => (opt + 108, opt + 112),
        _ => return Err(not_pe()),
    };
    let rva_count = u32_at(file, rva_count_at).ok_or_else(not_pe)? as usize;
    let security_entry = dirs + 8 * SECURITY_DIRECTORY;
    if rva_count <= SECURITY_DIRECTORY
        || security_entry + 8 > opt + opt_size
        || security_entry + 8 > file.len()
    {
        return Err(Error::NotSigned);
    }
    let table = u32_at(file, security_entry).ok_or_else(not_pe)? as usize;
    let table_len = u32_at(file, security_entry + 4).ok_or_else(not_pe)? as usize;
    if table == 0 || table_len == 0 {
        return Err(Error::NotSigned);
    }
    if table < security_entry + 8 || !table.is_multiple_of(8) {
        return Err(Error::Malformed("certificate table position"));
    }
    match table.checked_add(table_len) {
        Some(end) if end == file.len() => {}
        Some(end) if end < file.len() => return Err(Error::DataAfterCertificateTable),
        _ => {
            return Err(Error::Malformed(
                "certificate table past the end of the file",
            ));
        }
    }
    Ok(Layout {
        checksum: opt + 64,
        security_entry,
        table,
        table_len,
    })
}

/// The table's one PKCS#7 SignedData. The table holds exactly one `WIN_CERTIFICATE` (its length
/// rounded up to 8 is the table's), and inside it only zero bytes may follow the DER value: data
/// hidden there would not be covered by the digest (CVE-2013-3900).
pub fn signature<'a>(file: &'a [u8], l: &Layout) -> Result<&'a [u8], Error> {
    let t = &file[l.table..l.table + l.table_len];
    let len = u32_at(t, 0).ok_or(Error::Malformed("WIN_CERTIFICATE"))? as usize;
    if u16_at(t, 4) != Some(WIN_CERT_REVISION_2_0)
        || u16_at(t, 6) != Some(WIN_CERT_TYPE_PKCS_SIGNED_DATA)
    {
        return Err(Error::Malformed("WIN_CERTIFICATE type"));
    }
    if len < 8 || len > t.len() || len.next_multiple_of(8) != t.len() {
        return Err(Error::DataAfterCertificateTable);
    }
    let blob = &t[8..len];
    let mut r = crate::der::Reader::new(blob);
    let v = r.expect(crate::der::SEQUENCE, "PKCS#7 ContentInfo")?;
    if r.rest().iter().any(|&b| b != 0) || t[len..].iter().any(|&b| b != 0) {
        return Err(Error::DataAfterCertificateTable);
    }
    Ok(v.raw)
}

/// The image digest with `alg`.
pub fn digest(file: &[u8], l: &Layout, alg: vmmate_crypto::hash::Alg) -> Vec<u8> {
    let mut h = vmmate_crypto::hash::Hasher::new(alg);
    h.update(&file[..l.checksum]);
    h.update(&file[l.checksum + 4..l.security_entry]);
    h.update(&file[l.security_entry + 8..l.table]);
    h.finish()[..alg.output_len()].to_vec()
}
