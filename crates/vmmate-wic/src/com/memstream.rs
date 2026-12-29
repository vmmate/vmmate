// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/stream.c
//   Copyright 2009 Tony Wasserka
//! A read-only IStream over bytes it co-owns (an `Arc`), handed to Wine's decoder for metadata.
//!
//! Wine's decoder, its frame and the metadata readers made from them outlive our decoder when an
//! app keeps a query or block reader after releasing the decoder and frame: Wine's decoder holds
//! its stream to the end, so that stream must keep its bytes alive by itself (an IWICStream from
//! InitializeFromMemory would borrow ours and read freed memory then). The answers follow Wine's
//! memory stream (windowscodecs stream.c, StreamOnMemory), so Wine's decoder sees no difference.

use core::ffi::c_void;
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, S_OK, STG_E_ACCESSDENIED};
use windows::Win32::System::Com::{
    ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC, STGTY_STREAM,
    STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
};
use windows_core::{HRESULT, Ref, Result, implement};

#[implement(IStream)]
pub struct MemStream {
    bytes: Arc<Vec<u8>>,
    pos: Mutex<usize>,
    /// A test stream that cannot report its position (Seek from STREAM_SEEK_CUR fails).
    #[cfg(test)]
    cur_fails: bool,
    /// A test stream that answers a read reaching past its end with an error (the bytes it has, then E_FAIL).
    #[cfg(test)]
    end_errors: bool,
    /// A test stream whose Stat reports size 0 and whose read asking for more than remains copies
    /// nothing and fails.
    #[cfg(test)]
    strict: bool,
}

impl MemStream {
    pub fn stream(bytes: Arc<Vec<u8>>) -> IStream {
        MemStream {
            bytes,
            pos: Mutex::new(0),
            #[cfg(test)]
            cur_fails: false,
            #[cfg(test)]
            end_errors: false,
            #[cfg(test)]
            strict: false,
        }
        .into()
    }

    /// A stream whose reads reaching past its end fail (after copying what it has), as some app streams do.
    #[cfg(test)]
    pub fn stream_with_end_errors(bytes: Arc<Vec<u8>>) -> IStream {
        MemStream {
            bytes,
            pos: Mutex::new(0),
            cur_fails: false,
            end_errors: true,
            strict: false,
        }
        .into()
    }

    /// A stream whose Stat reports size 0 and whose reads asking past its end fail with nothing copied.
    #[cfg(test)]
    pub fn stream_with_strict_reads(bytes: Arc<Vec<u8>>) -> IStream {
        MemStream {
            bytes,
            pos: Mutex::new(0),
            cur_fails: false,
            end_errors: false,
            strict: true,
        }
        .into()
    }

    /// A stream whose Seek from STREAM_SEEK_CUR fails, as some app streams do.
    #[cfg(test)]
    pub fn stream_without_position(bytes: Arc<Vec<u8>>) -> IStream {
        MemStream {
            bytes,
            pos: Mutex::new(0),
            cur_fails: true,
            end_errors: false,
            strict: false,
        }
        .into()
    }

    fn stat_size(&self) -> u64 {
        #[cfg(test)]
        if self.strict {
            return 0;
        }
        self.bytes.len() as u64
    }

    fn pos(&self) -> std::sync::MutexGuard<'_, usize> {
        self.pos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl ISequentialStream_Impl for MemStream_Impl {
    fn Read(&self, pv: *mut c_void, cb: u32, read: *mut u32) -> HRESULT {
        if pv.is_null() {
            return E_INVALIDARG;
        }
        let mut pos = self.pos();
        let rest = self.bytes.get(*pos..).unwrap_or_default();
        #[cfg(test)]
        if self.strict && rest.len() < cb as usize {
            if !read.is_null() {
                // SAFETY: the caller's optional out-pointer
                unsafe { *read = 0 };
            }
            return windows::Win32::Foundation::E_FAIL;
        }
        let n = rest.len().min(cb as usize);
        // SAFETY: the caller's buffer holds cb >= n bytes (Read's contract); ours is a separate allocation
        unsafe { core::ptr::copy_nonoverlapping(rest.as_ptr(), pv.cast::<u8>(), n) };
        *pos += n;
        if !read.is_null() {
            // SAFETY: the caller's optional out-pointer
            unsafe { *read = n as u32 };
        }
        #[cfg(test)]
        if self.end_errors && n < cb as usize {
            return windows::Win32::Foundation::E_FAIL;
        }
        S_OK
    }

    fn Write(&self, _pv: *const c_void, _cb: u32, _written: *mut u32) -> HRESULT {
        // read-only (Wine's decoders never write to their stream)
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for MemStream_Impl {
    fn Seek(&self, mv: i64, origin: STREAM_SEEK, newpos: *mut u64) -> Result<()> {
        #[cfg(test)]
        if self.cur_fails && origin == STREAM_SEEK_CUR {
            return Err(E_NOTIMPL.into());
        }
        let mut pos = self.pos();
        let len = self.bytes.len() as i128;
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => *pos as i128,
            STREAM_SEEK_END => len,
            _ => return Err(E_INVALIDARG.into()),
        };
        let p = base + mv as i128;
        // past the end is allowed (reads there return nothing), as in HGLOBAL and file streams
        // Wine's decoders otherwise meet (ICO's region streams seek there before a short read)
        if p < 0 || p > u32::MAX as i128 + len {
            return Err(E_INVALIDARG.into());
        }
        *pos = p as usize;
        if !newpos.is_null() {
            // SAFETY: the caller's optional out-pointer
            unsafe { *newpos = p as u64 };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Stat(&self, st: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        if st.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: the caller's checked out-pointer; STATSTG is plain data (pwcsName stays NULL)
        unsafe {
            st.write(STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.stat_size(),
                ..Default::default()
            });
        }
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}
