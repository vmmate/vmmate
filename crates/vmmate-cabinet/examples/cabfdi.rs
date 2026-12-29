// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
//! FDI-path benchmark: runs fdi::copy over a cabinet with file-backed callbacks,
//! as an app's FDICopy would. cabfdi <file.cab> [dump-file] [threads]: the dump is every written
//! byte in callback order (CFFILE order), for a byte comparison with Wine's FDICopy dump.

use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::time::Instant;
use vmmate_cabinet::fdi::{self, Config, CopyResult, Host, Notification, STATS};

struct FileHost {
    cab: Option<File>,
    dump: Option<std::io::BufWriter<File>>,
    files: u32,
    errors: Vec<(i32, u32)>,
    /// CABFDI_WRITE_PASSES: passes of a hash over every written byte, standing in for the cost of
    /// the installer's own write callback.
    passes: u32,
}

impl Host for FileHost {
    fn alloc(&mut self, cb: u32) -> *mut c_void {
        Box::into_raw(vec![0u8; cb as usize].into_boxed_slice()).cast()
    }
    fn free(&mut self, _p: *mut c_void) {}
    fn open(&mut self, name: &mut [u8], _oflag: i32, _pmode: i32) -> isize {
        let n = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        match File::open(String::from_utf8_lossy(&name[..n]).as_ref()) {
            Ok(f) => {
                self.cab = Some(f);
                1
            }
            Err(_) => -1,
        }
    }
    fn read(&mut self, _hf: isize, buf: &mut [u8]) -> u32 {
        let f = self.cab.as_mut().expect("open cabinet");
        let mut got = 0;
        while got < buf.len() {
            match f.read(&mut buf[got..]) {
                Ok(0) | Err(_) => break,
                Ok(k) => got += k,
            }
        }
        got as u32
    }
    fn write(&mut self, _hf: isize, buf: &[u8]) -> u32 {
        for _ in 0..self.passes {
            let mut h = 0u64;
            for c in buf.chunks(8) {
                h = h.rotate_left(5) ^ c.iter().fold(0u64, |a, &b| a << 8 | u64::from(b));
            }
            std::hint::black_box(h);
        }
        if let Some(d) = self.dump.as_mut() {
            d.write_all(buf).expect("dump");
        }
        buf.len() as u32
    }
    fn close(&mut self, _hf: isize) -> i32 {
        0
    }
    fn seek(&mut self, _hf: isize, dist: i32, kind: i32) -> i32 {
        let f = self.cab.as_mut().expect("open cabinet");
        let to = match kind {
            fdi::SEEK_SET => SeekFrom::Start(dist as u32 as u64),
            fdi::SEEK_CUR => SeekFrom::Current(i64::from(dist)),
            _ => SeekFrom::End(i64::from(dist)),
        };
        f.seek(to).map_or(-1, |p| p as i32)
    }
    fn notify(&mut self, kind: i32, _n: &mut Notification) -> isize {
        if kind == fdi::FDINT_COPY_FILE {
            self.files += 1;
            return 2;
        }
        0
    }
    fn set_error(&mut self, oper: i32, err: u32) {
        self.errors.push((oper, err));
    }
    fn set_last_error(&mut self, _err: u32) {}
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut cfg = Config::for_host();
    if let Some(t) = args.get(3) {
        cfg.threads = t.parse().expect("threads");
    }
    let dump = args.get(2).filter(|p| !p.is_empty() && p.as_str() != "-");
    let mut h = FileHost {
        cab: None,
        dump: dump.map(|p| std::io::BufWriter::new(File::create(p).expect("dump"))),
        files: 0,
        errors: Vec::new(),
        passes: std::env::var("CABFDI_WRITE_PASSES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
    };
    let t = Instant::now();
    let r = fdi::copy(
        &mut h,
        Some(args[1].as_bytes()),
        Some(b""),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        cfg,
    );
    let s = t.elapsed().as_secs_f64();
    if let Some(d) = h.dump.as_mut() {
        d.flush().expect("dump");
    }
    let ok = matches!(r, CopyResult::Done(true));
    let w = STATS.written.load(std::sync::atomic::Ordering::Relaxed);
    println!(
        "fdi {}: ok {} threads {} files {} written {} {:.3} s inline_blocks {} reads {} writes {} wait {:.3} decode {:.3} errors {:?}",
        args[1],
        ok,
        cfg.threads,
        h.files,
        w,
        s,
        STATS
            .inline_blocks
            .load(std::sync::atomic::Ordering::Relaxed),
        STATS.read_calls.load(std::sync::atomic::Ordering::Relaxed),
        STATS.write_calls.load(std::sync::atomic::Ordering::Relaxed),
        STATS
            .caller_wait_ns
            .load(std::sync::atomic::Ordering::Relaxed) as f64
            / 1e9,
        STATS
            .worker_decode_ns
            .load(std::sync::atomic::Ordering::Relaxed) as f64
            / 1e9,
        h.errors
    );
    std::process::exit(i32::from(!ok));
}
