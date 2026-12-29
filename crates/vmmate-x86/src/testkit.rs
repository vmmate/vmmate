//! Test and benchmark support (not part of the runtime): fixed guest regions, the Rosetta
//! oracle client, an x86-64 assembler front end (clang) and Mach-O text extraction.
//!
//! Snippets run at the same guest addresses in the oracle (x86_64 under Rosetta) and in the
//! emulator (this arm64 process, identity-mapped), so pointer-valued registers compare equal:
//! this process maps one guest window anywhere ([`window`]) and the oracle maps the same
//! addresses (Rosetta processes leave that range free). [`lock`] serializes users.

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, MutexGuard};

use crate::state::CpuState;

mod golden;
pub use golden::{GoldenMode, GoldenOracle, golden_decode, golden_encode, golden_key};

/// Guest code region size (snippets end before [`CODE_LIMIT`]).
pub const CODE_REGION: usize = 0x10000;
pub const CODE_LIMIT: usize = 0xf000;
/// Offset of the data region in the window, and its maximum size.
const DATA_OFF: u64 = 0x10_0000;
pub const DATA_MAX: usize = 0x20_0000;

/// The process-wide guest window: code at `code`, data at `data`.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub code: u64,
    pub data: u64,
}

/// Where the window is mapped (golden data stores window addresses relative to it).
pub const WINDOW_BASE: u64 = 0xf0_0000_0000;

/// The guest window (mapped on first use, never unmapped).
pub fn window() -> Window {
    static W: std::sync::OnceLock<Window> = std::sync::OnceLock::new();
    *W.get_or_init(|| {
        let len = (DATA_OFF as usize + DATA_MAX) * 2;
        // At WINDOW_BASE exactly when that range is free (vm_allocate with VM_FLAGS_FIXED never
        // replaces a mapping), so values that hold parts of window addresses (32-bit halves,
        // unaligned stores) are the same in every run (golden data, testkit/golden.rs); mmap
        // treats the address as a hint only and often places the window elsewhere. The range
        // is one the oracle process leaves free,
        // so the oracle maps the same addresses.
        let p = fixed_window(len).unwrap_or_else(|| {
            // SAFETY: a fresh anonymous mapping (no MAP_FIXED).
            let p = unsafe {
                libc::mmap(
                    WINDOW_BASE as *mut libc::c_void,
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            assert!(p != libc::MAP_FAILED, "guest window mmap failed");
            p as u64
        });
        let base = (p + DATA_OFF - 1) & !(DATA_OFF - 1);
        // (the code half stands for a mapped PE image: tier-1 regions form only there)
        #[cfg(feature = "test-hooks")]
        crate::jit::test_image(base, DATA_OFF);
        Window {
            code: base,
            data: base + DATA_OFF,
        }
    })
}

/// `len` bytes at [`WINDOW_BASE`] exactly, when nothing is mapped there.
#[cfg(target_os = "macos")]
fn fixed_window(len: usize) -> Option<u64> {
    allocate_at(WINDOW_BASE, len)
}

/// `len` bytes at `at` exactly, when nothing is mapped there (vm_allocate with
/// VM_FLAGS_FIXED never replaces a mapping).
#[cfg(target_os = "macos")]
#[allow(
    deprecated,
    reason = "libc marks its Mach bindings deprecated in favour of the mach2 crate; these calls are stable kernel ABI"
)]
fn allocate_at(at: u64, len: usize) -> Option<u64> {
    let mut a: libc::vm_address_t = at as libc::vm_address_t;
    // SAFETY: allocating fresh anonymous memory in our own task, at a fixed address only
    // when nothing is mapped there; kept for the life of the process.
    let kr = unsafe {
        libc::vm_allocate(
            libc::mach_task_self(),
            &mut a,
            len as libc::vm_size_t,
            libc::VM_FLAGS_FIXED,
        )
    };
    (kr == 0).then_some(a as u64)
}

/// `len` bytes at [`WINDOW_BASE`] exactly, when nothing is mapped there (MAP_FIXED_NOREPLACE).
#[cfg(not(target_os = "macos"))]
fn fixed_window(len: usize) -> Option<u64> {
    map_fixed(WINDOW_BASE, len)
}

