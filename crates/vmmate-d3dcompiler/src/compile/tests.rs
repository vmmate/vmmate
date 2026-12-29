//! The compile front end over a fake backend: a "compiler" that expands `#include "x"` lines
//! through the ID3DInclude it is given (parent: the including file's data, NULL for the main
//! file, as Windows passes it) and returns the expanded text as its code blob.

#![allow(
    clippy::undocumented_unsafe_blocks,
    reason = "test fakes over our own Recorder"
)]

use super::include::{IncludeVtbl, Source};
use super::*;
use crate::cache::key::IncludeMode;
use crate::cache::store::Miss;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

/// Include files by name; checks the Open/Close discipline of a stack-based app handler: every
/// Open's parent is the innermost open file (NULL at the top), every Close the innermost.
#[derive(Clone, Default)]
struct Files {
    files: HashMap<Vec<u8>, Vec<u8>>,
    stack: Vec<usize>,
    bufs: Vec<Box<[u8]>>,
    opens: u32,
}

impl Files {
    fn with(files: &[(&str, &str)]) -> Self {
        Self {
            files: files
                .iter()
                .map(|(n, c)| (n.as_bytes().to_vec(), c.as_bytes().to_vec()))
                .collect(),
            ..Self::default()
        }
    }
}

impl Source for Files {
    fn open(
        &mut self,
        _: u32,
        name: &[u8],
        parent: *const c_void,
    ) -> Result<(*const c_void, u32), i32> {
        assert_eq!(
            parent as usize,
            self.stack.last().copied().unwrap_or(0),
            "parent is the innermost file"
        );
        let c = self.files.get(name).ok_or(-1)?.clone();
        self.opens += 1;
        let b: Box<[u8]> = c.into_boxed_slice();
        let p = b.as_ptr() as usize;
        let n = b.len() as u32;
        self.bufs.push(b);
        self.stack.push(p);
        Ok((p as *const c_void, n))
    }
    fn close(&mut self, data: *const c_void) {
        assert_eq!(self.stack.pop(), Some(data as usize), "LIFO close");
    }
}

/// The fake compiler: expands includes depth-first, then prefixes flags1 so flags matter.
unsafe fn expand(inc: *mut c_void, parent: *const c_void, text: &[u8], out: &mut Vec<u8>) -> bool {
    for line in text.split(|&c| c == b'\n') {
        let Some(name) = line
            .strip_prefix(b"#include \"")
            .and_then(|l| l.strip_suffix(b"\""))
        else {
            out.extend_from_slice(line);
            out.push(b'\n');
            continue;
        };
        if inc.is_null() {
            return false;
        }
        let vt = unsafe { &**inc.cast::<*const IncludeVtbl>() };
        let mut cname = name.to_vec();
        cname.push(0);
        let mut data = core::ptr::null();
        let mut len = 0u32;
        if unsafe {
            (vt.open)(
                inc,
                0,
                cname.as_ptr().cast(),
                parent,
                &raw mut data,
                &raw mut len,
            )
        } < 0
        {
            return false;
        }
        let body = unsafe { core::slice::from_raw_parts(data.cast::<u8>(), len as usize) }.to_vec();
        let ok = unsafe { expand(inc, data, &body, out) };
        unsafe { (vt.close)(inc, data) };
        if !ok {
            return false;
        }
    }
    true
}

struct Fake {
    calls: AtomicU32,
}

impl Fake {
    fn compile(&self, src: &[u8], flags1: u32, warn: bool, inc: *mut c_void) -> Out {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut out = format!("flags={flags1}\n").into_bytes();
        // SAFETY: inc is the front end's Recorder or null.
        if !unsafe { expand(inc, core::ptr::null(), src, &mut out) } {
            let e = crate::api::blob(b"error: include\0").unwrap();
            return Out {
                hr: crate::com::E_FAIL,
                code: core::ptr::null_mut(),
                errors: e.cast(),
            };
        }
        let errors = if warn {
            crate::api::blob(b"warning\0").unwrap().cast()
        } else {
            core::ptr::null_mut()
        };
        Out {
            hr: 0,
            code: crate::api::blob(&out).unwrap().cast(),
            errors,
        }
    }
}

fn take(o: Out) -> (i32, Option<Vec<u8>>, Option<Vec<u8>>) {
    let b = |p: *mut c_void| {
        (!p.is_null()).then(|| {
            let v = crate::blob::tests::bytes(p.cast()).to_vec();
            crate::blob::tests::rel(p.cast());
            v
        })
    };
    (o.hr, b(o.code), b(o.errors))
}

struct Env {
    root: std::path::PathBuf,
    store: Store,
    flights: Flights,
    fake: Fake,
}

impl Env {
    fn new(tag: &str) -> Self {
        Self::with_bound(tag, 1 << 30)
    }

