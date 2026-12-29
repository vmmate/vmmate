//! Host-level crash reports without the macOS crash dialog.
//!
//! A Windows exception in a guest program ends in winedbg (crash.rs). A *host* crash does not:
//! an abort in libmalloc (heap corruption), a fault in Wine's unix side or in the x86 emulator's
//! own threads kills the process with a signal, and macOS's ReportCrash then writes an `.ips`
//! and, for a process with a window-server connection (every `wine` process with winemac or
//! winemagic), shows "wine quit unexpectedly" on the person's screen: test runs left those
//! dialogs to dismiss (2026-10-28, a Firefox close cycle).
//!
//! The environment host is the parent of every engine process of its environment, and a task's
//! exception ports are inherited across fork and exec. So the host takes the task-level
//! EXC_CRASH and EXC_CORPSE_NOTIFY ports for itself before it starts anything: the kernel
//! offers a dying descendant's crash to the task port first, and a handler that answers
//! KERN_SUCCESS ends the search, so the host-level port (ReportCrash) never sees it (measured:
//! no `.ips`, the child still ends with its signal, and its parent's waitpid status is the
//! same). Other exception types (EXC_BAD_ACCESS, ...) keep their default path: the kernel still
//! turns them into the signals Wine's handlers rely on.
//!
//! The handler writes what an agent needs instead, into the environment's crash directory
//! (`C:\ProgramData\vmmate\crashes`, the one the controller already collects from:
//! crash.rs), named `<time>-<pid>-host.txt`: the process and its run, the exception and
//! signal, and every thread's registers and frame-pointer backtrace as `image + offset` with
//! the images' load addresses and UUIDs, so offsets symbolicate with `atos -l` against the
//! build with that UUID. `VMMATE_HOST_CRASH_REPORTER=macos` in the controller's environment
//! keeps macOS's reporter instead (the host is then not registered).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

type MachPort = u32;
type KernReturn = i32;

const EXC_CRASH: i32 = 10;
const EXC_CORPSE_NOTIFY: i32 = 13;
const EXC_MASK_CRASH: u32 = 1 << EXC_CRASH;
const EXC_MASK_CORPSE_NOTIFY: u32 = 1 << EXC_CORPSE_NOTIFY;
const EXCEPTION_DEFAULT: i32 = 1;
const MACH_EXCEPTION_CODES: i32 = 0x8000_0000u32 as i32;
const THREAD_STATE_NONE: i32 = 5; // mach/arm/thread_status.h
const ARM_THREAD_STATE64: i32 = 6;
const ARM_THREAD_STATE64_COUNT: u32 = 68;
const TASK_DYLD_INFO: u32 = 17;
const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
const MACH_RCV_MSG: i32 = 2;
/// MACH_RCV_TRAILER_ELEMENTS(MACH_RCV_TRAILER_AUDIT): the trailer carries the sender's audit token.
const MACH_RCV_TRAILER_AUDIT_OPT: i32 = 3 << 24;
const MACH_RCV_TOO_LARGE: KernReturn = 0x1000_4004;
const MACH_SEND_MSG: i32 = 1;
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const MACH_MSG_PORT_DESCRIPTOR: u8 = 0;
/// A send right as a received port descriptor carries it (MACH_MSG_TYPE_PORT_SEND).
const MACH_MSG_TYPE_PORT_SEND: u8 = 17;
/// mach_exception_raise's request without trailer: header, body, two port descriptors, NDR,
/// exception, codeCnt (68 bytes), then codeCnt 64-bit codes.
const RAISE_FIXED: u32 = 68;
/// mach_exc.defs: mach_exception_raise (EXCEPTION_DEFAULT | MACH_EXCEPTION_CODES).
const MSG_RAISE: i32 = 2405;

unsafe extern "C" {
    static mach_task_self_: MachPort;
    fn mach_port_allocate(task: MachPort, right: u32, name: *mut MachPort) -> KernReturn;
    fn mach_port_insert_right(
        task: MachPort,
        name: MachPort,
        poly: MachPort,
        ty: u32,
    ) -> KernReturn;
    fn mach_port_deallocate(task: MachPort, name: MachPort) -> KernReturn;
    fn mach_msg_destroy(msg: *mut MsgHeader);
    fn task_set_exception_ports(
        task: MachPort,
        mask: u32,
        port: MachPort,
        behavior: i32,
        flavor: i32,
    ) -> KernReturn;
    fn mach_msg(
        msg: *mut MsgHeader,
        option: i32,
        send_size: u32,
        rcv_size: u32,
        rcv_name: MachPort,
        timeout: u32,
        notify: MachPort,
    ) -> KernReturn;
    fn pid_for_task(task: MachPort, pid: *mut i32) -> KernReturn;
    fn thread_get_state(
        thread: MachPort,
        flavor: i32,
        state: *mut u32,
        count: *mut u32,
    ) -> KernReturn;
    fn task_threads(task: MachPort, list: *mut *mut MachPort, count: *mut u32) -> KernReturn;
    fn task_info(task: MachPort, flavor: u32, info: *mut u32, count: *mut u32) -> KernReturn;
    fn mach_vm_read_overwrite(
        task: MachPort,
        addr: u64,
        size: u64,
        data: u64,
        out: *mut u64,
    ) -> KernReturn;
    fn mach_vm_deallocate(task: MachPort, addr: u64, size: u64) -> KernReturn;
    fn proc_pidpath(pid: i32, buf: *mut libc::c_void, size: u32) -> i32;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MsgHeader {
    bits: u32,
    size: u32,
    remote: MachPort,
    local: MachPort,
    voucher: MachPort,
    id: i32,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy, Default)]