/// Fresh read-write memory at exactly `at`, never over another mapping. macOS keeps the low
/// 4 GiB of a 64-bit process as __PAGEZERO: a range of it is taken over with MAP_FIXED, which
/// only a process holding com.apple.developer.cross-architecture-support may do (the probe of
/// patches-arm64/0006; a plain process cannot map below 4 GiB at all), and only when the
/// whole range lies in that reservation (protection and maximum protection none). None when
/// the range holds another mapping or the kernel refuses.
#[cfg(target_os = "macos")]
#[allow(
    deprecated,
    reason = "libc marks its Mach bindings deprecated in favour of the mach2 crate; these calls are stable kernel ABI"
)]
pub fn map_fixed(at: u64, len: usize) -> Option<u64> {
    if let Some(p) = allocate_at(at, len) {
        return Some(p);
    }
    /// vm_region_basic_info_64 (as jit::smc::host_prot declares it).
    #[repr(C, packed(4))]
    #[derive(Default)]
    struct BasicInfo64 {
        protection: i32,
        max_protection: i32,
        inheritance: u32,
        shared: u32,
        reserved: u32,
        offset: u64,
        behavior: i32,
        user_wired_count: u16,
    }
    unsafe extern "C" {
        fn mach_vm_region(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            flavor: i32,
            info: *mut BasicInfo64,
            count: *mut u32,
            object_name: *mut u32,
        ) -> i32;
    }
    const VM_REGION_BASIC_INFO_64: i32 = 9;
    let (mut start, mut size, mut info, mut object) = (at, 0u64, BasicInfo64::default(), 0u32);
    let mut count = (std::mem::size_of::<BasicInfo64>() / 4) as u32;
    // SAFETY: a read-only query of our own task's map; the out-parameters are local.
    let kr = unsafe {
        mach_vm_region(
            libc::mach_task_self(),
            &mut start,
            &mut size,
            VM_REGION_BASIC_INFO_64,
            &mut info,
            &mut count,
            &mut object,
        )
    };
    let (prot, max) = (info.protection, info.max_protection);
    if kr != 0 || start > at || start + size < at + len as u64 || prot != 0 || max != 0 {
        return None;
    }
    // SAFETY: replaces only the inaccessible reservation checked above; the caller owns the
    // mapping.
    let p = unsafe {
        libc::mmap(
            at as *mut libc::c_void,
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    (p as u64 == at).then_some(at)
}

/// Fresh read-write memory at exactly `at`, never over an existing mapping
/// (MAP_FIXED_NOREPLACE). None when the range is taken.
#[cfg(not(target_os = "macos"))]
pub fn map_fixed(at: u64, len: usize) -> Option<u64> {
    // SAFETY: a fresh anonymous mapping that replaces nothing; the caller owns it.
    let p = unsafe {
        libc::mmap(
            at as *mut libc::c_void,
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED_NOREPLACE,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return None;
    }
    if p as u64 != at {
        // (a kernel older than 4.17 takes the flag as a hint)
        // SAFETY: the mapping just made.
        unsafe { libc::munmap(p, len) };
        return None;
    }
    Some(at)
}

/// Register/flag/XMM snapshot exchanged with the oracle (layout shared with oracle.rs).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Snap {
    pub gpr: [u64; 16],
    pub rflags: u64,
    pub mxcsr: u64,
    pub xmm: [[u64; 2]; 16],
}
const SNAP: usize = 400;
const _: () = assert!(std::mem::size_of::<Snap>() == SNAP);

impl Snap {
    fn to_bytes(self) -> [u8; SNAP] {
        let mut b = [0u8; SNAP];
        // SAFETY: Snap is repr(C), plain integers, exactly SNAP bytes.
        unsafe {
            std::ptr::copy_nonoverlapping((&self as *const Snap).cast::<u8>(), b.as_mut_ptr(), SNAP)
        };
        b
    }
    fn from_bytes(b: &[u8]) -> Snap {
        assert!(b.len() >= SNAP);
        // SAFETY: as above; any bit pattern is a valid Snap.
        unsafe { std::ptr::read_unaligned(b.as_ptr().cast()) }
    }
    pub fn to_cpu(&self, rip: u64) -> CpuState {
        let mut c = CpuState::new();
        c.gpr = self.gpr;
        c.set_rflags(self.rflags);
        c.mxcsr = self.mxcsr as u32;
        c.xmm = self.xmm;
        c.rip = rip;
        c
    }
    pub fn from_cpu(c: &CpuState) -> Snap {
        Snap {
            gpr: c.gpr,
            rflags: c.rflags(),
            mxcsr: c.mxcsr as u64,
            xmm: c.xmm,
        }
    }
}

static LOCK: Mutex<()> = Mutex::new(());

/// For a test's child process that is meant to die of a signal: macOS writes no crash report
/// (`~/Library/Logs/DiagnosticReports/*.ips`, ReportCrash's CPU, a "quit unexpectedly" dialog
/// for bundled processes) for it. ReportCrash gets a dying process's EXC_CRASH / corpse
/// notification through the task exception ports launchd gives every process; with those ports
/// null the process still dies of its signal (the parent sees the same status), unreported.
/// Verified 2026-10-30 (docs/compat/mac-crashes-20261030.md): a null-port child left no report,
/// the same binary without it one.
#[cfg(target_os = "macos")]
pub fn quiet_crash_reports() {
    // Under scripts/nocrash.sh the inherited ports are vmmate's crash handler, which files no
    // report; null ports hand the crash to ReportCrash (macOS 27: a forked
    // null-port child got an .ips bare and under nocrash.sh, one keeping nocrash's ports none).
    if std::env::var_os("VMMATE_NOCRASH_ACTIVE").is_some() {
        return;
    }
    const EXC_MASK_CRASH: u32 = 1 << 10;
    const EXC_MASK_CORPSE_NOTIFY: u32 = 1 << 13;
    const EXCEPTION_DEFAULT: i32 = 1;
    const THREAD_STATE_NONE: i32 = 5; // arm64 (mach/arm/thread_status.h)
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn task_set_exception_ports(
            task: u32,
            mask: u32,
            port: u32,
            behavior: i32,
            flavor: i32,
        ) -> i32;
    }
    // SAFETY: plain Mach call on our own task; MACH_PORT_NULL (0) clears the ports for the mask.
    unsafe {
        task_set_exception_ports(
            mach_task_self_,
            EXC_MASK_CRASH | EXC_MASK_CORPSE_NOTIFY,
            0,
            EXCEPTION_DEFAULT,
            THREAD_STATE_NONE,
        );
    }
}

/// Linux: no core file for a child meant to die of a signal (RLIMIT_CORE 0).
#[cfg(not(target_os = "macos"))]
pub fn quiet_crash_reports() {
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain call on our own process.
    unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) };
}

/// Serialize use of the fixed guest regions (and the oracle) within this process.
pub fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// The Rosetta oracle process.
pub struct Oracle {
    child: Child,
    tx: ChildStdin,
    rx: ChildStdout,
}

/// Path of the oracle binary, if it was built.
pub fn oracle_path() -> Option<&'static str> {
    let p = env!("VMMATE_X86_ORACLE");
    if p.is_empty() { None } else { Some(p) }
}

