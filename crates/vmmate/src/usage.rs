//! Per-environment resource usage: memory footprint and CPU time of *every* process an
//! environment needs, attributed to a role.
//!
//! Roles:
//! - `app`: engine processes whose working directory is inside the environment and whose
//!   argv[0] is not one of Wine's own programs (the program the agent launched, and any
//!   process it handed off to, e.g. Firefox's browser and content processes).
//! - `wine_services`: services.exe, winedevice.exe, plugplay.exe, explorer.exe, svchost.exe,
//!   rpcss.exe, ... (same location test, argv[0] in `run::WINE_SERVICES`).
//! - `wineserver`: the environment's wineserver (an engine image whose working directory is
//!   the prefix's server dir, `/private/tmp/.wine-<uid>/server-<dev>-<ino>`).
//! - `helpers`: our own helper programs and anything else in the run's process group.
//!
//! "Memory" of an environment is the sum over all roles: what the machine pays to keep the
//! app running. VMMate runs the app as the group leader with no launcher left behind.
//!
//! Metrics come from `proc_pid_rusage(RUSAGE_INFO_V4)`:
//! - footprint = `ri_phys_footprint`, what Activity Monitor shows as "Memory": private
//!   dirty + compressed + IOKit/Metal memory owned by the process. Unlike resident size it
//!   does not count shared pages (system libraries, shared file mappings) once per process,
//!   so summing it over processes is meaningful.
//! - resident = `ri_resident_size` (RSS). Kept for reference; its sum over-counts shared
//!   pages (Firefox: 3.3 GB summed RSS).
//! - CPU = `ri_user_time + ri_system_time` (Mach absolute time, converted to ns).
//!
//! Rosetta: x86_64 processes (every Wine process today) are reported as-is. Their footprint
//! includes Rosetta's runtime state and JIT translation buffers; AOT translations live in
//! files mapped from the Rosetta cache and do not count. The CPU that `oahd` spends
//! translating a binary the first time it is seen is not attributed to any environment.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Value, json};

/// Which part of an environment a process is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Role {
    App,
    WineServices,
    Wineserver,
    Helpers,
}

impl Role {
    pub const ALL: [Role; 4] = [
        Role::App,
        Role::WineServices,
        Role::Wineserver,
        Role::Helpers,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Role::App => "app",
            Role::WineServices => "wine_services",
            Role::Wineserver => "wineserver",
            Role::Helpers => "helpers",
        }
    }
}

/// What the kernel says about one process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProcUsage {
    pub footprint: u64,
    pub resident: u64,
    pub cpu_ns: u64,
    /// `ri_proc_start_abstime`: with the pid, identifies the process across samples (a
    /// recycled pid has a different start).
    pub start: u64,
    pub x86_64: bool,
}

/// Facts about a process that decide its role (pure input, see `role_of`).
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// The executable belongs to the engine (`Engine::owns_image`).
    pub engine: bool,
    /// Working directory inside the environment's prefix.
    pub in_env: bool,
    /// Working directory is the environment's wineserver directory.
    pub in_server_dir: bool,
    /// Member of the live run's process group.
    pub in_group: bool,
    /// argv[0] (Wine sets it to the Windows path of the program).
    pub argv0: Option<String>,
}

/// Is `argv0` the program of a comparison engine that only starts the app and waits for it?
/// Our own engine leaves none behind.
#[cfg(crossover_compare)]
fn is_launcher(argv0: &str) -> bool {
    crate::engine::crossover::is_launcher(argv0)
}
#[cfg(not(crossover_compare))]
fn is_launcher(_: &str) -> bool {
    false
}

/// The role of a process in an environment, or None if it is not part of it.
pub fn role_of(f: &Facts) -> Option<Role> {
    if f.engine && f.in_server_dir {
        return Some(Role::Wineserver);
    }
    if f.engine && f.in_env {
        let argv0 = f.argv0.as_deref();
        if argv0.is_some_and(|a| is_launcher(a) || crate::run::is_vmmate_helper(a)) {
            return Some(Role::Helpers);
        }
        let service = argv0.is_some_and(crate::run::is_wine_service);
        return Some(if service {
            Role::WineServices
        } else {
            Role::App
        });
    }
    f.in_group.then_some(Role::Helpers)
}

