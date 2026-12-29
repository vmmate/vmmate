//! TLS directory (`IMAGE_TLS_DIRECTORY32/64`) and its callback array.
//!
//! All addresses in the directory are VAs relative to the preferred image base (the loader
//! relocates them); they are returned as RVAs.

use crate::error::{Error, Result};
use crate::image::{Pe, dir};

pub const MAX_TLS_CALLBACKS: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tls {
    /// Template data to copy into each thread's block: `[start, end)` as RVAs.
    pub raw_data: (u32, u32),
    pub size_of_zero_fill: u32,
    /// Where the loader stores the module's TLS slot index.
    pub index_rva: u32,
    /// Callback RVAs in call order (empty when there are none).
    pub callbacks: Vec<u32>,
}

impl Tls {
    /// Bytes each thread's TLS block needs.
    pub fn block_size(&self) -> u64 {
        (self.raw_data.1 - self.raw_data.0) as u64 + self.size_of_zero_fill as u64
    }
}

/// Parse the TLS directory, if any. VAs outside the image are errors.
pub fn parse(pe: &Pe<'_>) -> Result<Option<Tls>> {
    let Some(d) = pe.dir(dir::TLS) else {
        return Ok(None);
    };
    let ps = pe.ptr_size() as u32;
    let rd = |i: u32| pe.ptr_at(d.rva.saturating_add(i * ps), "tls directory");
    let (start, end, index, cbs) = (rd(0)?, rd(1)?, rd(2)?, rd(3)?);
    let zero_fill = pe.u32_at(d.rva.saturating_add(4 * ps), "tls directory")?;
    let rva = |va: u64, what: &'static str| {
        pe.va_to_rva(va).ok_or(Error::BadRva {
            what,
            rva: va.wrapping_sub(pe.image_base) as u32,
        })
    };
    let raw_data = if start == 0 && end == 0 {
        (0, 0)
    } else {
        let (s, e) = (
            rva(start, "tls raw start")?,
            rva(end.saturating_sub(1), "tls raw end")? + 1,
        );
        if e < s {
            return Err(Error::Malformed("tls raw data range"));
        }
        (s, e)
    };
    let index_rva = if index == 0 {
        0
    } else {
        rva(index, "tls index")?
    };
    let mut callbacks = Vec::new();
    if cbs != 0 {
        let mut at = rva(cbs, "tls callbacks")?;
        loop {
            let cb = pe.ptr_at(at, "tls callback slot")?;
            if cb == 0 {
                break;
            }
            if callbacks.len() == MAX_TLS_CALLBACKS {
                return Err(Error::Limit("tls callbacks"));
            }
            callbacks.push(rva(cb, "tls callback")?);
            at = at
                .checked_add(ps)
                .ok_or(Error::Malformed("tls callback array"))?;
        }
    }
    Ok(Some(Tls {
        raw_data,
        size_of_zero_fill: zero_fill,
        index_rva,
        callbacks,
    }))
}