impl Oracle {
    /// Start the oracle (None when it was not built or Rosetta cannot run it).
    pub fn start() -> Option<Oracle> {
        let path = oracle_path()?;
        let mut child = Command::new(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let tx = child.stdin.take()?;
        let rx = child.stdout.take()?;
        Some(Oracle { child, tx, rx })
    }

    fn send_case(&mut self, cmd: u32, code: &[u8], data: &[u8], s: &Snap) {
        let mut m = Vec::with_capacity(code.len() + data.len() + 512);
        m.extend_from_slice(&cmd.to_le_bytes());
        m.extend_from_slice(&window().code.to_le_bytes());
        m.extend_from_slice(&(code.len() as u32).to_le_bytes());
        m.extend_from_slice(code);
        m.extend_from_slice(&window().data.to_le_bytes());
        m.extend_from_slice(&(data.len() as u32).to_le_bytes());
        m.extend_from_slice(data);
        m.extend_from_slice(&s.to_bytes());
        self.tx.write_all(&m).expect("oracle write");
    }

    /// Run `code` at the window's code address with `data` at its data address from state `s` natively under
    /// Rosetta. Returns the final state and data.
    /// `Err(signal)` when the snippet faulted under Rosetta (SIGSEGV, SIGILL, SIGFPE, ...; -1
    /// when the oracle died otherwise); the oracle is restarted for the next call.
    pub fn run(&mut self, code: &[u8], data: &[u8], s: &Snap) -> Result<(Snap, Vec<u8>), i32> {
        self.send_case(1, code, data, s);
        self.tx.flush().expect("oracle flush");
        let status = self.status();
        if status != 0 {
            self.restart();
            return Err(status);
        }
        let mut b = vec![0u8; SNAP + data.len()];
        self.rx.read_exact(&mut b).expect("oracle reply");
        Ok((Snap::from_bytes(&b), b[SNAP..].to_vec()))
    }

    fn status(&mut self) -> i32 {
        let mut st = [0u8; 4];
        match self.rx.read_exact(&mut st) {
            Ok(()) => i32::from_le_bytes(st),
            Err(_) => -1,
        }
    }

    fn restart(&mut self) {
        let _ = self.child.wait();
        let fresh = Oracle::start().expect("oracle restart");
        // `fresh` is dropped after the swap: that waits for the dead child.
        let _old = std::mem::replace(self, fresh);
    }

    /// Like [`Oracle::run`], `reps` times; also returns the best wall time in ns.
    pub fn bench(&mut self, code: &[u8], data: &[u8], s: &Snap, reps: u32) -> (Snap, Vec<u8>, u64) {
        self.send_case(2, code, data, s);
        self.tx
            .write_all(&reps.to_le_bytes())
            .expect("oracle write");
        self.tx.flush().expect("oracle flush");
        let st = self.status();
        assert_eq!(
            st, 0,
            "benchmark snippet faulted under Rosetta (signal {st})"
        );
        let mut b = vec![0u8; SNAP + data.len() + 8];
        self.rx.read_exact(&mut b).expect("oracle died");
        let n = b.len();
        let ns = u64::from_le_bytes(b[n - 8..].try_into().unwrap_or([0; 8]));
        (Snap::from_bytes(&b), b[SNAP..n - 8].to_vec(), ns)
    }

    /// Run AOT-compiled kernel `id` (oracle/kernels.s inside the oracle binary) with Win64 args;
    /// args with bit 63 set are offsets into an oracle-side buffer of `buf_len` bytes.
    pub fn bench_aot(&mut self, id: u32, args: [u64; 4], buf_len: u32, reps: u32) -> (u64, u64) {
        let mut m = Vec::new();
        m.extend_from_slice(&3u32.to_le_bytes());
        m.extend_from_slice(&id.to_le_bytes());
        for a in args {
            m.extend_from_slice(&a.to_le_bytes());
        }
        m.extend_from_slice(&buf_len.to_le_bytes());
        m.extend_from_slice(&reps.to_le_bytes());
        self.tx.write_all(&m).expect("oracle write");
        self.tx.flush().expect("oracle flush");
        let mut b = [0u8; 16];
        self.rx.read_exact(&mut b).expect("oracle died");
        (
            u64::from_le_bytes(b[..8].try_into().unwrap_or([0; 8])),
            u64::from_le_bytes(b[8..].try_into().unwrap_or([0; 8])),
        )
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        let _ = self.tx.write_all(&0u32.to_le_bytes());
        let _ = self.tx.flush();
        let _ = self.child.wait();
    }
}

/// An assembled x86-64 object: the __text bytes and its symbols (name -> offset).
pub struct Object {
    pub text: Vec<u8>,
    pub syms: Vec<(String, usize)>,
}

impl Object {
    pub fn sym(&self, name: &str) -> usize {
        self.syms
            .iter()
            .find(|(n, _)| n == name)
            .map(|s| s.1)
            .unwrap_or_else(|| panic!("symbol {name} not found"))
    }
    /// Bytes of symbol `name` up to the next symbol (or the end of the text).
    pub fn func(&self, name: &str) -> &[u8] {
        let start = self.sym(name);
        let end = self
            .syms
            .iter()
            .map(|s| s.1)
            .filter(|&o| o > start)
            .min()
            .unwrap_or(self.text.len());
        &self.text[start..end]
    }
}

/// Assemble AT&T-syntax x86-64 source with clang (`-arch x86_64`). The text section must not
/// need relocations (use local labels).
pub fn assemble(src: &str) -> Result<Object, String> {
    assemble_arch(src, "x86_64")
}

/// Assemble for `arch` (`x86_64` or `arm64`) with clang.
pub fn assemble_arch(src: &str, arch: &str) -> Result<Object, String> {
    let dir = std::env::temp_dir().join(format!("vmmate-x86-asm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let s = dir.join(format!("a{n}.s"));
    let o = dir.join(format!("a{n}.o"));
    std::fs::write(&s, src).map_err(|e| e.to_string())?;
    let mut cmd = Command::new("clang");
    // Mach-O objects on every host ([`parse_macho_text`]): clang's -arch is Darwin-only
    if cfg!(target_os = "macos") {
        cmd.args(["-arch", arch]);
    } else {
        cmd.arg(format!("--target={arch}-apple-macos11"));
    }
    if arch == "arm64" {
        cmd.arg("-mcpu=apple-m1");
    }
    let out = cmd
        .args(["-c", "-o"])
        .arg(&o)
        .arg(&s)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let bin = std::fs::read(&o).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&s);
    let _ = std::fs::remove_file(&o);
    parse_macho_text(&bin)
}

static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap_or([0; 4]))
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap_or([0; 8]))
}