/// `C:\\windows\\system32\\svchost.exe -k netsvcs` -> `svchost.exe -k netsvcs`: the
/// program's file name (lower case) and its arguments, which tell instances apart
/// (`explorer.exe /desktop`, one `winedevice.exe` per driver group).
pub fn service_label(args: &[String]) -> String {
    let mut out = args
        .first()
        .map(|a| {
            a.rsplit(['\\', '/'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    for a in args.iter().skip(1).filter(|a| !a.is_empty()) {
        out.push(' ');
        out.push_str(a);
    }
    out
}

/// Mach absolute time units -> nanoseconds (1:1 on Intel, 125/3 on Apple Silicon).
fn timebase() -> (u64, u64) {
    /// `struct mach_timebase_info` from <mach/mach_time.h> (libc's copy is deprecated).
    #[repr(C)]
    struct MachTimebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut MachTimebase) -> libc::c_int;
    }
    static TB: OnceLock<(u64, u64)> = OnceLock::new();
    *TB.get_or_init(|| {
        let mut tb = MachTimebase { numer: 0, denom: 0 };
        // SAFETY: tb is a valid, writable mach_timebase_info.
        let rc = unsafe { mach_timebase_info(&mut tb) };
        if rc != 0 || tb.numer == 0 || tb.denom == 0 {
            (1, 1)
        } else {
            (u64::from(tb.numer), u64::from(tb.denom))
        }
    })
}

pub fn abs_to_ns(t: u64) -> u64 {
    let (n, d) = timebase();
    ((u128::from(t) * u128::from(n)) / u128::from(d)) as u64
}

/// True if the process runs x86_64 code (under Rosetta on Apple Silicon).
fn is_x86_64(pid: i32) -> bool {
    const PROC_PIDARCHINFO: libc::c_int = 19; // <sys/proc_info.h>
    const CPU_TYPE_X86_64: i32 = 0x0100_0007; // CPU_TYPE_X86 | CPU_ARCH_ABI64
    let mut info = [0i32; 2]; // struct proc_archinfo { cpu_type_t; cpu_subtype_t; }
    // SAFETY: info is writable for its 8 bytes, the size of struct proc_archinfo.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDARCHINFO,
            0,
            info.as_mut_ptr().cast(),
            std::mem::size_of_val(&info) as libc::c_int,
        )
    };
    n == std::mem::size_of_val(&info) as libc::c_int && info[0] == CPU_TYPE_X86_64
}

/// Footprint, RSS and CPU time of one process of this user, or None if it is gone.
pub fn process_usage(pid: i32) -> Option<ProcUsage> {
    // SAFETY: an all-zero rusage_info_v4 is a valid value (plain integers).
    let mut ri: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: ri is a writable rusage_info_v4, the struct RUSAGE_INFO_V4 fills.
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V4,
            (&mut ri as *mut libc::rusage_info_v4).cast(),
        )
    };
    if rc != 0 {
        return None;
    }
    Some(ProcUsage {
        footprint: ri.ri_phys_footprint,
        resident: ri.ri_resident_size,
        cpu_ns: abs_to_ns(ri.ri_user_time.saturating_add(ri.ri_system_time)),
        start: ri.ri_proc_start_abstime,
        x86_64: is_x86_64(pid),
    })
}

/// Process group of a process, or None.
fn process_pgid(pid: i32) -> Option<i32> {
    // SAFETY: an all-zero proc_bsdinfo is a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info is a valid, writable proc_bsdinfo of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size).then_some(info.pbi_pgid as i32)
}

/// Arguments read per process (KERN_PROCARGS2 returns them all at once; this only bounds
/// the copy).
const MAX_ARGS: usize = 64;

/// `firefox.exe -contentproc -parentBuildID ... 2988 tab` -> `firefox.exe -contentproc ...
/// tab`: the program's file name, its first argument and, if there are more, its last one.
/// Multi-process apps name the process kind at either end (Chromium `--type=renderer`
/// first, Firefox `tab`/`gpu`/`socket`/`rdd`/`utility` last), which tells the processes of
/// one program apart in the per-process list.
pub fn app_label(args: &[String]) -> String {
    let mut out = service_label(&args[..args.len().min(1)]);
    let rest: Vec<&String> = args.iter().skip(1).filter(|a| !a.is_empty()).collect();
    if let Some(first) = rest.first() {
        out.push(' ');
        out.push_str(first);
    }
    if rest.len() > 2 {
        out.push_str(" ...");
    }
    if let Some(last) = rest.iter().skip(1).last() {
        out.push(' ');
        out.push_str(last);
    }
    out
}

/// How many processes `usage.processes` lists (busiest first).
const TOP_PROCESSES: usize = 12;

/// Where an environment's processes are found.
pub struct Scope<'a> {
    /// Real path of the prefix.
    pub env_dir: PathBuf,
    /// Real path of its wineserver directory (None if the prefix is gone).
    pub server_dir: Option<PathBuf>,
    /// Process group of the live run, if any.
    pub pgid: Option<i32>,
    pub owns_image: &'a dyn Fn(&Path) -> bool,
}

/// One process in a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proc {
    pub pid: i32,
    pub role: Role,
    pub usage: ProcUsage,
}

/// Every process of an environment at one moment.
#[derive(Debug, Clone, Default)]
pub struct Sample {
    pub procs: Vec<Proc>,
    /// pid -> what a Wine service or app process runs (`service_label`, e.g. `svchost.exe
    /// -k LocalServiceNetworkRestricted`; `app_label`, e.g. `firefox.exe -contentproc ...
    /// tab`), for the per-service and per-process breakdowns.
    pub labels: HashMap<i32, String>,
}

/// Totals for one role (or the whole environment).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Totals {
    pub processes: usize,
    pub footprint: u64,
    pub resident: u64,
    pub cpu_ns: u64,
    pub x86_64: usize,
}

