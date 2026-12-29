// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - include/wine/server_protocol.h: no copyright line; generated from server/protocol.def
//   Copyright (C) 2001 Alexandre Julliard
// - dlls/ntoskrnl.exe/ntoskrnl.c
//   Copyright (C) 2007 Alexandre Julliard
//   Copyright (C) 2010 Damjan Jovanovic
//   Copyright (C) 2016 Sebastian Lackner
//   Copyright (C) 2016 CodeWeavers, Aric Stewart
//! Wineserver's device-manager protocol, the request side a driver host speaks (Wine's
//! ntoskrnl.exe main loop, reimplemented): one `get_next_device_request` both reports the
//! previous request's result and fetches the next IRP. This module is the pure part: the
//! IRP parameters as wineserver sends them (`union irp_params`, 32 bytes), the result a
//! device returns, and how an IOCTL's buffers are laid out. Everything a client sends is
//! untrusted: lengths are checked before use, nothing here can panic on bad input.
//!
//! Layouts are pinned to the engine's protocol (`include/wine/server_protocol.h`,
//! SERVER_PROTOCOL_VERSION 1809, CrossOver 26.3 / Wine 11.0); `crates/vmmate-svchost`
//! tests them against values measured from that header with the mingw compiler.

/// `enum irp_type`.
pub const IRP_CALL_CREATE: u32 = 1;
pub const IRP_CALL_CLOSE: u32 = 2;
pub const IRP_CALL_READ: u32 = 3;
pub const IRP_CALL_WRITE: u32 = 4;
pub const IRP_CALL_FLUSH: u32 = 5;
pub const IRP_CALL_IOCTL: u32 = 6;
pub const IRP_CALL_VOLUME: u32 = 7;
pub const IRP_CALL_FREE: u32 = 8;
pub const IRP_CALL_CANCEL: u32 = 9;

/// Size of `union irp_params`.
pub const IRP_PARAMS_SIZE: usize = 32;

// NTSTATUS values used by the devices.
pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_PENDING: u32 = 0x0000_0103;
pub const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;
pub const STATUS_INVALID_HANDLE: u32 = 0xC000_0008;
pub const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
pub const STATUS_NO_SUCH_DEVICE: u32 = 0xC000_000E;
pub const STATUS_INVALID_DEVICE_REQUEST: u32 = 0xC000_0010;
pub const STATUS_ACCESS_DENIED: u32 = 0xC000_0022;
pub const STATUS_BUFFER_TOO_SMALL: u32 = 0xC000_0023;
pub const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
pub const STATUS_INFO_LENGTH_MISMATCH: u32 = 0xC000_0004;
pub const STATUS_INSUFFICIENT_RESOURCES: u32 = 0xC000_009A;
pub const STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;
pub const STATUS_BAD_DEVICE_TYPE: u32 = 0xC000_00CB;
pub const STATUS_CANCELLED: u32 = 0xC000_0120;
pub const STATUS_NOT_FOUND: u32 = 0xC000_0225;

/// Largest request input the host serves. wineserver keeps an IRP at the head of the device
/// queue until a get_next_device_request reply buffer can take all of its input, so a larger
/// request is still received once (into a buffer of its size, as Wine's ntoskrnl grows its own)
/// and then refused by [`oversize`] instead of dispatched: waiting for it wedged every device
/// the host serves (mountmgr, nsi, raw input).
pub const MAX_IN: usize = 256 << 20;

/// The answer to a request whose input is `in_size` bytes, if it is too large to serve.
pub fn oversize(in_size: usize) -> Option<Outcome> {
    (in_size > MAX_IN).then(|| Outcome::status(STATUS_INSUFFICIENT_RESOURCES))
}

/// Largest output buffer a client may ask a device to fill. The tables served here are a
/// few KB; a bigger request is refused instead of allocating what the client names.
pub const MAX_OUT: u32 = 16 << 20;

