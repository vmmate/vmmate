// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! APP1 (Exif) reader, as Wine master's load_app1_metadata_internal: "Exif\0\0", a TIFF header
//! whose byte order the nested readers take, and one item (schema VT_EMPTY, id VT_UI2 0) whose
//! value is IFD0's reader; offsets count from the TIFF header.

use super::{Budget, Error, Format, Item, Reader, Value, ifd};

pub(crate) fn read(b: &[u8], budget: &mut Budget) -> Result<Reader, Error> {
    budget.bad_header = true;
    let h = b.get(..14).ok_or(Error::Corrupt)?;
    if &h[..6] != b"Exif\0\0" {
        return Err(Error::Corrupt);
    }
    let le = match &h[6..8] {
        b"II" => true,
        b"MM" => false,
        _ => return Err(Error::Corrupt),
    };
    let (marker, ifd0) = if le {
        (
            u16::from_le_bytes([h[8], h[9]]),
            u32::from_le_bytes([h[10], h[11], h[12], h[13]]),
        )
    } else {
        (
            u16::from_be_bytes([h[8], h[9]]),
            u32::from_be_bytes([h[10], h[11], h[12], h[13]]),
        )
    };
    if marker != 0x2a {
        return Err(Error::Corrupt);
    }
    budget.bad_header = false;
    let ifd = ifd::read(Format::Ifd, &b[6..], u64::from(ifd0), le, budget)?;
    Ok(Reader {
        format: Format::App1,
        items: vec![Item {
            schema: Value::Empty,
            id: Value::U2(0),
            value: Value::Reader(std::sync::Arc::new(ifd)),
        }],
    })
}
