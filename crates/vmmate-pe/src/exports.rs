//! Export directory: lookup by name (hint first, then binary search) and by ordinal, with
//! forwarders (`"DLL.Symbol"` / `"DLL.#123"` strings inside the export directory).

use crate::error::{Error, Result};
use crate::image::{Pe, dir};
use crate::imports::{MAX_NAME, MAX_SYMBOL};

/// Ordinals are 16-bit, so no export table needs more entries than this.
pub const MAX_EXPORTS: u32 = 1 << 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForwardSymbol<'a> {
    Name(&'a [u8]),
    /// Ordinal as written (`#123`), not biased by the target's `Base`.
    Ordinal(u16),
}

/// Where an export resolves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Export<'a> {
    /// Code or data at this RVA of the exporting image.
    Rva(u32),
    /// Forwarded to another DLL (module name without `.dll` as written, e.g. `NTDLL`).
    Forward {
        dll: &'a [u8],
        symbol: ForwardSymbol<'a>,
    },
}

#[derive(Clone, Debug)]
pub struct Exports<'p, 'a> {
    pe: &'p Pe<'a>,
    dir_rva: u32,
    dir_size: u32,
    /// The DLL's own name as recorded at link time.
    pub name: &'a [u8],
    /// Ordinal of the first entry of the address table.
    pub base: u32,
    pub n_functions: u32,
    pub n_names: u32,
    functions: u32,
    names: u32,
    ordinals: u32,
}

/// Split a forwarder string at its last '.' (as Windows and Wine do).
pub fn parse_forwarder(s: &[u8]) -> Result<(&[u8], ForwardSymbol<'_>)> {
    let dot = s
        .iter()
        .rposition(|&c| c == b'.')
        .ok_or(Error::Malformed("forwarder without '.'"))?;
    let (dll, sym) = (&s[..dot], &s[dot + 1..]);
    if dll.is_empty() || sym.is_empty() {
        return Err(Error::Malformed("forwarder"));
    }
    if let Some(num) = sym.strip_prefix(b"#") {
        let mut v: u32 = 0;
        if num.is_empty() {
            return Err(Error::Malformed("forwarder ordinal"));
        }
        for &c in num {
            if !c.is_ascii_digit() {
                return Err(Error::Malformed("forwarder ordinal"));
            }
            v = v * 10 + (c - b'0') as u32;
            if v > 0xffff {
                return Err(Error::Malformed("forwarder ordinal"));
            }
        }
        return Ok((dll, ForwardSymbol::Ordinal(v as u16)));
    }
    Ok((dll, ForwardSymbol::Name(sym)))
}

impl<'p, 'a> Exports<'p, 'a> {
    /// `None` when the image exports nothing.
    pub fn new(pe: &'p Pe<'a>) -> Result<Option<Self>> {
        let Some(d) = pe.dir(dir::EXPORT) else {
            return Ok(None);
        };
        let b = pe.bytes_at(d.rva, 40, "export directory")?;
        let rd = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let (name_rva, base, n_functions, n_names) = (rd(12), rd(16), rd(20), rd(24));
        let (functions, names, ordinals) = (rd(28), rd(32), rd(36));
        if n_functions > MAX_EXPORTS || n_names > MAX_EXPORTS {
            return Err(Error::Limit("exports"));
        }
        // Validate the three tables up front so lookups only fail on the strings they touch.
        pe.bytes_at(functions, n_functions as usize * 4, "export address table")?;
        pe.bytes_at(names, n_names as usize * 4, "export name table")?;
        pe.bytes_at(ordinals, n_names as usize * 2, "export ordinal table")?;
        let name = if name_rva == 0 {
            &[][..]
        } else {
            pe.cstr_at(name_rva, MAX_NAME, "export dll name")?
        };
        Ok(Some(Exports {
            pe,
            dir_rva: d.rva,
            dir_size: d.size,
            name,
            base,
            n_functions,
            n_names,
            functions,
            names,
            ordinals,
        }))
    }

