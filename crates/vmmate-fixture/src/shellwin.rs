//! `--shellwindows`: CoCreateInstance(CLSID_ShellWindows, CLSCTX_SERVER) as .NET's Activator
//! does (ImageGlass 10 at start), timed: prints `shellwindows hr=0x... count=N ms=T`. Measures
//! the desktop's ShellWindows server, eager or started on demand by COM (app-v7).

use windows::Win32::System::Com::{
    CLSCTX_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Shell::{IShellWindows, ShellWindows};

pub fn run() -> i32 {
    // SAFETY: COM initialisation of this thread (MTA), no reserved pointer.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let t = std::time::Instant::now();
    // SAFETY: plain COM activation; the result is checked.
    let r: windows::core::Result<IShellWindows> =
        unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_SERVER) };
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    match r {
        Ok(sw) => {
            // SAFETY: a live IShellWindows.
            let count = unsafe { sw.Count() }.unwrap_or(-1);
            println!("shellwindows hr=0x00000000 count={count} ms={ms:.1}");
            0
        }
        Err(e) => {
            println!("shellwindows hr={:#010x} ms={ms:.1}", e.code().0);
            1
        }
    }
}