/// One IRP as wineserver hands it to the driver host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    /// A client opened a device. `file` is a handle to the new file object in the host's
    /// process (wineserver closes it once the request is answered); `device` is the
    /// pointer the host registered for the device.
    Create {
        device: u64,
        file: u32,
        access: u32,
        options: u32,
    },
    /// The last handle to a file was closed.
    Close {
        file: u64,
    },
    Read {
        file: u64,
        out_size: u32,
    },
    Write {
        file: u64,
    },
    Flush {
        file: u64,
    },
    Ioctl {
        file: u64,
        code: u32,
        out_size: u32,
    },
    /// `NtQueryVolumeInformationFile` on a device file.
    Volume {
        file: u64,
        class: u32,
        out_size: u32,
    },
    /// A kernel object (file) the host registered is gone.
    Free {
        obj: u64,
    },
    /// A pending IRP was cancelled; `irp` is the pointer the host reported for it.
    Cancel {
        irp: u64,
    },
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

impl Call {
    /// Decode `union irp_params`. `None` for an unknown type (protocol mismatch).
    pub fn parse(p: &[u8]) -> Option<Call> {
        if p.len() < IRP_PARAMS_SIZE {
            return None;
        }
        Some(match u32_at(p, 0)? {
            IRP_CALL_CREATE => Call::Create {
                access: u32_at(p, 4)?,
                options: u32_at(p, 12)?,
                device: u64_at(p, 16)?,
                file: u32_at(p, 24)?,
            },
            IRP_CALL_CLOSE => Call::Close {
                file: u64_at(p, 8)?,
            },
            IRP_CALL_READ => Call::Read {
                out_size: u32_at(p, 8)?,
                file: u64_at(p, 16)?,
            },
            IRP_CALL_WRITE => Call::Write {
                file: u64_at(p, 8)?,
            },
            IRP_CALL_FLUSH => Call::Flush {
                file: u64_at(p, 8)?,
            },
            IRP_CALL_IOCTL => Call::Ioctl {
                code: u32_at(p, 4)?,
                out_size: u32_at(p, 8)?,
                file: u64_at(p, 16)?,
            },
            IRP_CALL_VOLUME => Call::Volume {
                class: u32_at(p, 4)?,
                out_size: u32_at(p, 8)?,
                file: u64_at(p, 16)?,
            },
            IRP_CALL_FREE => Call::Free { obj: u64_at(p, 8)? },
            IRP_CALL_CANCEL => Call::Cancel { irp: u64_at(p, 8)? },
            _ => return None,
        })
    }
}

/// What a device answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Completed: status, `IoStatus.Information`, and the bytes to copy back to the
    /// client's output buffer (already clipped to what it asked for).
    Done {
        status: u32,
        info: u32,
        out: Vec<u8>,
    },
}

impl Outcome {
    pub fn status(status: u32) -> Outcome {
        Outcome::Done {
            status,
            info: 0,
            out: Vec::new(),
        }
    }
}

pub const METHOD_BUFFERED: u32 = 0;

pub fn ioctl_method(code: u32) -> u32 {
    code & 3
}

/// The input and output of an IOCTL as the device sees them. For METHOD_BUFFERED the data
/// wineserver sends is the input; for the direct/neither methods it is the input followed
/// by the client's current output buffer (Wine's ntoskrnl splits it the same way).
pub struct IoctlBuf<'a> {
    pub input: &'a [u8],
    /// Output of exactly `out_size` bytes, pre-filled as the client's buffer would be
    /// seen by a driver (zeroed for buffered I/O, the client's bytes otherwise).
    pub out: Vec<u8>,
    pub buffered: bool,
}

