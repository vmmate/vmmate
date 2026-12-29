//! Import (`IMAGE_IMPORT_DESCRIPTOR`) and delay-import (`IMAGE_DELAYLOAD_DESCRIPTOR`) tables.

use crate::error::{Error, Result};
use crate::image::{Kind, Pe, dir};

/// Longest DLL name accepted (Wine's loader uses 256-character buffers).
pub const MAX_NAME: usize = 256;
/// Longest imported/exported symbol name accepted. C++ decorated names are long: MSVC keeps
/// up to 4096 characters (longer ones are hashed), and Firefox's mozglue.dll exports names
/// over 256. Neither Windows nor Wine limits them.
pub const MAX_SYMBOL: usize = 4096;
/// Upper bound on descriptors per table and thunks per descriptor.
pub const MAX_DESCRIPTORS: usize = 4096;
pub const MAX_THUNKS: usize = 1 << 16;

/// What one IAT slot imports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportRef<'a> {
    Ordinal(u16),
    Name { hint: u16, name: &'a [u8] },
}

/// One imported symbol and the RVA of the IAT slot the loader writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thunk<'a> {
    pub iat_rva: u32,
    pub what: ImportRef<'a>,
}

/// One imported DLL (static or delay-loaded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportDll<'a> {
    pub dll: &'a [u8],
    /// Import lookup (name) table; equals `iat_rva` when the image has none.
    pub lookup_rva: u32,
    /// Import address table the loader patches.
    pub iat_rva: u32,
    /// Delay-load only: where the module handle is cached.
    pub module_handle_rva: Option<u32>,
}

fn read_thunk<'a>(pe: &Pe<'a>, rva: u32) -> Result<Option<ImportRef<'a>>> {
    let v = pe.ptr_at(rva, "import thunk")?;
    if v == 0 {
        return Ok(None);
    }
    let ord_flag = match pe.kind {
        Kind::Pe32 => 1u64 << 31,
        Kind::Pe32Plus => 1u64 << 63,
    };
    if v & ord_flag != 0 {
        return Ok(Some(ImportRef::Ordinal(v as u16)));
    }
    let hn = (v & 0x7fff_ffff) as u32;
    let hint = pe.u16_at(hn, "hint/name")?;
    let name = pe.cstr_at(
        hn.checked_add(2).ok_or(Error::Malformed("hint/name rva"))?,
        MAX_SYMBOL,
        "import name",
    )?;
    Ok(Some(ImportRef::Name { hint, name }))
}

/// The thunks of one imported DLL, in IAT order.
pub struct Thunks<'p, 'a> {
    pe: &'p Pe<'a>,
    lookup: u32,
    iat: u32,
    n: usize,
    done: bool,
}