struct PortDesc {
    name: MachPort,
    pad1: u32,
    pad2: u16,
    disposition: u8,
    ty: u8,
}

/// mach_exception_raise's request, as MIG lays it out (pack 4), with room for the trailer.
#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct RaiseReq {
    head: MsgHeader,
    descriptors: u32,
    thread: PortDesc,
    task: PortDesc,
    ndr: [u8; 8],
    exception: i32,
    code_cnt: u32,
    code: [i64; 2],
    trailer: [u8; 256],
}

#[repr(C, packed(4))]
struct RaiseReply {
    head: MsgHeader,
    ndr: [u8; 8],
    ret: KernReturn,
}

/// NDR_record: what MIG replies carry.
const NDR: [u8; 8] = [0, 0, 0, 0, 1, 0, 0, 0];

fn self_task() -> MachPort {
    // SAFETY: a plain read of libSystem's task-self port name.
    unsafe { mach_task_self_ }
}

/// The environment's directory (`WINEPREFIX` of the first program the host started).
static PREFIX: OnceLock<PathBuf> = OnceLock::new();

/// Note the environment directory from a spawn request's environment.
pub fn note_prefix(env: &[(String, String)]) {
    if PREFIX.get().is_none()
        && let Some((_, v)) = env.iter().find(|(k, _)| k == "WINEPREFIX")
        && Path::new(v).is_absolute()
    {
        let _ = PREFIX.set(PathBuf::from(v));
    }
}

/// Whether the controller keeps macOS's crash reporter (`VMMATE_HOST_CRASH_REPORTER=macos`).
pub fn keep_macos_reporter() -> bool {
    vmmate_brand::var_os("VMMATE_HOST_CRASH_REPORTER").is_some_and(|v| v == "macos")
}

/// The variable the controller passes to the host (set: the host leaves crashes to macOS).
pub const HOST_ENV: &str = "VMMATE_HOST_CRASH_REPORTER";

/// Reports written so far by this process's handler (`nocrash` and the tests wait on it).
static REPORTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Take this task's crash ports (inherited by every process the host starts from now on) and
/// serve them on a thread. False when a step failed (macOS's reporter then stays in charge).
/// Once per process: later calls answer the first one's result.
pub fn install() -> bool {
    static DONE: OnceLock<bool> = OnceLock::new();
    *DONE.get_or_init(install_once)
}

fn install_once() -> bool {
    let mut port: MachPort = 0;
    // SAFETY: plain Mach calls on our own task with out-pointers to locals.
    unsafe {
        if mach_port_allocate(self_task(), MACH_PORT_RIGHT_RECEIVE, &mut port) != 0
            || mach_port_insert_right(self_task(), port, port, MACH_MSG_TYPE_MAKE_SEND) != 0
        {
            return false;
        }
    }
    let spawned = std::thread::Builder::new()
        .name("hostcrash".into())
        .stack_size(512 << 10)
        .spawn(move || serve(port));
    if spawned.is_err() {
        return false;
    }
    // SAFETY: our own task, a port we hold a send right to.
    unsafe {
        task_set_exception_ports(
            self_task(),
            EXC_MASK_CRASH | EXC_MASK_CORPSE_NOTIFY,
            port,
            EXCEPTION_DEFAULT | MACH_EXCEPTION_CODES,
            THREAD_STATE_NONE,
        ) == 0
    }
}

/// Whether a received message is the kernel's mach_exception_raise: complex, exactly two port
/// descriptors carrying send rights, a size matching its code count, and an audit trailer
/// naming the kernel (pid 0). Every engine process can get a send right to this port
/// (task_get_exception_ports on itself), so anything else is a forgery and is never acted on.
fn is_kernel_raise(req: &RaiseReq) -> bool {
    let head = req.head;
    let (t, k, cnt) = (req.thread, req.task, req.code_cnt);
    let send_right =
        |d: PortDesc| d.ty == MACH_MSG_PORT_DESCRIPTOR && d.disposition == MACH_MSG_TYPE_PORT_SEND;
    head.id == MSG_RAISE
        && head.bits & MACH_MSGH_BITS_COMPLEX != 0
        && req.descriptors == 2
        && head.size >= RAISE_FIXED
        && send_right(t)
        && send_right(k)
        && cnt <= 2
        && head.size == RAISE_FIXED + 8 * cnt
        && audit_pid(req) == Some(0)
}