/// Extract __TEXT,__text and its symbols from a 64-bit Mach-O relocatable object.
pub fn parse_macho_text(b: &[u8]) -> Result<Object, String> {
    if b.len() < 32 || u32_at(b, 0) != 0xfeed_facf {
        return Err("not a Mach-O 64 object".into());
    }
    let ncmds = u32_at(b, 16) as usize;
    let mut p = 32;
    let mut text: Option<(u64, Vec<u8>, u8)> = None;
    let mut relocs = (0usize, 0usize);
    let mut symtab = None;
    let mut sect_index = 0u8;
    for _ in 0..ncmds {
        let cmd = u32_at(b, p);
        let size = u32_at(b, p + 4) as usize;
        if cmd == 0x19 {
            let nsects = u32_at(b, p + 64) as usize;
            for k in 0..nsects {
                sect_index += 1;
                let s = p + 72 + k * 80;
                let name = &b[s..s + 16];
                if name.starts_with(b"__text\0") {
                    let addr = u64_at(b, s + 32);
                    let sz = u64_at(b, s + 40) as usize;
                    let off = u32_at(b, s + 48) as usize;
                    let nreloc = u32_at(b, s + 60) as usize;
                    // (LLVM 18 on Linux and Apple clang 21 leave a branch to a local label
                    // that shares its address with a symbol as an external relocation:
                    // resolved below)
                    relocs = (u32_at(b, s + 56) as usize, nreloc);
                    text = Some((addr, b[off..off + sz].to_vec(), sect_index));
                }
            }
        } else if cmd == 0x2 {
            symtab = Some((
                u32_at(b, p + 8) as usize,
                u32_at(b, p + 12) as usize,
                u32_at(b, p + 16) as usize,
            ));
        }
        p += size;
    }
    let (addr, mut text, idx) = text.ok_or("no __text")?;
    let (reloff, nreloc) = relocs;
    // (the relocation types below are x86-64's: CPU_TYPE_X86_64 objects only)
    if nreloc != 0 && u32_at(b, 4) != 0x0100_0007 {
        return Err("__text has relocations and the object is not x86-64".into());
    }
    for r in 0..nreloc {
        // relocation_info: r_address, then symbolnum:24 pcrel:1 length:2 extern:1 type:4
        let at = u32_at(b, reloff + 8 * r) as usize;
        let info = u32_at(b, reloff + 8 * r + 4);
        let (sym, pcrel, len, ext, kind) = (
            (info & 0xff_ffff) as usize,
            info >> 24 & 1,
            info >> 25 & 3,
            info >> 27 & 1,
            info >> 28,
        );
        // X86_64_RELOC_SIGNED (1) / BRANCH (2), 32-bit pc-relative, to a symbol in __text
        let target = symtab.and_then(|(symoff, nsyms, _)| {
            let e = symoff + sym * 16;
            (sym < nsyms && b[e + 4] & 0x0e == 0x0e && b[e + 5] == idx)
                .then(|| (u64_at(b, e + 8) - addr) as usize)
        });
        let (Some(target), 1, 2, 1, 1 | 2) = (target, pcrel, len, ext, kind) else {
            return Err("__text has relocations (use local labels)".into());
        };
        if at + 4 > text.len() {
            return Err("relocation outside __text".into());
        }
        let addend = i32::from_le_bytes(text[at..at + 4].try_into().unwrap());
        let rel = (target as i64 - (at as i64 + 4) + addend as i64) as i32;
        text[at..at + 4].copy_from_slice(&rel.to_le_bytes());
    }
    let mut syms = Vec::new();
    if let Some((symoff, nsyms, stroff)) = symtab {
        for k in 0..nsyms {
            let e = symoff + k * 16;
            let strx = u32_at(b, e) as usize;
            let sect = b[e + 5];
            let value = u64_at(b, e + 8);
            if sect != idx {
                continue;
            }
            let name: Vec<u8> = b[stroff + strx..]
                .iter()
                .take_while(|&&c| c != 0)
                .copied()
                .collect();
            let name = String::from_utf8_lossy(&name);
            let name = name.strip_prefix('_').unwrap_or(&name).to_string();
            syms.push((name, (value - addr) as usize));
        }
    }
    syms.sort_by_key(|s| s.1);
    Ok(Object { text, syms })
}

/// Small deterministic PRNG (xorshift64*), for property tests and benchmark data.
pub struct Rng(pub u64);

impl Rng {
    pub fn u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.u64() % n
    }
    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len() as u64) as usize]
    }
}

/// One conformance case: `code` runs at the window's code address with `data` at its data address from `snap`
/// and ends by falling through its last byte. `flag_mask` selects the RFLAGS bits that are
/// architecturally defined at the end.
pub struct Case<'a> {
    pub name: &'a str,
    pub code: &'a [u8],
    pub data: &'a [u8],
    pub snap: Snap,
    pub flag_mask: u64,
}

/// Run `case` in the emulator with `mode`; returns the final snapshot and data (or the fault).
pub fn run_emulated(
    case: &Case,
    mode: crate::Mode,
    cfg: crate::jit::Config,
) -> Result<(Snap, Vec<u8>), crate::Fault> {
    run_emulated_with(case, mode, cfg, |_| {})
}