impl Totals {
    fn add(&mut self, u: &ProcUsage) {
        self.processes += 1;
        self.footprint += u.footprint;
        self.resident += u.resident;
        self.cpu_ns += u.cpu_ns;
        self.x86_64 += usize::from(u.x86_64);
    }
}

impl Sample {
    /// Scan this user's processes once and keep the environment's.
    pub fn take(scope: &Scope) -> Sample {
        let me = std::process::id() as i32;
        let mut labels = HashMap::new();
        let procs = user_pids()
            .into_iter()
            .filter(|&p| p > 0 && p != me)
            .filter_map(|pid| {
                let pgid = process_pgid(pid);
                let in_group = scope.pgid.is_some_and(|g| g > 0 && pgid == Some(g));
                let cwd = crate::run::process_cwd(pid);
                let in_env = cwd
                    .as_deref()
                    .is_some_and(|c| c.starts_with(&scope.env_dir));
                let in_server_dir = cwd
                    .as_deref()
                    .zip(scope.server_dir.as_deref())
                    .is_some_and(|(c, s)| c == s);
                if !(in_group || in_env || in_server_dir) {
                    return None;
                }
                let engine = crate::run::process_exe(pid).is_some_and(|e| (scope.owns_image)(&e));
                // Every argument: an app's process kind is often its last one (Firefox's
                // `-contentproc ... tab`), see `app_label`.
                let args = (engine && in_env)
                    .then(|| crate::run::process_args(pid, MAX_ARGS))
                    .flatten()
                    .unwrap_or_default();
                let role = role_of(&Facts {
                    engine,
                    in_env,
                    in_server_dir,
                    in_group,
                    argv0: args.first().cloned(),
                })?;
                match role {
                    Role::WineServices => {
                        labels.insert(pid, service_label(&args[..args.len().min(3)]));
                    }
                    Role::App => {
                        labels.insert(pid, app_label(&args));
                    }
                    _ => {}
                }
                Some(Proc {
                    pid,
                    role,
                    usage: process_usage(pid)?,
                })
            })
            .collect();
        Sample { procs, labels }
    }

    pub fn role(&self, role: Role) -> Totals {
        let mut t = Totals::default();
        for p in self.procs.iter().filter(|p| p.role == role) {
            t.add(&p.usage);
        }
        t
    }

    pub fn total(&self) -> Totals {
        let mut t = Totals::default();
        for p in &self.procs {
            t.add(&p.usage);
        }
        t
    }
}

/// CPU used per role between two samples. A process present in both contributes its
/// difference; one that appeared contributes all its CPU (it started in between). A process
/// that exited in between contributes nothing: its last interval is lost.
pub fn cpu_between(a: &Sample, b: &Sample) -> HashMap<Role, u64> {
    let before: HashMap<(i32, u64), u64> = a
        .procs
        .iter()
        .map(|p| ((p.pid, p.usage.start), p.usage.cpu_ns))
        .collect();
    let mut out = HashMap::new();
    for p in &b.procs {
        let prev = before.get(&(p.pid, p.usage.start)).copied().unwrap_or(0);
        *out.entry(p.role).or_insert(0) += p.usage.cpu_ns.saturating_sub(prev);
    }
    out
}

/// CPU used by an environment since a baseline (the launch), across processes that come
/// and go: every process ever observed keeps the last CPU time seen for it, so a launcher
/// that hands off and exits still counts up to its last observation.
#[derive(Debug, Clone, Default)]
pub struct CpuLedger {
    /// (pid, start) -> (role, CPU at baseline or 0 if started later, last CPU seen).
    seen: HashMap<(i32, u64), (Role, u64, u64)>,
    pub started_ms: u64,
}

impl CpuLedger {
    /// Everything running now is the baseline: only CPU used from here on counts.
    pub fn baseline(s: &Sample, now_ms: u64) -> CpuLedger {
        CpuLedger {
            seen: s
                .procs
                .iter()
                .map(|p| {
                    (
                        (p.pid, p.usage.start),
                        (p.role, p.usage.cpu_ns, p.usage.cpu_ns),
                    )
                })
                .collect(),
            started_ms: now_ms,
        }
    }

    pub fn observe(&mut self, p: &Proc) {
        let e = self
            .seen
            .entry((p.pid, p.usage.start))
            .or_insert((p.role, 0, 0));
        // A process found later by the full scan gets its real role (the launch loop
        // only knows the leader).
        e.0 = p.role;
        e.2 = e.2.max(p.usage.cpu_ns);
    }

    pub fn observe_all(&mut self, s: &Sample) {
        for p in &s.procs {
            self.observe(p);
        }
    }

    /// CPU ns per role since the baseline.
    pub fn since_baseline(&self) -> HashMap<Role, u64> {
        let mut out = HashMap::new();
        for (role, base, last) in self.seen.values() {
            *out.entry(*role).or_insert(0) += last.saturating_sub(*base);
        }
        out
    }
}