/// The sender's pid from the audit trailer the receive asked for (audit_token_t val[5]).
fn audit_pid(req: &RaiseReq) -> Option<u32> {
    // mach_msg_audit_trailer_t at the message's end: type, size, seqno, sender security token
    // (2 words), audit token (8 words; pid is word 5)
    let off = req.head.size as usize;
    // SAFETY: RaiseReq is plain data (integers only); its bytes are readable as a slice.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (req as *const RaiseReq).cast::<u8>(),
            std::mem::size_of::<RaiseReq>(),
        )
    };
    let word = |k: usize| {
        let o = off + 4 * k;
        bytes
            .get(o..o + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let (ty, size) = (word(0)?, word(1)?);
    if ty != 0 || size < 52 {
        return None;
    }
    word(5 + 5)
}

fn serve(port: MachPort) {
    let mut last_pid = 0;
    loop {
        // SAFETY: an all-zero request is a valid receive buffer.
        let mut req: RaiseReq = unsafe { std::mem::zeroed() };
        // No MACH_RCV_LARGE: a message bigger than the buffer is dequeued and destroyed by the
        // kernel (MACH_RCV_TOO_LARGE) instead of staying at the head of the queue, where any
        // sender could park one and stall every later crash report.
        // SAFETY: receive into our buffer, its size given.
        let kr = unsafe {
            mach_msg(
                &raw mut req.head,
                MACH_RCV_MSG | MACH_RCV_TRAILER_AUDIT_OPT,
                0,
                std::mem::size_of::<RaiseReq>() as u32,
                port,
                0,
                0,
            )
        };
        if kr == MACH_RCV_TOO_LARGE {
            continue;
        }
        if kr != 0 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            continue;
        }
        if !is_kernel_raise(&req) {
            // not the kernel's exception message: release the rights it carried, no reply
            // SAFETY: a message we just received; its rights are ours to destroy.
            unsafe { mach_msg_destroy(&raw mut req.head) };
            continue;
        }
        let head = req.head;
        let (thread, task) = (req.thread.name, req.task.name);
        let mut pid = 0;
        // SAFETY: a task port from the message, an out-pointer to a local.
        unsafe { pid_for_task(task, &mut pid) };
        // EXC_CRASH and a corpse notification can both come for one death: one report
        if pid != last_pid || req.exception == EXC_CRASH {
            let text = report(pid, task, thread, req.exception, req.code);
            write_report(pid, &text);
            REPORTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            last_pid = pid;
        }
        let mut rep = RaiseReply {
            head: MsgHeader {
                // MACH_MSGH_BITS(remote disposition of the request, 0)
                bits: head.bits & 0x1f,
                size: std::mem::size_of::<RaiseReply>() as u32,
                remote: head.remote,
                local: 0,
                voucher: 0,
                id: head.id + 100,
            },
            ndr: NDR,
            // KERN_SUCCESS: handled, so the search ends here (no ReportCrash)
            ret: 0,
        };
        // SAFETY: a reply to the request's reply port; the two send rights of the validated
        // descriptors released.
        unsafe {
            mach_msg(
                &raw mut rep.head,
                MACH_SEND_MSG,
                std::mem::size_of::<RaiseReply>() as u32,
                0,
                0,
                0,
                0,
            );
            if thread != 0 {
                mach_port_deallocate(self_task(), thread);
            }
            if task != 0 {
                mach_port_deallocate(self_task(), task);
            }
        }
    }
}

/// Read `n` bytes of the task at `a` (None when unmapped).
fn read(task: MachPort, a: u64, n: usize) -> Option<Vec<u8>> {
    let mut v = vec![0u8; n];
    let mut got = 0u64;
    // SAFETY: the kernel writes at most `n` bytes into our buffer.
    let kr = unsafe { mach_vm_read_overwrite(task, a, n as u64, v.as_mut_ptr() as u64, &mut got) };
    (kr == 0 && got as usize == n).then_some(v)
}

fn read_u64(task: MachPort, a: u64) -> Option<u64> {
    read(task, a, 8).map(|b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])))
}

