// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
// The fdi fuzz entry point, shared by fuzz_targets/fdi.rs (libFuzzer) and tests/fuzz32.rs: the
// input is a cabinet file, extracted by fdi::copy through in-memory callbacks that answer every
// file (so every folder, reset and skip path decodes). Inputs whose length is a multiple of 3 run
// with one decode worker, the rest on the caller's thread.
use std::ffi::c_void;
use vmmate_cabinet::fdi::{self, Config, Host, Notification};

struct Mem<'a> {
    data: &'a [u8],
    pos: usize,
    blocks: Vec<Box<[u8]>>,
    files: u32,
}

impl Host for Mem<'_> {
    fn alloc(&mut self, cb: u32) -> *mut c_void {
        if cb > 1 << 20 {
            return std::ptr::null_mut();
        }
        let mut b = vec![0u8; cb as usize].into_boxed_slice();
        let p = b.as_mut_ptr().cast();
        self.blocks.push(b);
        p
    }
    fn free(&mut self, _p: *mut c_void) {}
    fn open(&mut self, _name: &mut [u8], _oflag: i32, _pmode: i32) -> isize {
        self.pos = 0;
        1
    }
    fn read(&mut self, _hf: isize, buf: &mut [u8]) -> u32 {
        // a seek may go past the end, as on a file
        let rest = self.data.get(self.pos..).unwrap_or_default();
        let k = buf.len().min(rest.len());
        buf[..k].copy_from_slice(&rest[..k]);
        self.pos += k;
        k as u32
    }
    fn write(&mut self, _hf: isize, buf: &[u8]) -> u32 {
        buf.len() as u32
    }
    fn close(&mut self, _hf: isize) -> i32 {
        0
    }
    fn seek(&mut self, _hf: isize, dist: i32, kind: i32) -> i32 {
        let base = match kind {
            fdi::SEEK_SET => 0i64,
            fdi::SEEK_CUR => self.pos as i64,
            _ => self.data.len() as i64,
        };
        let p = base + i64::from(dist);
        if !(0..=i64::from(i32::MAX)).contains(&p) {
            return -1;
        }
        self.pos = p as usize;
        p as i32
    }
    fn notify(&mut self, kind: i32, _n: &mut Notification) -> isize {
        if kind == fdi::FDINT_COPY_FILE {
            self.files += 1;
            // a file budget keeps a header of 65535 entries over one big folder fast
            return if self.files > 64 { 0 } else { 2 };
        }
        0
    }
    fn set_error(&mut self, _oper: i32, _err: u32) {}
    fn set_last_error(&mut self, _err: u32) {}
}

pub fn run(data: &[u8]) {
    let cfg = Config {
        threads: usize::from(data.len().is_multiple_of(3)),
        write_max: 32768,
        read_chunk: 8192,
        job_out_cap: 1 << 18,
        job_in_cap: 1 << 17,
        inline_below: 0,
    };
    let mut h = Mem { data, pos: 0, blocks: Vec::new(), files: 0 };
    let _ = fdi::copy(&mut h, Some(b"f.cab"), Some(b""), std::ptr::null_mut(), std::ptr::null_mut(), cfg);
    let mut info = fdi::CabinetInfo::default();
    h.pos = 0;
    let _ = fdi::is_cabinet(&mut h, 1, &mut info);
}