fn user_pids() -> Vec<i32> {
    const PROC_UID_ONLY: u32 = 4; // <libproc.h>
    let mut pids = vec![0i32; 8192];
    // SAFETY: getuid has no preconditions; pids is writable for its byte size.
    let n = unsafe {
        libc::proc_listpids(
            PROC_UID_ONLY,
            libc::getuid(),
            pids.as_mut_ptr().cast(),
            (pids.len() * 4) as libc::c_int,
        )
    };
    if n <= 0 {
        return vec![];
    }
    pids.truncate(n as usize / 4);
    pids
}

const NOTE_ROSETTA: &str = "x86_64 processes run under Rosetta: their footprint includes Rosetta's runtime and JIT buffers, and CPU that oahd spends translating binaries on first sight is not attributed";

fn s(ns: u64) -> f64 {
    (ns as f64 / 1e6).round() / 1e3
}

/// The `usage` object of `status`. `interval`: (earlier sample, its age in ns) to report
/// CPU % over that interval; `ledger`: CPU since launch.
pub fn report(now: &Sample, interval: Option<(&Sample, u64)>, ledger: Option<&CpuLedger>) -> Value {
    let total = now.total();
    let since = ledger.map(CpuLedger::since_baseline);
    let between = interval.map(|(a, _)| cpu_between(a, now));
    let pct =
        |ns: u64| interval.map(|(_, dt)| (1000.0 * ns as f64 / dt.max(1) as f64).round() / 10.0);
    let mut roles = serde_json::Map::new();
    for r in Role::ALL {
        let t = now.role(r);
        let mut v = json!({
            "processes": t.processes,
            "footprint_bytes": t.footprint,
            "resident_bytes": t.resident,
            "cpu_s": s(t.cpu_ns),
            "x86_64_processes": t.x86_64,
        });
        if let Some(m) = &since {
            v["cpu_s_since_launch"] = json!(s(m.get(&r).copied().unwrap_or(0)));
        }
        if let Some(b) = &between {
            v["interval_cpu_pct"] = json!(pct(b.get(&r).copied().unwrap_or(0)));
        }
        roles.insert(r.key().into(), v);
    }
    // Per Wine service process, largest first: which service costs what.
    let mut services: Vec<&Proc> = now
        .procs
        .iter()
        .filter(|p| p.role == Role::WineServices)
        .collect();
    services.sort_by_key(|p| std::cmp::Reverse(p.usage.footprint));
    let earlier: HashMap<(i32, u64), u64> = interval
        .map(|(a, _)| {
            a.procs
                .iter()
                .map(|p| ((p.pid, p.usage.start), p.usage.cpu_ns))
                .collect()
        })
        .unwrap_or_default();
    let services: Vec<Value> = services
        .into_iter()
        .map(|p| {
            let mut v = json!({
                "program": now.labels.get(&p.pid).cloned().unwrap_or_default(),
                "pid": p.pid,
                "footprint_bytes": p.usage.footprint,
                "cpu_s": s(p.usage.cpu_ns),
            });
            if interval.is_some() {
                let prev = earlier.get(&(p.pid, p.usage.start)).copied().unwrap_or(0);
                v["interval_cpu_pct"] = json!(pct(p.usage.cpu_ns.saturating_sub(prev)));
            }
            v
        })
        .collect();
    // Every role, busiest first (CPU over the interval, else footprint): where an
    // environment's CPU goes, without sampling each pid by hand.
    let mut busiest: Vec<(u64, &Proc)> = now
        .procs
        .iter()
        .map(|p| {
            let prev = earlier.get(&(p.pid, p.usage.start)).copied().unwrap_or(0);
            (p.usage.cpu_ns.saturating_sub(prev), p)
        })
        .collect();
    if interval.is_some() {
        busiest.sort_by_key(|&(d, p)| (std::cmp::Reverse(d), std::cmp::Reverse(p.usage.footprint)));
    } else {
        busiest.sort_by_key(|&(_, p)| std::cmp::Reverse(p.usage.footprint));
    }
    let top: Vec<Value> = busiest
        .into_iter()
        .take(TOP_PROCESSES)
        .map(|(d, p)| {
            let mut v = json!({
                "pid": p.pid,
                "role": p.role.key(),
                // wineserver and helpers carry no label: their role names them.
                "program": now.labels.get(&p.pid).cloned().unwrap_or_else(|| p.role.key().into()),
                "footprint_bytes": p.usage.footprint,
                "cpu_s": s(p.usage.cpu_ns),
            });
            if interval.is_some() {
                v["interval_cpu_pct"] = json!(pct(d));
            }
            v
        })
        .collect();
    let mut v = json!({
        "processes": total.processes,
        "footprint_bytes": total.footprint,
        "resident_bytes": total.resident,
        "cpu_s": s(total.cpu_ns),
        "x86_64_processes": total.x86_64,
        "roles": roles,
        "services": services,
        "top": top,
        "definitions": "footprint = phys_footprint (Activity Monitor 'Memory', shared pages not double-counted); resident = RSS sum (over-counts shared pages); cpu_s = user+system CPU of live processes; roles: app, wine_services, wineserver, helpers (rest of the run's process group); top = the busiest processes of every role (CPU over the interval, else footprint), programs labelled by file name and first/last argument",
    });
    if let Some(m) = &since {
        v["cpu_s_since_launch"] = json!(s(m.values().sum()));
    }
    if let (Some(b), Some((_, dt))) = (&between, interval) {
        v["interval_ms"] = json!(dt / 1_000_000);
        v["interval_cpu_pct"] = json!(pct(b.values().sum()));
    }
    if total.x86_64 > 0 {
        v["note"] = json!(NOTE_ROSETTA);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: i32, role: Role, cpu_ns: u64, footprint: u64, start: u64) -> Proc {
        Proc {
            pid,
            role,
            usage: ProcUsage {
                footprint,
                resident: footprint * 2,
                cpu_ns,
                start,
                x86_64: role != Role::Helpers,
            },
        }
    }

    #[test]
    fn roles_from_facts() {
        let f = |engine, in_env, in_server_dir, in_group, argv0: Option<&str>| Facts {
            engine,
            in_env,
            in_server_dir,
            in_group,
            argv0: argv0.map(str::to_string),
        };
        let app = Some("C:\\Program Files\\Mozilla Firefox\\firefox.exe");
        let svc = Some("C:\\windows\\system32\\Services.exe");
        assert_eq!(role_of(&f(true, true, false, true, app)), Some(Role::App));
        assert_eq!(role_of(&f(true, true, false, false, app)), Some(Role::App));
        assert_eq!(
            role_of(&f(true, true, false, false, svc)),
            Some(Role::WineServices)
        );
        assert_eq!(
            role_of(&f(true, false, true, false, Some("/x/wineserver"))),
            Some(Role::Wineserver)
        );
        // A non-engine program in the run's group (e.g. a script launcher).
        assert_eq!(
            role_of(&f(false, false, false, true, None)),
            Some(Role::Helpers)
        );
        // A foreign program that happens to sit in the prefix is not the environment's.
        assert_eq!(role_of(&f(false, true, false, false, app)), None);
        assert_eq!(role_of(&f(false, false, true, false, None)), None);
        assert_eq!(role_of(&f(true, false, false, false, app)), None);
    }

    #[test]
    fn totals_sum_per_role() {
        let s = Sample {
            procs: vec![
                p(1, Role::App, 10, 100, 1),
                p(2, Role::App, 5, 50, 1),
                p(3, Role::Wineserver, 7, 30, 1),
                p(4, Role::Helpers, 1, 2, 1),
            ],
            ..Default::default()
        };
        let app = s.role(Role::App);
        assert_eq!((app.processes, app.footprint, app.cpu_ns), (2, 150, 15));
        assert_eq!(app.resident, 300);
        assert_eq!(app.x86_64, 2);
        assert_eq!(s.role(Role::WineServices), Totals::default());
        let t = s.total();
        assert_eq!(
            (t.processes, t.footprint, t.cpu_ns, t.x86_64),
            (4, 182, 23, 3)
        );
    }

    #[test]
    fn cpu_between_handles_new_exited_and_recycled_pids() {
        let a = Sample {
            procs: vec![
                p(1, Role::App, 100, 0, 1),
                p(2, Role::WineServices, 50, 0, 1),
                p(3, Role::App, 40, 0, 1), // exits before b
                p(4, Role::App, 1000, 0, 1),
            ],
            ..Default::default()
        };
        let b = Sample {
            procs: vec![
                p(1, Role::App, 130, 0, 1),
                p(2, Role::WineServices, 50, 0, 1),
                p(5, Role::Wineserver, 20, 0, 9), // new
                p(4, Role::App, 7, 0, 2),         // pid 4 recycled: a new process
            ],
            ..Default::default()
        };
        let d = cpu_between(&a, &b);
        assert_eq!(d[&Role::App], 30 + 7);
        assert_eq!(d[&Role::WineServices], 0);
        assert_eq!(d[&Role::Wineserver], 20);
        assert!(!d.contains_key(&Role::Helpers));
    }

    #[test]
    fn ledger_keeps_exited_processes_and_ignores_pre_launch_cpu() {
        // A service that ran during setup (900 ns) before the launch.
        let before = Sample {
            procs: vec![p(2, Role::WineServices, 900, 0, 1)],
            ..Default::default()
        };
        let mut l = CpuLedger::baseline(&before, 0);
        // The launcher (seen by the launch loop as App), then it hands off and exits.
        l.observe(&p(10, Role::App, 300, 0, 5));
        l.observe(&p(10, Role::App, 250, 0, 5)); // never goes backwards
        let later = Sample {
            procs: vec![
                p(2, Role::WineServices, 1000, 0, 1),
                p(11, Role::App, 500, 0, 6),
                p(12, Role::Wineserver, 40, 0, 6),
            ],
            ..Default::default()
        };
        l.observe_all(&later);
        let m = l.since_baseline();
        assert_eq!(m[&Role::App], 300 + 500);
        assert_eq!(m[&Role::WineServices], 100);
        assert_eq!(m[&Role::Wineserver], 40);
        let v = report(&later, None, Some(&l));
        assert_eq!(v["cpu_s_since_launch"], json!(0.0)); // ns -> s rounds to ms
        assert_eq!(v["roles"]["app"]["processes"], 1);
    }

    #[test]
    fn services_are_listed_per_process_largest_first() {
        let args = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(
            service_label(&args(&[
                "C:\\windows\\system32\\SvcHost.exe",
                "-k",
                "LocalServiceNetworkRestricted"
            ])),
            "svchost.exe -k LocalServiceNetworkRestricted"
        );
        assert_eq!(service_label(&[]), "");
        let a = Sample {
            procs: vec![p(2, Role::WineServices, 0, 0, 1)],
            ..Default::default()
        };
        let mut b = Sample {
            procs: vec![
                p(1, Role::App, 0, 500, 1),
                p(2, Role::WineServices, 100_000_000, 10, 1),
                p(3, Role::WineServices, 0, 20, 1),
            ],
            ..Default::default()
        };
        b.labels.insert(2, "services.exe".into());
        b.labels.insert(3, "explorer.exe /desktop".into());
        let v = report(&b, Some((&a, 1_000_000_000)), None);
        let svc = v["services"].as_array().unwrap();
        assert_eq!(svc.len(), 2);
        assert_eq!(svc[0]["program"], "explorer.exe /desktop");
        assert_eq!(svc[1]["program"], "services.exe");
        assert_eq!(svc[1]["interval_cpu_pct"], json!(10.0));
    }

    #[test]
    fn app_processes_are_labelled_by_their_kind() {
        let args = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(
            app_label(&args(&[
                "C:\\Program Files\\Mozilla Firefox\\firefox.exe",
                "-contentproc",
                "-isForBrowser",
                "-prefsHandle",
                "1608:28143",
                "tab"
            ])),
            "firefox.exe -contentproc ... tab"
        );
        assert_eq!(
            app_label(&args(&["C:\\x\\Code.exe", "--type=gpu-process", "x"])),
            "code.exe --type=gpu-process x"
        );
        assert_eq!(app_label(&args(&["C:\\x\\a.exe", "-k"])), "a.exe -k");
        assert_eq!(app_label(&args(&["C:\\x\\A.EXE"])), "a.exe");
        assert_eq!(app_label(&[]), "");
    }

    #[test]
    fn top_lists_the_busiest_processes_of_every_role() {
        let a = Sample {
            procs: vec![
                p(1, Role::App, 0, 500, 1),
                p(2, Role::App, 0, 100, 1),
                p(3, Role::Wineserver, 0, 30, 1),
            ],
            ..Default::default()
        };
        let mut b = Sample {
            procs: vec![
                p(1, Role::App, 10_000_000, 500, 1),
                p(2, Role::App, 300_000_000, 100, 1),
                p(3, Role::Wineserver, 50_000_000, 30, 1),
            ],
            ..Default::default()
        };
        b.labels
            .insert(2, "firefox.exe -contentproc ... tab".into());
        let v = report(&b, Some((&a, 1_000_000_000)), None);
        let top = v["top"].as_array().unwrap();
        let order: Vec<i64> = top.iter().map(|p| p["pid"].as_i64().unwrap()).collect();
        assert_eq!(order, [2, 3, 1]);
        assert_eq!(top[0]["interval_cpu_pct"], json!(30.0));
        assert_eq!(top[0]["program"], "firefox.exe -contentproc ... tab");
        assert_eq!(top[1]["role"], "wineserver");
        assert_eq!(top[1]["program"], "wineserver");
        // Without an interval: largest footprint first, no percentages.
        let v = report(&b, None, None);
        let top = v["top"].as_array().unwrap();
        assert_eq!(top[0]["pid"], 1);
        assert!(top[0].get("interval_cpu_pct").is_none());
    }

    #[test]
    fn report_shape_and_percentages() {
        let a = Sample {
            procs: vec![p(1, Role::App, 0, 10, 1)],
            ..Default::default()
        };
        let b = Sample {
            procs: vec![
                p(1, Role::App, 250_000_000, 1 << 20, 1),
                p(2, Role::Wineserver, 50_000_000, 1 << 10, 1),
            ],
            ..Default::default()
        };
        // 0.3 s of CPU over 1 s = 30 %.
        let v = report(&b, Some((&a, 1_000_000_000)), None);
        assert_eq!(v["interval_cpu_pct"], json!(30.0));
        assert_eq!(v["interval_ms"], 1000);
        assert_eq!(v["roles"]["app"]["interval_cpu_pct"], json!(25.0));
        assert_eq!(v["roles"]["wineserver"]["interval_cpu_pct"], json!(5.0));
        assert_eq!(v["roles"]["helpers"]["processes"], 0);
        assert_eq!(v["footprint_bytes"], (1u64 << 20) + (1 << 10));
        assert_eq!(v["processes"], 2);
        assert!(v["note"].as_str().unwrap().contains("Rosetta"));
        assert!(v.get("cpu_s_since_launch").is_none());
    }

    #[test]
    fn abs_to_ns_is_monotonic_and_scaled() {
        assert_eq!(abs_to_ns(0), 0);
        let (n, d) = timebase();
        assert_eq!(abs_to_ns(d * 1000), n * 1000);
    }

    #[test]
    fn usage_of_self_is_sane() {
        let me = std::process::id() as i32;
        let u = process_usage(me).unwrap();
        assert!(u.footprint > 0 && u.resident > 0 && u.start > 0);
        // Burn a little CPU and see it counted.
        let t = std::time::Instant::now();
        let mut x = 0u64;
        while t.elapsed() < std::time::Duration::from_millis(50) {
            x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(7));
        }
        let u2 = process_usage(me).unwrap();
        assert!(u2.cpu_ns >= u.cpu_ns + 30_000_000, "{u:?} -> {u2:?}");
        assert_eq!(u2.start, u.start);
        assert_eq!(u.x86_64, cfg!(target_arch = "x86_64"));
        assert!(process_usage(i32::MAX - 7).is_none());
    }

    /// Re-executed by `footprint_counts_a_child_allocation` as the child: waits for a line
    /// on stdin, allocates and touches VMM_ALLOC_MIB MiB, says so, waits for EOF.
    #[test]
    #[ignore = "child process of footprint_counts_a_child_allocation"]
    fn alloc_child() {
        use std::io::{BufRead, Write};
        let Ok(mib) = std::env::var("VMM_ALLOC_MIB") else {
            return;
        };
        let mib: usize = mib.parse().unwrap();
        let mut out = std::io::stdout();
        let mut lines = std::io::stdin().lock().lines();
        writeln!(out, "VMM-READY").unwrap();
        out.flush().unwrap();
        let _ = lines.next();
        let mut v = vec![0u8; mib << 20];
        for i in (0..v.len()).step_by(4096) {
            v[i] = (i / 4096) as u8 | 1;
        }
        std::hint::black_box(&v);
        writeln!(out, "VMM-ALLOCATED").unwrap();
        out.flush().unwrap();
        let _ = lines.next();
        drop(v);
    }

    /// An engine whose only image is this test binary: children re-executed from it with
    /// a Windows argv[0] and a working directory in the environment look like Wine's.
    struct TestEngine {
        root: PathBuf,
        me: PathBuf,
    }

    impl crate::engine::Engine for TestEngine {
        fn name(&self) -> &'static str {
            "stub"
        }
        fn install_root(&self) -> &Path {
            &self.root
        }
        fn z_drive(&self) -> Option<PathBuf> {
            None
        }
        fn base_dir(&self, base: &str) -> crate::error::Result<PathBuf> {
            Err(crate::error::Error::NotFound(base.into()))
        }
        fn env_dir(&self, env_id: &str) -> PathBuf {
            self.root.join(env_id)
        }
        fn run_cmd(
            &self,
            _: &str,
            _: &Path,
            _: &str,
            _: &[std::ffi::OsString],
        ) -> crate::engine::EngineCmd {
            unreachable!("status never runs anything")
        }
        fn exec_cmd(
            &self,
            _: &Path,
            _: &str,
            _: &[std::ffi::OsString],
        ) -> crate::engine::EngineCmd {
            unreachable!("status never runs anything")
        }
        fn blocking_dialog(&self, _: &Value) -> Option<String> {
            None
        }
        fn stop_cmd(&self, _: &Path) -> crate::engine::EngineCmd {
            unreachable!("status never runs anything")
        }
        fn owns_image(&self, exe: &Path) -> bool {
            exe == self.me
        }
        fn check(&self) -> crate::error::Result<()> {
            Ok(())
        }
    }

    /// A child of this test binary (see `alloc_child`) waiting on stdin, with `argv0` and
    /// working directory `cwd`; it allocates `mib` MiB after the first line.
    #[allow(
        clippy::disallowed_methods,
        reason = "a test-only child (this test binary), not an engine"
    )]
    fn test_child(
        exe: &Path,
        argv0: &str,
        cwd: &Path,
        mib: u64,
    ) -> (
        std::process::Child,
        std::process::ChildStdin,
        std::io::BufReader<std::process::ChildStdout>,
    ) {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let mut child = Command::new(exe)
            .arg0(argv0)
            .args([
                "--exact",
                "usage::tests::alloc_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("VMM_ALLOC_MIB", mib.to_string())
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        wait_for(&mut out, "VMM-READY");
        (child, stdin, out)
    }

    fn wait_for(out: &mut impl std::io::BufRead, want: &str) {
        let mut line = String::new();
        loop {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "child ended early");
            if line.contains(want) {
                return;
            }
        }
    }

    /// MCP level: `tools/call status` attributes an environment's processes to roles and
    /// reports footprint and interval CPU, through `mcp::handle`.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "test-only children, not engine processes"
    )]
    fn mcp_status_reports_usage_per_role() {
        let root = std::env::temp_dir().join(format!("vmm-usage-{}", crate::env::new_id()));
        let env_dir = root.join("env");
        let sys32 = env_dir.join("drive_c/windows/system32");
        let app_dir = env_dir.join("drive_c/apps/t");
        let home = root.join("home");
        for d in [&sys32, &app_dir, &home.join("envs")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let server = crate::env::wine_server_dir(&env_dir).unwrap();
        std::fs::create_dir_all(&server).unwrap();
        let me = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let (mut app, app_in, mut app_out) = test_child(&me, "C:\\apps\\t\\app.exe", &app_dir, 32);
        let svc = test_child(&me, "C:\\windows\\system32\\services.exe", &sys32, 0);
        let srv = test_child(&me, "/engine/bin/wineserver", &server, 0);
        // Not an engine image: sits in the prefix but is not the environment's.
        let mut foreign = std::process::Command::new("/bin/sleep")
            .arg("30")
            .current_dir(&app_dir)
            .spawn()
            .unwrap();

        let id = "00112233445566ff";
        let meta = json!({"id": id, "engine": "stub", "base": "t", "dir": env_dir, "created_ms": 0,
                          "helper_sha256": null, "arch": "win64"});
        std::fs::write(home.join(format!("envs/{id}.json")), meta.to_string()).unwrap();
        let engine = Box::new(TestEngine {
            root: root.join("engine"),
            me,
        });
        let mut rt = crate::runtime::Runtime::open(home, engine, Default::default()).unwrap();
        let status = |rt: &mut crate::runtime::Runtime, args: Value| {
            let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                             "params": {"name": "status", "arguments": args}});
            let r = crate::mcp::handle(rt, &msg).unwrap()["result"].clone();
            assert_eq!(r["isError"], false, "{r}");
            r["structuredContent"]["status"][0]["usage"].clone()
        };
        let u0 = status(&mut rt, json!({"env": id}));
        // The app allocates 32 MiB more: footprint (not RSS sums) shows it, in the app role.
        {
            use std::io::Write;
            let mut app_in = &app_in;
            writeln!(app_in, "go").unwrap();
        }
        wait_for(&mut app_out, "VMM-ALLOCATED");
        let u = status(&mut rt, json!({"env": id, "interval_ms": 200}));
        // Assertions run under catch_unwind so the children are reaped either way.
        let checks = || {
            assert_eq!(u["processes"], 3, "{u:#}");
            assert_eq!(u["roles"]["app"]["processes"], 1, "{u:#}");
            assert_eq!(u["roles"]["wine_services"]["processes"], 1);
            // Program name and its first arguments (here the test harness's).
            assert_eq!(
                u["services"][0]["program"],
                "services.exe --exact usage::tests::alloc_child"
            );
            assert_eq!(u["roles"]["wineserver"]["processes"], 1);
            assert_eq!(u["roles"]["helpers"]["processes"], 0);
            let fp = |v: &Value, k: &str| v["roles"][k]["footprint_bytes"].as_u64().unwrap();
            let grew = fp(&u, "app") - fp(&u0, "app");
            assert!(
                (30 << 20..=40 << 20).contains(&grew),
                "app footprint grew {grew}: {u0:#} -> {u:#}"
            );
            assert!(fp(&u, "wineserver") > 0);
            let total = u["footprint_bytes"].as_u64().unwrap();
            assert_eq!(
                total,
                fp(&u, "app") + fp(&u, "wine_services") + fp(&u, "wineserver")
            );
            assert!(u["resident_bytes"].as_u64().unwrap() > 0);
            assert!(u["interval_ms"].as_u64().unwrap() >= 200);
            assert!(u["interval_cpu_pct"].as_f64().unwrap() >= 0.0);
            assert!(u["roles"]["app"]["interval_cpu_pct"].is_number());
            // No launch through this runtime: no CPU-since-launch ledger.
            assert!(u.get("cpu_s_since_launch").is_none());
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(checks));
        drop(app_in);
        for (mut c, i, _) in [svc, srv] {
            drop(i);
            let _ = c.wait();
        }
        let _ = app.wait();
        let _ = foreign.kill();
        let _ = foreign.wait();
        drop(rt);
        let _ = std::fs::remove_dir(&server);
        let _ = std::fs::remove_dir_all(&root);
        if let Err(e) = outcome {
            std::panic::resume_unwind(e);
        }
    }

    #[test]
    fn footprint_counts_a_child_allocation() {
        use std::io::Write;
        const MIB: u64 = 64;
        let me = std::env::current_exe().unwrap();
        let (mut child, mut stdin, mut out) = test_child(&me, "alloc", &std::env::temp_dir(), MIB);
        let pid = child.id() as i32;
        let before = process_usage(pid).unwrap();
        writeln!(stdin, "go").unwrap();
        wait_for(&mut out, "VMM-ALLOCATED");
        let after = process_usage(pid).unwrap();
        drop(stdin);
        let _ = child.wait();
        let delta = after.footprint.saturating_sub(before.footprint);
        let want = MIB << 20;
        assert!(
            delta >= want * 95 / 100 && delta <= want * 115 / 100,
            "footprint grew {delta} bytes for a {want}-byte allocation ({before:?} -> {after:?})"
        );
        assert!(after.resident >= before.resident + want * 9 / 10);
        assert_eq!(before.start, after.start);
    }
}