fn read_cstr(task: MachPort, a: u64) -> Option<String> {
    let mut out = Vec::new();
    let mut p = a;
    while out.len() < 1024 {
        // page-safe chunks: never across a page the string does not reach
        let chunk = (0x4000 - (p & 0x3fff)).min(64) as usize;
        let b = read(task, p, chunk)?;
        if let Some(z) = b.iter().position(|&c| c == 0) {
            out.extend_from_slice(&b[..z]);
            return Some(String::from_utf8_lossy(&out).into_owned());
        }
        out.extend_from_slice(&b);
        p += chunk as u64;
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// A loaded image: load address, __TEXT size, path, UUID.
struct Image {
    base: u64,
    size: u64,
    path: String,
    uuid: Option<[u8; 16]>,
}

/// The task's images (dyld's all_image_infos), sorted by address.
fn images(task: MachPort) -> Vec<Image> {
    let mut info = [0u32; 5];
    let mut cnt = 5u32;
    // SAFETY: TASK_DYLD_INFO fills five words.
    if unsafe { task_info(task, TASK_DYLD_INFO, info.as_mut_ptr(), &mut cnt) } != 0 {
        return Vec::new();
    }
    let all = info[0] as u64 | (info[1] as u64) << 32;
    let Some(h) = read(task, all, 16) else {
        return Vec::new();
    };
    let count = u32::from_le_bytes([h[4], h[5], h[6], h[7]]).min(4096) as usize;
    let arr = u64::from_le_bytes(h[8..16].try_into().unwrap_or([0; 8]));
    let Some(raw) = read(task, arr, count * 24) else {
        return Vec::new();
    };
    let mut v: Vec<Image> = raw
        .as_chunks::<24>()
        .0
        .iter()
        .map(|e| {
            let base = u64::from_le_bytes(e[0..8].try_into().unwrap_or([0; 8]));
            let path = u64::from_le_bytes(e[8..16].try_into().unwrap_or([0; 8]));
            let (size, uuid) = text_size_uuid(task, base);
            Image {
                base,
                size,
                path: read_cstr(task, path).unwrap_or_default(),
                uuid,
            }
        })
        .collect();
    v.sort_by_key(|i| i.base);
    v
}

/// An image's __TEXT size and LC_UUID from its Mach-O header in the task.
fn text_size_uuid(task: MachPort, base: u64) -> (u64, Option<[u8; 16]>) {
    let Some(h) = read(task, base, 32) else {
        return (0, None);
    };
    if u32::from_le_bytes([h[0], h[1], h[2], h[3]]) != 0xfeed_facf {
        return (0, None);
    }
    let ncmds = u32::from_le_bytes([h[16], h[17], h[18], h[19]]) as usize;
    let size = (u32::from_le_bytes([h[20], h[21], h[22], h[23]]) as usize).min(64 << 10);
    let Some(c) = read(task, base + 32, size) else {
        return (0, None);
    };
    let (mut text, mut uuid, mut o) = (0u64, None, 0usize);
    for _ in 0..ncmds {
        if o + 8 > c.len() {
            break;
        }
        let cmd = u32::from_le_bytes([c[o], c[o + 1], c[o + 2], c[o + 3]]);
        let len = u32::from_le_bytes([c[o + 4], c[o + 5], c[o + 6], c[o + 7]]) as usize;
        if len < 8 || o + len > c.len() {
            break;
        }
        match cmd {
            // LC_SEGMENT_64 "__TEXT": vmsize at +32
            0x19 if &c[o + 8..o + 14] == b"__TEXT" && len >= 40 => {
                text = u64::from_le_bytes(c[o + 32..o + 40].try_into().unwrap_or([0; 8]));
            }
            // LC_UUID
            0x1b if len >= 24 => uuid = c[o + 8..o + 24].try_into().ok(),
            _ => {}
        }
        o += len;
    }
    (text, uuid)
}

fn where_is(imgs: &[Image], a: u64) -> String {
    let i = imgs.partition_point(|m| m.base <= a);
    match i.checked_sub(1).map(|k| &imgs[k]) {
        Some(m) if a - m.base < m.size.max(1) => {
            let name = m.path.rsplit('/').next().unwrap_or(&m.path);
            format!("{name} + {:#x}", a - m.base)
        }
        _ => "?".into(),
    }
}

/// Strip pointer-authentication bits from a code address.
fn strip(a: u64) -> u64 {
    a & ((1u64 << 47) - 1)
}

fn thread_text(task: MachPort, t: MachPort, imgs: &[Image], frames: usize, out: &mut String) {
    let mut st = [0u32; ARM_THREAD_STATE64_COUNT as usize];
    let mut cnt = ARM_THREAD_STATE64_COUNT;
    // SAFETY: the arm64 thread state fits the buffer we give with its count.
    if unsafe { thread_get_state(t, ARM_THREAD_STATE64, st.as_mut_ptr(), &mut cnt) } != 0 {
        let _ = writeln!(out, "  (no thread state)");
        return;
    }
    let r = |k: usize| st[2 * k] as u64 | (st[2 * k + 1] as u64) << 32;
    let (fp, lr, sp, pc) = (r(29), strip(r(30)), r(31), strip(r(32)));
    let _ = writeln!(
        out,
        "  pc {pc:#x} lr {lr:#x} sp {sp:#x} fp {fp:#x}  x0 {:#x} x1 {:#x} x2 {:#x}",
        r(0),
        r(1),
        r(2)
    );
    let _ = writeln!(out, "    0 {pc:#018x} {}", where_is(imgs, pc));
    let _ = writeln!(out, "    1 {lr:#018x} {} (lr)", where_is(imgs, lr));
    let mut f = fp;
    for n in 2..frames {
        if f == 0 || f & 7 != 0 {
            break;
        }
        let (Some(next), Some(ret)) = (read_u64(task, f), read_u64(task, f + 8)) else {
            break;
        };
        let ret = strip(ret);
        if ret == 0 {
            break;
        }
        let _ = writeln!(out, "  {n:>3} {ret:#018x} {}", where_is(imgs, ret));
        if next <= f {
            break;
        }
        f = next;
    }
}

/// argv[0..] and the environment of `pid` (KERN_PROCARGS2), when readable.
fn procargs(pid: i32) -> (Vec<String>, Vec<String>) {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut buf = vec![0u8; 256 << 10];
    let mut len = buf.len();
    // SAFETY: sysctl into our buffer with its length.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len < 4 {
        return (Vec::new(), Vec::new());
    }
    let argc = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]).max(0) as usize;
    let mut parts = buf[4..len].split(|&c| c == 0).filter(|s| !s.is_empty());
    let _exec_path = parts.next();
    let strs: Vec<String> = parts
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let argv = strs.iter().take(argc).cloned().collect();
    let env = strs.into_iter().skip(argc).collect();
    (argv, env)
}

