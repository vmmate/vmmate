//! PGO training dumps, compiled only into instrumented builds (`--cfg vmmate_pgo_gen`, set by
//! `scripts/pgo.sh gen`; use and off builds contain none of this, scripts/check-build-flags.py --no-pgo-dumper).
//!
//! The profiler runtime writes its profile at exit(3), and Wine processes rarely get there: they end in
//! _exit or are killed (wineserver -k, a harness timeout). LLVM's continuous mode (`%c`) keeps the block
//! counters in a mapped file but records no value profiles (indirect-call targets, memcpy sizes), so the
//! use build would get no indirect-call promotion. Merge mode (`%m`) has to read the existing file back,
//! and the environment's sandbox grants the raw dir for writing only (policy.rs emulator_profile_dir;
//! measured: every write after the first failed with EPERM). So each process keeps its own file,
//! `<raw dir>/<image file>-<pid>.profraw`, holding its cumulative counts, and rewrites it whole: every
//! [`PERIOD`] a background thread, and once more on the process-exit path, writes a fresh temporary
//! file and renames it over that name. A hard kill loses at most one period and never leaves a partly
//! written profile under the final name. Nothing reads a profile back and nothing resets a counter.
//!
//! The same file is compiled into vmmate-xtajit and vmmate-d3d-ndll (`#[path]`): each dylib links its
//! own copy of the profiler runtime, so each dumps its own profile; the image's file name (xtajit.so,
//! vmmate_x64.so, libvmmate_d3d_ndll.dylib) keeps two images in one process apart.
use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;
use std::sync::{Mutex, Once, OnceLock};
use std::time::Duration;

const PERIOD: Duration = Duration::from_secs(10);

#[repr(C)]
struct DlInfo {
    fname: *const c_char,
    fbase: *mut c_void,
    sname: *const c_char,
    saddr: *mut c_void,
}

// macOS only (the module is cfg'd on it): sigset_t is a u32 there; declared here because
// vmmate-d3d-ndll has no libc dependency
unsafe extern "C" {
    fn __llvm_profile_write_file() -> i32;
    fn __llvm_profile_set_filename(name: *const c_char);
    fn __llvm_profile_get_filename() -> *const c_char;
    fn dladdr(addr: *const c_void, info: *mut DlInfo) -> i32;
    fn pthread_sigmask(how: i32, set: *const u32, old: *mut u32) -> i32;
    fn pthread_set_qos_class_self_np(qos: u32, relative: i32) -> i32;
}
const SIG_BLOCK: i32 = 1;
const SIG_SETMASK: i32 = 3;
const QOS_CLASS_BACKGROUND: u32 = 0x09;

/// The temporary and the final file of this image in this process.
struct Files {
    tmp: CString,
    tmp_path: PathBuf,
    path: PathBuf,
}

static FILES: OnceLock<Option<Files>> = OnceLock::new();
static WRITE: Mutex<()> = Mutex::new(());

fn files() -> Option<&'static Files> {
    FILES
        .get_or_init(|| {
            // SAFETY: the runtime returns a NUL-terminated string it allocated (or an empty one).
            let baked = unsafe { CStr::from_ptr(__llvm_profile_get_filename()) };
            let dir = PathBuf::from(baked.to_str().ok()?).parent()?.to_path_buf();
            let mut info = DlInfo {
                fname: std::ptr::null(),
                fbase: std::ptr::null_mut(),
                sname: std::ptr::null(),
                saddr: std::ptr::null_mut(),
            };
            // SAFETY: an address inside this image; dladdr fills info or returns 0.
            if unsafe { dladdr(files as *const c_void, &mut info) } == 0 || info.fname.is_null() {
                return None;
            }
            // SAFETY: dyld's NUL-terminated path of a loaded image.
            let image = unsafe { CStr::from_ptr(info.fname) }.to_str().ok()?;
            let image = image.rsplit('/').next()?;
            let stem = format!("{image}-{}", std::process::id());
            let tmp_path = dir.join(format!("{stem}.tmp"));
            Some(Files {
                tmp: CString::new(tmp_path.to_str()?).ok()?,
                tmp_path,
                path: dir.join(format!("{stem}.profraw")),
            })
        })
        .as_ref()
}

/// Rewrite this image's profile for this process (its cumulative counts).
pub(crate) fn dump() {
    let Some(f) = files() else {
        return;
    };
    let _w = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    // the runtime appends to an existing file, so the temporary one must be gone first
    let _ = std::fs::remove_file(&f.tmp_path);
    // SAFETY: the profiler runtime's own entry points (this build links it, -Cprofile-generate); the name
    // has no %, so it is used as is; the write reads counters racily while other threads count.
    let ok = unsafe {
        __llvm_profile_set_filename(f.tmp.as_ptr());
        __llvm_profile_write_file() == 0
    };
    if ok {
        let _ = std::fs::rename(&f.tmp_path, &f.path);
    }
}

/// Start the dump thread (once per process). It is created with every signal blocked (a new thread inherits
/// the creator's mask), so none of Wine's signals can be delivered to it: Wine's handlers expect a Wine thread.
pub(crate) fn start() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let all = !0u32;
        let mut old = 0u32;
        // SAFETY: the calling thread's own mask, restored right after the spawn.
        unsafe { pthread_sigmask(SIG_BLOCK, &all, &mut old) };
        let _ = std::thread::Builder::new()
            .name("vmm-pgo-dump".into())
            .spawn(|| {
                // SAFETY: the background QoS class for the calling thread.
                unsafe { pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0) };
                loop {
                    std::thread::sleep(PERIOD);
                    dump();
                }
            });
        // SAFETY: as above.
        unsafe { pthread_sigmask(SIG_SETMASK, &old, std::ptr::null_mut()) };
    });
}
