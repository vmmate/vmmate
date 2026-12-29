// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/services/services.c
//   Copyright 2007 Google (Mikolaj Zalewski)
// - programs/services/services.h
//   Copyright 2007 Google (Mikolaj Zalewski)
// - programs/services/rpc.c
//   Copyright 2007 Google (Mikolaj Zalewski)
// - include/wine/svcctl.idl
//   Copyright 2007 Google (Mikolaj Zalewski)
//! The service control manager: the service database (read once from the registry's
//! `Services` keys), handles, status, and the start / control / stop rules that Wine's
//! service processes and drivers expect (Wine's services.exe semantics, reimplemented).
//!
//! Everything that touches the OS (processes, control pipes, the registry) goes through
//! [`Host`], so the rules here are tested on the build machine with a fake host.
//!
//! Some services are *hosted*: their server runs inside this process (RpcSs = irpcss, irot
//! and the endpoint mapper; PlugPlay; Eventlog, which Wine implements as a no-op). They are
//! always RUNNING with this process's id; starting one reports "already running", which is
//! what Wine's COM and rpcrt4 treat as success.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::ndr::{Ctx, eq_icase, w};

pub type W = Vec<u16>;
pub type SvcId = u32;
pub type ProcId = u32;

// Service types.
pub const SERVICE_KERNEL_DRIVER: u32 = 0x1;
pub const SERVICE_FILE_SYSTEM_DRIVER: u32 = 0x2;
pub const SERVICE_DRIVER: u32 = 0xb;
pub const SERVICE_WIN32_OWN_PROCESS: u32 = 0x10;
pub const SERVICE_WIN32_SHARE_PROCESS: u32 = 0x20;
pub const SERVICE_INTERACTIVE_PROCESS: u32 = 0x100;
// Start types.
pub const SERVICE_BOOT_START: u32 = 0;
pub const SERVICE_SYSTEM_START: u32 = 1;
pub const SERVICE_AUTO_START: u32 = 2;
pub const SERVICE_DEMAND_START: u32 = 3;
pub const SERVICE_DISABLED: u32 = 4;
pub const SERVICE_NO_CHANGE: u32 = 0xffff_ffff;
// States.
pub const SERVICE_STOPPED: u32 = 1;
pub const SERVICE_START_PENDING: u32 = 2;
pub const SERVICE_STOP_PENDING: u32 = 3;
pub const SERVICE_RUNNING: u32 = 4;
pub const SERVICE_ACTIVE: u32 = 1;
pub const SERVICE_INACTIVE: u32 = 2;
// Controls.
pub const SERVICE_CONTROL_START: u32 = 0;
pub const SERVICE_CONTROL_STOP: u32 = 1;
pub const SERVICE_CONTROL_PAUSE: u32 = 2;
pub const SERVICE_CONTROL_CONTINUE: u32 = 3;
pub const SERVICE_CONTROL_INTERROGATE: u32 = 4;
pub const SERVICE_CONTROL_SHUTDOWN: u32 = 5;
pub const SERVICE_CONTROL_PARAMCHANGE: u32 = 6;
pub const SERVICE_CONTROL_FORWARD_FLAG: u32 = 0x8000_0000;
// Access rights.
pub const SC_MANAGER_CREATE_SERVICE: u32 = 0x2;
pub const SC_MANAGER_ENUMERATE_SERVICE: u32 = 0x4;
pub const SC_MANAGER_ALL_ACCESS: u32 = 0xf003f;
pub const SERVICE_QUERY_CONFIG: u32 = 0x1;
pub const SERVICE_CHANGE_CONFIG: u32 = 0x2;
pub const SERVICE_QUERY_STATUS: u32 = 0x4;
pub const SERVICE_ENUMERATE_DEPENDENTS: u32 = 0x8;
pub const SC_MANAGER_LOCK: u32 = 0x8;
pub const SC_MANAGER_QUERY_LOCK_STATUS: u32 = 0x10;
pub const SERVICE_START: u32 = 0x10;
pub const SERVICE_STOP: u32 = 0x20;
pub const SERVICE_PAUSE_CONTINUE: u32 = 0x40;
pub const SERVICE_INTERROGATE: u32 = 0x80;
pub const SERVICE_USER_DEFINED_CONTROL: u32 = 0x100;
pub const SERVICE_ALL_ACCESS: u32 = 0xf01ff;
/// Wine's undocumented right a service process needs for SetServiceStatus.
pub const SERVICE_SET_STATUS: u32 = 0x8000;
pub const DELETE: u32 = 0x10000;
pub const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
// Win32 errors.
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_INVALID_HANDLE: u32 = 6;
pub const ERROR_GEN_FAILURE: u32 = 31;
pub const ERROR_INVALID_PARAMETER: u32 = 87;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
pub const ERROR_INVALID_NAME: u32 = 123;
pub const ERROR_INVALID_LEVEL: u32 = 124;
pub const ERROR_MORE_DATA: u32 = 234;
pub const ERROR_INVALID_SERVICE_CONTROL: u32 = 1052;
pub const ERROR_SERVICE_REQUEST_TIMEOUT: u32 = 1053;
pub const ERROR_SERVICE_DATABASE_LOCKED: u32 = 1055;
pub const ERROR_SERVICE_ALREADY_RUNNING: u32 = 1056;
pub const ERROR_SERVICE_DISABLED: u32 = 1058;
pub const ERROR_SERVICE_DOES_NOT_EXIST: u32 = 1060;
pub const ERROR_SERVICE_CANNOT_ACCEPT_CTRL: u32 = 1061;
pub const ERROR_SERVICE_NOT_ACTIVE: u32 = 1062;
pub const ERROR_DATABASE_DOES_NOT_EXIST: u32 = 1065;
pub const ERROR_PROCESS_ABORTED: u32 = 1067;
pub const ERROR_SERVICE_MARKED_FOR_DELETE: u32 = 1072;
pub const ERROR_SERVICE_EXISTS: u32 = 1073;
pub const ERROR_SERVICE_NEVER_STARTED: u32 = 1077;
pub const ERROR_DUPLICATE_SERVICE_NAME: u32 = 1078;
pub const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
pub const ERROR_INVALID_SERVICE_LOCK: u32 = 1071;
pub const ERROR_REQUEST_ABORTED: u32 = 1235;
pub const ERROR_ALREADY_REGISTERED: u32 = 1242;

/// SERVICE_ACCEPT_SHUTDOWN: what the hosted services report (Windows' EventLog accepts it).
pub const SERVICE_ACCEPT_SHUTDOWN: u32 = 0x4;

/// Services whose server lives in this process.
pub const HOSTED: &[&str] = &["RpcSs", "PlugPlay", "Eventlog"];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    pub service_type: u32,
    pub start_type: u32,
    pub error_control: u32,
    pub binary_path: Option<W>,
    pub group: Option<W>,
    pub tag: u32,
    pub start_name: Option<W>,
    pub display_name: Option<W>,
    pub description: Option<W>,
    pub depend_services: Vec<W>,
    pub depend_groups: Vec<W>,
    pub preshutdown_timeout: u32,
    pub delayed_autostart: bool,
    pub wow64: bool,
    /// The process machine a winedevice pseudo-service is started as (0: its image's own;
    /// [`IMAGE_FILE_MACHINE_AMD64`]: the ARM64X winedevice as an x64 process, for x64
    /// drivers on an arm64 host). Never persisted.
    pub machine: u16,
}

pub const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
pub const IMAGE_FILE_MACHINE_I386: u16 = 0x014c;

/// The process machine a driver of image machine `image` needs its winedevice to run as.
/// On an arm64 host winedevice.exe is native ARM64 and its loader
/// refuses an x64 `.sys` ("is for arch 8664": STATUS_DLL_INIT_FAILED, error 1114); the
/// ARM64X winedevice started as an x64 process is ARM64EC and loads it, running the
/// driver's code in the x86-64 emulator. Everything else (builtin ARM64X drivers, native
/// ARM64 ones, unknown images) keeps the native winedevice.
pub fn driver_host_machine(image: Option<u16>) -> u16 {
    if cfg!(target_arch = "aarch64") && image == Some(IMAGE_FILE_MACHINE_AMD64) {
        IMAGE_FILE_MACHINE_AMD64
    } else {
        0
    }
}

/// SERVICE_STATUS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Status {
    pub service_type: u32,
    pub current_state: u32,
    pub controls_accepted: u32,
    pub win32_exit_code: u32,
    pub specific_exit_code: u32,
    pub checkpoint: u32,
    pub wait_hint: u32,
}

impl Status {
    pub fn words(&self) -> [u32; 7] {
        [
            self.service_type,
            self.current_state,
            self.controls_accepted,
            self.win32_exit_code,
            self.specific_exit_code,
            self.checkpoint,
            self.wait_hint,
        ]
    }
}

#[derive(Debug, Clone)]
pub struct Service {
    pub name: W,
    pub config: Config,
    pub status: Status,
    pub hosted: bool,
    pub marked_for_delete: bool,
    process: Option<ProcId>,
    shared: bool,
    force_shutdown: bool,
    handles: u32,
    /// Bumped on every status change (Wine's status_changed_event).
    seq: u64,
    /// A `Winedevice<N>` entry made for a driver group (never in the registry).
    pseudo: bool,
}

impl Service {
    pub fn new(name: W, config: Config) -> Self {
        let hosted = HOSTED.iter().any(|h| eq_icase(&name, &w(h)));
        let status = Status {
            service_type: config.service_type,
            current_state: if hosted {
                SERVICE_RUNNING
            } else {
                SERVICE_STOPPED
            },
            controls_accepted: if hosted { SERVICE_ACCEPT_SHUTDOWN } else { 0 },
            win32_exit_code: if hosted {
                0
            } else {
                ERROR_SERVICE_NEVER_STARTED
            },
            ..Default::default()
        };
        Self {
            name,
            config,
            status,
            hosted,
            marked_for_delete: false,
            process: None,
            shared: false,
            force_shutdown: false,
            handles: 0,
            seq: 0,
            pseudo: false,
        }
    }

    fn display(&self) -> &[u16] {
        self.config.display_name.as_deref().unwrap_or(&self.name)
    }

    fn is_driver(&self) -> bool {
        self.config.service_type & (SERVICE_KERNEL_DRIVER | SERVICE_FILE_SYSTEM_DRIVER) != 0
    }
}

/// Wine's validate_service_config; also defaults the start name to LocalSystem.
pub fn validate_config(c: &mut Config) -> bool {
    if c.service_type & (SERVICE_WIN32_OWN_PROCESS | SERVICE_WIN32_SHARE_PROCESS) != 0
        && c.binary_path.as_ref().is_none_or(|p| p.is_empty())
    {
        return false;
    }
    match c.service_type {
        SERVICE_KERNEL_DRIVER
        | SERVICE_FILE_SYSTEM_DRIVER
        | SERVICE_WIN32_OWN_PROCESS
        | SERVICE_WIN32_SHARE_PROCESS => {}
        t if t == SERVICE_WIN32_OWN_PROCESS | SERVICE_INTERACTIVE_PROCESS
            || t == SERVICE_WIN32_SHARE_PROCESS | SERVICE_INTERACTIVE_PROCESS =>
        {
            if c.start_name
                .as_ref()
                .is_some_and(|n| !eq_icase(n, &w("LocalSystem")))
            {
                return false;
            }
        }
        _ => return false,
    }
    if c.start_type > SERVICE_DISABLED {
        return false;
    }
    if (c.start_type == SERVICE_BOOT_START || c.start_type == SERVICE_SYSTEM_START)
        && c.service_type & (SERVICE_WIN32_OWN_PROCESS | SERVICE_WIN32_SHARE_PROCESS) != 0
    {
        return false;
    }
    if c.start_name.is_none() {
        c.start_name = Some(w("LocalSystem"));
    }
    true
}

/// Valid service key name (non-empty, no path separators).
pub fn valid_name(n: &[u16]) -> bool {
    !n.is_empty() && !n.iter().any(|&c| c == '/' as u16 || c == '\\' as u16)
}