fn report(pid: i32, task: MachPort, thread: MachPort, exc: i32, code: [i64; 2]) -> String {
    let mut path = [0u8; 1024];
    // SAFETY: proc_pidpath writes at most the given size.
    let n = unsafe { proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    let exe = if n > 0 {
        String::from_utf8_lossy(&path[..n as usize]).into_owned()
    } else {
        String::new()
    };
    let (argv, env) = procargs(pid);
    // the Windows program a Wine process runs (its argv names it), else the host executable
    let program = argv
        .iter()
        .find(|a| a.contains('\\') || a.to_ascii_lowercase().ends_with(".exe"))
        .cloned()
        .unwrap_or_else(|| exe.clone());
    let run = env
        .iter()
        .find_map(|e| e.strip_prefix("VMMATE_RUN="))
        .map(str::to_string);
    let mut s = String::new();
    let _ = writeln!(s, "vmmate host crash report");
    let _ = writeln!(s, "Process: {pid:04x} {program}");
    if let Some(r) = run {
        let _ = writeln!(s, "Run: {r}");
    }
    // EXC_CRASH's code[0]: signal << 24 | original exception << 20 | original code
    let c0 = code[0] as u64;
    let (sig, orig) = ((c0 >> 24) & 0xff, (c0 >> 20) & 0xf);
    let signame = match sig {
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGEMT",
        8 => "SIGFPE",
        10 => "SIGBUS",
        11 => "SIGSEGV",
        12 => "SIGSYS",
        _ => "",
    };
    let _ = writeln!(
        s,
        "Host exception: {} (type {exc}), signal {sig} {signame}, original exception {orig}, codes {:#x} {:#x}",
        if exc == EXC_CRASH {
            "EXC_CRASH"
        } else {
            "EXC_CORPSE_NOTIFY"
        },
        code[0],
        code[1]
    );
    let _ = writeln!(s, "Executable: {exe}");
    let _ = writeln!(s, "Arguments: {}", argv.join(" "));
    let _ = writeln!(
        s,
        "(caught by the environment host instead of macOS's crash reporter: no dialog, no .ips)"
    );
    let imgs = images(task);
    let _ = writeln!(s, "\nCrashed thread:");
    thread_text(task, thread, &imgs, 64, &mut s);
    let mut list: *mut MachPort = std::ptr::null_mut();
    let mut cnt = 0u32;
    // SAFETY: task_threads allocates the list in our task; freed below.
    if unsafe { task_threads(task, &mut list, &mut cnt) } == 0 && !list.is_null() {
        // SAFETY: the kernel gave `cnt` thread ports at `list`.
        let ts = unsafe { std::slice::from_raw_parts(list, cnt as usize) }.to_vec();
        for (k, &t) in ts.iter().enumerate() {
            let _ = writeln!(
                s,
                "\nThread {k}{}:",
                if t == thread { " (crashed)" } else { "" }
            );
            thread_text(task, t, &imgs, 24, &mut s);
        }
        // SAFETY: the ports and the list task_threads gave us.
        unsafe {
            for &t in &ts {
                mach_port_deallocate(self_task(), t);
            }
            mach_vm_deallocate(self_task(), list as u64, (cnt as u64) * 4);
        }
    }
    let _ = writeln!(s, "\nImages:");
    for m in &imgs {
        let uuid = m.uuid.map_or(String::new(), |u| {
            u.iter().map(|b| format!("{b:02x}")).collect::<String>()
        });
        let _ = writeln!(s, "  {:#014x} {:#9x} {uuid} {}", m.base, m.size, m.path);
    }
    s
}

/// Reports with the same pid in the same second (a pid reused, EXC_CRASH plus a corpse
/// notification) still get their own names.
static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn report_name(pid: i32) -> String {
    // SAFETY: zeroed tm is a valid out-buffer for localtime_r.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: plain libc time calls with valid pointers.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        libc::localtime_r(&now, &mut tm);
    }
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{pid:04x}-{seq}-host.txt",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Where reports go when the environment's directory is unknown or refuses the write: the data
/// folder's `logs/host-crashes` (host-owned; inside an environment's sandbox this may be denied
/// too, and stderr is the last resort).
fn host_dir() -> PathBuf {
    crate::default_home().join("logs").join("host-crashes")
}

/// Set by [`nocrash_main`]: every report also goes to the data folder's `logs/host-crashes`,
/// the one place harness checks read for crashes the handler kept from ReportCrash
/// (scripts/mac-crashes.py, engine-probes.py).
static NOCRASH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn write_report(pid: i32, text: &str) {
    let name = report_name(pid);
    let written = deliver(
        PREFIX.get().map(PathBuf::as_path),
        &host_dir(),
        &name,
        text,
        NOCRASH.load(std::sync::atomic::Ordering::SeqCst),
    );
    match written {
        Some(p) => eprintln!(
            "vmmate: host crash of pid {pid} reported in {}",
            p.display()
        ),
        None => {
            eprintln!("vmmate: host crash of pid {pid} (no report file could be written)");
            eprint!("{text}");
        }
    }
}

/// [`write_report_in`], and with `also_host` (`nocrash`) a copy in `host` when the report went to
/// the environment: the harness checks find every report there. The path written first.
fn deliver(
    prefix: Option<&Path>,
    host: &Path,
    name: &str,
    text: &str,
    also_host: bool,
) -> Option<PathBuf> {
    let written = write_report_in(prefix, host, name, text);
    if also_host && written.as_deref().is_some_and(|p| p.parent() != Some(host)) {
        let _ = write_report_in(None, host, name, text);
    }
    written
}

/// Write a report named `name` into the environment's crash directory under `prefix` (the
/// guest's: every component opened without following a link, the file created exclusively and
/// `O_NOFOLLOW`), else into `host`. The path written, or None.
fn write_report_in(prefix: Option<&Path>, host: &Path, name: &str, text: &str) -> Option<PathBuf> {
    if let Some(prefix) = prefix {
        let dir = prefix.join(crate::crash::GUEST_DIR);
        if let Ok(fd) = crate::guestfs::create_dir_all(prefix, &dir)
            && create_at(&fd, name, text).is_ok()
        {
            return Some(dir.join(name));
        }
    }
    std::fs::create_dir_all(host).ok()?;
    let fd = crate::guestfs::open_dir(host, host).ok()?;
    create_at(&fd, name, text).ok()?;
    prune_host_reports(host, MAX_HOST_REPORTS);
    Some(host.join(name))
}

/// Most reports kept in the data folder's `logs/host-crashes`: harness parents (check.sh, the
/// queue runner, detach.sh) run under `nocrash` (TP1), and tests crash children on purpose.
const MAX_HOST_REPORTS: usize = 2000;

/// Remove the oldest reports beyond `keep` (names start with their local time, so they sort
/// by age); only our own `*-host.txt` files.
fn prune_host_reports(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<std::ffi::OsString> = rd
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| n.to_string_lossy().ends_with("-host.txt"))
        .collect();
    if names.len() <= keep {
        return;
    }
    names.sort();
    for n in &names[..names.len() - keep] {
        let _ = std::fs::remove_file(dir.join(n));
    }
}

