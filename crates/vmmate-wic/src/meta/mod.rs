// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Metadata readers: bytes in, the items an IWICMetadataReader serves out (schema, id, value as
//! PROPVARIANTs), portable and host-tested; the COM layer wraps a `Reader` per block.
//! IFD/Exif/GPS/Interop and App1 follow Wine's metadatahandler.c (master: Wine 9.0 has only the
//! IFD reader; neither has an Interop reader, Windows resolves 0xA005 inside Exif and so do we);
//! XMP (no Wine reader) follows Windows' item model.

pub mod app1;
pub mod ifd;
pub mod xmp;

pub use crate::codec::Error;

use std::collections::HashMap;
use std::sync::Arc;

/// A PROPVARIANT's value, by VARTYPE.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Empty,
    I1(i8),
    U1(u8),
    I2(i16),
    U2(u16),
    I4(i32),
    U4(u32),
    I8(i64),
    U8(u64),
    R4(f32),
    R8(f64),
    /// VT_LPSTR: one char per byte (U+0000-U+00FF), up to the first NUL
    Str(String),
    /// VT_LPWSTR
    WStr(String),
    Blob(Vec<u8>),
    /// VT_VECTOR | the elements' type (all elements of one variant)
    Vector(Vec<Value>),
    /// VT_UNKNOWN: a nested metadata reader (shared by the entries that point at one IFD)
    Reader(Arc<Reader>),
    Bool(bool),
    Filetime(u64),
    Clsid([u8; 16]),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub schema: Value,
    pub id: Value,
    pub value: Value,
}

/// GUID_MetadataFormat* of a reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Ifd,
    Exif,
    Gps,
    Interop,
    App1,
    Xmp,
    /// rdf:Bag, rdf:Seq, rdf:Alt and struct values inside XMP (only as nested readers)
    XmpBag,
    XmpSeq,
    XmpAlt,
    XmpStruct,
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reader {
    pub format: Format,
    pub items: Vec<Item>,
}

/// Bytes one `read` may hold in values (items, vector elements, strings and blobs at their size
/// in memory); above it `Error::TooBig`. Hostile IFDs point many entries at one large range.
pub const MAX_VALUE_BYTES: usize = 64 << 20;

/// `read_at(format, bytes, 0, little_endian)`.
pub fn read(format: Format, bytes: &[u8], little_endian: bool) -> Result<Reader, Error> {
    read_at(format, bytes, 0, little_endian)
}

/// The reader of `format` over a stream holding `bytes`, positioned at `at` (Wine's LoadEx).
/// IFD-family offsets are relative to the stream's start (the TIFF header);
/// `little_endian` is their byte order (WICPersistOptionBigEndian clear), App1 takes its own
/// from its TIFF header. Errors: `Corrupt` for a bad header or a value outside the stream,
/// `TooBig` over MAX_VALUE_BYTES, `Unsupported` for a format only nested readers have, or XMP
/// not in UTF-8.
pub fn read_at(
    format: Format,
    bytes: &[u8],
    at: usize,
    little_endian: bool,
) -> Result<Reader, Error> {
    read_at_ex(format, bytes, at, little_endian).map_err(|f| f.error)
}

/// Why `read_at_ex` failed: the error, and whether Wine reports it as
/// WINCODEC_ERR_BADMETADATAHEADER (an App1 header, an IFD chain, an XMP packet) rather than
/// E_FAIL (an IFD or its values outside the stream).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub error: Error,
    pub bad_header: bool,
}

/// `read_at` with the failure's class.
pub fn read_at_ex(
    format: Format,
    bytes: &[u8],
    at: usize,
    little_endian: bool,
) -> Result<Reader, Failure> {
    let mut budget = Budget {
        left: MAX_VALUE_BYTES,
        bad_header: false,
        nested: HashMap::new(),
    };
    let rest = bytes.get(at..).unwrap_or_default();
    let r = match format {
        Format::Ifd | Format::Exif | Format::Gps | Format::Interop => {
            ifd::read(format, bytes, at as u64, little_endian, &mut budget)
        }
        Format::App1 => app1::read(rest, &mut budget),
        Format::Xmp => xmp::read(rest, &mut budget).inspect_err(|&e| {
            budget.bad_header = e != Error::TooBig;
        }),
        Format::Unknown => budget.bytes(rest).map(|b| Reader {
            format,
            items: vec![Item {
                schema: Value::Empty,
                id: Value::Empty,
                value: Value::Blob(b),
            }],
        }),
        Format::XmpBag | Format::XmpSeq | Format::XmpAlt | Format::XmpStruct => {
            Err(Error::Unsupported)
        }
    };
    r.map_err(|error| Failure {
        error,
        bad_header: budget.bad_header,
    })
}

pub(crate) struct Budget {
    left: usize,
    /// the failure is Wine's WINCODEC_ERR_BADMETADATAHEADER
    pub(crate) bad_header: bool,
    /// nested IFD readers already read, by format and offset (ifd.rs reads each once)
    pub(crate) nested: HashMap<(Format, u64), Arc<Reader>>,
}

impl Budget {
    pub(crate) fn take(&mut self, n: usize) -> Result<(), Error> {
        self.left = self.left.checked_sub(n).ok_or(Error::TooBig)?;
        Ok(())
    }

    /// A vector for `n` values of `T`, charged and reserved (fallible).
    pub(crate) fn vec<T>(&mut self, n: usize) -> Result<Vec<T>, Error> {
        self.take(n.checked_mul(size_of::<T>()).ok_or(Error::TooBig)?)?;
        let mut v = Vec::new();
        v.try_reserve_exact(n).map_err(|_| Error::TooBig)?;
        Ok(v)
    }

    pub(crate) fn bytes(&mut self, b: &[u8]) -> Result<Vec<u8>, Error> {
        let mut v = self.vec(b.len())?;
        v.extend_from_slice(b);
        Ok(v)
    }
}

/// A JPEG file's metadata blocks in file order, as Wine master's jpeg_decoder_get_metadata_blocks
/// walks the segments (from after SOI to SOS or EOI, no fill bytes): each APP1 holding "Exif"
/// (an App1 reader over its payload) and, as Windows lists it (Wine does not), each APP1 holding
/// an XMP packet (an XMP reader over the packet). Payloads are clamped to the file.
#[must_use]
pub fn jpeg_blocks(b: &[u8]) -> Vec<(Format, core::ops::Range<usize>)> {
    let mut out = Vec::new();
    let mut i = 2usize;
    while let Some(h) = b.get(i..i + 4) {
        let marker = u16::from_be_bytes([h[0], h[1]]);
        let len = usize::from(u16::from_be_bytes([h[2], h[3]]).wrapping_sub(2));
        let start = i + 4;
        let end = (start + len).min(b.len());
        if marker == 0xffe1 {
            let p = b.get(start..end).unwrap_or_default();
            if p.starts_with(b"Exif") {
                out.push((Format::App1, start..end));
            } else if let Some(x) = p
                .strip_prefix(b"http://ns.adobe.com/xap/1.0/")
                .and_then(|r| r.strip_prefix(&[0]))
            {
                out.push((Format::Xmp, end - x.len()..end));
            }
        } else if marker == 0xffd9 || marker == 0xffda {
            break;
        }
        i = start + len;
    }
    out
}