impl<'a> IoctlBuf<'a> {
    pub fn split(code: u32, data: &'a [u8], out_size: u32) -> Option<IoctlBuf<'a>> {
        if out_size > MAX_OUT {
            return None;
        }
        let out_size = out_size as usize;
        if ioctl_method(code) == METHOD_BUFFERED {
            // One system buffer serves both ways: the driver sees its input at the start
            // of the output buffer (Wine's ntoskrnl copies it there).
            let mut out = vec![0; out_size];
            let n = data.len().min(out_size);
            out[..n].copy_from_slice(&data[..n]);
            Some(IoctlBuf {
                input: data,
                out,
                buffered: true,
            })
        } else {
            let at = data.len().checked_sub(out_size)?;
            Some(IoctlBuf {
                input: &data[..at],
                out: data[at..].to_vec(),
                buffered: false,
            })
        }
    }

    /// The reply for a device that wrote `info` bytes into `out` (buffered: the first
    /// `min(info, out_size)` bytes unless the status is an error; direct/neither: the whole
    /// output buffer, as Wine copies it back regardless).
    pub fn finish(self, status: u32, info: u32) -> Outcome {
        let out = if self.buffered {
            if is_error(status) {
                Vec::new()
            } else {
                let n = (info as usize).min(self.out.len());
                let mut o = self.out;
                o.truncate(n);
                o
            }
        } else {
            self.out
        };
        Outcome::Done { status, info, out }
    }
}

/// NT_ERROR: severity "error" (warnings such as STATUS_BUFFER_OVERFLOW still return data).
pub fn is_error(status: u32) -> bool {
    status >> 30 == 3
}

/// Little-endian field access on a byte buffer whose bounds are not trusted.
pub trait Le {
    fn u16_at(&self, off: usize) -> Option<u16>;
    fn u32_at(&self, off: usize) -> Option<u32>;
    #[allow(
        dead_code,
        reason = "64-bit fields are read only by some handlers and tests; the accessor set stays complete"
    )]
    fn u64_at(&self, off: usize) -> Option<u64>;
}

impl Le for [u8] {
    fn u16_at(&self, off: usize) -> Option<u16> {
        Some(u16::from_le_bytes(self.get(off..off + 2)?.try_into().ok()?))
    }
    fn u32_at(&self, off: usize) -> Option<u32> {
        u32_at(self, off)
    }
    fn u64_at(&self, off: usize) -> Option<u64> {
        u64_at(self, off)
    }
}

/// Writes into a pre-sized buffer; a write past the end is dropped (the caller sized the
/// buffer from the same layout, so that only happens on a bug, never on client input).
pub struct Put<'a>(pub &'a mut [u8]);