impl<'a> Iterator for Thunks<'_, 'a> {
    type Item = Result<Thunk<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if self.n >= MAX_THUNKS {
            self.done = true;
            return Some(Err(Error::Limit("thunks per import")));
        }
        let step = self.pe.ptr_size() as u32 * self.n as u32;
        let res = (|| {
            let l = self
                .lookup
                .checked_add(step)
                .ok_or(Error::Malformed("thunk rva"))?;
            let i = self
                .iat
                .checked_add(step)
                .ok_or(Error::Malformed("thunk rva"))?;
            Ok(read_thunk(self.pe, l)?.map(|what| Thunk { iat_rva: i, what }))
        })();
        self.n += 1;
        match res {
            Ok(Some(t)) => Some(Ok(t)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

impl<'a> ImportDll<'a> {
    pub fn thunks<'p>(&self, pe: &'p Pe<'a>) -> Thunks<'p, 'a> {
        Thunks {
            pe,
            lookup: self.lookup_rva,
            iat: self.iat_rva,
            n: 0,
            done: false,
        }
    }
}

/// Static imports (data directory 1). Stops at the first descriptor with `Name == 0` or
/// `FirstThunk == 0`, as Windows and Wine do.
pub struct Imports<'p, 'a> {
    pe: &'p Pe<'a>,
    rva: u32,
    i: usize,
    done: bool,
}

impl<'p, 'a> Imports<'p, 'a> {
    pub fn new(pe: &'p Pe<'a>) -> Self {
        match pe.dir(dir::IMPORT) {
            Some(d) => Imports {
                pe,
                rva: d.rva,
                i: 0,
                done: false,
            },
            None => Imports {
                pe,
                rva: 0,
                i: 0,
                done: true,
            },
        }
    }
}

impl<'a> Iterator for Imports<'_, 'a> {
    type Item = Result<ImportDll<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if self.i >= MAX_DESCRIPTORS {
            self.done = true;
            return Some(Err(Error::Limit("import descriptors")));
        }
        let pe = self.pe;
        let res = (|| {
            let at = self
                .rva
                .checked_add(self.i as u32 * 20)
                .ok_or(Error::Malformed("import rva"))?;
            let d = pe.bytes_at(at, 20, "import descriptor")?;
            let rd = |o: usize| u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
            let (oft, name, ft) = (rd(0), rd(12), rd(16));
            if name == 0 || ft == 0 {
                return Ok(None);
            }
            let dll = pe.cstr_at(name, MAX_NAME, "import dll name")?;
            Ok(Some(ImportDll {
                dll,
                lookup_rva: if oft != 0 { oft } else { ft },
                iat_rva: ft,
                module_handle_rva: None,
            }))
        })();
        self.i += 1;
        match res {
            Ok(Some(d)) => Some(Ok(d)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// Delay imports (data directory 13). Old (VC6) descriptors without the RVA-based attribute
/// hold VAs; they are converted with the preferred image base.
pub struct DelayImports<'p, 'a> {
    pe: &'p Pe<'a>,
    rva: u32,
    i: usize,
    done: bool,
}

impl<'p, 'a> DelayImports<'p, 'a> {
    pub fn new(pe: &'p Pe<'a>) -> Self {
        match pe.dir(dir::DELAY_IMPORT) {
            Some(d) => DelayImports {
                pe,
                rva: d.rva,
                i: 0,
                done: false,
            },
            None => DelayImports {
                pe,
                rva: 0,
                i: 0,
                done: true,
            },
        }
    }
}

impl<'a> Iterator for DelayImports<'_, 'a> {
    type Item = Result<ImportDll<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if self.i >= MAX_DESCRIPTORS {
            self.done = true;
            return Some(Err(Error::Limit("delay import descriptors")));
        }
        let pe = self.pe;
        let res = (|| {
            let at = self
                .rva
                .checked_add(self.i as u32 * 32)
                .ok_or(Error::Malformed("delay rva"))?;
            let d = pe.bytes_at(at, 32, "delay descriptor")?;
            let rd = |o: usize| u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
            let (attrs, name, hmod, iat, int) = (rd(0), rd(4), rd(8), rd(12), rd(16));
            if name == 0 {
                return Ok(None);
            }
            let fix = |v: u32| -> Result<u32> {
                if attrs & 1 != 0 {
                    Ok(v)
                } else {
                    pe.va_to_rva(v as u64).ok_or(Error::BadRva {
                        what: "delay descriptor VA",
                        rva: v,
                    })
                }
            };
            let dll = pe.cstr_at(fix(name)?, MAX_NAME, "delay dll name")?;
            Ok(Some(ImportDll {
                dll,
                lookup_rva: fix(int)?,
                iat_rva: fix(iat)?,
                module_handle_rva: Some(fix(hmod)?),
            }))
        })();
        self.i += 1;
        match res {
            Ok(Some(d)) => Some(Ok(d)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::testpe;

    /// Body at RVA 0x1000. Layout: descriptors @0, INT @0x100, IAT @0x180, names @0x200.
    fn import_body(kind64: bool) -> Vec<u8> {
        let mut b = vec![0u8; 0x300];
        let w32 = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        w32(&mut b, 0, 0x1100); // OriginalFirstThunk
        w32(&mut b, 12, 0x1200); // Name
        w32(&mut b, 16, 0x1180); // FirstThunk
        b[0x200..0x20d].copy_from_slice(b"kernel32.dll\0");
        b[0x210..0x212].copy_from_slice(&7u16.to_le_bytes());
        b[0x212..0x21f].copy_from_slice(b"GetLastError\0");
        let ps = if kind64 { 8 } else { 4 };
        let ord: u64 = if kind64 {
            (1 << 63) | 42
        } else {
            (1 << 31) | 42
        };
        for (i, v) in [0x1210u64, ord].iter().enumerate() {
            let o = 0x100 + i * ps;
            b[o..o + ps].copy_from_slice(&v.to_le_bytes()[..ps]);
        }
        b
    }

    #[test]
    fn walks_descriptors_and_thunks_both_widths() {
        for kind64 in [true, false] {
            let body = import_body(kind64);
            let bytes = testpe::build(kind64, false, &[(dir::IMPORT, 0x1000, 40)], &body);
            let pe = Pe::parse(&bytes).unwrap();
            let dlls: Vec<_> = Imports::new(&pe).collect::<Result<_>>().unwrap();
            assert_eq!(dlls.len(), 1);
            assert_eq!(dlls[0].dll, b"kernel32.dll");
            let th: Vec<_> = dlls[0].thunks(&pe).collect::<Result<_>>().unwrap();
            let ps = if kind64 { 8 } else { 4 };
            assert_eq!(
                th,
                vec![
                    Thunk {
                        iat_rva: 0x1180,
                        what: ImportRef::Name {
                            hint: 7,
                            name: b"GetLastError"
                        }
                    },
                    Thunk {
                        iat_rva: 0x1180 + ps,
                        what: ImportRef::Ordinal(42)
                    },
                ]
            );
        }
    }

    #[test]
    fn bad_name_rva_is_an_error_not_a_panic() {
        let mut body = import_body(true);
        body[12..16].copy_from_slice(&0xdead_0000u32.to_le_bytes());
        let bytes = testpe::build(true, false, &[(dir::IMPORT, 0x1000, 40)], &body);
        let pe = Pe::parse(&bytes).unwrap();
        let r: Result<Vec<_>> = Imports::new(&pe).collect();
        assert!(matches!(r, Err(Error::BadRva { .. })));
    }
}