/// Create `name` in the open directory `dir` (new file only, never through a link) and write it.
fn create_at(dir: &std::os::fd::OwnedFd, name: &str, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::fd::{AsRawFd, FromRawFd};
    let n = std::ffi::CString::new(name).map_err(std::io::Error::other)?;
    // SAFETY: `dir` is an open directory, `n` NUL-terminated; a new file, no link followed.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            n.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd was just opened and is owned here.
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    f.write_all(text.as_bytes())
}

/// The command [`nocrash_main`] runs, for [`forward`] (0: none yet).
static FORWARD_TO: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

extern "C" fn forward(sig: libc::c_int) {
    let pid = FORWARD_TO.load(std::sync::atomic::Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: kill(2) is async-signal-safe.
        unsafe { libc::kill(pid, sig) };
    }
}

/// Signals whose default action is a crash (a core): the ones that come with EXC_CRASH.
fn crash_signal(sig: i32) -> bool {
    matches!(
        sig,
        libc::SIGQUIT
            | libc::SIGILL
            | libc::SIGTRAP
            | libc::SIGABRT
            | libc::SIGEMT
            | libc::SIGFPE
            | libc::SIGBUS
            | libc::SIGSEGV
            | libc::SIGSYS
    )
}

/// `vmmate nocrash -- <cmd> [args...]`: run a command (a direct `wine` run, a probe) with this
/// process's crash handler, so a host crash of it or of anything it starts while this runs is
/// reported (into `$WINEPREFIX`'s crash directory, else the data folder's `logs/host-crashes`)
/// instead of reaching macOS's dialog and `.ips`. Exits with the command's status (128 + the
/// signal for a signal). Processes that outlive the command (wineserver) leave the handler
/// with it: their later crashes go to macOS again.
#[allow(
    clippy::disallowed_methods,
    reason = "a developer tool that runs the given command as the user asked, unconfined, like a shell"
)]
pub fn nocrash_main(args: &[String]) -> i32 {
    let cmd = match args {
        [dd, rest @ ..] if dd == "--" && !rest.is_empty() => rest,
        [first, ..] if first != "--" => args,
        _ => {
            eprintln!("usage: vmmate nocrash -- <command> [args...]");
            return 2;
        }
    };
    if let Ok(p) = std::env::var("WINEPREFIX") {
        note_prefix(&[("WINEPREFIX".into(), p)]);
    }
    NOCRASH.store(true, std::sync::atomic::Ordering::SeqCst);
    if !install() {
        eprintln!("vmmate nocrash: could not take the crash ports; macOS's reporter stays");
    }
    let before = REPORTS.load(std::sync::atomic::Ordering::SeqCst);
    // TERM, INT and HUP sent to this wrapper (`kill <pid>`, a timeout, a closed terminal) go
    // on to the command, so stopping a wrapped check.sh stops it too.
    // Blocked across the spawn: a signal in between waits until the child's pid is known.
    let fwd = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];
    // SAFETY: an all-zero sigset_t is a valid value to initialise.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: plain sigset calls on a local set; the mask is this thread's.
    unsafe {
        libc::sigemptyset(&mut set);
        for s in fwd {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    // (clean_signal_mask gives the child an empty mask; the handlers below come after the spawn)
    let child = crate::policy::clean_signal_mask(&mut std::process::Command::new(&cmd[0]))
        .args(&cmd[1..])
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            eprintln!("vmmate nocrash: {}: {e}", cmd[0]);
            return 127;
        }
    };
    FORWARD_TO.store(child.id() as i32, std::sync::atomic::Ordering::SeqCst);
    for s in fwd {
        // SAFETY: an async-signal-safe handler (an atomic load and kill(2)).
        unsafe { libc::signal(s, forward as *const () as libc::sighandler_t) };
    }
    // SAFETY: as above.
    unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) };
    let st = loop {
        match child.wait() {
            Ok(st) => break st,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                FORWARD_TO.store(0, std::sync::atomic::Ordering::SeqCst);
                eprintln!("vmmate nocrash: wait for {}: {e}", cmd[0]);
                return 1;
            }
        }
    };
    // reaped: its pid may be reused from now on, so nothing more is forwarded to it (a TERM
    // during the crash report wait below just ends this wrapper)
    FORWARD_TO.store(0, std::sync::atomic::Ordering::SeqCst);
    use std::os::unix::process::ExitStatusExt;
    if let Some(sig) = st.signal() {
        // a signal without a crash (TERM, INT, KILL...): end with it too, as the command did,
        // so a caller sees the same status as without the wrapper (no report is involved)
        if !crash_signal(sig) {
            // SAFETY: default disposition, then the signal to ourselves.
            unsafe {
                libc::signal(sig, libc::SIG_DFL);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                libc::kill(libc::getpid(), sig);
            }
            return 128 + sig;
        }
        // the report is written before the kernel's reply wait ends, but the exit status can
        // reach us first: give the handler a moment to finish
        if crash_signal(sig) {
            for _ in 0..50 {
                if REPORTS.load(std::sync::atomic::Ordering::SeqCst) > before {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        return 128 + sig;
    }
    st.code().unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn task_get_exception_ports(
            task: MachPort,
            mask: u32,
            masks: *mut u32,
            count: *mut u32,
            ports: *mut MachPort,
            behaviors: *mut i32,
            flavors: *mut i32,
        ) -> KernReturn;
        fn mach_port_get_refs(
            task: MachPort,
            name: MachPort,
            right: u32,
            refs: *mut u32,
        ) -> KernReturn;
    }
    const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
    const MACH_SEND_TIMEOUT: i32 = 0x10;
    const MACH_PORT_RIGHT_SEND: u32 = 0;

    /// The crash port, as any process that inherited it can get it.
    fn handler_port() -> MachPort {
        let (mut masks, mut ports, mut beh, mut fl) =
            ([0u32; 32], [0u32; 32], [0i32; 32], [0i32; 32]);
        let mut cnt = 32u32;
        // SAFETY: arrays of 32 with their count.
        let kr = unsafe {
            task_get_exception_ports(
                self_task(),
                EXC_MASK_CRASH,
                masks.as_mut_ptr(),
                &mut cnt,
                ports.as_mut_ptr(),
                beh.as_mut_ptr(),
                fl.as_mut_ptr(),
            )
        };
        assert_eq!(kr, 0);
        (0..cnt as usize)
            .find(|&k| masks[k] & EXC_MASK_CRASH != 0)
            .map(|k| ports[k])
            .expect("crash port")
    }

    fn send(head: *mut MsgHeader, size: u32) -> KernReturn {
        // SAFETY: `head` starts a message of `size` bytes.
        unsafe { mach_msg(head, MACH_SEND_MSG | MACH_SEND_TIMEOUT, size, 0, 0, 2000, 0) }
    }

    fn reports_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|d| {
                d.filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A child that aborts under the host's crash port: the handler writes a report naming the
    /// signal and the abort frames, and the child still ends with SIGABRT, also after a
    /// sender parked an oversized message on the port (once hung the handler) and sent
    /// forged mach_exception_raise messages (once made it deallocate names of the sender's
    /// choosing, or report a crash that did not happen).
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test re-runs its own binary as the crashing child; no confinement involved"
    )]
    fn a_crashing_child_is_reported_here_despite_junk_on_the_port() {
        let tmp = std::env::temp_dir().join(format!("hostcrash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        note_prefix(&[("WINEPREFIX".into(), tmp.to_string_lossy().into_owned())]);
        assert!(install());
        let port = handler_port();

        // 1. an oversized message (MACH_RCV_LARGE kept it queued forever)
        #[repr(C)]
        struct Big {
            head: MsgHeader,
            body: [u8; 4096],
        }
        let mut big = Big {
            head: MsgHeader {
                bits: MACH_MSG_TYPE_COPY_SEND,
                size: std::mem::size_of::<Big>() as u32,
                remote: port,
                id: MSG_RAISE,
                ..Default::default()
            },
            body: [0; 4096],
        };
        assert_eq!(
            send(&raw mut big.head, std::mem::size_of::<Big>() as u32),
            0
        );

        // 2. a non-complex raise whose "descriptors" name a send right we hold
        let mut bait: MachPort = 0;
        // SAFETY: our own task, out-pointer to a local.
        unsafe {
            assert_eq!(
                mach_port_allocate(self_task(), MACH_PORT_RIGHT_RECEIVE, &mut bait),
                0
            );
            assert_eq!(
                mach_port_insert_right(self_task(), bait, bait, MACH_MSG_TYPE_MAKE_SEND),
                0
            );
        }
        // SAFETY: all-zero is a valid RaiseReq.
        let mut forged: RaiseReq = unsafe { std::mem::zeroed() };
        forged.head = MsgHeader {
            bits: MACH_MSG_TYPE_COPY_SEND,
            size: 84,
            remote: port,
            id: MSG_RAISE,
            ..Default::default()
        };
        forged.descriptors = 2;
        forged.thread.name = bait;
        forged.task.name = bait;
        forged.exception = EXC_CRASH;
        forged.code_cnt = 2;
        assert_eq!(send(&raw mut forged.head, 84), 0);

        // 3. a well-formed complex raise naming our own task, from a user sender (not the kernel)
        // SAFETY: all-zero is a valid RaiseReq.
        let mut fake: RaiseReq = unsafe { std::mem::zeroed() };
        fake.head = MsgHeader {
            bits: MACH_MSG_TYPE_COPY_SEND | MACH_MSGH_BITS_COMPLEX,
            size: 84,
            remote: port,
            id: MSG_RAISE,
            ..Default::default()
        };
        fake.descriptors = 2;
        for d in [&mut fake.thread, &mut fake.task] {
            *d = PortDesc {
                name: self_task(),
                disposition: MACH_MSG_TYPE_COPY_SEND as u8,
                ty: MACH_MSG_PORT_DESCRIPTOR,
                ..Default::default()
            };
        }
        fake.exception = EXC_CRASH;
        fake.code_cnt = 2;
        fake.code = [6 << 24, 0];
        assert_eq!(send(&raw mut fake.head, 84), 0);

        // the child: this test binary re-run on a test that aborts at once
        let exe = std::env::current_exe().unwrap();
        let child = std::process::Command::new(exe)
            .args([
                "--exact",
                "hostcrash::tests::abort_child",
                "--ignored",
                "--nocapture",
            ])
            .env("HOSTCRASH_ABORT", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let child_pid = child.id();
        let st = child.wait_with_output().unwrap().status;
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(st.signal(), Some(libc::SIGABRT));
        let dir = tmp.join(crate::crash::GUEST_DIR);
        let mut texts = Vec::new();
        for _ in 0..100 {
            texts = reports_in(&dir);
            if !texts.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // messages are received in order: the junk was handled before the crash
        assert_eq!(texts.len(), 1, "{texts:?}");
        let text = &texts[0];
        assert!(
            text.contains(&format!("Process: {child_pid:04x} ")),
            "{text}"
        );
        assert!(text.contains("signal 6 SIGABRT"), "{text}");
        assert!(text.contains("libsystem_c.dylib + "), "{text}");
        assert!(text.contains("Images:"), "{text}");
        // the bait's send right was not deallocated by the forged message
        let mut refs = 0u32;
        // SAFETY: our own port name, out-pointer to a local.
        let kr = unsafe { mach_port_get_refs(self_task(), bait, MACH_PORT_RIGHT_SEND, &mut refs) };
        assert_eq!((kr, refs), (0, 1));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[ignore = "the crashing child of a_crashing_child_is_reported_here_despite_junk_on_the_port"]
    fn abort_child() {
        if std::env::var_os("HOSTCRASH_ABORT").is_some() {
            std::process::abort();
        }
    }

    /// Under `nocrash` every report also lands in the data folder's `logs/host-crashes`, which
    /// the harness checks read (mac-crashes.py, engine-probes.py).
    #[test]
    fn a_nocrash_report_always_reaches_the_host_dir() {
        let d = std::env::temp_dir().join(format!("vmm-hcdeliver-{}", crate::env::new_id()));
        let (prefix, host) = (d.join("env"), d.join("host"));
        std::fs::create_dir_all(&prefix).unwrap();
        let in_env = deliver(Some(&prefix), &host, "a-host.txt", "r", false).unwrap();
        assert!(in_env.starts_with(&prefix) && !host.join("a-host.txt").exists());
        let in_env = deliver(Some(&prefix), &host, "b-host.txt", "r", true).unwrap();
        assert!(in_env.starts_with(&prefix));
        assert_eq!(
            std::fs::read_to_string(host.join("b-host.txt")).unwrap(),
            "r"
        );
        // no prefix: one report, in the host dir
        assert_eq!(
            deliver(None, &host, "c-host.txt", "r", true).unwrap(),
            host.join("c-host.txt")
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn host_reports_beyond_the_cap_go_oldest_first() {
        let d = std::env::temp_dir().join(format!("vmm-hcprune-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..5 {
            std::fs::write(d.join(format!("2026111{i}-000000-0001-0-host.txt")), b"r").unwrap();
        }
        std::fs::write(d.join("other.txt"), b"x").unwrap();
        prune_host_reports(&d, 3);
        let mut left: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "20261112-000000-0001-0-host.txt",
                "20261113-000000-0001-0-host.txt",
                "20261114-000000-0001-0-host.txt",
                "other.txt"
            ]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A guest-planted link on the crash directory's path is not followed: the report goes to
    /// the host directory instead; two reports of one pid in one second get two names.
    #[test]
    fn reports_never_follow_guest_links_and_never_collide() {
        let tmp = std::env::temp_dir().join(format!("hostcrash-w-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (env, host, elsewhere) = (tmp.join("env"), tmp.join("host"), tmp.join("elsewhere"));
        std::fs::create_dir_all(env.join("drive_c/ProgramData/vmmate")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, env.join(crate::crash::GUEST_DIR)).unwrap();
        let p = write_report_in(Some(&env), &host, &report_name(7), "x").unwrap();
        assert!(p.starts_with(&host), "{}", p.display());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        // a link planted at the report's own name is refused too
        std::fs::remove_file(env.join(crate::crash::GUEST_DIR)).unwrap();
        std::fs::create_dir(env.join(crate::crash::GUEST_DIR)).unwrap();
        let name = report_name(7);
        std::os::unix::fs::symlink(
            elsewhere.join("t"),
            env.join(crate::crash::GUEST_DIR).join(&name),
        )
        .unwrap();
        let p = write_report_in(Some(&env), &host, &name, "y").unwrap();
        assert!(p.starts_with(&host), "{}", p.display());
        assert!(!elsewhere.join("t").exists());
        // no prefix: the host directory; same pid twice: two files
        let a = write_report_in(None, &host, &report_name(9), "a").unwrap();
        let b = write_report_in(Some(&env), &host, &report_name(9), "b").unwrap();
        assert_ne!(a.file_name(), b.file_name());
        assert!(b.starts_with(&env));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
