//! Once-per-process diagnostics for what a run's log could not tell (GI1 FFXV with
//! `VMMATE_D3D11_GPU_INDIRECT=1`, 12 Nov): [`crate::stall`]'s lines through [`log_line`] with the
//! indirect-call counts, and panic lines that name the calling frames, first as raw addresses,
//! then as module+offset with the modules' bases. Release builds are stripped and abort on a
//! panic, so the default report
//! ("Object has been over-released" at windows-core's ref_count.rs, thread 009c) had neither a
//! backtrace nor a module map; module+offset resolves against the unstripped build of the
//! same commit.

use super::*;

/// The one line [`init`] writes to the engine log, the first time it runs in a process.
const START_LINE: &str = "diag: on (stall lines and panic frames)";

/// Tests: the start lines written so far in this process.
#[cfg(test)]
static START_LINES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Installs both and writes [`START_LINE`], once per process (every device entry point calls
/// it; later calls are one atomic load and allocate nothing).
pub(crate) fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        log_line(START_LINE);
        #[cfg(test)]
        START_LINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::stall::set_sink(stall_line);
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            prev(info);
            let ips = capture(1);
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
                .unwrap_or("(no message)");
            let at = info
                .location()
                .map_or_else(String::new, |l| format!(" at {}:{}", l.file(), l.line()));
            log_line(&format!(
                "panic on thread {:04x}: {msg}{at}; ips: {}",
                crate::stall::tid(),
                ips_line(&ips)
            ));
            log_line(&format!("panic frames: {}", frames_line(&ips)));
        }));
    });
}

/// [`crate::stall`]'s sink.
fn stall_line(line: &str) {
    log_line(&format!(
        "{line}; {}",
        crate::indirect::COUNTS
            .line()
            .unwrap_or_else(|| "no indirect calls".to_string())
    ));
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn RtlCaptureStackBackTrace(skip: u32, n: u32, frames: *mut *mut c_void, hash: *mut u32)
    -> u16;
}

/// The caller's return addresses (`skip` more frames skipped), at most 48.
pub(crate) fn capture(skip: u32) -> Vec<usize> {
    let mut ips = [std::ptr::null_mut::<c_void>(); 48];
    // SAFETY: fills at most `ips.len()` entries; no hash wanted.
    let n = unsafe {
        RtlCaptureStackBackTrace(
            skip + 1,
            ips.len() as u32,
            ips.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    } as usize;
    ips[..n.min(ips.len())]
        .iter()
        .take_while(|ip| !ip.is_null())
        .map(|&ip| ip as usize)
        .collect()
}

/// The addresses as printed before any lookup (`0x6fff0001a2b3 0x14004c5d`).
pub(crate) fn ips_line(ips: &[usize]) -> String {
    ips.iter()
        .map(|ip| format!("{ip:#x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The addresses as `module+offset`, then each module's base:
/// `vmmate_d3d.dll+0x1a2b3 app.exe+0x4c5d; modules: vmmate_d3d.dll@0x6fff00000000 ...`. The
/// lookups take the loader lock, so the panic hook prints this after [`ips_line`].
pub(crate) fn frames_line(ips: &[usize]) -> String {
    let mut modules: Vec<(usize, String)> = Vec::new();
    let frames: Vec<String> = ips
        .iter()
        .map(|&ip| {
            let Some((base, name, off)) =
                module_of(ip).and_then(|(b, n)| Some((b, n, ip.checked_sub(b)?)))
            else {
                return format!("{ip:#x}");
            };
            let at = format!("{name}+{off:#x}");
            if !modules.iter().any(|m| m.0 == base) {
                modules.push((base, name));
            }
            at
        })
        .collect();
    let modules: Vec<String> = modules
        .iter()
        .map(|(b, name)| format!("{name}@{b:#x}"))
        .collect();
    format!("{}; modules: {}", frames.join(" "), modules.join(" "))
}

/// The executable's base address (the process's image, read from the PEB by
/// GetModuleHandleW(NULL): no loader lock), for matching raw addresses to its frames.
pub(crate) fn exe_base() -> usize {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    // SAFETY: a null name asks for the process's image; no reference taken.
    unsafe { GetModuleHandleW(PCWSTR::null()) }.map_or(0, |h| h.0 as usize)
}

/// The base and file name of the module holding address `ip` (no reference taken).
fn module_of(ip: usize) -> Option<(usize, String)> {
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW,
    };
    let mut h = HMODULE::default();
    // SAFETY: an address lookup that takes no reference; out pointer.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(ip as *const u16),
            &mut h,
        )
    }
    .ok()?;
    let mut buf = [0u16; 260];
    // SAFETY: a module handle from the lookup above; the buffer's length bounds the write.
    let n = unsafe { GetModuleFileNameW(Some(h), &mut buf) } as usize;
    let path = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    let name = path.rsplit(['\\', '/']).next().unwrap_or("?").to_string();
    Some((h.0 as usize, name))
}

#[cfg(test)]
mod tests {
    /// Two calls, on two threads at once, write one start line for the whole process.
    #[test]
    fn init_writes_one_start_line() {
        let t = std::thread::spawn(super::init);
        super::init();
        t.join().unwrap();
        super::init();
        assert_eq!(
            super::START_LINES.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    /// The panic line's frames resolve to this module (the test executable here, the DLL in an
    /// app) with offsets inside it, and the module's base is listed once.
    #[test]
    fn frames_resolve_to_module_offsets() {
        let ips = super::capture(0);
        let raw = super::ips_line(&ips);
        assert!(raw.starts_with("0x") && !raw.contains("0x0 "), "{raw}");
        let l = super::frames_line(&ips);
        let exe = std::env::current_exe().unwrap();
        let me = exe.file_name().unwrap().to_string_lossy().into_owned();
        assert!(l.starts_with(&format!("{me}+0x")), "{l}");
        assert_eq!(l.matches(&format!(" {me}@0x")).count(), 1, "{l}");
        assert!(!l.contains(" 0x0"), "no null frames: {l}");
    }
}