    /// Resolve an index into the address table (ordinal - `base`). `Ok(None)`: no such export.
    pub fn by_index(&self, index: u32) -> Result<Option<Export<'a>>> {
        if index >= self.n_functions {
            return Ok(None);
        }
        let rva = self
            .pe
            .u32_at(self.functions + index * 4, "export address")?;
        if rva == 0 {
            return Ok(None);
        }
        if rva >= self.dir_rva && (rva as u64) < self.dir_rva as u64 + self.dir_size as u64 {
            let s = self
                .pe
                .cstr_at(rva, MAX_NAME + 1 + MAX_SYMBOL, "forwarder string")?;
            let (dll, symbol) = parse_forwarder(s)?;
            return Ok(Some(Export::Forward { dll, symbol }));
        }
        Ok(Some(Export::Rva(rva)))
    }

    /// Resolve a (biased) ordinal as an import by ordinal does.
    pub fn by_ordinal(&self, ordinal: u32) -> Result<Option<Export<'a>>> {
        match ordinal.checked_sub(self.base) {
            Some(i) => self.by_index(i),
            None => Ok(None),
        }
    }

    /// The `i`-th exported name (names are sorted, as the binary search requires).
    pub fn name_at(&self, i: u32) -> Result<&'a [u8]> {
        if i >= self.n_names {
            return Err(Error::Malformed("export name index"));
        }
        let rva = self.pe.u32_at(self.names + i * 4, "export name rva")?;
        self.pe.cstr_at(rva, MAX_SYMBOL, "export name")
    }

    fn ordinal_index_at(&self, i: u32) -> Result<u32> {
        Ok(self.pe.u16_at(self.ordinals + i * 2, "export ordinal")? as u32)
    }

    /// Find a named export: try the hint slot first, then binary search (Wine/Windows order).
    pub fn by_name(&self, name: &[u8], hint: Option<u16>) -> Result<Option<Export<'a>>> {
        if let Some(h) = hint.map(u32::from).filter(|&h| h < self.n_names)
            && self.name_at(h)? == name
        {
            return self.by_index(self.ordinal_index_at(h)?);
        }
        let (mut lo, mut hi) = (0u32, self.n_names);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.name_at(mid)?.cmp(name) {
                std::cmp::Ordering::Equal => return self.by_index(self.ordinal_index_at(mid)?),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        Ok(None)
    }

    /// Every (name, export) pair in name order.
    pub fn iter_named(&self) -> impl Iterator<Item = Result<(&'a [u8], Option<Export<'a>>)>> + '_ {
        (0..self.n_names).map(move |i| {
            let n = self.name_at(i)?;
            Ok((n, self.by_index(self.ordinal_index_at(i)?)?))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarder_strings() {
        assert_eq!(
            parse_forwarder(b"NTDLL.RtlAllocateHeap"),
            Ok((&b"NTDLL"[..], ForwardSymbol::Name(b"RtlAllocateHeap")))
        );
        assert_eq!(
            parse_forwarder(b"api-ms-win-core-x-l1-1-0.Foo"),
            Ok((
                &b"api-ms-win-core-x-l1-1-0"[..],
                ForwardSymbol::Name(b"Foo")
            ))
        );
        assert_eq!(
            parse_forwarder(b"b.#12"),
            Ok((&b"b"[..], ForwardSymbol::Ordinal(12)))
        );
        assert!(parse_forwarder(b"b.#").is_err());
        assert!(parse_forwarder(b"b.#99999").is_err());
        assert!(parse_forwarder(b"nodot").is_err());
        assert!(parse_forwarder(b".x").is_err());
    }

    /// name_at past the name table is an error, never an `i * 4` overflow (pe_walk fuzz target:
    /// `name_at(u32::MAX)` panicked with debug assertions and read another table's bytes in
    /// release).
    #[test]
    fn name_at_refuses_an_index_past_the_table() {
        let mut body = vec![0u8; 0x48];
        let w32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        w32(&mut body, 16, 1);
        w32(&mut body, 20, 1);
        w32(&mut body, 24, 1);
        w32(&mut body, 28, 0x1030);
        w32(&mut body, 32, 0x1028);
        w32(&mut body, 36, 0x102c);
        w32(&mut body, 0x28, 0x1040);
        w32(&mut body, 0x30, 0x1044);
        body[0x40] = b'f';
        let bytes = crate::image::testpe::build(true, true, &[(0, 0x1000, 40)], &body);
        let pe = Pe::parse(&bytes).unwrap();
        let ex = Exports::new(&pe).unwrap().unwrap();
        assert_eq!(ex.name_at(0).unwrap(), b"f");
        assert_eq!(ex.by_name(b"f", None).unwrap(), Some(Export::Rva(0x1044)));
        for i in [1, 0x4000_0000, u32::MAX] {
            assert_eq!(ex.name_at(i), Err(Error::Malformed("export name index")));
        }
    }
}