impl Put<'_> {
    pub fn bytes(&mut self, off: usize, b: &[u8]) {
        if let Some(d) = self.0.get_mut(off..off + b.len()) {
            d.copy_from_slice(b);
        }
    }
    pub fn u8(&mut self, off: usize, v: u8) {
        self.bytes(off, &[v]);
    }
    pub fn u16(&mut self, off: usize, v: u16) {
        self.bytes(off, &v.to_le_bytes());
    }
    pub fn u32(&mut self, off: usize, v: u32) {
        self.bytes(off, &v.to_le_bytes());
    }
    pub fn u64(&mut self, off: usize, v: u64) {
        self.bytes(off, &v.to_le_bytes());
    }
    pub fn utf16(&mut self, off: usize, s: &[u16]) {
        for (i, c) in s.iter().enumerate() {
            self.u16(off + 2 * i, *c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(words: &[(usize, u64, usize)]) -> [u8; 32] {
        let mut p = [0u8; 32];
        for &(off, v, n) in words {
            p[off..off + n].copy_from_slice(&v.to_le_bytes()[..n]);
        }
        p
    }

    /// A request whose input is over MAX_IN is answered (out of resources) instead of left at
    /// the head of wineserver's queue; anything up to MAX_IN is served.
    #[test]
    fn oversized_requests_are_refused_not_left_waiting() {
        for n in [0, 4096, MAX_IN] {
            assert_eq!(oversize(n), None, "{n}");
        }
        for n in [MAX_IN + 1, u32::MAX as usize] {
            assert_eq!(
                oversize(n),
                Some(Outcome::Done {
                    status: STATUS_INSUFFICIENT_RESOURCES,
                    info: 0,
                    out: Vec::new()
                }),
                "{n}"
            );
        }
    }

    #[test]
    fn parses_every_irp_type_at_wines_offsets() {
        let p = params(&[
            (0, 1, 4),
            (4, 0x80, 4),
            (12, 0x20, 4),
            (16, 0xdead0, 8),
            (24, 0x44, 4),
        ]);
        assert_eq!(
            Call::parse(&p),
            Some(Call::Create {
                device: 0xdead0,
                file: 0x44,
                access: 0x80,
                options: 0x20
            })
        );
        let p = params(&[(0, 6, 4), (4, 0x6d4084, 4), (8, 512, 4), (16, 0x1234, 8)]);
        assert_eq!(
            Call::parse(&p),
            Some(Call::Ioctl {
                file: 0x1234,
                code: 0x6d4084,
                out_size: 512
            })
        );
        let p = params(&[(0, 7, 4), (4, 5, 4), (8, 536, 4), (16, 9, 8)]);
        assert_eq!(
            Call::parse(&p),
            Some(Call::Volume {
                file: 9,
                class: 5,
                out_size: 536
            })
        );
        for (t, want) in [
            (2u64, Call::Close { file: 7 }),
            (4, Call::Write { file: 7 }),
            (5, Call::Flush { file: 7 }),
            (8, Call::Free { obj: 7 }),
            (9, Call::Cancel { irp: 7 }),
        ] {
            assert_eq!(Call::parse(&params(&[(0, t, 4), (8, 7, 8)])), Some(want));
        }
        assert_eq!(
            Call::parse(&params(&[(0, 3, 4), (8, 64, 4), (16, 7, 8)])),
            Some(Call::Read {
                file: 7,
                out_size: 64
            })
        );
        assert_eq!(Call::parse(&params(&[(0, 0, 4)])), None);
        assert_eq!(Call::parse(&params(&[(0, 10, 4)])), None);
        assert_eq!(Call::parse(&[1, 0, 0]), None);
    }

    #[test]
    fn ioctl_buffers_split_like_ntoskrnl() {
        // Buffered: the data is the input, and the output buffer starts as a copy of it.
        let b = IoctlBuf::split(0x6d4084, &[1, 2, 3], 8).unwrap();
        assert_eq!(
            (b.input, b.out.len(), b.buffered),
            (&[1u8, 2, 3][..], 8, true)
        );
        assert_eq!(
            b.finish(STATUS_SUCCESS, 100),
            Outcome::Done {
                status: 0,
                info: 100,
                out: vec![1, 2, 3, 0, 0, 0, 0, 0]
            }
        );
        let b = IoctlBuf::split(0x6d4084, &[1, 2, 3], 2).unwrap();
        assert_eq!(b.out, [1, 2]);
        let b = IoctlBuf::split(0x6d4084, &[], 8).unwrap();
        assert_eq!(
            b.finish(STATUS_INVALID_PARAMETER, 4),
            Outcome::Done {
                status: STATUS_INVALID_PARAMETER,
                info: 4,
                out: vec![]
            }
        );
        // Neither: the tail of the data is the client's output buffer.
        let b = IoctlBuf::split(0xb0193, &[1, 2, 3, 4], 3).unwrap();
        assert_eq!((b.input, b.out.as_slice()), (&[1u8][..], &[2u8, 3, 4][..]));
        assert!(IoctlBuf::split(0xb0193, &[1, 2], 3).is_none());
        assert!(IoctlBuf::split(0x6d4084, &[], MAX_OUT + 1).is_none());
        assert!(is_error(STATUS_INVALID_PARAMETER));
        assert!(!is_error(STATUS_BUFFER_OVERFLOW));
        assert!(!is_error(STATUS_PENDING));
    }

    #[test]
    fn put_never_writes_out_of_bounds() {
        let mut b = [0u8; 4];
        let mut p = Put(&mut b);
        p.u32(2, 0xffff_ffff);
        p.u16(2, 0x0102);
        p.u64(0, 1);
        assert_eq!(b, [0, 0, 2, 1]);
        assert_eq!(b[..].u32_at(1), None);
        assert_eq!(b[..].u16_at(2), Some(0x0102));
    }
}