/// [`run_emulated`] with `prep` applied to the starting state (after the snapshot is loaded;
/// e.g. lazy flags of a producer the interpreter ran, as a previous block leaves them).
pub fn run_emulated_with(
    case: &Case,
    mode: crate::Mode,
    cfg: crate::jit::Config,
    prep: impl FnOnce(&mut crate::CpuState),
) -> Result<(Snap, Vec<u8>), crate::Fault> {
    let w = window();
    assert!(case.code.len() <= CODE_LIMIT && case.data.len() <= DATA_MAX);
    // SAFETY: the window is mapped read/write for the life of the process; `lock` callers
    // are the only users.
    let (code, data) = unsafe {
        (
            std::slice::from_raw_parts_mut(w.code as *mut u8, CODE_REGION),
            std::slice::from_raw_parts_mut(w.data as *mut u8, case.data.len()),
        )
    };
    code.fill(0xcc);
    code[..case.code.len()].copy_from_slice(case.code);
    data.copy_from_slice(case.data);
    let mut emu = crate::Emulator::with_config(mode, cfg);
    run_on(&mut emu, case, mode, cfg, prep, |_, _| false)
}

/// [`run_emulated_with`] in an emulator the caller keeps (made with `mode` and `cfg`), for
/// cases that all have the same code: its translations are reused from case to case. Code
/// different from what the region holds is written there only for an emulator that has run
/// nothing yet (`fresh`); a kept one would run its old translations, so that panics.
pub fn run_emulated_on(
    emu: &mut crate::Emulator,
    fresh: bool,
    case: &Case,
    mode: crate::Mode,
    cfg: crate::jit::Config,
    prep: impl FnOnce(&mut crate::CpuState),
) -> Result<(Snap, Vec<u8>), crate::Fault> {
    let w = window();
    assert!(case.code.len() <= CODE_LIMIT && case.data.len() <= DATA_MAX);
    // SAFETY: as in run_emulated_with.
    let (code, data) = unsafe {
        (
            std::slice::from_raw_parts_mut(w.code as *mut u8, CODE_REGION),
            std::slice::from_raw_parts_mut(w.data as *mut u8, case.data.len()),
        )
    };
    if code[..case.code.len()] != *case.code || code[case.code.len()] != 0xcc {
        assert!(
            fresh,
            "{}: run_emulated_on with different code in a kept emulator",
            case.name
        );
        code.fill(0xcc);
        code[..case.code.len()].copy_from_slice(case.code);
    }
    data.copy_from_slice(case.data);
    run_on(emu, case, mode, cfg, prep, |_, _| false)
}

/// [`run_emulated_on`] that goes on after a fault when `on_fault` (given the state at the fault,
/// which it may change, e.g. after mapping the page) returns true: the run continues from that
/// state, as a guest exception handler that fixes the fault and returns would.
pub fn run_emulated_on_resuming(
    emu: &mut crate::Emulator,
    fresh: bool,
    case: &Case,
    mode: crate::Mode,
    cfg: crate::jit::Config,
    on_fault: impl FnMut(&mut crate::CpuState, crate::Fault) -> bool,
) -> Result<(Snap, Vec<u8>), crate::Fault> {
    let w = window();
    assert!(case.code.len() <= CODE_LIMIT && case.data.len() <= DATA_MAX);
    // SAFETY: as in run_emulated_with.
    let (code, data) = unsafe {
        (
            std::slice::from_raw_parts_mut(w.code as *mut u8, CODE_REGION),
            std::slice::from_raw_parts_mut(w.data as *mut u8, case.data.len()),
        )
    };
    if code[..case.code.len()] != *case.code || code[case.code.len()] != 0xcc {
        assert!(fresh, "{}: different code in a kept emulator", case.name);
        code.fill(0xcc);
        code[..case.code.len()].copy_from_slice(case.code);
    }
    data.copy_from_slice(case.data);
    run_on(emu, case, mode, cfg, |_| {}, on_fault)
}

fn run_on(
    emu: &mut crate::Emulator,
    case: &Case,
    mode: crate::Mode,
    cfg: crate::jit::Config,
    prep: impl FnOnce(&mut crate::CpuState),
    mut on_fault: impl FnMut(&mut crate::CpuState, crate::Fault) -> bool,
) -> Result<(Snap, Vec<u8>), crate::Fault> {
    let w = window();
    let end = w.code + case.code.len() as u64;
    emu.add_exit(end);
    // The guest state lives in the window too, at the same address in every run and build
    // (not on this stack: generated code holds pointers into it, x28 = &CpuState and addresses
    // derived from it, and a mutant that drops a register write reads such a pointer; with the
    // state on the stack, stack ASLR and the build's frame layout decided whether the mutant
    // was caught: tests/mutation.rs, 2026-10-24, `fxch %st(1)` one over its bound at random).
    let slot = state_slot();
    // SAFETY: the slot is mapped read/write for the life of the process, aligned for a
    // CpuState and used by nothing else; `lock` callers are its only users (as for the code
    // and data regions). CpuState is plain data (no Drop), so overwriting the last run's is
    // fine.
    let cpu = unsafe {
        slot.write(case.snap.to_cpu(w.code));
        &mut *slot
    };
    prep(cpu);
    cpu.rip = w.code;
    loop {
        // SAFETY: the snippet's code and data live in the regions mapped above; generated and
        // hand-written snippets only address those regions.
        let exit = unsafe { emu.run(cpu) };
        match exit {
            crate::Exit::Boundary(a) if a == end => break,
            crate::Exit::Boundary(a) => {
                panic!("{}: stopped at unexpected boundary {a:#x}", case.name)
            }
            crate::Exit::Fault(f) if on_fault(cpu, f) => {}
            crate::Exit::Fault(f) => return Err(f),
        }
    }
    // SAFETY: the data region (mapped for the life of the process), read after the run.
    let out = unsafe { std::slice::from_raw_parts(w.data as *const u8, case.data.len()) }.to_vec();
    let mut snap = Snap::from_cpu(cpu);
    if mode == crate::Mode::Jit && !cfg.exact_de {
        snap.mxcsr |= NO_DE;
    }
    Ok((snap, out))
}

