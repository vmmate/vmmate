// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/metadatahandler.c
//   Copyright 2012 Vincent Povirk for CodeWeavers
//   Copyright 2012 Dmitry Timoshkov
//! IFD, Exif, GPS and Interop readers: one item per entry as Wine's load_IFD_entry builds it
//! (schema VT_EMPTY, id VT_UI2 tag, value by TIFF type and count). The IFD reader resolves the
//! Exif (0x8769) and GPS (0x8825) pointers, the Exif reader the Interop pointer (0xA005, as
//! Windows; Wine master leaves it VT_UI4), into nested readers; nothing else nests, so the
//! depth is at most three and pointer cycles cannot recurse. Each distinct nested offset is read
//! once per load and shared by every entry pointing at it.

use std::sync::Arc;

use super::{Budget, Error, Format, Item, Reader, Value};

/// IFDs after the first that the chain check walks (Wine: 4096, then BADMETADATAHEADER).
const MAX_CHAIN: usize = 4096;
/// Budget bytes each IFD a read visits costs (the IFD and every link of its chain check), so
/// empty IFDs are not free.
const IFD_COST: usize = 64;

#[derive(Clone, Copy)]
struct Rd<'a> {
    b: &'a [u8],
    le: bool,
}

impl<'a> Rd<'a> {
    fn get(&self, at: u64, n: u64) -> Option<&'a [u8]> {
        let s = usize::try_from(at).ok()?;
        let e = usize::try_from(at.checked_add(n)?).ok()?;
        self.b.get(s..e)
    }

    fn u16(&self, s: &[u8]) -> u16 {
        let a = [s[0], s[1]];
        if self.le {
            u16::from_le_bytes(a)
        } else {
            u16::from_be_bytes(a)
        }
    }

    fn u32(&self, s: &[u8]) -> u32 {
        let a = [s[0], s[1], s[2], s[3]];
        if self.le {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        }
    }

    fn u16_at(&self, at: u64) -> Result<u16, Error> {
        Ok(self.u16(self.get(at, 2).ok_or(Error::Corrupt)?))
    }

    fn u32_at(&self, at: u64) -> Result<u32, Error> {
        Ok(self.u32(self.get(at, 4).ok_or(Error::Corrupt)?))
    }
}

pub(crate) fn read(
    format: Format,
    b: &[u8],
    at: u64,
    le: bool,
    budget: &mut Budget,
) -> Result<Reader, Error> {
    let rd = Rd { b, le };
    let n = rd.u16_at(at)?;
    let entries = rd.get(at + 2, 12 * u64::from(n)).ok_or(Error::Corrupt)?;
    let mut pos = at + 2 + 12 * u64::from(n);
    let mut ended = false;
    budget.take(IFD_COST)?;
    for _ in 0..MAX_CHAIN {
        budget.take(IFD_COST)?;
        let Ok(next) = rd.u32_at(pos) else {
            break;
        };
        if next == 0 {
            ended = true;
            break;
        }
        let Ok(n) = rd.u16_at(u64::from(next)) else {
            break;
        };
        pos = u64::from(next) + 2 + 12 * u64::from(n);
    }
    if !ended {
        budget.bad_header = true;
        return Err(Error::Corrupt);
    }
    let mut items = budget.vec(usize::from(n))?;
    for e in entries.as_chunks::<12>().0 {
        items.push(entry(format, rd, e, budget)?);
    }
    Ok(Reader { format, items })
}

fn entry(format: Format, rd: Rd, e: &[u8], budget: &mut Budget) -> Result<Item, Error> {
    let id = rd.u16(&e[0..]);
    let ty = rd.u16(&e[2..]);
    let mut count = rd.u32(&e[4..]);
    let inline = &e[8..12];
    let off = u64::from(rd.u32(inline));
    let value = match ty {
        1 | 6 | 3 | 8 | 4 | 9 | 11 => {
            count = count.max(1);
            let size = match ty {
                1 | 6 => 1,
                3 | 8 => 2,
                _ => 4,
            };
            let one = |s: &[u8]| match ty {
                1 => Value::U1(s[0]),
                6 => Value::I1(s[0] as i8),
                3 => Value::U2(rd.u16(s)),
                8 => Value::I2(rd.u16(s) as i16),
                4 => Value::U4(rd.u32(s)),
                9 => Value::I4(rd.u32(s) as i32),
                _ => Value::R4(f32::from_bits(rd.u32(s))),
            };
            if count == 1 {
                one(inline)
            } else {
                let total = u64::from(count) * size;
                let data = if total <= 4 {
                    &inline[..total as usize]
                } else {
                    rd.get(off, total).ok_or(Error::Corrupt)?
                };
                vector(data, size as usize, budget, one)?
            }
        }
        5 | 10 | 12 => {
            if count == 0 {
                Value::Empty
            } else {
                let data = rd.get(off, u64::from(count) * 8).ok_or(Error::Corrupt)?;
                let one = |s: &[u8]| {
                    let (a, b) = (rd.u32(s), rd.u32(&s[4..]));
                    match ty {
                        5 => Value::U8(u64::from(a) | (u64::from(b) << 32)),
                        10 => Value::I8((u64::from(a) | (u64::from(b) << 32)) as i64),
                        _ => {
                            let (hi, lo) = if rd.le { (b, a) } else { (a, b) };
                            Value::R8(f64::from_bits((u64::from(hi) << 32) | u64::from(lo)))
                        }
                    }
                };
                if count == 1 {
                    one(data)
                } else {
                    vector(data, 8, budget, one)?
                }
            }
        }
        2 => {
            let data = if count <= 4 {
                &inline[..count as usize]
            } else {
                rd.get(off, u64::from(count)).ok_or(Error::Corrupt)?
            };
            let data = data.split(|&c| c == 0).next().unwrap_or_default();
            budget.take(data.len() * 2)?;
            let mut s = String::new();
            s.try_reserve_exact(data.len() * 2)
                .map_err(|_| Error::TooBig)?;
            s.extend(data.iter().map(|&c| char::from(c)));
            Value::Str(s)
        }
        7 => {
            if count == 0 {
                Value::Empty
            } else if count <= 4 {
                Value::Blob(inline[..count as usize].to_vec())
            } else {
                Value::Blob(budget.bytes(rd.get(off, u64::from(count)).ok_or(Error::Corrupt)?)?)
            }
        }
        0 => Value::Empty,
        _ => Value::Blob(Vec::new()),
    };
    let sub = match (format, id) {
        (Format::Ifd, 0x8769) => Some(Format::Exif),
        (Format::Ifd, 0x8825) => Some(Format::Gps),
        (Format::Exif, 0xa005) => Some(Format::Interop),
        _ => None,
    };
    let value = match (sub, value) {
        (Some(f), Value::U4(at)) => {
            let key = (f, u64::from(at));
            if let Some(r) = budget.nested.get(&key) {
                Value::Reader(Arc::clone(r))
            } else {
                let r = Arc::new(read(f, rd.b, key.1, rd.le, budget)?);
                budget.nested.insert(key, Arc::clone(&r));
                Value::Reader(r)
            }
        }
        (_, v) => v,
    };
    Ok(Item {
        schema: Value::Empty,
        id: Value::U2(id),
        value,
    })
}

fn vector(
    data: &[u8],
    size: usize,
    budget: &mut Budget,
    one: impl Fn(&[u8]) -> Value,
) -> Result<Value, Error> {
    let mut v = budget.vec(data.len() / size)?;
    v.extend(data.chunks_exact(size).map(one));
    Ok(Value::Vector(v))
}
