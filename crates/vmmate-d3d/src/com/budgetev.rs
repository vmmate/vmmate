//! IDXGIAdapter3's budget change events on the COM path (G24). Register keeps a duplicate of the
//! app's event in a [BudgetEvents]; a watcher thread, started with the first registration and gone
//! one period after the last unregistration, reads the host's memory pressure once a second
//! ([super::hostcaps::host]: the executor's live words, refreshed about once a second) and sets
//! every registered event when the budget QueryVideoMemoryInfo answers moved (a pressure change
//! under VMMATE_D3D12_CAPS=next; caps::budget). The duplicates are set under the registry lock, so
//! one an Unregister removed is never set, and closed by the Unregister.
//!
//! VMMATE_DXGI_BUDGET_LIVE=0: today's cookie 1, nothing kept, nothing ever set.

use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use vmmate_d3d12::caps::BudgetEvents;
use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, E_INVALIDARG, E_OUTOFMEMORY, HANDLE,
};
use windows::Win32::System::Threading::{GetCurrentProcess, SetEvent};
use windows::core::Result;

/// How often the watcher reads the pressure (the live words change about once a second).
const PERIOD: Duration = Duration::from_secs(1);

struct Registry {
    events: BudgetEvents,
    watching: bool,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    events: BudgetEvents::new(),
    watching: false,
});

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// VMMATE_DXGI_BUDGET_LIVE is not 0 (read once; logged once when off).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = vmmate_switches::DXGI_BUDGET_LIVE.on();
        if !on {
            super::log_line("dxgi: budget events off (VMMATE_DXGI_BUDGET_LIVE=0)");
        }
        on
    })
}

/// RegisterVideoMemoryBudgetChangeNotificationEvent(event): its cookie.
pub(crate) fn register(event: HANDLE) -> Result<u32> {
    if !on() {
        return Ok(1);
    }
    if event.0.is_null() {
        return Err(E_INVALIDARG.into());
    }
    let mut dup = HANDLE::default();
    // SAFETY: duplicating the app's handle within this process (it may close its own).
    unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(me, event, me, &mut dup, 0, false, DUPLICATE_SAME_ACCESS)
    }
    .map_err(|_| windows::core::Error::from(E_INVALIDARG))?;
    // the budget only moves under next (com.rs query_video_memory_info): no watcher otherwise
    let moves = vmmate_d3d12::caps::answers(super::hostcaps::mode(), None).host_memory;
    let mut r = registry();
    let Some(cookie) = r.events.register(dup.0 as usize as u64) else {
        drop(r);
        close(dup.0 as usize as u64);
        return Err(E_OUTOFMEMORY.into());
    };
    if moves && !r.watching {
        // pinned: an app's FreeLibrary while the watcher sleeps must not unload its code
        r.watching = super::spawn_pinned("vmmate-dxgi-budget", Box::new(watch));
    }
    Ok(cookie)
}

/// UnregisterVideoMemoryBudgetChangeNotification(cookie): closes the duplicate.
pub(crate) fn unregister(cookie: u32) {
    if !on() {
        return;
    }
    let event = registry().events.unregister(cookie);
    if let Some(e) = event {
        close(e);
    }
}

fn close(e: u64) {
    // SAFETY: a duplicate this module owns, removed from the registry: closed exactly once.
    unsafe {
        let _ = CloseHandle(HANDLE(e as usize as *mut c_void));
    }
}

fn watch() {
    loop {
        std::thread::sleep(PERIOD);
        // the hostcaps lock is taken and dropped before the registry's (register never nests them)
        let pressure = super::hostcaps::host().pressure;
        let mut r = registry();
        if r.events.is_empty() {
            r.watching = false;
            return;
        }
        for e in r.events.observe(pressure) {
            // SAFETY: a registered duplicate this module owns (Unregister removes it under this
            // lock before closing it).
            unsafe {
                let _ = SetEvent(HANDLE(e as usize as *mut c_void));
            }
        }
    }
}