/// Where the i386 window is mapped: low 4 GiB, as WoW64 guests' code and data are. On macOS
/// only a process holding the cross-architecture entitlement can map there ([`map_fixed`]; the
/// entitled test runner, docs/designs/x86-emulator.md 10.34); elsewhere [`skip_i386`] skips.
pub const WINDOW32_BASE: u64 = 0x3000_0000;

/// The i386 window, None when this process cannot map it.
fn try_window32() -> Option<Window> {
    static W: std::sync::OnceLock<Option<Window>> = std::sync::OnceLock::new();
    *W.get_or_init(|| {
        let len = (DATA_OFF as usize + DATA_MAX) * 2;
        let p = map_fixed(WINDOW32_BASE, len)?;
        // (the code half stands for a mapped PE image: tier-1 regions form only there)
        #[cfg(feature = "test-hooks")]
        crate::jit::test_image(p, DATA_OFF);
        Some(Window {
            code: p,
            data: p + DATA_OFF,
        })
    })
}

/// The i386 guest window (mapped on first use at [`WINDOW32_BASE`], never unmapped): its layout
/// is [`window`]'s, so a [`Case`] runs in either. Tests call [`skip_i386`] first.
pub fn window32() -> Window {
    try_window32().unwrap_or_else(|| panic!("i386 window: {WINDOW32_BASE:#x} cannot be mapped"))
}

/// True, after a SKIP line naming the test (written past the test harness's capture, so a
/// passing run shows it), when this process cannot map the i386 window: a
/// macOS test binary run without com.apple.developer.cross-architecture-support (its low 4 GiB
/// is __PAGEZERO). The entitled runner sets VMMATE_X86_I386_REQUIRE=1, which makes that
/// a failure; on Linux the window is always expected.
pub fn skip_i386() -> bool {
    if cfg!(not(target_os = "macos"))
        || try_window32().is_some()
        || std::env::var_os("VMMATE_X86_I386_REQUIRE").is_some()
    {
        window32();
        return false;
    }
    let _ = std::io::Write::write_fmt(
        &mut std::io::stderr(),
        format_args!(
            "SKIP {}: no i386 window below 4 GiB (macOS needs com.apple.developer.cross-architecture-support: the entitled runner)\n",
            std::thread::current().name().unwrap_or("test")
        ),
    );
    true
}

/// The guest widths a test covers here, as `bits32` values: 64-bit, and 32-bit when this
/// process can map the i386 window ([`skip_i386`] prints the SKIP line when it can't).
pub fn guest_widths() -> &'static [bool] {
    if skip_i386() {
        &[false]
    } else {
        &[false, true]
    }
}

/// Run the i386 `case` (32-bit code, from the i386 window) in a fresh emulator with `mode` and
/// `cfg` (`bits32` set for both the state and the translator). The snapshot's eight 32-bit
/// registers are zero-extended first (WoW64's invariant, `Jit::run` checks it); the other eight
/// stay as they are (32-bit code cannot reach them). Hold [`lock`].
pub fn run_emulated32(
    case: &Case,
    mode: crate::Mode,
    cfg: crate::jit::Config,
) -> Result<(Snap, Vec<u8>), crate::Fault> {
    run_emulated32_with(case, mode, cfg, |_, _| {})
}

/// [`run_emulated32`] with `prep` applied to the emulator and the start state before the run
/// (exits, native bindings, FS base).
pub fn run_emulated32_with(
    case: &Case,
    mode: crate::Mode,
    mut cfg: crate::jit::Config,
    prep: impl FnOnce(&mut crate::Emulator, &mut crate::CpuState),
) -> Result<(Snap, Vec<u8>), crate::Fault> {
    let w = window32();
    assert!(case.code.len() <= CODE_LIMIT && case.data.len() <= DATA_MAX);
    // SAFETY: the i386 window is mapped read/write for the life of the process; `lock` callers
    // are its only users.
    let (code, data) = unsafe {
        (
            std::slice::from_raw_parts_mut(w.code as *mut u8, CODE_REGION),
            std::slice::from_raw_parts_mut(w.data as *mut u8, case.data.len()),
        )
    };
    code.fill(0xcc);
    code[..case.code.len()].copy_from_slice(case.code);
    data.copy_from_slice(case.data);
    cfg.bits32 = true;
    let mut emu = crate::Emulator::with_config(mode, cfg);
    let end = w.code + case.code.len() as u64;
    emu.add_exit(end);
    let slot = state_slot();
    // SAFETY: as in run_on (the slot is the 64-bit window's: host memory, any address).
    let cpu = unsafe {
        slot.write(case.snap.to_cpu(w.code));
        &mut *slot
    };
    cpu.bits32 = 1;
    for r in &mut cpu.gpr[..8] {
        *r &= 0xffff_ffff;
    }
    cpu.rip = w.code;
    prep(&mut emu, cpu);
    // SAFETY: the snippet's code and data live in the i386 window.
    let exit = unsafe { emu.run(cpu) };
    *LAST_STATS.lock().unwrap_or_else(|e| e.into_inner()) = emu.jit_stats();
    match exit {
        crate::Exit::Boundary(a) if a == end => {}
        crate::Exit::Boundary(a) => panic!("{}: stopped at unexpected boundary {a:#x}", case.name),
        crate::Exit::Fault(f) => return Err(f),
    }
    // SAFETY: the data region, read after the run.
    let out = unsafe { std::slice::from_raw_parts(w.data as *const u8, case.data.len()) }.to_vec();
    let mut snap = Snap::from_cpu(cpu);
    if mode == crate::Mode::Jit && !cfg.exact_de {
        snap.mxcsr |= NO_DE;
    }
    Ok((snap, out))
}