    fn with_bound(tag: &str, bound: u64) -> Self {
        let root =
            std::env::temp_dir().join(format!("vmmate-d3dc-run-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        Self {
            store: Store::new(&root, &[5; 32], bound),
            root,
            flights: Flights::default(),
            fake: Fake {
                calls: AtomicU32::new(0),
            },
        }
    }

    fn call(
        &self,
        src: &str,
        flags1: u32,
        defines: &[(Vec<u8>, Option<Vec<u8>>)],
        files: &mut Files,
        warn: bool,
    ) -> (i32, Option<Vec<u8>>, Option<Vec<u8>>) {
        let req = Request {
            backend: &[5; 32],
            version: 47,
            kind: key::Kind::Compile,
            name: Some(b"main.hlsl"),
            source: src.as_bytes(),
            defines,
            include: IncludeMode::App,
            entry: Some(b"main"),
            target: Some(b"ps_5_0"),
            flags1,
            flags2: 0,
            secondary_flags: 0,
            secondary: None,
            cwd: None,
        };
        let main = src.as_ptr().cast();
        let out = run(&self.store, &self.flights, &req, main, files, &mut |inc| {
            self.fake.compile(src.as_bytes(), flags1, warn, inc)
        });
        assert!(files.stack.is_empty(), "every Open closed");
        take(out)
    }

    fn calls(&self) -> u32 {
        self.fake.calls.load(Ordering::SeqCst)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const SRC: &str = "a\n#include \"x.h\"\nb\n#include \"y.h\"\n";

fn files() -> Files {
    Files::with(&[
        ("x.h", "x1\n#include \"z.h\"\nx2"),
        ("y.h", "y"),
        ("z.h", "z"),
    ])
}

#[test]
fn miss_then_hit_is_byte_identical() {
    let e = Env::new("hit");
    let mut f = files();
    let first = e.call(SRC, 0, &[], &mut f, true);
    assert_eq!(first.0, 0);
    assert_eq!(first.2.as_deref(), Some(&b"warning\0"[..]));
    assert_eq!(e.calls(), 1);
    let second = e.call(SRC, 0, &[], &mut f, true);
    assert_eq!(second, first, "code and warnings");
    assert_eq!(e.calls(), 1, "served from the cache");
    assert_eq!(f.opens, 6, "a hit replays the same three opens");
    let none = e.call("plain\n", 0, &[], &mut f, false);
    assert_eq!(e.call("plain\n", 0, &[], &mut f, false), none);
    assert_eq!(none.2, None, "no warnings blob stays none");
}

#[test]
fn inputs_invalidate() {
    let e = Env::new("inval");
    let mut f = files();
    let base = e.call(SRC, 0, &[], &mut f, false);
    // a nested include changes: miss, new output; changing it back hits the old variant
    f.files.insert(b"z.h".to_vec(), b"Z".to_vec());
    let changed = e.call(SRC, 0, &[], &mut f, false);
    assert_ne!(changed.1, base.1);
    assert_eq!(e.calls(), 2);
    f.files.insert(b"z.h".to_vec(), b"z".to_vec());
    assert_eq!(e.call(SRC, 0, &[], &mut f, false), base);
    assert_eq!(e.calls(), 2, "old variant still cached");
    // a flag, a define, the source
    assert_ne!(e.call(SRC, 1, &[], &mut f, false).1, base.1);
    assert_eq!(e.calls(), 3);
    e.call(SRC, 0, &[(b"D".to_vec(), None)], &mut f, false);
    assert_eq!(e.calls(), 4);
    e.call("a\n#include \"x.h\"\n", 0, &[], &mut f, false);
    assert_eq!(e.calls(), 5);
}

#[test]
fn failures_are_not_cached() {
    let e = Env::new("fail");
    let mut f = Files::with(&[("x.h", "x")]);
    let r = e.call(SRC, 0, &[], &mut f, false);
    assert_eq!(r.0, crate::com::E_FAIL);
    assert!(r.2.is_some());
    e.call(SRC, 0, &[], &mut f, false);
    assert_eq!(e.calls(), 2, "the backend answers every failing call");
}

#[test]
fn removed_include_misses() {
    let e = Env::new("removed");
    let mut f = files();
    e.call(SRC, 0, &[], &mut f, false);
    f.files.remove(b"y.h".as_slice());
    let r = e.call(SRC, 0, &[], &mut f, false);
    assert_eq!(
        r.0,
        crate::com::E_FAIL,
        "the backend's own error, not a stale hit"
    );
    assert_eq!(e.calls(), 2);
}

#[test]
fn corrupt_store_recompiles_and_heals() {
    let e = Env::new("heal");
    let mut f = files();
    let base = e.call(SRC, 0, &[], &mut f, false);
    for sub in std::fs::read_dir(e.root.join(crate::cache::key::hex(&[5u8; 8]))).unwrap() {
        for file in std::fs::read_dir(sub.unwrap().path()).unwrap() {
            let p = file.unwrap().path();
            let mut b = std::fs::read(&p).unwrap();
            let n = b.len() - 1;
            b[n] ^= 0x40;
            std::fs::write(&p, b).unwrap();
        }
    }
    assert_eq!(e.call(SRC, 0, &[], &mut f, false), base);
    assert_eq!(e.calls(), 2);
    assert_eq!(e.call(SRC, 0, &[], &mut f, false), base);
    assert_eq!(e.calls(), 2, "stored again");
}

#[test]
fn threads_same_and_mixed_keys() {
    let e = Env::new("threads");
    let base = files();
    std::thread::scope(|s| {
        for _ in 0..8 {
            let (e, mut f) = (&e, base.clone());
            s.spawn(move || {
                e.call(SRC, 0, &[], &mut f, false);
            });
        }
    });
    assert_eq!(e.calls(), 1, "one compile per key in flight");
    std::thread::scope(|s| {
        for n in 1..=8u32 {
            let (e, mut f) = (&e, base.clone());
            s.spawn(move || {
                e.call(SRC, n, &[], &mut f, false);
            });
        }
    });
    assert_eq!(e.calls(), 9);
    for n in 0..=8u32 {
        e.call(SRC, n, &[], &mut base.clone(), false);
    }
    assert_eq!(e.calls(), 9, "all hits");
}

#[test]
fn two_stores_share_a_root() {
    // two processes: their own Store and Flights over one directory
    let e = Env::new("procs");
    let other = Store::new(&e.root, &[5; 32], 1 << 30);
    let mut f = files();
    let base = e.call(SRC, 0, &[], &mut f, false);
    let k1 = key::direct(&Request {
        backend: &[5; 32],
        version: 47,
        kind: key::Kind::Compile,
        name: Some(b"main.hlsl"),
        source: SRC.as_bytes(),
        defines: &[],
        include: IncludeMode::App,
        entry: Some(b"main"),
        target: Some(b"ps_5_0"),
        flags1: 0,
        flags2: 0,
        secondary_flags: 0,
        secondary: None,
        cwd: None,
    });
    let hit = lookup(&other, &k1, SRC.as_ptr().cast(), &mut f).expect("the other store sees it");
    assert_eq!(Some(hit.code), base.1);
    assert_eq!(other.read_result(&[0; 32]), Err(Miss::Absent));
}

#[test]
fn unwritable_root_still_compiles() {
    let root = std::env::temp_dir().join(format!("vmmate-d3dc-ro-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::write(&root, b"a file, not a directory").unwrap();
    let store = Store::new(&root, &[5; 32], 1 << 30);
    let fake = Fake {
        calls: AtomicU32::new(0),
    };
    let mut f = files();
    let req = Request {
        backend: &[5; 32],
        version: 47,
        kind: key::Kind::Compile,
        name: None,
        source: SRC.as_bytes(),
        defines: &[],
        include: IncludeMode::App,
        entry: None,
        target: None,
        flags1: 0,
        flags2: 0,
        secondary_flags: 0,
        secondary: None,
        cwd: None,
    };
    for _ in 0..2 {
        let o = run(
            &store,
            &Flights::default(),
            &req,
            SRC.as_ptr().cast(),
            &mut f,
            &mut |inc| fake.compile(SRC.as_bytes(), 0, false, inc),
        );
        assert_eq!(take(o).0, 0);
    }
    assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
    let _ = std::fs::remove_file(&root);
}

/// Bytes of entry files (.r, .m) under `d`.
fn entry_bytes(d: &std::path::Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(d) else {
        return 0;
    };
    rd.filter_map(Result::ok)
        .map(|e| {
            let p = e.path();
            if p.is_dir() {
                entry_bytes(&p)
            } else if p.extension().is_some_and(|x| x == "r" || x == "m") {
                p.metadata().map_or(0, |m| m.len())
            } else {
                0
            }
        })
        .sum()
}

#[test]
fn stores_keep_the_bound_within_the_hour() {
    let bound = 40_000;
    let e = Env::with_bound("bound", bound);
    let pad = "p".repeat(2000);
    let mut f = files();
    // a fresh stamp: the hourly trim is off, only the per-process budget can trim
    std::fs::create_dir_all(&e.root).unwrap();
    std::fs::write(e.root.join("trim.stamp"), b"").unwrap();
    for n in 0..100 {
        let src = format!("{pad}{n}\n");
        assert_eq!(e.call(&src, 0, &[], &mut f, false).0, 0);
    }
    assert_eq!(e.calls(), 100);
    // the last forced trim may still be running on its thread
    let t0 = std::time::Instant::now();
    while entry_bytes(&e.root) > bound && t0.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let left = entry_bytes(&e.root);
    assert!(
        left > 0 && left <= bound,
        "{left} bytes left, bound {bound}"
    );
}