/// Generic access rights -> specific (RtlMapGenericMask with the SCM's mappings).
pub fn map_access(mut access: u32, manager: bool) -> u32 {
    const READ: u32 = 0x8000_0000;
    const WRITE: u32 = 0x4000_0000;
    const EXECUTE: u32 = 0x2000_0000;
    const ALL: u32 = 0x1000_0000;
    const STD_READ: u32 = 0x20000; // READ_CONTROL
    let (r, wr, x, all) = if manager {
        (
            STD_READ | SC_MANAGER_ENUMERATE_SERVICE | 0x10,
            STD_READ | SC_MANAGER_CREATE_SERVICE | 0x20,
            STD_READ | 0x1 | 0x8,
            SC_MANAGER_ALL_ACCESS,
        )
    } else {
        (
            STD_READ | SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS | SERVICE_INTERROGATE | 0x8,
            STD_READ | SERVICE_CHANGE_CONFIG,
            STD_READ
                | SERVICE_START
                | SERVICE_STOP
                | SERVICE_PAUSE_CONTINUE
                | SERVICE_USER_DEFINED_CONTROL,
            SERVICE_ALL_ACCESS,
        )
    };
    if access & MAXIMUM_ALLOWED != 0 {
        access |= all;
    }
    for (bit, m) in [(READ, r), (WRITE, wr), (EXECUTE, x), (ALL, all)] {
        if access & bit != 0 {
            access = (access & !bit) | m;
        }
    }
    access
}

/// What the SCM needs from the operating system.
pub trait Host: Send + Sync + 'static {
    /// Start an own-process service: create its control pipe, publish the pipe number
    /// (`ServiceCurrent`) and create the process. Returns the process id.
    /// `machine`: the process machine to start it as (0: the image's own).
    fn spawn(
        &self,
        proc: ProcId,
        image: &[u16],
        interactive: bool,
        machine: u16,
    ) -> Result<u32, u32>;
    /// Send one control message to a service process and return the service's reply
    /// (connecting the control pipe first if needed); serialized per process.
    fn control(&self, proc: ProcId, name: &[u16], control: u32, data: &[u8]) -> Result<u32, u32>;
    fn alive(&self, proc: ProcId) -> bool;
    fn terminate(&self, proc: ProcId);
    /// Terminate the process after `ms` unless it exits first.
    fn terminate_after(&self, proc: ProcId, ms: u32);
    /// The SCM no longer tracks this process: release its handles.
    fn forget(&self, proc: ProcId);
    /// Persist a service's configuration (registry); a Win32 error on failure.
    fn save(&self, svc: &Service) -> u32;
    /// Delete a service's registry key.
    fn delete(&self, name: &[u16]);
    /// Path of winedevice.exe for 64-bit or WoW64 drivers.
    fn winedevice_path(&self, wow64: bool) -> W;
    /// Whether a driver image is 32-bit (None: unknown).
    fn image_is_32bit(&self, path: &[u16]) -> Option<bool>;
    /// IMAGE_FILE_HEADER.Machine of a driver image (None: unreadable or not PE).
    fn image_machine(&self, path: &[u16]) -> Option<u16>;
    /// The command line to run for a service: environment variables expanded, system
    /// directory redirected to SysWOW64 for WoW64 services.
    fn command_line(&self, path: &[u16], wow64: bool) -> W;
    /// Run work on another thread.
    fn run_async(&self, f: Box<dyn FnOnce() + Send>);
    /// This process's id (hosted services report it).
    fn self_pid(&self) -> u32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HKind {
    Manager,
    Service(SvcId),
    /// A NotifyServiceStatusChange registration (`SC_NOTIFY_RPC_HANDLE`).
    Notify(u64),
}

#[derive(Debug)]
struct Handle {
    assoc: u32,
    kind: HKind,
    access: u32,
    /// Service handles: the registration waiting for a state in its mask.
    notify: Option<u64>,
    /// Service handles: the current state was already reported through this handle
    /// (Wine's status_notified: a new registration then waits for the next change).
    status_notified: bool,
}

/// What GetNotifyResults returns (SERVICE_NOTIFY_STATUS_CHANGE_PARAMS_2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotifyResult {
    pub mask: u32,
    pub status: Status,
    pub pid: u32,
    /// SERVICE_NOTIFY_* bit of the state that fired.
    pub triggered: u32,
}

/// A NotifyServiceStatusChange registration (Wine's sc_notify_handle).
#[derive(Debug)]
struct Notify {
    mask: u32,
    result: Option<NotifyResult>,
    /// Its service handle was closed before a state in the mask came: GetNotifyResults
    /// returns ERROR_REQUEST_ABORTED.
    aborted: bool,
    /// GetNotifyResults took the result; another one returns ERROR_REQUEST_ABORTED.
    taken: bool,
}

/// SERVICE_NOTIFY_* bit of a service state (SERVICE_NOTIFY_STOPPED = 1 << 0, ...).
fn notify_bit(state: u32) -> u32 {
    match state {
        1..=7 => 1 << (state - 1),
        _ => 0,
    }
}

#[derive(Debug, Default)]
struct Proc {
    use_count: u32,
    pid: u32,
    exited: bool,
}

#[derive(Default)]
struct State {
    services: BTreeMap<SvcId, Service>,
    procs: BTreeMap<ProcId, Proc>,
    handles: BTreeMap<[u8; 16], Handle>,
    notifies: BTreeMap<u64, Notify>,
    next_notify: u64,
    next_svc: SvcId,
    next_proc: ProcId,
    next_handle: u64,
    winedevice_n: u32,
    startup_locked: bool,
}

impl State {
    fn find(&self, name: &[u16]) -> Option<SvcId> {
        self.services
            .iter()
            .find(|(_, s)| eq_icase(&s.name, name))
            .map(|(&id, _)| id)
    }

    fn find_display(&self, name: &[u16]) -> Option<SvcId> {
        self.services
            .iter()
            .find(|(_, s)| {
                s.config
                    .display_name
                    .as_ref()
                    .is_some_and(|d| eq_icase(d, name))
            })
            .map(|(&id, _)| id)
    }

    fn add(&mut self, svc: Service) -> SvcId {
        self.next_svc += 1;
        self.services.insert(self.next_svc, svc);
        self.next_svc
    }

    /// Drop one use of a process; returns the remaining count.
    fn release(&mut self, p: ProcId) -> u32 {
        match self.procs.get_mut(&p) {
            Some(pr) => {
                pr.use_count = pr.use_count.saturating_sub(1);
                pr.use_count
            }
            None => 0,
        }
    }
}

/// Timeouts (registry `ServicesPipeTimeout`, `WaitToKillServiceTimeout`, `AutoStartDelay`).
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub pipe_ms: u32,
    pub kill_ms: u32,
    pub autostart_delay_ms: u32,
}

impl Default for Timeouts {
    fn default() -> Self {
        // Wine (CW): 40 s pipe timeout (slow service starts under Rosetta), 60 s kill.
        Self {
            pipe_ms: 40_000,
            kill_ms: 60_000,
            autostart_delay_ms: 120_000,
        }
    }
}

pub struct Scm<H: Host> {
    pub host: H,
    st: Mutex<State>,
    changed: Condvar,
    startup: Condvar,
    nonce: u64,
    pub timeouts: Timeouts,
}

/// QUERY_SERVICE_CONFIGW as the RPC returns it.
pub struct ConfigReply {
    pub service_type: u32,
    pub start_type: u32,
    pub error_control: u32,
    pub binary_path: Option<W>,
    pub group: Option<W>,
    pub tag: u32,
    pub start_name: Option<W>,
    pub display_name: Option<W>,
}

/// One entry of an enumeration.
pub struct EnumEntry {
    pub name: W,
    pub display: Option<W>,
    pub status: Status,
    pub pid: u32,
}

/// Arguments of CreateServiceW / ChangeServiceConfigW (None = not given / no change).
#[derive(Default)]
pub struct ConfigChange {
    pub service_type: u32,
    pub start_type: u32,
    pub error_control: u32,
    pub binary_path: Option<W>,
    pub group: Option<W>,
    pub dependencies: Option<Vec<W>>,
    pub start_name: Option<W>,
    pub display_name: Option<W>,
    pub tag: Option<u32>,
}