/// The JIT counters of the last [`run_emulated32`] (None for the interpreter).
static LAST_STATS: Mutex<Option<crate::jit::Stats>> = Mutex::new(None);

/// [`LAST_STATS`]: the JIT counters of the last [`run_emulated32`]. Hold [`lock`].
pub fn last_stats() -> Option<crate::jit::Stats> {
    *LAST_STATS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The state of the last run (an i386 one's x87 stack; the state at a fault, the fault
/// address): valid until the next run. Hold [`lock`].
pub fn last_state() -> crate::CpuState {
    // SAFETY: the slot holds the last run's plain-data state; `lock` callers are its only users.
    unsafe { (*state_slot()).clone() }
}

/// Where [`run_on`] keeps the guest state: after the data region's maximum size, at an offset
/// with mixed low bits (the window's base is aligned to `DATA_OFF`, so the address's low 20
/// bits are this offset's in every run, and the window extends past it). Not a round address:
/// a mutant reading a leftover pointer to the state should see bits that look like a value,
/// as with the stack addresses before, not zeros (which mimic a cleared field, e.g. bits 10-11
/// as "round to nearest", and let such mutants survive).
const STATE_OFF: u64 = 0xa5a0;

/// The slot's pointer: dereference it only while holding [`lock`] (one run at a time).
fn state_slot() -> *mut crate::CpuState {
    const _: () = assert!(
        STATE_OFF.is_multiple_of(16)
            && STATE_OFF as usize + std::mem::size_of::<crate::CpuState>() <= DATA_OFF as usize
    );
    (window().data + DATA_MAX as u64 + STATE_OFF) as *mut crate::CpuState
}

/// Describe the differences between two final states (empty when equal under `flag_mask`).
/// Marks a snapshot whose MXCSR.DE is not meaningful (see [`diff_with`]).
pub const NO_DE: u64 = 1 << 63;

pub fn diff(a: &(Snap, Vec<u8>), b: &(Snap, Vec<u8>), flag_mask: u64) -> String {
    diff_with(a, b, flag_mask, false)
}

/// Rosetta flips the sign of the NaN an SSE3 horizontal/alternating subtraction (HSUBPS,
/// HSUBPD, the subtracting lanes of ADDSUBPS/PD) propagates from its second operand, as
/// if the operand's sign had been inverted; x86 (SDM vol. 1 4.8.3.5) never changes a NaN's sign there, and
/// the emulator follows x86 (`interp::ROSETTA_HOP_NAN_QUIRK` reproduces Rosetta for tests).
/// True when `x` and `y` are 32-bit lanes that are the same NaN up to the sign.
pub fn nan_sign_only(x: u32, y: u32) -> bool {
    let nan = |v: u32| v & 0x7f80_0000 == 0x7f80_0000 && v & 0x7f_ffff != 0;
    nan(x) && nan(y) && x ^ y == 0x8000_0000
}

/// [`diff`]; with `nan_sign_lenient`, XMM lanes that differ only in a NaN's sign (see
/// [`nan_sign_only`]; 32-bit lanes, which also covers the high word of a double) are equal.
pub fn diff_with(
    a: &(Snap, Vec<u8>),
    b: &(Snap, Vec<u8>),
    flag_mask: u64,
    nan_sign_lenient: bool,
) -> String {
    let mut s = String::new();
    for r in 0..16 {
        if a.0.gpr[r] != b.0.gpr[r] {
            s += &format!("  r{r}: oracle {:#x} emu {:#x}\n", a.0.gpr[r], b.0.gpr[r]);
        }
    }
    // MXCSR: exception flags and controls (bits 0..15); DE only where the emulator tracks it
    // (bit 63 of a snapshot's mxcsr: produced by generated code without Config::exact_de)
    let mx_mask = if (a.0.mxcsr | b.0.mxcsr) & NO_DE != 0 {
        0xfffd
    } else {
        0xffff
    };
    if (a.0.mxcsr ^ b.0.mxcsr) & mx_mask != 0 {
        s += &format!(
            "  mxcsr: oracle {:#06x} emu {:#06x}\n",
            a.0.mxcsr & 0xffff,
            b.0.mxcsr & 0xffff
        );
    }
    if (a.0.rflags ^ b.0.rflags) & flag_mask != 0 {
        s += &format!(
            "  rflags: oracle {:#x} emu {:#x} (mask {flag_mask:#x})\n",
            a.0.rflags & flag_mask,
            b.0.rflags & flag_mask
        );
    }
    for r in 0..16 {
        let same = |x: [u64; 2], y: [u64; 2]| {
            (0..4).all(|k| {
                let (p, q) = (
                    (x[k / 2] >> (32 * (k % 2))) as u32,
                    (y[k / 2] >> (32 * (k % 2))) as u32,
                );
                p == q || (nan_sign_lenient && nan_sign_only(p, q))
            })
        };
        if !same(a.0.xmm[r], b.0.xmm[r]) {
            s += &format!("  xmm{r}: oracle {:x?} emu {:x?}\n", a.0.xmm[r], b.0.xmm[r]);
        }
    }
    if let Some(k) = (0..a.1.len()).find(|&k| a.1[k] != b.1[k]) {
        s += &format!(
            "  data[{k:#x}]: oracle {:#04x} emu {:#04x}\n",
            a.1[k], b.1[k]
        );
    }
    s
}

/// A starting state: random registers; RBX, RSI, RDI, RBP and RSP point into the data region.
pub fn random_snap(rng: &mut Rng, data_len: u64) -> Snap {
    let mut s = Snap::default();
    for r in 0..16 {
        s.gpr[r] = match rng.below(4) {
            0 => rng.below(256),
            1 => rng.u64() as u32 as u64,
            _ => rng.u64(),
        };
    }
    let d = window().data;
    s.gpr[crate::state::reg::RBX] = d;
    s.gpr[crate::state::reg::RSI] = d + 0x100;
    s.gpr[crate::state::reg::RDI] = d + 0x400;
    s.gpr[crate::state::reg::RBP] = d + data_len - 0x100;
    s.gpr[crate::state::reg::RSP] = d + data_len - 0x200;
    s.rflags = 0x202 | (rng.u64() & crate::state::fl::ARITH);
    s.mxcsr = 0x1f80;
    for x in s.xmm.iter_mut() {
        *x = [rng.u64(), rng.u64()];
    }
    s
}

/// The `Config` `vmmate_xtajit::i386_config()` builds when the environment is unset (including
/// hardware-TSO fallback, host FP probe and `VMMATE_X86_NAN_HW`'s `exact_nan` rule), for
/// `vmmate-x86`'s own i386 tests (which run on Linux under `scripts/x86-linux-jit-tests.py`,
/// where `vmmate-xtajit` is not built). Pinned field-for-field against
/// `vmmate_xtajit::i386_config()` by `vmmate-xtajit`'s `callinl_i386_engine` test.
pub fn i386_engine_config() -> crate::jit::Config {
    use crate::jit::{
        AVXQ_ALL, BLOCK_SIMD_DEFAULT, CALL_INLINE_DEFAULT, CodeAlign, Config, FSCOPE_ALL,
        IC_CALLINL_DEOPT_DEFAULT, REGION_DEFAULT, T2FUNC_HOT_DEFAULT, T2FUNC_K_DEFAULT, Tso,
        UNIT_CAP_DEFAULT,
    };
    let mut cfg = Config {
        tso: if crate::jit::enable_hw_tso() {
            Tso::Hardware
        } else {
            Tso::Rcpc
        },
        exact_nan: true,
        nan_defer: true,
        back_edge_checks: true,
        x87_carry: true,
        x87_pe_sticky: true,
        x87_vcache: true,
        x87_screen_run: true,
        x87_f64: true,
        x87_range: true,
        x87_static: true,
        x87_static_arith: true,
        x87_short: true,
        x87_g1: true,
        x87_neon: true,
        x87_neon_zone: true,
        x87_neon_fcomi: true,
        x87_fpcr_free: true,
        x87_window: true,
        vec_plain: true,
        inline_ec: false,
        ec_ret_slot: true,
        native_fpcr: true,
        fp_exceptions: crate::fpx::Switch::On,
        bits32: true,
        direct_native: true,
        direct_continue: true,
        tier2: 32,
        tier2_heat: 8,
        tier2_span: 4096,
        tier2_budget: 10,
        tier2_i386: true,
        ec_count_off: 0,
        flags_through_calls: true,
        x64_flags_calls: true,
        x64_heap: true,
        fault_flags: true,
        split_lock_exact: true,
        call_cont: true,
        call_next: true,
        cf_into_incdec: true,
        ycache_loop: true,
        given_up_checks: true,
        nzcv_into_jcc: true,
        x87_zone_links: true,
        native_forms: true,
        maskmov_inline: true,
        ic_calls: true,
        ic_jumps: true,
        jitapp: true,
        smc_trim: true,
        park_range: true,
        dispatch2: true,
        region_max: REGION_DEFAULT,
        avxq: AVXQ_ALL,
        align: CodeAlign::Loops,
        mmx_lazy: true,
        spinwait: true,
        pause_isb: true,
        fence_lite: true,
        rdtsc_plain: true,
        lock_inline: true,
        lock_faultsplit: true,
        flag_inline: true,
        t2_poll: true,
        t2_ret_fwd: true,
        call_lit: true,
        ring_fault: true,
        ring_keep: true,
        cc128: true,
        xlate_pool: true,
        xlate_jcc: true,
        lockfree_hits: true,
        addr32_fold: true,
        addr32_carry: true,
        statemap: true,
        flags2: true,
        ywb: true,
        unit_cap: UNIT_CAP_DEFAULT,
        call_inline: true,
        call_inline_max: CALL_INLINE_DEFAULT,
        call_inline_big: 0,
        call_inline_unit: true,
        call_inline_x87: true,
        tier2_func: true,
        t2func_hot: T2FUNC_HOT_DEFAULT,
        t2func_k: T2FUNC_K_DEFAULT,
        t2func_callout: true,
        simd_lower: true,
        shuf_single: true,
        maddubs_keep: true,
        rep_chunk: true,
        mmxv: true,
        shuf_two: true,
        blend_mask: true,
        int_fast: true,
        zero_idiom: true,
        rep_bulk: true,
        nan_acc2: true,
        mmxwb: true,
        mmx_warm: true,
        mmxr: true,
        mmx_loop: true,
        vra: true,
        loop_steady: true,
        max_block_insts_simd: BLOCK_SIMD_DEFAULT,
        stage_jit: true,
        prelock: true,
        fallsb: false,
        fallsb_back: true,
        fallsb_f2: true,
        ind_probe: true,
        flagx: true,
        nzcv_carrier: true,
        rmw_pend: true,
        fscope: FSCOPE_ALL,
        narrow_fast: true,
        flags_nzcv: true,
        shld_fast: true,
        carrier_rec: true,
        carrier_dyn_ext: true,
        carrier_edge_trim: true,
        bcond_exact: true,
        ret_hoist: true,
        stub_mat: true,
        leaf_poll: true,
        ic_miss_trim: true,
        ic_callinl: true,
        ic_callinl_deopt: IC_CALLINL_DEOPT_DEFAULT,
        ..Config::default()
    };
    let (inert, afpcr) = crate::jit::probe_fp_host();
    cfg.afpcr = afpcr;
    if inert {
        cfg.afp = false;
    }
    if cfg.tso == Tso::Hardware && !cfg.afp {
        cfg.exact_nan = false;
    }
    cfg
}