impl<H: Host> Scm<H> {
    pub fn new(host: H, services: Vec<Service>, nonce: u64, timeouts: Timeouts) -> Arc<Self> {
        let mut st = State::default();
        for s in services {
            st.add(s);
        }
        Arc::new(Self {
            host,
            st: Mutex::new(st),
            changed: Condvar::new(),
            startup: Condvar::new(),
            nonce,
            timeouts,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---------- handles ----------

    fn new_handle(&self, st: &mut State, assoc: u32, kind: HKind, access: u32) -> Ctx {
        st.next_handle += 1;
        let mut uuid = [0u8; 16];
        uuid[..8].copy_from_slice(&self.nonce.to_le_bytes());
        uuid[8..].copy_from_slice(&st.next_handle.to_le_bytes());
        st.handles.insert(
            uuid,
            Handle {
                assoc,
                kind,
                access,
                notify: None,
                status_notified: false,
            },
        );
        if let HKind::Service(id) = kind
            && let Some(s) = st.services.get_mut(&id)
        {
            s.handles += 1;
        }
        Ctx {
            attributes: 0,
            uuid,
        }
    }

    /// Wine's validate_context_handle: the handle must exist in this association, be of
    /// the right type, then allow the access.
    fn check(
        &self,
        st: &State,
        assoc: u32,
        h: &Ctx,
        manager: bool,
        need: u32,
    ) -> Result<HKind, u32> {
        let hd = st
            .handles
            .get(&h.uuid)
            .filter(|hd| hd.assoc == assoc)
            .ok_or(ERROR_INVALID_HANDLE)?;
        match hd.kind {
            HKind::Manager if manager => {}
            HKind::Service(id) if !manager && st.services.contains_key(&id) => {}
            _ => return Err(ERROR_INVALID_HANDLE),
        }
        if hd.access & need != need {
            return Err(ERROR_ACCESS_DENIED);
        }
        Ok(hd.kind)
    }

    fn manager(&self, st: &State, assoc: u32, h: &Ctx, need: u32) -> Result<(), u32> {
        self.check(st, assoc, h, true, need).map(|_| ())
    }

    fn service(&self, st: &State, assoc: u32, h: &Ctx, need: u32) -> Result<SvcId, u32> {
        match self.check(st, assoc, h, false, need)? {
            HKind::Service(id) => Ok(id),
            HKind::Manager | HKind::Notify(_) => Err(ERROR_INVALID_HANDLE),
        }
    }

    pub fn open_manager(
        &self,
        assoc: u32,
        database: Option<&[u16]>,
        access: u32,
    ) -> Result<Ctx, u32> {
        if let Some(db) = database.filter(|d| !d.is_empty()) {
            if db == w("ServicesFailed") {
                return Err(ERROR_DATABASE_DOES_NOT_EXIST);
            }
            if db != w("ServicesActive") {
                return Err(ERROR_INVALID_NAME);
            }
        }
        let mut st = self.lock();
        Ok(self.new_handle(&mut st, assoc, HKind::Manager, map_access(access, true)))
    }

    pub fn open_service(
        &self,
        assoc: u32,
        mgr: &Ctx,
        name: &[u16],
        access: u32,
    ) -> Result<Ctx, u32> {
        let mut st = self.lock();
        self.manager(&st, assoc, mgr, 0)?;
        if !valid_name(name) {
            return Err(ERROR_INVALID_NAME);
        }
        let id = st.find(name).ok_or(ERROR_SERVICE_DOES_NOT_EXIST)?;
        Ok(self.new_handle(
            &mut st,
            assoc,
            HKind::Service(id),
            map_access(access, false),
        ))
    }

    /// CloseServiceHandle (a manager or service handle).
    pub fn close(&self, assoc: u32, h: &Ctx) -> u32 {
        let mut st = self.lock();
        match st.handles.get(&h.uuid) {
            Some(hd) if hd.assoc == assoc && !matches!(hd.kind, HKind::Notify(_)) => {}
            _ => return ERROR_INVALID_HANDLE,
        }
        let hd = st.handles.remove(&h.uuid).unwrap();
        self.drop_handle(&mut st, hd);
        drop(st);
        self.changed.notify_all();
        0
    }

    fn drop_handle(&self, st: &mut State, hd: Handle) {
        if let HKind::Notify(n) = hd.kind {
            // Closing a registration that is still waiting frees its service handle for a
            // new one (Wine keeps it registered until the service handle closes).
            st.notifies.remove(&n);
            for h in st.handles.values_mut() {
                if h.notify == Some(n) {
                    h.notify = None;
                }
            }
            return;
        }
        // A registration still waiting on this service handle ends unanswered (Wine sets
        // the event without results: GetNotifyResults returns ERROR_REQUEST_ABORTED).
        if let Some(n) = hd.notify.and_then(|n| st.notifies.get_mut(&n)) {
            n.aborted = true;
        }
        if let HKind::Service(id) = hd.kind
            && let Some(s) = st.services.get_mut(&id)
        {
            s.handles = s.handles.saturating_sub(1);
            if s.marked_for_delete && s.handles == 0 {
                let s = st.services.remove(&id).unwrap();
                if !s.pseudo {
                    self.host.delete(&s.name);
                }
            }
        }
    }

    /// The client association is gone: close every handle it held (Wine's rundown).
    pub fn rundown(&self, assoc: u32) {
        let mut st = self.lock();
        let gone: Vec<[u8; 16]> = st
            .handles
            .iter()
            .filter(|(_, h)| h.assoc == assoc)
            .map(|(k, _)| *k)
            .collect();
        for k in gone {
            let hd = st.handles.remove(&k).unwrap();
            self.drop_handle(&mut st, hd);
        }
        drop(st);
        self.changed.notify_all();
    }

    // ---------- status change notifications ----------

    /// NotifyServiceStatusChange on a service handle: a registration handle. When the
    /// service is already in a state of `mask` that this handle has not reported yet, the
    /// result is ready at once; otherwise the next SetServiceStatus (or process exit) into
    /// such a state fills it. Wine's svcctl_NotifyServiceStatusChange.
    pub fn notify_register(&self, assoc: u32, h: &Ctx, mask: u32) -> Result<Ctx, u32> {
        let mut st = self.lock();
        let hd = st
            .handles
            .get(&h.uuid)
            .filter(|hd| hd.assoc == assoc)
            .ok_or(ERROR_INVALID_HANDLE)?;
        let id = match hd.kind {
            HKind::Service(_) => self.service(&st, assoc, h, SERVICE_QUERY_STATUS)?,
            HKind::Manager => {
                self.manager(&st, assoc, h, SC_MANAGER_ENUMERATE_SERVICE)?;
                // Service creation/deletion notifications: not in Wine either.
                crate::log::gap("svcctl", "NotifyServiceStatusChange(manager handle)");
                return Err(ERROR_CALL_NOT_IMPLEMENTED);
            }
            HKind::Notify(_) => return Err(ERROR_INVALID_HANDLE),
        };
        if hd.notify.is_some_and(|n| st.notifies.contains_key(&n)) {
            return Err(ERROR_ALREADY_REGISTERED);
        }
        let s = &st.services[&id];
        let now = notify_bit(s.status.current_state);
        let result = (!hd.status_notified && mask & now != 0).then(|| NotifyResult {
            mask,
            status: s.status,
            pid: self.pid_of(&st, s),
            triggered: now,
        });
        st.next_notify += 1;
        let n = st.next_notify;
        st.notifies.insert(
            n,
            Notify {
                mask,
                result,
                aborted: false,
                taken: false,
            },
        );
        let hd = st.handles.get_mut(&h.uuid).unwrap();
        if result.is_some() {
            hd.status_notified = true;
        } else {
            hd.notify = Some(n);
        }
        Ok(self.new_handle(&mut st, assoc, HKind::Notify(n), 0))
    }

    /// GetNotifyResults: wait for the registration's result (taken once). Ends with
    /// ERROR_REQUEST_ABORTED when its service handle is closed first or the caller is gone
    /// (`alive`, checked every second), ERROR_INVALID_HANDLE when the registration is closed.
    pub fn notify_wait(
        &self,
        assoc: u32,
        h: &Ctx,
        alive: &dyn Fn() -> bool,
    ) -> Result<NotifyResult, u32> {
        let mut st = self.lock();
        let n = match st.handles.get(&h.uuid) {
            Some(hd) if hd.assoc == assoc => match hd.kind {
                HKind::Notify(n) => n,
                _ => return Err(ERROR_INVALID_HANDLE),
            },
            _ => return Err(ERROR_INVALID_HANDLE),
        };
        let mut next_check = Instant::now() + Duration::from_secs(1);
        loop {
            let Some(nt) = st.notifies.get_mut(&n) else {
                return Err(ERROR_INVALID_HANDLE);
            };
            if let Some(r) = nt.result.take() {
                nt.taken = true;
                return Ok(r);
            }
            // aborted, or its result was already taken (Wine: the event stays set, the
            // list is gone)
            if nt.aborted || nt.taken {
                return Err(ERROR_REQUEST_ABORTED);
            }
            let now = Instant::now();
            if now >= next_check {
                // the caller check is a wineserver round trip: not under the SCM lock
                drop(st);
                if !alive() {
                    return Err(ERROR_REQUEST_ABORTED);
                }
                st = self.lock();
                next_check = Instant::now() + Duration::from_secs(1);
                continue;
            }
            st = self
                .changed
                .wait_timeout(st, next_check - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// CloseNotifyHandle: end a registration.
    pub fn notify_close(&self, assoc: u32, h: &Ctx) -> u32 {
        let mut st = self.lock();
        match st.handles.get(&h.uuid) {
            Some(hd) if hd.assoc == assoc && matches!(hd.kind, HKind::Notify(_)) => {}
            _ => return ERROR_INVALID_HANDLE,
        }
        let hd = st.handles.remove(&h.uuid).unwrap();
        self.drop_handle(&mut st, hd);
        drop(st);
        self.changed.notify_all();
        0
    }

    /// A service's state changed: fill the registrations waiting for it, and let every other
    /// handle report the new state again (Wine's notify_service_state).
    fn notify_state(&self, st: &mut State, id: SvcId) {
        let Some(s) = st.services.get(&id) else {
            return;
        };
        let bit = notify_bit(s.status.current_state);
        let result = NotifyResult {
            mask: 0,
            status: s.status,
            pid: self.pid_of(st, s),
            triggered: bit,
        };
        let State {
            handles, notifies, ..
        } = st;
        for hd in handles.values_mut() {
            if hd.kind != HKind::Service(id) {
                continue;
            }
            match hd.notify.and_then(|n| notifies.get_mut(&n)) {
                Some(nt) if nt.mask & bit != 0 => {
                    nt.result = Some(NotifyResult {
                        mask: nt.mask,
                        ..result
                    });
                    hd.notify = None;
                    hd.status_notified = true;
                }
                _ => hd.status_notified = false,
            }
        }
    }

    // ---------- queries ----------

    pub fn query_status(&self, assoc: u32, h: &Ctx) -> Result<Status, u32> {
        let st = self.lock();
        let id = self.service(&st, assoc, h, SERVICE_QUERY_STATUS)?;
        Ok(st.services[&id].status)
    }

    /// SERVICE_STATUS_PROCESS: status and process id (0 for drivers and stopped services).
    pub fn query_status_ex(&self, assoc: u32, h: &Ctx) -> Result<(Status, u32), u32> {
        let st = self.lock();
        let id = self.service(&st, assoc, h, SERVICE_QUERY_STATUS)?;
        let s = &st.services[&id];
        Ok((s.status, self.pid_of(&st, s)))
    }

    /// The process id a status reports: none for drivers (also the ones this process
    /// hosts) and stopped services.
    fn pid_of(&self, st: &State, s: &Service) -> u32 {
        if s.config.service_type & SERVICE_DRIVER != 0 {
            0
        } else if s.hosted {
            self.host.self_pid()
        } else {
            s.process
                .and_then(|p| st.procs.get(&p))
                .map_or(0, |p| p.pid)
        }
    }

    fn set_pid(&self, proc: ProcId, pid: u32) {
        if let Some(p) = self.lock().procs.get_mut(&proc) {
            p.pid = pid;
        }
    }

    pub fn query_config(&self, assoc: u32, h: &Ctx) -> Result<ConfigReply, u32> {
        let st = self.lock();
        let id = self.service(&st, assoc, h, SERVICE_QUERY_CONFIG)?;
        let c = &st.services[&id].config;
        Ok(ConfigReply {
            service_type: c.service_type,
            start_type: c.start_type,
            error_control: c.error_control,
            binary_path: c.binary_path.clone(),
            group: c.group.clone(),
            tag: c.tag,
            start_name: c.start_name.clone(),
            display_name: c.display_name.clone(),
        })
    }

    /// QueryServiceConfig2W: (buffer of `size` bytes, bytes needed, error).
    pub fn query_config2(&self, assoc: u32, h: &Ctx, level: u32, size: u32) -> (Vec<u8>, u32, u32) {
        let mut buf = vec![0u8; size as usize];
        let st = self.lock();
        let id = match self.service(&st, assoc, h, SERVICE_QUERY_CONFIG) {
            Ok(id) => id,
            Err(e) => return (buf, 0, e),
        };
        let c = &st.services[&id].config;
        match level {
            1 => {
                // struct service_description { USHORT size; WCHAR description[1]; }
                let d = c.description.as_deref().unwrap_or(&[]);
                let total = 4 + 2 * d.len() as u32;
                if size < total {
                    return (buf, total, ERROR_INSUFFICIENT_BUFFER);
                }
                let n = if d.is_empty() { 0 } else { (total - 2) as u16 };
                buf[..2].copy_from_slice(&n.to_le_bytes());
                for (i, ch) in d.iter().enumerate() {
                    buf[2 + 2 * i..4 + 2 * i].copy_from_slice(&ch.to_le_bytes());
                }
                (buf, total, 0)
            }
            3 | 7 => {
                let v = if level == 7 {
                    c.preshutdown_timeout
                } else {
                    c.delayed_autostart as u32
                };
                if size < 4 {
                    return (buf, 4, ERROR_INSUFFICIENT_BUFFER);
                }
                buf[..4].copy_from_slice(&v.to_le_bytes());
                (buf, 4, 0)
            }
            _ => {
                crate::log::gap("svcctl", &format!("QueryServiceConfig2W(level {level})"));
                (buf, 0, ERROR_INVALID_LEVEL)
            }
        }
    }

    pub fn display_name(&self, assoc: u32, mgr: &Ctx, name: &[u16]) -> Result<W, u32> {
        let st = self.lock();
        self.manager(&st, assoc, mgr, 0)?;
        let id = st.find(name).ok_or(ERROR_SERVICE_DOES_NOT_EXIST)?;
        Ok(st.services[&id].display().to_vec())
    }

    pub fn key_name(&self, assoc: u32, mgr: &Ctx, display: &[u16]) -> Result<W, u32> {
        let st = self.lock();
        self.manager(&st, assoc, mgr, 0)?;
        let id = st
            .find_display(display)
            .ok_or(ERROR_SERVICE_DOES_NOT_EXIST)?;
        Ok(st.services[&id].name.clone())
    }

    /// EnumServicesStatus(Ex)W: services matching type, state and group (`Some(None)`:
    /// no group filter given; `group` semantics as Wine's match_group).
    pub fn enumerate(
        &self,
        assoc: u32,
        mgr: &Ctx,
        ty: u32,
        state: u32,
        group: Option<&[u16]>,
    ) -> Result<Vec<EnumEntry>, u32> {
        if ty == 0 || state == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let st = self.lock();
        self.manager(&st, assoc, mgr, SC_MANAGER_ENUMERATE_SERVICE)?;
        if let Some(g) = group
            && !g.is_empty()
            && !st
                .services
                .values()
                .any(|s| s.config.group.as_ref().is_some_and(|sg| eq_icase(sg, g)))
        {
            return Err(ERROR_SERVICE_DOES_NOT_EXIST);
        }
        let state_ok = |s: u32| {
            if s == SERVICE_STOPPED {
                state & SERVICE_INACTIVE != 0
            } else {
                state & SERVICE_ACTIVE != 0
            }
        };
        let group_ok = |sg: &Option<W>| match group {
            None => true,
            Some([]) => sg.as_ref().is_none_or(|x| x.is_empty()),
            Some(g) => sg.as_deref() == Some(g),
        };
        Ok(st
            .services
            .values()
            .filter(|s| {
                s.status.service_type & ty != 0
                    && state_ok(s.status.current_state)
                    && group_ok(&s.config.group)
            })
            .map(|s| EnumEntry {
                name: s.name.clone(),
                display: s.config.display_name.clone(),
                status: s.status,
                pid: self.pid_of(&st, s),
            })
            .collect())
    }

    /// EnumDependentServicesW: every service that depends on this one, directly (by name or
    /// through its load-order group) or through another dependent, the deepest first (the
    /// order they must stop in), filtered by state as EnumServicesStatus does.
    pub fn dependents(&self, assoc: u32, h: &Ctx, state: u32) -> Result<Vec<EnumEntry>, u32> {
        let st = self.lock();
        let id = self.service(&st, assoc, h, SERVICE_ENUMERATE_DEPENDENTS)?;
        if state == 0 || state & !(SERVICE_ACTIVE | SERVICE_INACTIVE) != 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let depends_on = |dep: &Service, on: &Service| {
            dep.config
                .depend_services
                .iter()
                .any(|n| eq_icase(n, &on.name))
                || on.config.group.as_ref().is_some_and(|g| {
                    !g.is_empty() && dep.config.depend_groups.iter().any(|n| eq_icase(n, g))
                })
        };
        // depth-first, post-order: a dependent's own dependents come before it
        fn walk(
            st: &State,
            on: SvcId,
            seen: &mut Vec<SvcId>,
            out: &mut Vec<SvcId>,
            depends_on: &dyn Fn(&Service, &Service) -> bool,
        ) {
            for (&d, ds) in &st.services {
                if d != on && !seen.contains(&d) && depends_on(ds, &st.services[&on]) {
                    seen.push(d);
                    walk(st, d, seen, out, depends_on);
                    out.push(d);
                }
            }
        }
        let (mut seen, mut order) = (vec![id], Vec::new());
        walk(&st, id, &mut seen, &mut order, &depends_on);
        Ok(order
            .into_iter()
            .map(|d| &st.services[&d])
            .filter(|s| {
                if s.status.current_state == SERVICE_STOPPED {
                    state & SERVICE_INACTIVE != 0
                } else {
                    state & SERVICE_ACTIVE != 0
                }
            })
            .map(|s| EnumEntry {
                name: s.name.clone(),
                display: s.config.display_name.clone(),
                status: s.status,
                pid: self.pid_of(&st, s),
            })
            .collect())
    }

    /// The one lock handle LockServiceDatabase hands out (this SCM's nonce, then all ones:
    /// real handles count up from 1 and never reach it).
    fn lock_ctx(&self) -> Ctx {
        let mut uuid = [0u8; 16];
        uuid[..8].copy_from_slice(&self.nonce.to_le_bytes());
        uuid[8..].copy_from_slice(&u64::MAX.to_le_bytes());
        Ctx {
            attributes: 0,
            uuid,
        }
    }

    pub fn is_lock(&self, h: &Ctx) -> bool {
        h.uuid == self.lock_ctx().uuid
    }

    /// LockServiceDatabase: a no-op since Vista (Wine and Windows hand out a lock nobody
    /// waits for); the manager handle must exist. Returns the lock's context handle.
    pub fn lock_database(&self, assoc: u32, mgr: &Ctx) -> Result<Ctx, u32> {
        let st = self.lock();
        self.manager(&st, assoc, mgr, SC_MANAGER_LOCK)?;
        Ok(self.lock_ctx())
    }

    /// QueryServiceLockStatusW: the database is never locked.
    pub fn lock_status(&self, assoc: u32, mgr: &Ctx) -> Result<(), u32> {
        let st = self.lock();
        self.manager(&st, assoc, mgr, SC_MANAGER_QUERY_LOCK_STATUS)
    }

    // ---------- configuration ----------

    pub fn create(
        &self,
        assoc: u32,
        mgr: &Ctx,
        name: &[u16],
        access: u32,
        ch: ConfigChange,
        wow64: bool,
    ) -> Result<Ctx, u32> {
        let mut st = self.lock();
        self.manager(&st, assoc, mgr, SC_MANAGER_CREATE_SERVICE)?;
        if !valid_name(name) {
            return Err(ERROR_INVALID_NAME);
        }
        if ch.binary_path.as_ref().is_none_or(|p| p.is_empty()) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let (depend_services, depend_groups) =
            split_dependencies(ch.dependencies.unwrap_or_default());
        let mut config = Config {
            service_type: ch.service_type,
            start_type: ch.start_type,
            error_control: ch.error_control,
            binary_path: ch.binary_path,
            group: ch.group,
            tag: ch.tag.unwrap_or(0),
            start_name: ch.start_name,
            display_name: ch.display_name,
            depend_services,
            depend_groups,
            preshutdown_timeout: 180_000,
            wow64,
            ..Default::default()
        };
        if !validate_config(&mut config) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        if let Some(id) = st.find(name) {
            return Err(if st.services[&id].marked_for_delete {
                ERROR_SERVICE_MARKED_FOR_DELETE
            } else {
                ERROR_SERVICE_EXISTS
            });
        }
        let svc = Service::new(name.to_vec(), config);
        if st.find_display(svc.display()).is_some() {
            return Err(ERROR_DUPLICATE_SERVICE_NAME);
        }
        if self.host.save(&svc) != 0 {
            return Err(ERROR_GEN_FAILURE);
        }
        let id = st.add(svc);
        Ok(self.new_handle(
            &mut st,
            assoc,
            HKind::Service(id),
            map_access(access, false),
        ))
    }

    pub fn change_config(&self, assoc: u32, h: &Ctx, ch: ConfigChange) -> u32 {
        let mut st = self.lock();
        let id = match self.service(&st, assoc, h, SERVICE_CHANGE_CONFIG) {
            Ok(id) => id,
            Err(e) => return e,
        };
        if st.services[&id].marked_for_delete {
            return ERROR_SERVICE_MARKED_FOR_DELETE;
        }
        if let Some(d) = &ch.display_name
            && st.find_display(d).is_some_and(|other| other != id)
        {
            return ERROR_DUPLICATE_SERVICE_NAME;
        }
        let mut new = st.services[&id].clone();
        let c = &mut new.config;
        if ch.service_type != SERVICE_NO_CHANGE {
            c.service_type = ch.service_type;
        }
        if ch.start_type != SERVICE_NO_CHANGE {
            c.start_type = ch.start_type;
        }
        if ch.error_control != SERVICE_NO_CHANGE {
            c.error_control = ch.error_control;
        }
        if ch.binary_path.is_some() {
            c.binary_path = ch.binary_path;
        }
        if ch.group.is_some() {
            c.group = ch.group;
        }
        if ch.start_name.is_some() {
            c.start_name = ch.start_name;
        }
        if ch.display_name.is_some() {
            c.display_name = ch.display_name;
        }
        // Wine replaces the dependencies on every change (NULL clears them).
        (c.depend_services, c.depend_groups) =
            split_dependencies(ch.dependencies.unwrap_or_default());
        if !validate_config(c) {
            return ERROR_INVALID_PARAMETER;
        }
        let err = self.host.save(&new);
        if err == 0 {
            st.services.insert(id, new);
        }
        err
    }

    pub fn change_config2(&self, assoc: u32, h: &Ctx, change: Config2) -> u32 {
        let mut st = self.lock();
        let id = match self.service(&st, assoc, h, SERVICE_CHANGE_CONFIG) {
            Ok(id) => id,
            Err(e) => return e,
        };
        let s = st.services.get_mut(&id).unwrap();
        match change {
            Config2::Description(None) => return 0,
            Config2::Description(Some(d)) => {
                s.config.description = (!d.is_empty()).then_some(d);
            }
            Config2::Preshutdown(ms) => s.config.preshutdown_timeout = ms,
            Config2::DelayedAutostart(v) => {
                if v > 1 {
                    return ERROR_INVALID_PARAMETER;
                }
                s.config.delayed_autostart = v == 1;
            }
            // Accepted and ignored like Wine: no restart policy, no per-service SIDs.
            Config2::FailureActions | Config2::SidInfo => {
                crate::trace!(
                    "change_config2",
                    "ignored level for {}",
                    crate::ndr::s(&s.name)
                );
                return 0;
            }
            Config2::Other(level) => {
                crate::log::gap("svcctl", &format!("ChangeServiceConfig2W(level {level})"));
                return ERROR_INVALID_LEVEL;
            }
        }
        let s = s.clone();
        self.host.save(&s);
        0
    }

    pub fn delete(&self, assoc: u32, h: &Ctx) -> u32 {
        let mut st = self.lock();
        let id = match self.service(&st, assoc, h, DELETE) {
            Ok(id) => id,
            Err(e) => return e,
        };
        let s = st.services.get_mut(&id).unwrap();
        if s.marked_for_delete {
            return ERROR_SERVICE_MARKED_FOR_DELETE;
        }
        s.marked_for_delete = true;
        0
    }

    // ---------- status, start, control ----------

    /// SetServiceStatus from a service process.
    pub fn set_status(self: &Arc<Self>, assoc: u32, h: &Ctx, new: &Status) -> u32 {
        let mut st = self.lock();
        let id = match self.service(&st, assoc, h, SERVICE_SET_STATUS) {
            Ok(id) => id,
            Err(e) => return e,
        };
        let s = st.services.get_mut(&id).unwrap();
        s.status = Status {
            service_type: s.status.service_type,
            ..*new
        };
        s.seq += 1;
        let (proc, shared) = (s.process, s.shared);
        if let Some(p) = proc
            && new.current_state == SERVICE_STOPPED
        {
            st.services.get_mut(&id).unwrap().process = None;
            let left = self.release(&mut st, p);
            if left == 0 {
                self.host.terminate_after(p, self.timeouts.kill_ms);
            }
            if shared && left <= 1 {
                self.shutdown_shared(&mut st, p);
            }
        }
        self.notify_state(&mut st, id);
        drop(st);
        self.changed.notify_all();
        0
    }

    /// The last driver of a shared winedevice stopped: stop the host process too.
    fn shutdown_shared(self: &Arc<Self>, st: &mut State, p: ProcId) {
        for s in st.services.values_mut().filter(|s| s.process == Some(p)) {
            s.status.current_state = SERVICE_STOP_PENDING;
        }
        let me = self.clone();
        self.host.run_async(Box::new(move || {
            let _ = me.host.control(p, &[], SERVICE_CONTROL_STOP, &[]);
        }));
    }

    /// Take the start lock (one start at a time, like Wine), waiting at most `ms`.
    pub fn lock_startup(&self, ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut st = self.lock();
        while st.startup_locked {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            st = self
                .startup
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        st.startup_locked = true;
        true
    }

    pub fn unlock_startup(&self) {
        self.lock().startup_locked = false;
        self.startup.notify_all();
    }

    /// StartServiceW.
    pub fn rpc_start(self: &Arc<Self>, assoc: u32, h: &Ctx, args: &[W]) -> u32 {
        let id = {
            let st = self.lock();
            match self.service(&st, assoc, h, SERVICE_START) {
                Ok(id) if st.services[&id].config.start_type == SERVICE_DISABLED => {
                    return ERROR_SERVICE_DISABLED;
                }
                Ok(id) => id,
                Err(e) => return e,
            }
        };
        if !self.lock_startup(3000) {
            return ERROR_SERVICE_DATABASE_LOCKED;
        }
        let r = self.start(id, args);
        self.unlock_startup();
        r
    }

    /// Start a service (the caller holds the start lock).
    pub fn start(self: &Arc<Self>, id: SvcId, args: &[W]) -> u32 {
        let mut st = self.lock();
        let Some(s) = st.services.get_mut(&id) else {
            return ERROR_SERVICE_DOES_NOT_EXIST;
        };
        if s.hosted {
            return ERROR_SERVICE_ALREADY_RUNNING;
        }
        if let Some(p) = s.process {
            if self.host.alive(p) {
                return ERROR_SERVICE_ALREADY_RUNNING;
            }
            s.process = None;
            self.release(&mut st, p);
        }
        let s = st.services.get_mut(&id).unwrap();
        s.force_shutdown = false;
        let name = s.name.clone();
        let proc;
        let seq0;
        let reply = if s.is_driver() {
            let path = s.config.binary_path.clone().unwrap_or_default();
            // One resolved path for both (image_machine understands \??\, \SystemRoot\ and
            // relative ImagePaths; GetBinaryTypeW does not).
            let image_machine = self.host.image_machine(&path);
            let wow64 = match image_machine {
                Some(m) => m == IMAGE_FILE_MACHINE_I386,
                None => self.host.image_is_32bit(&path).unwrap_or(s.config.wow64),
            };
            let machine = if wow64 {
                0
            } else {
                driver_host_machine(image_machine)
            };
            let image = self.host.winedevice_path(wow64);
            let group = s.config.group.clone();
            proc = match self.find_winedevice(&st, &image, group.as_deref(), wow64, machine) {
                Some(p) => p,
                None => {
                    let wd = self.add_winedevice(&mut st, image, group.clone(), wow64, machine);
                    drop(st);
                    let err = self.start(wd, &group.iter().cloned().collect::<Vec<_>>());
                    st = self.lock();
                    let p = st.services.get(&wd).and_then(|s| s.process);
                    if err != 0 || p.is_none() {
                        if let Some(s) = st.services.get(&wd)
                            && s.handles == 0
                            && s.process.is_none()
                        {
                            st.services.remove(&wd);
                        }
                        return if err != 0 {
                            err
                        } else {
                            ERROR_SERVICE_REQUEST_TIMEOUT
                        };
                    }
                    p.unwrap()
                }
            };
            let s = st.services.get_mut(&id).unwrap();
            s.status.current_state = SERVICE_START_PENDING;
            s.status.controls_accepted = 0;
            s.process = Some(proc);
            s.shared = true;
            seq0 = s.seq;
            st.procs.entry(proc).or_default().use_count += 1;
            drop(st);
            let data = wstr_bytes(&[name.as_slice()]);
            self.host.control(
                proc,
                &[],
                SERVICE_CONTROL_START | SERVICE_CONTROL_FORWARD_FLAG,
                &data,
            )
        } else {
            let interactive = s.config.service_type & SERVICE_INTERACTIVE_PROCESS != 0;
            let machine = s.config.machine;
            let cmd = self.host.command_line(
                s.config.binary_path.as_deref().unwrap_or(&[]),
                s.config.wow64,
            );
            st.next_proc += 1;
            proc = st.next_proc;
            st.procs.insert(
                proc,
                Proc {
                    use_count: 1,
                    ..Default::default()
                },
            );
            let s = st.services.get_mut(&id).unwrap();
            s.status.current_state = SERVICE_START_PENDING;
            s.status.controls_accepted = 0;
            s.process = Some(proc);
            s.shared = false;
            seq0 = s.seq;
            drop(st);
            match self.host.spawn(proc, &cmd, interactive, machine) {
                Ok(pid) => {
                    self.set_pid(proc, pid);
                    let mut parts: Vec<&[u16]> = vec![&name];
                    parts.extend(args.iter().map(|a| a.as_slice()));
                    let data = wstr_bytes(&parts);
                    self.host.control(proc, &name, SERVICE_CONTROL_START, &data)
                }
                Err(e) => {
                    crate::err!(
                        "start",
                        "{}: cannot create the process: {e}",
                        crate::ndr::s(&name)
                    );
                    let mut st = self.lock();
                    if let Some(s) = st.services.get_mut(&id) {
                        s.status.current_state = SERVICE_STOPPED;
                        s.process = None;
                    }
                    st.procs.remove(&proc);
                    self.host.forget(proc);
                    return e;
                }
            }
        };
        let err = match reply {
            Ok(0) => self.wait_started(id, proc, seq0),
            Ok(e) | Err(e) => e,
        };
        if err != 0 {
            let mut st = self.lock();
            if let Some(s) = st.services.get_mut(&id)
                && s.process == Some(proc)
            {
                s.status.current_state = SERVICE_STOPPED;
                s.process = None;
                if self.release(&mut st, proc) == 0 {
                    self.host.terminate(proc);
                }
            }
        }
        crate::trace!("start", "{} -> {err}", crate::ndr::s(&name));
        err
    }

    /// Wine's service_wait_for_startup: a status report, the process exiting, or the
    /// pipe timeout.
    fn wait_started(&self, id: SvcId, proc: ProcId, seq0: u64) -> u32 {
        let deadline = Instant::now() + Duration::from_millis(self.timeouts.pipe_ms as u64);
        let mut st = self.lock();
        loop {
            let Some(s) = st.services.get(&id) else {
                return ERROR_SERVICE_REQUEST_TIMEOUT;
            };
            if s.seq != seq0 {
                return match s.status.current_state {
                    SERVICE_START_PENDING | SERVICE_RUNNING => 0,
                    _ => ERROR_SERVICE_REQUEST_TIMEOUT,
                };
            }
            let now = Instant::now();
            if now >= deadline || !self.host.alive(proc) {
                return ERROR_SERVICE_REQUEST_TIMEOUT;
            }
            // Wake at least every second to notice a process that died without a report.
            let wait = (deadline - now).min(Duration::from_secs(1));
            st = self
                .changed
                .wait_timeout(st, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn find_winedevice(
        &self,
        st: &State,
        image: &[u16],
        group: Option<&[u16]>,
        wow64: bool,
        machine: u16,
    ) -> Option<ProcId> {
        let group = group?;
        st.services.values().find_map(|s| {
            (s.pseudo
                && matches!(
                    s.status.current_state,
                    SERVICE_START_PENDING | SERVICE_RUNNING
                )
                && s.config.wow64 == wow64
                && s.config.machine == machine
                && s.config.binary_path.as_deref() == Some(image)
                && s.config.group.as_deref() == Some(group))
            .then_some(s.process)
            .flatten()
            .filter(|&p| self.host.alive(p))
        })
    }

    fn add_winedevice(
        &self,
        st: &mut State,
        image: W,
        group: Option<W>,
        wow64: bool,
        machine: u16,
    ) -> SvcId {
        let name = loop {
            st.winedevice_n += 1;
            let n = w(&format!("Winedevice{}", st.winedevice_n));
            if st.find(&n).is_none() {
                break n;
            }
        };
        let mut s = Service::new(
            name.clone(),
            Config {
                service_type: SERVICE_WIN32_OWN_PROCESS,
                start_type: SERVICE_DEMAND_START,
                binary_path: Some(image),
                group,
                start_name: Some(w("LocalSystem")),
                display_name: Some(name),
                wow64,
                machine,
                ..Default::default()
            },
        );
        s.pseudo = true;
        s.marked_for_delete = true;
        st.add(s)
    }

    /// ControlService: (error, status after the control).
    pub fn control(self: &Arc<Self>, assoc: u32, h: &Ctx, control: u32) -> (u32, Option<Status>) {
        let need = match control {
            SERVICE_CONTROL_CONTINUE
            | SERVICE_CONTROL_PAUSE
            | SERVICE_CONTROL_PARAMCHANGE
            | 7..=10 => SERVICE_PAUSE_CONTINUE,
            SERVICE_CONTROL_INTERROGATE => SERVICE_INTERROGATE,
            SERVICE_CONTROL_STOP => SERVICE_STOP,
            128..=255 => SERVICE_USER_DEFINED_CONTROL,
            _ => return (ERROR_INVALID_PARAMETER, None),
        };
        let mut st = self.lock();
        let id = match self.service(&st, assoc, h, need) {
            Ok(id) => id,
            Err(e) => return (e, None),
        };
        let s = st.services.get_mut(&id).unwrap();
        let mut err = match s.status.current_state {
            SERVICE_STOPPED => ERROR_SERVICE_NOT_ACTIVE,
            SERVICE_START_PENDING if control == SERVICE_CONTROL_STOP => 0,
            SERVICE_START_PENDING | SERVICE_STOP_PENDING => ERROR_SERVICE_CANNOT_ACCEPT_CTRL,
            _ => 0,
        };
        if err == 0 && s.force_shutdown {
            err = ERROR_SERVICE_CANNOT_ACCEPT_CTRL;
            if let Some(p) = s.process.take()
                && self.release(&mut st, p) == 0
            {
                self.host.terminate(p);
            }
        }
        let s = st.services.get_mut(&id).unwrap();
        if err != 0 {
            return (err, Some(s.status));
        }
        if s.hosted {
            // Hosted services run as long as this process; they accept no controls.
            return if control == SERVICE_CONTROL_INTERROGATE {
                (0, Some(s.status))
            } else {
                (ERROR_INVALID_SERVICE_CONTROL, None)
            };
        }
        if !accepts(s.status.controls_accepted, control) {
            return (ERROR_INVALID_SERVICE_CONTROL, None);
        }
        if control == SERVICE_CONTROL_STOP {
            s.force_shutdown = true;
        }
        let (Some(p), shared, name) = (s.process, s.shared, s.name.clone()) else {
            return (ERROR_SERVICE_CANNOT_ACCEPT_CTRL, None);
        };
        drop(st);
        let r = if shared {
            self.host.control(
                p,
                &[],
                control | SERVICE_CONTROL_FORWARD_FLAG,
                &wstr_bytes(&[name.as_slice()]),
            )
        } else {
            self.host.control(p, &name, control, &[])
        };
        let st = self.lock();
        let status = st.services.get(&id).map(|s| s.status);
        (r.err().unwrap_or(0), status)
    }

    // ---------- processes ----------

    /// Drop one use of a process; a process that exited and has no users is forgotten.
    fn release(&self, st: &mut State, p: ProcId) -> u32 {
        let left = st.release(p);
        if left == 0 && st.procs.get(&p).is_some_and(|x| x.exited) {
            st.procs.remove(&p);
            self.host.forget(p);
        }
        left
    }

    /// A service process exited (the host's job completion port): its services stop.
    pub fn on_exit(&self, proc: ProcId) {
        let mut st = self.lock();
        let Some(pr) = st.procs.get_mut(&proc) else {
            return;
        };
        pr.exited = true;
        let ids: Vec<SvcId> = st
            .services
            .iter()
            .filter(|(_, s)| s.process == Some(proc))
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            let s = st.services.get_mut(&id).unwrap();
            // A pending start notices the exit itself (and cleans up).
            if s.status.current_state == SERVICE_START_PENDING {
                continue;
            }
            crate::trace!(
                "on_exit",
                "{} stopped: its process exited",
                crate::ndr::s(&s.name)
            );
            s.status = Status {
                service_type: s.status.service_type,
                current_state: SERVICE_STOPPED,
                win32_exit_code: ERROR_PROCESS_ABORTED,
                ..Default::default()
            };
            s.process = None;
            s.seq += 1;
            self.release(&mut st, proc);
            self.notify_state(&mut st, id);
        }
        st.services
            .retain(|_, s| !(s.pseudo && s.process.is_none() && s.handles == 0));
        if st.procs.get(&proc).is_some_and(|p| p.use_count == 0) {
            st.procs.remove(&proc);
            self.host.forget(proc);
        }
        drop(st);
        self.changed.notify_all();
    }

    /// Serve these services inside this process from now on (the drivers the device host
    /// took over: mountmgr, nsiproxy, NDIS). Only services not running yet are taken.
    pub fn host_services(&self, names: &[&str]) {
        let mut st = self.lock();
        for s in st.services.values_mut() {
            if names.iter().any(|n| eq_icase(&s.name, &w(n)))
                && s.status.current_state == SERVICE_STOPPED
                && s.process.is_none()
            {
                s.hosted = true;
                s.status.current_state = SERVICE_RUNNING;
                s.status.win32_exit_code = 0;
                s.seq += 1;
            }
        }
        drop(st);
        self.changed.notify_all();
    }

    /// Start every boot, system and auto-start service and every service that owns a
    /// root-enumerated device (Wine starts those regardless of their start type), in
    /// start-type then tag order; delayed auto-start services after the configured delay.
    pub fn autostart(self: &Arc<Self>, root_pnp: &[W]) {
        let mut list: Vec<(u32, u32, SvcId, bool)> = {
            let st = self.lock();
            st.services
                .iter()
                .filter(|(_, s)| {
                    !s.hosted
                        && (s.config.start_type <= SERVICE_AUTO_START
                            || root_pnp.iter().any(|r| eq_icase(r, &s.name)))
                })
                .map(|(&id, s)| {
                    (
                        s.config.start_type,
                        s.config.tag,
                        id,
                        s.config.delayed_autostart,
                    )
                })
                .collect()
        };
        list.sort_by_key(|&(start, tag, _, _)| (start, tag));
        self.lock_startup(3_600_000);
        let mut delayed = Vec::new();
        for (_, _, id, delay) in list {
            if delay {
                delayed.push(id);
                continue;
            }
            let err = self.start(id, &[]);
            if err != 0 && err != ERROR_SERVICE_ALREADY_RUNNING {
                let name = self
                    .lock()
                    .services
                    .get(&id)
                    .map(|s| crate::ndr::s(&s.name))
                    .unwrap_or_default();
                crate::log::line(
                    "fixme",
                    "autostart",
                    format_args!("Auto-start service {name:?} failed to start: {err}"),
                );
            }
        }
        self.unlock_startup();
        if !delayed.is_empty() {
            let me = self.clone();
            let ms = self.timeouts.autostart_delay_ms as u64;
            self.host.run_async(Box::new(move || {
                std::thread::sleep(Duration::from_millis(ms));
                me.lock_startup(3_600_000);
                for id in delayed {
                    let stopped = me
                        .lock()
                        .services
                        .get(&id)
                        .is_some_and(|s| s.status.current_state == SERVICE_STOPPED);
                    if stopped {
                        me.start(id, &[]);
                    }
                }
                me.unlock_startup();
            }));
        }
    }

    /// The environment shuts down: end every service process.
    pub fn shutdown(&self) {
        let st = self.lock();
        for p in st.procs.keys() {
            self.host.terminate(*p);
        }
    }

    /// Names of the services and their states (for logs and tests).
    pub fn states(&self) -> Vec<(String, u32)> {
        self.lock()
            .services
            .values()
            .map(|s| (crate::ndr::s(&s.name), s.status.current_state))
            .collect()
    }
}

/// ChangeServiceConfig2W levels.
#[derive(Debug, PartialEq)]
pub enum Config2 {
    /// SERVICE_CONFIG_DESCRIPTION (None: the description pointer was NULL, no change).
    Description(Option<W>),
    FailureActions,
    DelayedAutostart(u32),
    SidInfo,
    Preshutdown(u32),
    Other(u32),
}

/// Split a dependency multi-string into services and `+group`s.
pub fn split_dependencies(deps: Vec<W>) -> (Vec<W>, Vec<W>) {
    let mut services = Vec::new();
    let mut groups = Vec::new();
    for d in deps {
        match d.split_first() {
            Some((&p, rest)) if p == '+' as u16 && !rest.is_empty() => groups.push(rest.to_vec()),
            Some((&p, _)) if p == '+' as u16 => {}
            Some(_) => services.push(d),
            None => {}
        }
    }
    (services, groups)
}

/// NUL-separated, double-NUL-terminated UTF-16LE bytes (a service start message).
pub fn wstr_bytes(parts: &[&[u16]]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in parts {
        for c in *p {
            out.extend_from_slice(&c.to_le_bytes());
        }
        out.extend_from_slice(&[0, 0]);
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// Whether a service with these accepted controls takes `control` (Wine's
/// service_accepts_control).
fn accepts(a: u32, control: u32) -> bool {
    match control {
        128..=255 | SERVICE_CONTROL_INTERROGATE => true,
        SERVICE_CONTROL_STOP => a & 0x1 != 0,
        SERVICE_CONTROL_SHUTDOWN => a & 0x4 != 0,
        SERVICE_CONTROL_PAUSE | SERVICE_CONTROL_CONTINUE => a & 0x2 != 0,
        SERVICE_CONTROL_PARAMCHANGE => a & 0x8 != 0,
        7..=10 => a & 0x10 != 0,
        12 => a & 0x20 != 0,
        13 => a & 0x40 != 0,
        14 => a & 0x80 != 0,
        _ => false,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::{OnceLock, Weak};

    /// A fake OS: service processes are simulated by calling back into the SCM the way
    /// sechost/winedevice do (open a handle with SERVICE_SET_STATUS, report status).
    #[derive(Default)]
    pub struct Fake {
        pub scm: OnceLock<Weak<Scm<Fake>>>,
        pub log: Mutex<Vec<String>>,
        alive: Mutex<BTreeSet<ProcId>>,
        /// proc -> the service it runs (own process) / winedevice pseudo name
        owner: Mutex<BTreeMap<ProcId, W>>,
        /// services (or drivers) that fail to start: report STOPPED, reply 1359
        pub failing: Mutex<BTreeSet<String>>,
        /// services that never report
        pub silent: Mutex<BTreeSet<String>>,
        pub saved: Mutex<Vec<String>>,
        pub deleted: Mutex<Vec<String>>,
    }

    impl Fake {
        fn scm(&self) -> Arc<Scm<Fake>> {
            self.scm.get().unwrap().upgrade().unwrap()
        }
        fn note(&self, s: String) {
            self.log.lock().unwrap().push(s);
        }
        /// What a service process does when told to start `name`.
        fn report(&self, proc: ProcId, name: &[u16], state: u32) {
            let scm = self.scm();
            let assoc = 1000 + proc;
            let mgr = scm.open_manager(assoc, None, 1).unwrap();
            let h = scm
                .open_service(assoc, &mgr, name, SERVICE_SET_STATUS)
                .unwrap();
            scm.close(assoc, &mgr);
            let st = Status {
                current_state: state,
                controls_accepted: if state == SERVICE_RUNNING { 1 } else { 0 },
                ..Default::default()
            };
            assert_eq!(scm.set_status(assoc, &h, &st), 0);
        }
        pub fn kill(&self, proc: ProcId) {
            self.alive.lock().unwrap().remove(&proc);
            self.scm().on_exit(proc);
        }
    }

    fn first_str(data: &[u8]) -> W {
        data.as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|&c| c != 0)
            .collect()
    }

    impl Host for Fake {
        fn spawn(
            &self,
            proc: ProcId,
            image: &[u16],
            interactive: bool,
            machine: u16,
        ) -> Result<u32, u32> {
            if machine == 0 {
                self.note(format!(
                    "spawn {proc} {} {interactive}",
                    crate::ndr::s(image)
                ));
            } else {
                self.note(format!(
                    "spawn {proc} {} {interactive} {machine:x}",
                    crate::ndr::s(image)
                ));
            }
            self.alive.lock().unwrap().insert(proc);
            Ok(100 + proc)
        }
        fn control(
            &self,
            proc: ProcId,
            name: &[u16],
            control: u32,
            data: &[u8],
        ) -> Result<u32, u32> {
            let target = if control & SERVICE_CONTROL_FORWARD_FLAG != 0 {
                first_str(data)
            } else {
                name.to_vec()
            };
            let t = crate::ndr::s(&target);
            self.note(format!("control {proc} {:#x} {t}", control));
            if !self.alive.lock().unwrap().contains(&proc) {
                return Err(109); // ERROR_BROKEN_PIPE
            }
            match control & !SERVICE_CONTROL_FORWARD_FLAG {
                SERVICE_CONTROL_START => {
                    if control & SERVICE_CONTROL_FORWARD_FLAG == 0 {
                        self.owner.lock().unwrap().insert(proc, target.clone());
                    }
                    if self.silent.lock().unwrap().contains(&t) {
                        return Ok(0);
                    }
                    if self.failing.lock().unwrap().contains(&t) {
                        self.report(proc, &target, SERVICE_STOPPED);
                        return Ok(1359);
                    }
                    self.report(proc, &target, SERVICE_RUNNING);
                    Ok(0)
                }
                SERVICE_CONTROL_STOP => {
                    let own = if target.is_empty() {
                        self.owner.lock().unwrap().get(&proc).cloned().unwrap()
                    } else {
                        target
                    };
                    self.report(proc, &own, SERVICE_STOPPED);
                    Ok(0)
                }
                _ => Ok(0),
            }
        }
        fn alive(&self, proc: ProcId) -> bool {
            self.alive.lock().unwrap().contains(&proc)
        }
        fn terminate(&self, proc: ProcId) {
            self.note(format!("terminate {proc}"));
            self.alive.lock().unwrap().remove(&proc);
        }
        fn terminate_after(&self, proc: ProcId, _ms: u32) {
            self.note(format!("terminate_after {proc}"));
        }
        fn forget(&self, proc: ProcId) {
            self.note(format!("forget {proc}"));
        }
        fn save(&self, svc: &Service) -> u32 {
            self.saved.lock().unwrap().push(crate::ndr::s(&svc.name));
            0
        }
        fn delete(&self, name: &[u16]) {
            self.deleted.lock().unwrap().push(crate::ndr::s(name));
        }
        fn winedevice_path(&self, wow64: bool) -> W {
            w(if wow64 {
                "C:\\windows\\syswow64\\winedevice.exe"
            } else {
                "C:\\windows\\system32\\winedevice.exe"
            })
        }
        fn image_is_32bit(&self, _path: &[u16]) -> Option<bool> {
            Some(false)
        }
        /// `...\drivers\x64*.sys` is an AMD64 image, every other one ARM64X.
        fn image_machine(&self, path: &[u16]) -> Option<u16> {
            let p = crate::ndr::s(path);
            if p.contains("\\unknown") {
                return None;
            }
            Some(if p.contains("\\x64") {
                IMAGE_FILE_MACHINE_AMD64
            } else if p.contains("\\x86") {
                IMAGE_FILE_MACHINE_I386
            } else {
                0xa64e
            })
        }
        fn command_line(&self, path: &[u16], _wow64: bool) -> W {
            path.to_vec()
        }
        fn run_async(&self, f: Box<dyn FnOnce() + Send>) {
            std::thread::spawn(f);
        }
        fn self_pid(&self) -> u32 {
            42
        }
    }

    fn driver(name: &str, start: u32, group: &str) -> Service {
        Service::new(
            w(name),
            Config {
                service_type: SERVICE_KERNEL_DRIVER,
                start_type: start,
                binary_path: Some(w(&format!("C:\\windows\\system32\\drivers\\{name}.sys"))),
                group: Some(w(group)),
                start_name: Some(w("LocalSystem")),
                ..Default::default()
            },
        )
    }

    fn own(name: &str, start: u32) -> Service {
        Service::new(
            w(name),
            Config {
                service_type: SERVICE_WIN32_OWN_PROCESS,
                start_type: start,
                binary_path: Some(w(&format!("C:\\windows\\system32\\{name}.exe -x"))),
                start_name: Some(w("LocalSystem")),
                display_name: Some(w(&format!("{name} display"))),
                ..Default::default()
            },
        )
    }

    /// The services of a Wine prefix after VMMate's lean edits.
    pub fn prefix() -> Vec<Service> {
        const SBE: &str = "System Bus Extender";
        vec![
            own("Eventlog", SERVICE_DEMAND_START),
            driver("MountMgr", SERVICE_BOOT_START, SBE),
            driver("NDIS", SERVICE_AUTO_START, SBE),
            driver("nsiproxy", SERVICE_SYSTEM_START, SBE),
            own("PlugPlay", SERVICE_DEMAND_START),
            own("RpcSs", SERVICE_DEMAND_START),
            own("Schedule", SERVICE_DEMAND_START),
            driver("winebth", SERVICE_DEMAND_START, SBE),
            driver("winebus", SERVICE_DEMAND_START, SBE),
            driver("winehid", SERVICE_DEMAND_START, SBE),
        ]
    }

    pub fn scm_with(services: Vec<Service>, pipe_ms: u32) -> Arc<Scm<Fake>> {
        let scm = Scm::new(
            Fake::default(),
            services,
            0x1122,
            Timeouts {
                pipe_ms,
                kill_ms: 1000,
                autostart_delay_ms: 10,
            },
        );
        scm.host.scm.set(Arc::downgrade(&scm)).ok().unwrap();
        scm
    }

    fn state(scm: &Scm<Fake>, name: &str) -> u32 {
        scm.states().into_iter().find(|(n, _)| n == name).unwrap().1
    }

    #[test]
    fn hosted_drivers_take_no_winedevice() {
        let scm = scm_with(prefix(), 2000);
        scm.host_services(&["MountMgr", "nsiproxy", "ndis"]);
        // winebus / winebth disabled and left out of the root PnP list by the caller.
        scm.autostart(&[]);
        let log = scm.host.log.lock().unwrap().clone();
        assert!(!log.iter().any(|l| l.starts_with("spawn")), "{log:?}");
        for running in ["MountMgr", "nsiproxy", "NDIS"] {
            assert_eq!(state(&scm, running), SERVICE_RUNNING, "{running}");
        }
        let mgr = scm.open_manager(7, None, 0).unwrap();
        let h = scm
            .open_service(7, &mgr, &w("nsiproxy"), SERVICE_ALL_ACCESS)
            .unwrap();
        assert_eq!(scm.rpc_start(7, &h, &[]), ERROR_SERVICE_ALREADY_RUNNING);
        // A driver still not hosted starts in its own winedevice as before.
        let h = scm
            .open_service(7, &mgr, &w("winebus"), SERVICE_ALL_ACCESS)
            .unwrap();
        assert_eq!(scm.rpc_start(7, &h, &[]), 0);
        assert!(
            scm.host
                .log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.starts_with("spawn"))
        );
    }

    /// x64 drivers get their own winedevice started as an x64 process (shared between
    /// them per group); ARM64X/native drivers keep the native one.
    #[test]
    fn x64_drivers_get_an_x64_winedevice() {
        let scm = scm_with(
            vec![
                driver("native", SERVICE_DEMAND_START, "g"),
                driver("x64a", SERVICE_DEMAND_START, "g"),
                driver("x64b", SERVICE_DEMAND_START, "g"),
                driver("x86drv", SERVICE_DEMAND_START, "g"),
                driver("unknown", SERVICE_DEMAND_START, "g"),
            ],
            2000,
        );
        let mgr = scm.open_manager(7, None, 0).unwrap();
        for name in ["native", "x64a", "x64b", "x86drv", "unknown"] {
            let h = scm
                .open_service(7, &mgr, &w(name), SERVICE_ALL_ACCESS)
                .unwrap();
            assert_eq!(scm.rpc_start(7, &h, &[]), 0, "{name}");
            assert_eq!(state(&scm, name), SERVICE_RUNNING, "{name}");
        }
        let log = scm.host.log.lock().unwrap().clone();
        let spawns: Vec<_> = log.iter().filter(|l| l.starts_with("spawn")).collect();
        let want = if cfg!(target_arch = "aarch64") {
            vec![
                "spawn 1 C:\\windows\\system32\\winedevice.exe false",
                "spawn 2 C:\\windows\\system32\\winedevice.exe false 8664",
                "spawn 3 C:\\windows\\syswow64\\winedevice.exe false",
            ]
        } else {
            vec![
                "spawn 1 C:\\windows\\system32\\winedevice.exe false",
                "spawn 2 C:\\windows\\syswow64\\winedevice.exe false",
            ]
        };
        // "unknown" (no PE header read) fell back to image_is_32bit (false): the native one.
        assert_eq!(spawns, want, "{log:?}");
        assert_eq!(driver_host_machine(Some(0xaa64)), 0);
        assert_eq!(driver_host_machine(None), 0);
    }

    #[test]
    fn boot_shares_one_winedevice_and_skips_hosted_services() {
        let scm = scm_with(prefix(), 2000);
        scm.host.failing.lock().unwrap().insert("winebth".into());
        scm.autostart(&[w("winebus"), w("WINEBTH")]);
        let log = scm.host.log.lock().unwrap().clone();
        // One process for every driver, the Winedevice service started with its group.
        let spawns: Vec<_> = log.iter().filter(|l| l.starts_with("spawn")).collect();
        assert_eq!(
            spawns,
            ["spawn 1 C:\\windows\\system32\\winedevice.exe false"]
        );
        assert_eq!(log[1], "control 1 0x0 Winedevice1");
        // Order: boot (MountMgr), system (nsiproxy), auto (NDIS), then root PnP drivers.
        let starts: Vec<_> = log
            .iter()
            .filter(|l| l.starts_with("control 1 0x80000000"))
            .map(|l| l.rsplit(' ').next().unwrap())
            .collect();
        assert_eq!(
            starts,
            ["MountMgr", "nsiproxy", "NDIS", "winebth", "winebus"]
        );
        for running in ["Winedevice1", "MountMgr", "nsiproxy", "NDIS", "winebus"] {
            assert_eq!(state(&scm, running), SERVICE_RUNNING, "{running}");
        }
        assert_eq!(state(&scm, "winebth"), SERVICE_STOPPED);
        assert_eq!(state(&scm, "winehid"), SERVICE_STOPPED);
        // Hosted services were never spawned and report this process.
        assert_eq!(state(&scm, "RpcSs"), SERVICE_RUNNING);
        let mgr = scm.open_manager(7, None, 0).unwrap();
        let h = scm
            .open_service(7, &mgr, &w("rpcss"), SERVICE_ALL_ACCESS)
            .unwrap();
        assert_eq!(scm.query_status_ex(7, &h).unwrap().1, 42);
        assert_eq!(scm.rpc_start(7, &h, &[]), ERROR_SERVICE_ALREADY_RUNNING);
        assert_eq!(
            scm.control(7, &h, SERVICE_CONTROL_STOP).0,
            ERROR_INVALID_SERVICE_CONTROL
        );
        assert_eq!(scm.control(7, &h, SERVICE_CONTROL_INTERROGATE).0, 0);
        // Drivers report no process id.
        let h = scm
            .open_service(7, &mgr, &w("MountMgr"), SERVICE_QUERY_STATUS)
            .unwrap();
        assert_eq!(scm.query_status_ex(7, &h).unwrap().1, 0);
        let h = scm
            .open_service(7, &mgr, &w("Winedevice1"), SERVICE_QUERY_STATUS)
            .unwrap();
        assert_eq!(scm.query_status_ex(7, &h).unwrap().1, 101);
    }

    #[test]
    fn own_process_service_start_stop_and_crash() {
        let scm = scm_with(prefix(), 2000);
        let mgr = scm.open_manager(1, None, 0x1).unwrap();
        let h = scm
            .open_service(1, &mgr, &w("Schedule"), SERVICE_ALL_ACCESS)
            .unwrap();
        assert_eq!(scm.rpc_start(1, &h, &[w("a1")]), 0);
        assert_eq!(
            scm.query_status(1, &h).unwrap().current_state,
            SERVICE_RUNNING
        );
        assert!(
            scm.host
                .log
                .lock()
                .unwrap()
                .contains(&"spawn 1 C:\\windows\\system32\\Schedule.exe -x false".to_string())
        );
        assert_eq!(scm.rpc_start(1, &h, &[]), ERROR_SERVICE_ALREADY_RUNNING);
        assert_eq!(scm.query_status_ex(1, &h).unwrap().1, 101);
        // Stop: the control goes to the process, which reports STOPPED.
        let (err, st) = scm.control(1, &h, SERVICE_CONTROL_STOP);
        assert_eq!(err, 0);
        assert_eq!(st.unwrap().current_state, SERVICE_STOPPED);
        assert!(
            scm.host
                .log
                .lock()
                .unwrap()
                .contains(&"terminate_after 1".to_string())
        );
        // Restart, then the process dies: STOPPED with ERROR_PROCESS_ABORTED, forgotten.
        assert_eq!(scm.rpc_start(1, &h, &[]), 0);
        scm.host.kill(2);
        let st = scm.query_status(1, &h).unwrap();
        assert_eq!(
            (st.current_state, st.win32_exit_code),
            (SERVICE_STOPPED, ERROR_PROCESS_ABORTED)
        );
        assert!(
            scm.host
                .log
                .lock()
                .unwrap()
                .contains(&"forget 2".to_string())
        );
        assert_eq!(
            scm.control(1, &h, SERVICE_CONTROL_STOP).0,
            ERROR_SERVICE_NOT_ACTIVE
        );
    }

    /// Whether a registration has its result (without taking it).
    fn ready(scm: &Arc<Scm<Fake>>, n: &Ctx) -> bool {
        let st = scm.lock();
        match st.handles[&n.uuid].kind {
            HKind::Notify(id) => st.notifies[&id].result.is_some(),
            _ => panic!("not a notify handle"),
        }
    }

    /// advapi32's test_servicenotify and services' test_kill_service_process, on the SCM.
    #[test]
    fn status_change_notifications() {
        const STOPPED: u32 = 1;
        const RUNNING: u32 = 8;
        let scm = scm_with(prefix(), 2000);
        let mgr = scm.open_manager(1, None, SC_MANAGER_ALL_ACCESS).unwrap();
        let svc = scm
            .open_service(1, &mgr, &w("Schedule"), SERVICE_ALL_ACCESS)
            .unwrap();
        let svc2 = scm
            .open_service(1, &mgr, &w("Schedule"), SERVICE_ALL_ACCESS)
            .unwrap();
        let alive = || true;
        // The current state (stopped) is reported at once, once per handle.
        let n = scm.notify_register(1, &svc, STOPPED | RUNNING).unwrap();
        let r = scm.notify_wait(1, &n, &alive).unwrap();
        assert_eq!((r.triggered, r.mask), (STOPPED, STOPPED | RUNNING));
        assert_eq!(r.status.current_state, SERVICE_STOPPED);
        assert_eq!(scm.notify_close(1, &n), 0);
        assert_eq!(scm.notify_close(1, &n), ERROR_INVALID_HANDLE);
        // Start: the next registration reports RUNNING with the process id.
        assert_eq!(scm.rpc_start(1, &svc, &[]), 0);
        let n = scm.notify_register(1, &svc, STOPPED | RUNNING).unwrap();
        let r = scm.notify_wait(1, &n, &alive).unwrap();
        assert_eq!(
            (r.triggered, r.status.current_state, r.pid),
            (RUNNING, SERVICE_RUNNING, 101)
        );
        scm.notify_close(1, &n);
        // Already reported: the next one waits; a second one on the handle is refused.
        let n = scm.notify_register(1, &svc, STOPPED | RUNNING).unwrap();
        assert!(!ready(&scm, &n));
        assert_eq!(
            scm.notify_register(1, &svc, STOPPED | RUNNING),
            Err(ERROR_ALREADY_REGISTERED)
        );
        // Another handle registers too; a stop fills both.
        let n2 = scm.notify_register(1, &svc2, STOPPED).unwrap();
        assert!(!ready(&scm, &n2));
        assert_eq!(scm.control(1, &svc, SERVICE_CONTROL_STOP).0, 0);
        assert_eq!(scm.notify_wait(1, &n, &alive).unwrap().triggered, STOPPED);
        assert_eq!(scm.notify_wait(1, &n2, &alive).unwrap().triggered, STOPPED);
        // Taken once: a second wait returns at once.
        assert_eq!(scm.notify_wait(1, &n, &|| true), Err(ERROR_REQUEST_ABORTED));
        scm.notify_close(1, &n);
        scm.notify_close(1, &n2);
        // Cancelation: closing the service handle aborts its waiting registration.
        let n = scm.notify_register(1, &svc, STOPPED | RUNNING).unwrap();
        assert!(!ready(&scm, &n));
        assert_eq!(scm.close(1, &n), ERROR_INVALID_HANDLE); // not a service handle
        assert_eq!(scm.close(1, &svc), 0);
        assert_eq!(scm.rpc_start(1, &svc2, &[]), 0);
        assert_eq!(scm.notify_wait(1, &n, &alive), Err(ERROR_REQUEST_ABORTED));
        scm.notify_close(1, &n);
        // The process dies: STOPPED, ERROR_PROCESS_ABORTED, no process id.
        let n = scm.notify_register(1, &svc2, STOPPED).unwrap();
        assert!(!ready(&scm, &n));
        scm.host.kill(2);
        let r = scm.notify_wait(1, &n, &alive).unwrap();
        assert_eq!(
            (r.triggered, r.status.win32_exit_code, r.pid),
            (STOPPED, ERROR_PROCESS_ABORTED, 0)
        );
        // Manager handles: not implemented (as Wine); other associations: invalid.
        assert_eq!(
            scm.notify_register(1, &mgr, STOPPED),
            Err(ERROR_CALL_NOT_IMPLEMENTED)
        );
        assert_eq!(
            scm.notify_register(2, &svc2, STOPPED),
            Err(ERROR_INVALID_HANDLE)
        );
        // A waiter wakes when the registration is run down with its association.
        let n = scm.notify_register(1, &svc2, RUNNING).unwrap();
        let s2 = scm.clone();
        let t = std::thread::spawn(move || s2.notify_wait(1, &n, &|| true));
        std::thread::sleep(Duration::from_millis(50));
        scm.rundown(1);
        assert_eq!(t.join().unwrap(), Err(ERROR_INVALID_HANDLE));
    }

    /// Drivers report no process id, also the ones this process hosts; the hosted
    /// services accept the shutdown control.
    #[test]
    fn hosted_drivers_have_no_process_id() {
        let scm = scm_with(prefix(), 1000);
        scm.host_services(&["MountMgr"]);
        let mgr = scm.open_manager(1, None, SC_MANAGER_ALL_ACCESS).unwrap();
        let h = scm
            .open_service(1, &mgr, &w("MountMgr"), SERVICE_ALL_ACCESS)
            .unwrap();
        let (st, pid) = scm.query_status_ex(1, &h).unwrap();
        assert_eq!((st.current_state, pid), (SERVICE_RUNNING, 0));
        let h = scm
            .open_service(1, &mgr, &w("Eventlog"), SERVICE_ALL_ACCESS)
            .unwrap();
        let (st, pid) = scm.query_status_ex(1, &h).unwrap();
        assert_eq!((st.controls_accepted, pid), (SERVICE_ACCEPT_SHUTDOWN, 42));
    }

    /// EnumDependentServices: direct, transitive and group dependents, deepest first.
    #[test]
    fn dependent_services() {
        let mut svcs = prefix();
        let mut a = own("DepA", SERVICE_DEMAND_START);
        a.config.depend_services = vec![w("rpcss")];
        let mut b = own("DepB", SERVICE_DEMAND_START);
        b.config.depend_services = vec![w("DepA")];
        let mut g = own("DepGroup", SERVICE_DEMAND_START);
        g.config.depend_groups = vec![w("system bus extender")];
        svcs.extend([b, a, g]);
        let scm = scm_with(svcs, 1000);
        let mgr = scm.open_manager(1, None, SC_MANAGER_ALL_ACCESS).unwrap();
        let names = |svc: &str, state: u32| -> Result<Vec<String>, u32> {
            let h = scm
                .open_service(1, &mgr, &w(svc), SERVICE_ALL_ACCESS)
                .unwrap();
            scm.dependents(1, &h, state)
                .map(|v| v.iter().map(|e| crate::ndr::s(&e.name)).collect())
        };
        assert_eq!(names("RpcSs", 3), Ok(vec!["DepB".into(), "DepA".into()]));
        assert_eq!(names("DepA", 3), Ok(vec!["DepB".into()]));
        assert_eq!(names("DepB", 3), Ok(vec![]));
        assert_eq!(names("NDIS", 3), Ok(vec!["DepGroup".into()]));
        // stopped services only with SERVICE_INACTIVE
        assert_eq!(names("RpcSs", SERVICE_ACTIVE), Ok(vec![]));
        assert_eq!(names("RpcSs", 4), Err(ERROR_INVALID_PARAMETER));
        let h = scm
            .open_service(1, &mgr, &w("RpcSs"), SERVICE_QUERY_STATUS)
            .unwrap();
        assert_eq!(
            scm.dependents(1, &h, 3).map(|v| v.len()),
            Err(ERROR_ACCESS_DENIED)
        );
        // the database lock: a manager handle with SC_MANAGER_LOCK
        assert!(scm.lock_database(1, &mgr).is_ok());
        assert_eq!(scm.lock_database(1, &h), Err(ERROR_INVALID_HANDLE));
        assert_eq!(scm.lock_status(1, &mgr), Ok(()));
    }

    #[test]
    fn a_service_that_never_reports_times_out_and_is_killed() {
        let scm = scm_with(prefix(), 150);
        scm.host.silent.lock().unwrap().insert("Schedule".into());
        let mgr = scm.open_manager(1, None, 0).unwrap();
        let h = scm
            .open_service(1, &mgr, &w("Schedule"), SERVICE_START)
            .unwrap();
        let t = Instant::now();
        assert_eq!(scm.rpc_start(1, &h, &[]), ERROR_SERVICE_REQUEST_TIMEOUT);
        assert!(t.elapsed() >= Duration::from_millis(150));
        assert_eq!(state(&scm, "Schedule"), SERVICE_STOPPED);
        assert!(
            scm.host
                .log
                .lock()
                .unwrap()
                .contains(&"terminate 1".to_string())
        );
        // Disabled services do not start.
        let mut s = prefix();
        s[6].config.start_type = SERVICE_DISABLED;
        let scm = scm_with(s, 150);
        let mgr = scm.open_manager(1, None, 0).unwrap();
        let h = scm
            .open_service(1, &mgr, &w("Schedule"), SERVICE_START)
            .unwrap();
        assert_eq!(scm.rpc_start(1, &h, &[]), ERROR_SERVICE_DISABLED);
    }

    #[test]
    fn handles_are_checked_scoped_and_run_down() {
        let scm = scm_with(prefix(), 1000);
        assert_eq!(
            scm.open_manager(1, Some(&w("ServicesFailed")), 0),
            Err(ERROR_DATABASE_DOES_NOT_EXIST)
        );
        assert_eq!(
            scm.open_manager(1, Some(&w("Bogus")), 0),
            Err(ERROR_INVALID_NAME)
        );
        let mgr = scm.open_manager(1, Some(&w("ServicesActive")), 0).unwrap();
        assert_eq!(
            scm.open_service(1, &mgr, &w("FBNetFilter"), SERVICE_ALL_ACCESS),
            Err(ERROR_SERVICE_DOES_NOT_EXIST)
        );
        assert_eq!(
            scm.open_service(1, &mgr, &w("a\\b"), SERVICE_ALL_ACCESS),
            Err(ERROR_INVALID_NAME)
        );
        let h = scm
            .open_service(1, &mgr, &w("Schedule"), SERVICE_QUERY_CONFIG)
            .unwrap();
        assert_ne!(h.uuid, mgr.uuid);
        assert_eq!(scm.query_status(1, &h), Err(ERROR_ACCESS_DENIED));
        assert_eq!(
            scm.query_config(1, &h).unwrap().start_type,
            SERVICE_DEMAND_START
        );
        // Another association cannot use these handles; a manager is not a service.
        assert_eq!(scm.query_config(2, &h).err(), Some(ERROR_INVALID_HANDLE));
        assert_eq!(scm.query_config(1, &mgr).err(), Some(ERROR_INVALID_HANDLE));
        // Generic rights map to specific ones.
        let g = scm
            .open_service(1, &mgr, &w("Schedule"), 0x8000_0000)
            .unwrap();
        assert!(scm.query_status(1, &g).is_ok());
        assert_eq!(scm.close(1, &g), 0);
        assert_eq!(scm.close(1, &g), ERROR_INVALID_HANDLE);
        // Delete: marked, gone (and its key deleted) when the last handle closes.
        let d = scm.open_service(1, &mgr, &w("Schedule"), DELETE).unwrap();
        assert_eq!(scm.delete(1, &d), 0);
        assert_eq!(scm.delete(1, &d), ERROR_SERVICE_MARKED_FOR_DELETE);
        assert_eq!(scm.close(1, &d), 0);
        assert!(scm.host.deleted.lock().unwrap().is_empty());
        scm.rundown(1);
        assert_eq!(*scm.host.deleted.lock().unwrap(), ["Schedule"]);
        assert_eq!(scm.query_config(1, &h).err(), Some(ERROR_INVALID_HANDLE));
        assert_eq!(
            scm.open_service(1, &scm.open_manager(1, None, 0).unwrap(), &w("Schedule"), 1),
            Err(ERROR_SERVICE_DOES_NOT_EXIST)
        );
    }

    #[test]
    fn create_change_describe_and_enumerate() {
        let scm = scm_with(prefix(), 1000);
        let ro = scm.open_manager(1, None, 0x1).unwrap();
        let ch = || ConfigChange {
            service_type: SERVICE_WIN32_OWN_PROCESS,
            start_type: SERVICE_DEMAND_START,
            error_control: 1,
            binary_path: Some(w("C:\\mm\\maintenanceservice.exe")),
            display_name: Some(w("Mozilla Maintenance Service")),
            ..Default::default()
        };
        assert_eq!(
            scm.create(
                1,
                &ro,
                &w("MozillaMaintenance"),
                SERVICE_ALL_ACCESS,
                ch(),
                false
            ),
            Err(ERROR_ACCESS_DENIED)
        );
        let mgr = scm.open_manager(1, None, SC_MANAGER_ALL_ACCESS).unwrap();
        let h = scm
            .create(
                1,
                &mgr,
                &w("MozillaMaintenance"),
                SERVICE_ALL_ACCESS,
                ch(),
                false,
            )
            .unwrap();
        assert_eq!(*scm.host.saved.lock().unwrap(), ["MozillaMaintenance"]);
        assert_eq!(
            scm.create(
                1,
                &mgr,
                &w("mozillamaintenance"),
                SERVICE_ALL_ACCESS,
                ch(),
                false
            ),
            Err(ERROR_SERVICE_EXISTS)
        );
        let mut dup = ch();
        dup.display_name = Some(w("Schedule display"));
        assert_eq!(
            scm.create(1, &mgr, &w("Other"), SERVICE_ALL_ACCESS, dup, false),
            Err(ERROR_DUPLICATE_SERVICE_NAME)
        );
        let mut bad = ch();
        bad.start_type = SERVICE_BOOT_START;
        assert_eq!(
            scm.create(1, &mgr, &w("Other"), SERVICE_ALL_ACCESS, bad, false),
            Err(ERROR_INVALID_PARAMETER)
        );
        let c = scm.query_config(1, &h).unwrap();
        assert_eq!(c.start_name, Some(w("LocalSystem")));
        // ChangeServiceConfigW: only what is given changes.
        let change = ConfigChange {
            service_type: SERVICE_NO_CHANGE,
            start_type: SERVICE_AUTO_START,
            error_control: SERVICE_NO_CHANGE,
            ..Default::default()
        };
        assert_eq!(scm.change_config(1, &h, change), 0);
        let c = scm.query_config(1, &h).unwrap();
        assert_eq!((c.start_type, c.error_control), (SERVICE_AUTO_START, 1));
        // Description round trip through QueryServiceConfig2W's layout.
        assert_eq!(
            scm.change_config2(1, &h, Config2::Description(Some(w("Keeps it updated")))),
            0
        );
        let (buf, needed, err) = scm.query_config2(1, &h, 1, 2);
        assert_eq!(
            (needed, err, buf.len()),
            (4 + 32, ERROR_INSUFFICIENT_BUFFER, 2)
        );
        let (buf, needed, err) = scm.query_config2(1, &h, 1, 64);
        assert_eq!((needed, err), (36, 0));
        assert_eq!(u16::from_le_bytes([buf[0], buf[1]]), 34);
        assert_eq!(first_str(&buf[2..]), w("Keeps it updated"));
        assert_eq!(
            scm.change_config2(1, &h, Config2::Other(9)),
            ERROR_INVALID_LEVEL
        );
        assert_eq!(
            scm.change_config2(1, &h, Config2::DelayedAutostart(2)),
            ERROR_INVALID_PARAMETER
        );
        assert_eq!(scm.query_config2(1, &h, 99, 8).2, ERROR_INVALID_LEVEL);
        // Display and key names.
        assert_eq!(
            scm.display_name(1, &mgr, &w("mozillamaintenance")).unwrap(),
            w("Mozilla Maintenance Service")
        );
        assert_eq!(
            scm.key_name(1, &mgr, &w("Mozilla Maintenance Service"))
                .unwrap(),
            w("MozillaMaintenance")
        );
        // Enumerate: Win32 services, any state; hosted ones are active.
        let all = scm.enumerate(1, &mgr, 0x30, 3, None).unwrap();
        assert_eq!(all.len(), 5);
        let active = scm.enumerate(1, &mgr, 0x30, SERVICE_ACTIVE, None).unwrap();
        let names: Vec<_> = active.iter().map(|e| crate::ndr::s(&e.name)).collect();
        assert_eq!(names, ["Eventlog", "PlugPlay", "RpcSs"]);
        assert!(active.iter().all(|e| e.pid == 42));
        assert_eq!(
            scm.enumerate(1, &mgr, 0xb, 3, Some(&w("System Bus Extender")))
                .unwrap()
                .len(),
            6
        );
        assert!(scm.enumerate(1, &mgr, 0xb, 3, Some(&w("Nope"))).is_err());
        assert_eq!(
            scm.enumerate(1, &mgr, 0, 3, None).err(),
            Some(ERROR_INVALID_PARAMETER)
        );
        assert_eq!(
            scm.enumerate(1, &ro, 0x30, 3, None).err(),
            Some(ERROR_ACCESS_DENIED)
        );
    }

    #[test]
    fn last_driver_stopping_stops_the_shared_host() {
        let scm = scm_with(prefix(), 2000);
        scm.autostart(&[]);
        let mgr = scm.open_manager(1, None, 0).unwrap();
        for d in ["MountMgr", "nsiproxy", "NDIS"] {
            let h = scm.open_service(1, &mgr, &w(d), SERVICE_STOP).unwrap();
            assert_eq!(scm.control(1, &h, SERVICE_CONTROL_STOP).0, 0, "{d}");
        }
        // Winedevice1 received a STOP of its own (name "") and reported STOPPED.
        let deadline = Instant::now() + Duration::from_secs(2);
        while state(&scm, "Winedevice1") != SERVICE_STOPPED {
            assert!(Instant::now() < deadline, "winedevice did not stop");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            scm.host
                .log
                .lock()
                .unwrap()
                .contains(&"control 1 0x1 ".to_string())
        );
        assert!(
            scm.host
                .log
                .lock()
                .unwrap()
                .contains(&"terminate_after 1".to_string())
        );
    }

    #[test]
    fn helpers() {
        assert_eq!(
            split_dependencies(vec![w("Tcpip"), w("+NetworkProvider"), w("+"), w("")]),
            (vec![w("Tcpip")], vec![w("NetworkProvider")])
        );
        assert_eq!(
            wstr_bytes(&[&w("ab"), &w("c")]),
            [97, 0, 98, 0, 0, 0, 99, 0, 0, 0, 0, 0]
        );
        assert!(accepts(0, 200) && accepts(0, 4) && !accepts(0, 1) && accepts(1, 1));
        assert_eq!(
            map_access(0x8000_0000, false) & SERVICE_QUERY_STATUS,
            SERVICE_QUERY_STATUS
        );
        assert_eq!(
            map_access(MAXIMUM_ALLOWED, true) & SC_MANAGER_ALL_ACCESS,
            SC_MANAGER_ALL_ACCESS
        );
        let mut c = Config {
            service_type: SERVICE_WIN32_OWN_PROCESS | SERVICE_INTERACTIVE_PROCESS,
            start_type: SERVICE_DEMAND_START,
            binary_path: Some(w("x")),
            start_name: Some(w("NT AUTHORITY\\LocalService")),
            ..Default::default()
        };
        assert!(!validate_config(&mut c));
        c.start_name = None;
        assert!(validate_config(&mut c));
        assert_eq!(c.start_name, Some(w("LocalSystem")));
        c.binary_path = None;
        assert!(!validate_config(&mut c));
    }
}
