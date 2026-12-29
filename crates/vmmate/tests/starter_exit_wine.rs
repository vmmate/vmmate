//! Starter-exit hand-over and background leftovers under real Wine (`VMMATE_STARTER_EXIT`):
//! a small launcher starts the real program and exits (code 0 or non-zero, plain/detached/job,
//! before or after the child's window appears), and a window that closes while a quiet helper
//! runs on transitions to `"background"` so the next launch starts beside it without ending the
//! helper.
//!
//! Live: needs the engine, a base and llvm-mingw, so it runs only with `VMMATE_LIVE=1`
//! (optional `VMMATE_LIVE_BASE`, default `win64-ref1`) and skips otherwise. One environment
//! (an APFS clone, destroyed at the end).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use vmmate::mcp;
use vmmate::runtime::Runtime;

fn call(rt: &Runtime, tool: &str, a: Value) -> vmmate::error::Result<Value> {
    mcp::dispatch(rt, tool, &a).map(|o| o.json)
}

fn has_title(wins: &Value, title: &str) -> bool {
    wins.as_array()
        .is_some_and(|a| a.iter().any(|w| w["title"].as_str() == Some(title)))
}

fn running_pids(running: &Value) -> Vec<i32> {
    running
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|p| p["mac_pid"].as_i64().and_then(|n| i32::try_from(n).ok()))
                .collect()
        })
        .unwrap_or_default()
}

fn all_pids_exist(pids: &[i32]) -> bool {
    !pids.is_empty() && pids.iter().all(|&p| vmmate::run::pid_exists(p))
}

const PROBE: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>
#include <shellapi.h>
#include <winsvc.h>

#if defined(__aarch64__)
#define SVC_NAME "StarterExitSvcAarch64"
#elif defined(__x86_64__)
#define SVC_NAME "StarterExitSvcX86_64"
#elif defined(__i386__)
#define SVC_NAME "StarterExitSvcI686"
#else
#define SVC_NAME "StarterExitSvc"
#endif

static UINT g_show_msg = 0;
static SERVICE_STATUS_HANDLE g_svc_status = NULL;
static HANDLE g_svc_stop_event = NULL;

static LRESULT CALLBACK wnd_proc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp)
{
    switch (msg) {
    case WM_TIMER:
    case WM_CLOSE:
        DestroyWindow(hwnd);
        return 0;
    case WM_QUERYENDSESSION:
        return TRUE;
    case WM_ENDSESSION:
        if (wp) DestroyWindow(hwnd);
        return 0;
    case WM_DESTROY:
        PostQuitMessage(0);
        return 0;
    default:
        return DefWindowProcA(hwnd, msg, wp, lp);
    }
}

static int run_window(const char *title, DWORD delay_ms, DWORD life_ms)
{
    WNDCLASSA wc;
    HINSTANCE inst = GetModuleHandleA(NULL);
    HWND hwnd;
    MSG msg;

    if (delay_ms > 0) Sleep(delay_ms);
    memset(&wc, 0, sizeof(wc));
    wc.lpfnWndProc = wnd_proc;
    wc.hInstance = inst;
    wc.hbrBackground = (HBRUSH)(COLOR_WINDOW + 1);
    wc.lpszClassName = "StarterExitProbeWnd";
    RegisterClassA(&wc);

    hwnd = CreateWindowExA(
        0,
        wc.lpszClassName,
        title,
        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
        100,
        100,
        400,
        300,
        NULL,
        NULL,
        inst,
        NULL
    );
    if (!hwnd) return 2;
    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    if (life_ms > 0) SetTimer(hwnd, 1, life_ms, NULL);
    while (GetMessageA(&msg, NULL, 0, 0) > 0) {
        TranslateMessage(&msg);
        DispatchMessageA(&msg);
    }
    return 0;
}

static LRESULT CALLBACK tray_wnd_proc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp)
{
    if (g_show_msg != 0 && msg == g_show_msg) {
        KillTimer(hwnd, 1);
        ShowWindow(hwnd, SW_SHOW);
        InvalidateRect(hwnd, NULL, TRUE);
        UpdateWindow(hwnd);
        return 0;
    }
    switch (msg) {
    case WM_TIMER:
        KillTimer(hwnd, 1);
        ShowWindow(hwnd, SW_HIDE);
        return 0;
    case WM_CLOSE:
        DestroyWindow(hwnd);
        return 0;
    case WM_QUERYENDSESSION:
        return TRUE;
    case WM_ENDSESSION:
        if (wp) DestroyWindow(hwnd);
        return 0;
    case WM_DESTROY: {
        NOTIFYICONDATAA nid;
        memset(&nid, 0, sizeof(nid));
        nid.cbSize = sizeof(nid);
        nid.hWnd = hwnd;
        nid.uID = 1;
        Shell_NotifyIconA(NIM_DELETE, &nid);
        PostQuitMessage(0);
        return 0;
    }
    default:
        return DefWindowProcA(hwnd, msg, wp, lp);
    }
}

static int run_tray(const char *title, DWORD life_ms)
{
    WNDCLASSA wc;
    HINSTANCE inst = GetModuleHandleA(NULL);
    HWND hwnd;
    NOTIFYICONDATAA nid;
    MSG msg;

    g_show_msg = RegisterWindowMessageA("StarterExitShow");
    memset(&wc, 0, sizeof(wc));
    wc.lpfnWndProc = tray_wnd_proc;
    wc.hInstance = inst;
    wc.hbrBackground = (HBRUSH)(COLOR_WINDOW + 1);
    wc.lpszClassName = "StarterExitTrayWnd";
    RegisterClassA(&wc);

    hwnd = CreateWindowExA(
        0,
        wc.lpszClassName,
        title,
        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
        100,
        100,
        400,
        300,
        NULL,
        NULL,
        inst,
        NULL
    );
    if (!hwnd) return 2;
    memset(&nid, 0, sizeof(nid));
    nid.cbSize = sizeof(nid);
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_USER;
    snprintf(nid.szTip, sizeof(nid.szTip), "%s", title);
    Shell_NotifyIconA(NIM_ADD, &nid);

    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    if (life_ms > 0) SetTimer(hwnd, 1, life_ms, NULL);
    while (GetMessageA(&msg, NULL, 0, 0) > 0) {
        TranslateMessage(&msg);
        DispatchMessageA(&msg);
    }
    return 0;
}

static int run_single(const char *title, DWORD life_ms)
{
    HWND existing;
    g_show_msg = RegisterWindowMessageA("StarterExitShow");
    existing = FindWindowA("StarterExitTrayWnd", NULL);
    if (existing) {
        PostMessageA(existing, g_show_msg, 0, 0);
        return 0;
    }
    return run_tray(title, life_ms);
}

static int run_msgtray(void)
{
    WNDCLASSA wc;
    HINSTANCE inst = GetModuleHandleA(NULL);
    HWND hwnd;
    NOTIFYICONDATAA nid;
    MSG msg;

    memset(&wc, 0, sizeof(wc));
    wc.lpfnWndProc = tray_wnd_proc;
    wc.hInstance = inst;
    wc.lpszClassName = "StarterExitMsgTrayWnd";
    RegisterClassA(&wc);

    hwnd = CreateWindowExA(
        0,
        wc.lpszClassName,
        "msgtray",
        0,
        0,
        0,
        0,
        0,
        HWND_MESSAGE,
        NULL,
        inst,
        NULL
    );
    if (!hwnd) return 2;
    memset(&nid, 0, sizeof(nid));
    nid.cbSize = sizeof(nid);
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_USER;
    snprintf(nid.szTip, sizeof(nid.szTip), "msgtray");
    Shell_NotifyIconA(NIM_ADD, &nid);

    while (GetMessageA(&msg, NULL, 0, 0) > 0) {
        TranslateMessage(&msg);
        DispatchMessageA(&msg);
    }
    return 0;
}

static int spawn_exe(const char *exe, const char *flags, int child_argc, char **child_argv)
{
    char cmd[4096];
    size_t pos = 0;
    int i;
    DWORD creation = 0;
    int use_job = 0;
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;

    pos += (size_t)snprintf(cmd + pos, sizeof(cmd) - pos, "\"%s\"", exe);
    for (i = 0; i < child_argc && pos + 2 < sizeof(cmd); i++) {
        pos += (size_t)snprintf(cmd + pos, sizeof(cmd) - pos, " %s", child_argv[i]);
    }
    if (!strcmp(flags, "detached")) {
        creation = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    } else if (!strcmp(flags, "job")) {
        creation = CREATE_SUSPENDED;
        use_job = 1;
    }

    memset(&si, 0, sizeof(si));
    si.cb = sizeof(si);
    memset(&pi, 0, sizeof(pi));
    if (!CreateProcessA(exe, cmd, NULL, NULL, FALSE, creation, NULL, NULL, &si, &pi)) {
        return 11;
    }
    if (use_job) {
        HANDLE job = CreateJobObjectA(NULL, NULL);
        if (job) {
            AssignProcessToJobObject(job, pi.hProcess);
            CloseHandle(job);
        }
        ResumeThread(pi.hThread);
    }
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return 0;
}

static int spawn_self(const char *flags, int child_argc, char **child_argv)
{
    char exe[MAX_PATH];

    if (!GetModuleFileNameA(NULL, exe, sizeof(exe))) return 10;
    return spawn_exe(exe, flags, child_argc, child_argv);
}

static void report_svc_status(DWORD state)
{
    SERVICE_STATUS st;
    memset(&st, 0, sizeof(st));
    st.dwServiceType = SERVICE_WIN32_OWN_PROCESS;
    st.dwCurrentState = state;
    st.dwControlsAccepted = (state == SERVICE_RUNNING) ? SERVICE_ACCEPT_STOP : 0;
    SetServiceStatus(g_svc_status, &st);
}

static VOID WINAPI svc_ctrl_handler(DWORD ctrl)
{
    if (ctrl == SERVICE_CONTROL_STOP) {
        report_svc_status(SERVICE_STOP_PENDING);
        if (g_svc_stop_event) SetEvent(g_svc_stop_event);
    }
}

static VOID WINAPI svc_main(DWORD argc, LPSTR *argv)
{
    (void)argc;
    (void)argv;
    g_svc_status = RegisterServiceCtrlHandlerA(SVC_NAME, svc_ctrl_handler);
    if (!g_svc_status) return;
    g_svc_stop_event = CreateEventA(NULL, TRUE, FALSE, NULL);
    report_svc_status(SERVICE_RUNNING);
    if (g_svc_stop_event) {
        WaitForSingleObject(g_svc_stop_event, 600000);
        CloseHandle(g_svc_stop_event);
        g_svc_stop_event = NULL;
    } else {
        Sleep(600000);
    }
    report_svc_status(SERVICE_STOPPED);
}

static int run_svc(void)
{
    SERVICE_TABLE_ENTRYA table[2];
    memset(table, 0, sizeof(table));
    table[0].lpServiceName = (LPSTR)SVC_NAME;
    table[0].lpServiceProc = svc_main;
    if (!StartServiceCtrlDispatcherA(table)) return 25;
    return 0;
}

static int run_svcowner(const char *svc_exe, const char *title, DWORD life_ms)
{
    SC_HANDLE scm, svc;
    char bin_path[4096];
    int n = snprintf(bin_path, sizeof(bin_path), "\"%s\" svc", svc_exe);

    if (n < 0 || (size_t)n >= sizeof(bin_path)) return 20;
    scm = OpenSCManagerA(NULL, NULL, SC_MANAGER_ALL_ACCESS);
    if (!scm) return 21;
    svc = CreateServiceA(
        scm,
        SVC_NAME,
        SVC_NAME,
        SERVICE_ALL_ACCESS,
        SERVICE_WIN32_OWN_PROCESS,
        SERVICE_DEMAND_START,
        SERVICE_ERROR_NORMAL,
        bin_path,
        NULL,
        NULL,
        NULL,
        NULL,
        NULL
    );
    if (!svc) {
        CloseServiceHandle(scm);
        return 22;
    }
    if (!StartServiceA(svc, 0, NULL)) {
        CloseServiceHandle(svc);
        CloseServiceHandle(scm);
        return 23;
    }
    CloseServiceHandle(svc);
    CloseServiceHandle(scm);
    {
        char *quiet_args[2];
        quiet_args[0] = (char *)"quiet";
        quiet_args[1] = (char *)"600000";
        if (spawn_exe(svc_exe, "plain", 2, quiet_args) != 0) return 24;
    }
    return run_window(title, 0, life_ms);
}

int main(int argc, char **argv)
{
    if (argc < 2) return 0;
    if (!strcmp(argv[1], "start")) {
        DWORD code, delay;
        if (argc < 6) return 1;
        if (spawn_self(argv[2], argc - 5, argv + 5) != 0) return 12;
        code = (DWORD)strtoul(argv[3], NULL, 0);
        delay = (DWORD)strtoul(argv[4], NULL, 0);
        if (delay > 0) Sleep(delay);
        ExitProcess(code);
    }
    if (!strcmp(argv[1], "startother")) {
        DWORD code;
        if (argc < 4) return 1;
        if (spawn_exe(argv[2], "plain", argc - 4, argv + 4) != 0) return 14;
        code = (DWORD)strtoul(argv[3], NULL, 0);
        ExitProcess(code);
    }
    if (!strcmp(argv[1], "relay")) {
        if (argc < 4) return 1;
        if (spawn_exe(argv[2], "plain", argc - 4, argv + 4) != 0) return 15;
        Sleep((DWORD)strtoul(argv[3], NULL, 0));
        return 0;
    }
    if (!strcmp(argv[1], "window")) {
        if (argc < 5) return 1;
        return run_window(
            argv[2],
            (DWORD)strtoul(argv[3], NULL, 0),
            (DWORD)strtoul(argv[4], NULL, 0)
        );
    }
    if (!strcmp(argv[1], "quiet")) {
        if (argc < 3) return 1;
        Sleep((DWORD)strtoul(argv[2], NULL, 0));
        return 0;
    }
    if (!strcmp(argv[1], "closing")) {
        char *quiet_args[2];
        if (argc < 4) return 1;
        quiet_args[0] = (char *)"quiet";
        quiet_args[1] = (char *)"600000";
        if (spawn_self("plain", 2, quiet_args) != 0) return 13;
        return run_window(argv[2], 0, (DWORD)strtoul(argv[3], NULL, 0));
    }
    if (!strcmp(argv[1], "tray")) {
        if (argc < 4) return 1;
        return run_tray(argv[2], (DWORD)strtoul(argv[3], NULL, 0));
    }
    if (!strcmp(argv[1], "single")) {
        if (argc < 4) return 1;
        return run_single(argv[2], (DWORD)strtoul(argv[3], NULL, 0));
    }
    if (!strcmp(argv[1], "msgtray")) {
        return run_msgtray();
    }
    if (!strcmp(argv[1], "svcowner")) {
        if (argc < 5) return 1;
        return run_svcowner(argv[2], argv[3], (DWORD)strtoul(argv[4], NULL, 0));
    }
    if (!strcmp(argv[1], "svc")) {
        return run_svc();
    }
    return 1;
}
"#;

/// The probe built for `triple` into `out`, or None without the toolchain.
#[allow(
    clippy::disallowed_methods,
    reason = "the host's cross compiler, not a guest program"
)]
fn build(cc_dir: &Path, triple: &str, out: &Path) -> Option<PathBuf> {
    let cc = cc_dir.join(format!("{triple}-gcc"));
    if !cc.is_file() {
        return None;
    }
    let src = out.join("starter_probe.c");
    std::fs::write(&src, PROBE).unwrap();
    let exe = out.join(format!("starter-{triple}.exe"));
    let ok = Command::new(&cc)
        .args(["-O1", "-o"])
        .arg(&exe)
        .arg(&src)
        .args(["-lgdi32", "-luser32", "-lshell32", "-ladvapi32"])
        .status()
        .is_ok_and(|s| s.success());
    ok.then_some(exe)
}

#[allow(
    clippy::too_many_arguments,
    reason = "shared check for plain, non-zero, detached and job starter cases"
)]
fn check_delayed_window_handoff(
    rt: &Runtime,
    id: &str,
    triple: &str,
    dest: &str,
    label: &str,
    flags: &str,
    code: i64,
    title: &str,
    failures: &mut Vec<String>,
) {
    let code_s = code.to_string();
    let r = call(
        rt,
        "launch",
        json!({
            "env": id,
            "exe": dest,
            "args": ["start", flags, code_s, "0", "window", title, "3000", "60000"],
            "ready_ms": 60000,
            "display": "headless"
        }),
    );
    match r {
        Ok(r) => {
            let win_ok = has_title(&r["windows"], title);
            let ms_ok = r["window_ms"].as_f64().is_some_and(|ms| ms >= 2000.0);
            let code_ok = r["starter"]["exit_code"] == code;
            let running_ok = r["starter"]["running"]
                .as_array()
                .is_some_and(|a| !a.is_empty());
            if !(win_ok && ms_ok && code_ok && running_ok) {
                failures.push(format!(
                    "{triple} {label}: bad launch result win={win_ok} window_ms={} starter={}",
                    r["window_ms"], r["starter"]
                ));
            } else {
                std::thread::sleep(Duration::from_secs(15));
                let st = call(rt, "status", json!({"env": id}));
                let ws = call(rt, "windows", json!({"env": id}));
                match (st, ws) {
                    (Ok(st), Ok(ws))
                        if st["status"][0]["state"] == "running"
                            && has_title(&ws["windows"], title) =>
                    {
                        eprintln!(
                            "{triple} {label}: ok (window_ms={}, starter_code={code})",
                            r["window_ms"]
                        );
                    }
                    (st, ws) => failures.push(format!(
                        "{triple} {label}: after 15 s status={st:?} windows={ws:?}"
                    )),
                }
            }
        }
        Err(e) => failures.push(format!("{triple} {label}: launch failed: {e}")),
    }
    let _ = call(rt, "stop", json!({"env": id}));
}

#[test]
fn starter_exit_handoff_and_background_leftovers() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var("VMMATE_LIVE").as_deref() != Ok("1") {
        eprintln!("starter_exit_wine: skipped (set VMMATE_LIVE=1)");
        return;
    }
    let base = std::env::var("VMMATE_LIVE_BASE").unwrap_or_else(|_| "win64-ref1".into());
    let home = vmmate::default_home();
    if !home.join("bases").join(&base).is_dir() {
        eprintln!("starter_exit_wine: skipped (no base {base})");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("starter-exit-wine-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let cc_dir = home.join("toolchains/llvm-mingw-20261006/bin");
    let probes: Vec<(&str, PathBuf)> = [
        "aarch64-w64-mingw32",
        "x86_64-w64-mingw32",
        "i686-w64-mingw32",
    ]
    .into_iter()
    .filter_map(|t| build(&cc_dir, t, &tmp).map(|e| (t, e)))
    .collect();
    if probes.is_empty() {
        eprintln!(
            "starter_exit_wine: skipped (no llvm-mingw in {})",
            cc_dir.display()
        );
        return;
    }
    // VMMATE_LIVE_BIN: a copy on the internal disk when the target directory is on an external one
    vmmate::envhost::enable(std::env::var_os("VMMATE_LIVE_BIN").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_vmmate")),
        PathBuf::from,
    ));
    let engine = vmmate::engine_from_env(&home);
    let rt = Runtime::open(home, engine, vmmate::find_helpers()).expect("runtime");
    let e = call(&rt, "env_create", json!({"base": base})).unwrap();
    let id = e["env"].as_str().unwrap().to_string();
    let mut failures = Vec::new();

    for (triple, exe) in &probes {
        let dest = format!("C:\\starter\\{triple}.exe");
        call(
            &rt,
            "install",
            json!({"env": id, "path": exe, "dest": dest}),
        )
        .expect("install");
        let elsewhere = format!("C:\\elsewhere\\p-{triple}.exe");
        call(
            &rt,
            "install",
            json!({"env": id, "path": exe, "dest": elsewhere}),
        )
        .expect("install elsewhere");
        let crash_tool = "C:\\starter\\crashpad_handler.exe";
        call(
            &rt,
            "install",
            json!({"env": id, "path": exe, "dest": crash_tool}),
        )
        .expect("install crash tool");
        let svc_exe = format!("C:\\starter-svc-{triple}\\svc.exe");
        call(
            &rt,
            "install",
            json!({"env": id, "path": exe, "dest": svc_exe}),
        )
        .expect("install svc");

        // a. plain, code 0, delay 0, window after 3000 ms
        check_delayed_window_handoff(
            &rt,
            &id,
            triple,
            &dest,
            "a(plain-0)",
            "plain",
            0,
            "win_a",
            &mut failures,
        );

        // b. plain, code 7, delay 0, window after 3000 ms
        check_delayed_window_handoff(
            &rt,
            &id,
            triple,
            &dest,
            "b(plain-7)",
            "plain",
            7,
            "win_b",
            &mut failures,
        );

        // c. starter leaves 4000 ms after its child's window shows
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["start", "plain", "0", "4000", "window", "win_c", "0", "60000"],
                "ready_ms": 60000,
                "display": "headless"
            }),
        );
        match r {
            Ok(r) if has_title(&r["windows"], "win_c") => {
                std::thread::sleep(Duration::from_secs(8));
                match call(&rt, "status", json!({"env": id})) {
                    Ok(st)
                        if st["status"][0]["starter"]["exited"] == true
                            && st["status"][0]["state"] == "running" =>
                    {
                        eprintln!("{triple} c(late-exit): ok");
                    }
                    other => failures.push(format!("{triple} c(late-exit): after 8 s {other:?}")),
                }
            }
            other => failures.push(format!("{triple} c(late-exit): launch {other:?}")),
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // d. detached and job
        check_delayed_window_handoff(
            &rt,
            &id,
            triple,
            &dest,
            "d(detached)",
            "detached",
            0,
            "win_d_det",
            &mut failures,
        );
        check_delayed_window_handoff(
            &rt,
            &id,
            triple,
            &dest,
            "d(job)",
            "job",
            0,
            "win_d_job",
            &mut failures,
        );

        // e. quiet child with ready_ms 25000 (the starter itself may need 10 s on a busy Mac)
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["start", "plain", "0", "0", "quiet", "60000"],
                "ready_ms": 25000,
                "display": "headless"
            }),
        );
        match r {
            Ok(r)
                if r["window_ms"].is_null()
                    && r["starter"]["note"]
                        .as_str()
                        .is_some_and(|s| s.contains("wait_window"))
                    && r["state"] == "running" =>
            {
                eprintln!("{triple} e(quiet): ok");
            }
            other => failures.push(format!("{triple} e(quiet): {other:?}")),
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // f. child gone too: AppExitedEarly with code Some(0) and empty starter.running long before
        // ready_ms (the time includes the environment's boot)
        let t0 = Instant::now();
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["start", "plain", "0", "0", "quiet", "3000"],
                "ready_ms": 90000,
                "display": "headless"
            }),
        );
        let elapsed = t0.elapsed();
        match r {
            Err(vmmate::error::Error::AppExitedEarly {
                code: Some(0),
                report,
            }) if report["starter"]["running"]
                .as_array()
                .is_some_and(Vec::is_empty)
                && elapsed < Duration::from_secs(45) =>
            {
                eprintln!(
                    "{triple} f(child-gone): ok ({:.1} s)",
                    elapsed.as_secs_f64()
                );
            }
            other => failures.push(format!(
                "{triple} f(child-gone): after {:.1} s got {other:?}",
                elapsed.as_secs_f64()
            )),
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // g. closing: launch directly, poll status up to 60 s until "background", then launch
        //    again beside it; the first helper must survive
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["closing", "t", "3000"],
                "ready_ms": 60000,
                "display": "headless"
            }),
        );
        match r {
            Ok(_) => {
                let until = Instant::now() + Duration::from_secs(60);
                let mut helper_pids = Vec::new();
                while Instant::now() < until {
                    if let Ok(st) = call(&rt, "status", json!({"env": id}))
                        && st["status"][0]["state"] == "background"
                    {
                        helper_pids = running_pids(&st["status"][0]["starter"]["running"]);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
                if helper_pids.is_empty() {
                    let last = call(&rt, "status", json!({"env": id}));
                    failures.push(format!(
                        "{triple} g(closing): never became background with running pids within 60 s (last={last:?})"
                    ));
                } else {
                    match call(
                        &rt,
                        "launch",
                        json!({
                            "env": id,
                            "exe": dest,
                            "args": ["window", "again", "0", "60000"],
                            "ready_ms": 60000,
                            "display": "headless"
                        }),
                    ) {
                        Ok(r2)
                            if has_title(&r2["windows"], "again")
                                && r2["beside"]["running"]
                                    .as_array()
                                    .is_some_and(|a| !a.is_empty())
                                && all_pids_exist(&helper_pids) =>
                        {
                            eprintln!("{triple} g(closing): ok");
                        }
                        other => failures.push(format!(
                            "{triple} g(closing): second launch without stop failed (pids={helper_pids:?} alive={}): {other:?}",
                            all_pids_exist(&helper_pids)
                        )),
                    }
                }
            }
            Err(e) => failures.push(format!("{triple} g(closing): initial launch failed: {e}")),
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // h. closing without polling: sleep 45 s, then launch again beside the surviving helper
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["closing", "t", "3000"],
                "ready_ms": 60000,
                "display": "headless"
            }),
        );
        match r {
            Ok(_) => {
                std::thread::sleep(Duration::from_secs(45));
                match call(
                    &rt,
                    "launch",
                    json!({
                        "env": id,
                        "exe": dest,
                        "args": ["window", "again_h", "0", "60000"],
                        "ready_ms": 60000,
                        "display": "headless"
                    }),
                ) {
                    Ok(r2) => {
                        let helper_pids = running_pids(&r2["beside"]["running"]);
                        if has_title(&r2["windows"], "again_h")
                            && !helper_pids.is_empty()
                            && all_pids_exist(&helper_pids)
                        {
                            eprintln!("{triple} h(closing-unpolled): ok");
                        } else {
                            failures.push(format!(
                                "{triple} h(closing-unpolled): helper did not survive or window missing (pids={helper_pids:?} alive={}): {r2}",
                                all_pids_exist(&helper_pids)
                            ));
                        }
                    }
                    other => failures.push(format!(
                        "{triple} h(closing-unpolled): second launch without polling failed: {other:?}"
                    )),
                }
            }
            Err(e) => failures.push(format!(
                "{triple} h(closing-unpolled): initial launch failed: {e}"
            )),
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // i. non-zero starter whose short child dies before the 2 s settle: AppExitedEarly(Some(7))
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["start", "plain", "7", "0", "quiet", "300"],
                "ready_ms": 20000,
                "display": "headless"
            }),
        );
        match r {
            Err(vmmate::error::Error::AppExitedEarly { code: Some(7), .. }) => {
                eprintln!("{triple} i(nonzero-short-child): ok");
            }
            other => failures.push(format!("{triple} i(nonzero-short-child): got {other:?}")),
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // j. hidden-app: tray hides its window, status reaches "background", next launch starts
        //    beside it without ending the hidden program
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["start", "plain", "0", "0", "tray", "win_j", "3000"],
                "ready_ms": 60000,
                "display": "headless"
            }),
        );
        match r {
            Ok(r) => {
                let run_id = r["run"].as_str().map(str::to_string);
                let until = Instant::now() + Duration::from_secs(60);
                let mut leftover_pids = Vec::new();
                while Instant::now() < until {
                    if let Ok(st) = call(&rt, "status", json!({"env": id}))
                        && st["status"][0]["state"] == "background"
                    {
                        leftover_pids = running_pids(&st["status"][0]["starter"]["running"]);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
                if leftover_pids.is_empty() {
                    let last = call(&rt, "status", json!({"env": id}));
                    failures.push(format!(
                        "{triple} j(hidden-app): never became background with running pids within 60 s (last={last:?})"
                    ));
                } else {
                    match call(
                        &rt,
                        "launch",
                        json!({
                            "env": id,
                            "exe": dest,
                            "args": ["window", "beside_j", "0", "60000"],
                            "ready_ms": 60000,
                            "display": "headless"
                        }),
                    ) {
                        Ok(r2)
                            if has_title(&r2["windows"], "beside_j")
                                && r2["beside"]["running"]
                                    .as_array()
                                    .is_some_and(|a| !a.is_empty())
                                && all_pids_exist(&leftover_pids)
                                && r2["run"].as_str() == run_id.as_deref() =>
                        {
                            std::thread::sleep(Duration::from_secs(5));
                            match call(&rt, "status", json!({"env": id})) {
                                Ok(st2)
                                    if st2["status"][0]["state"] == "running"
                                        && all_pids_exist(&leftover_pids) =>
                                {
                                    eprintln!("{triple} j(hidden-app): ok");
                                }
                                other => failures.push(format!(
                                    "{triple} j(hidden-app): after 5 s status={other:?} pids_alive={}",
                                    all_pids_exist(&leftover_pids)
                                )),
                            }
                        }
                        other => failures.push(format!(
                            "{triple} j(hidden-app): beside launch failed (run_id={run_id:?} pids={leftover_pids:?} alive={}): {other:?}",
                            all_pids_exist(&leftover_pids)
                        )),
                    }
                }
            }
            Err(e) => failures.push(format!(
                "{triple} j(hidden-app): initial launch failed: {e}"
            )),
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // k. single-instance: hidden tray app brings its own window back when launched again
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["start", "plain", "0", "0", "single", "win_k", "3000"],
                "ready_ms": 60000,
                "display": "headless"
            }),
        );
        match r {
            Ok(_) => {
                let until = Instant::now() + Duration::from_secs(60);
                let mut leftover_pids = Vec::new();
                while Instant::now() < until {
                    if let Ok(st) = call(&rt, "status", json!({"env": id}))
                        && st["status"][0]["state"] == "background"
                    {
                        leftover_pids = running_pids(&st["status"][0]["starter"]["running"]);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
                if leftover_pids.is_empty() {
                    let last = call(&rt, "status", json!({"env": id}));
                    failures.push(format!(
                        "{triple} k(single-instance): never became background with running pids within 60 s (last={last:?})"
                    ));
                } else {
                    match call(
                        &rt,
                        "launch",
                        json!({
                            "env": id,
                            "exe": dest,
                            "args": ["single", "win_k", "3000"],
                            "ready_ms": 60000,
                            "display": "headless"
                        }),
                    ) {
                        Ok(r2)
                            if has_title(&r2["windows"], "win_k")
                                && all_pids_exist(&leftover_pids) =>
                        {
                            eprintln!("{triple} k(single-instance): ok");
                        }
                        other => failures.push(format!(
                            "{triple} k(single-instance): second launch failed (pids={leftover_pids:?} alive={}): {other:?}",
                            all_pids_exist(&leftover_pids)
                        )),
                    }
                }
            }
            Err(e) => {
                failures.push(format!(
                    "{triple} k(single-instance): initial launch failed: {e}"
                ));
            }
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // l. hidden-unpolled: as j without any status call in between
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["start", "plain", "0", "0", "tray", "win_l", "3000"],
                "ready_ms": 60000,
                "display": "headless"
            }),
        );
        match r {
            Ok(r) => {
                let run_id = r["run"].as_str().map(str::to_string);
                let leftover_pids = running_pids(&r["starter"]["running"]);
                if leftover_pids.is_empty() {
                    failures.push(format!(
                        "{triple} l(hidden-unpolled): initial launch had empty starter.running ({r})"
                    ));
                } else {
                    std::thread::sleep(Duration::from_secs(20));
                    match call(
                        &rt,
                        "launch",
                        json!({
                            "env": id,
                            "exe": dest,
                            "args": ["window", "beside_l", "0", "60000"],
                            "ready_ms": 60000,
                            "display": "headless"
                        }),
                    ) {
                        Ok(r2)
                            if has_title(&r2["windows"], "beside_l")
                                && r2["beside"]["running"]
                                    .as_array()
                                    .is_some_and(|a| !a.is_empty())
                                && all_pids_exist(&leftover_pids)
                                && r2["run"].as_str() == run_id.as_deref() =>
                        {
                            std::thread::sleep(Duration::from_secs(5));
                            match call(&rt, "status", json!({"env": id})) {
                                Ok(st2)
                                    if st2["status"][0]["state"] == "running"
                                        && all_pids_exist(&leftover_pids) =>
                                {
                                    eprintln!("{triple} l(hidden-unpolled): ok");
                                }
                                other => failures.push(format!(
                                    "{triple} l(hidden-unpolled): after 5 s status={other:?} pids_alive={}",
                                    all_pids_exist(&leftover_pids)
                                )),
                            }
                        }
                        other => failures.push(format!(
                            "{triple} l(hidden-unpolled): beside launch failed (run_id={run_id:?} pids={leftover_pids:?} alive={}): {other:?}",
                            all_pids_exist(&leftover_pids)
                        )),
                    }
                }
            }
            Err(e) => {
                failures.push(format!(
                    "{triple} l(hidden-unpolled): initial launch failed: {e}"
                ));
            }
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // m. other-folder: starter starts a program in C:\elsewhere and exits; quiet leaves
        //    state "starter_ended" with unclear alive, while a window turns it into "running"
        for code in [7i64, 0] {
            let code_s = code.to_string();
            let r = call(
                &rt,
                "launch",
                json!({
                    "env": id,
                    "exe": dest,
                    "args": ["startother", &elsewhere, &code_s, "quiet", "180000"],
                    "ready_ms": 45000,
                    "display": "headless"
                }),
            );
            match r {
                Ok(r) => {
                    let unclear_pids = running_pids(&r["starter"]["unclear"]);
                    if r["state"] == "starter_ended"
                        && r["starter"]["exit_code"] == code
                        && r["starter"]["note"]
                            .as_str()
                            .is_some_and(|s| s.contains("no window found"))
                        && !unclear_pids.is_empty()
                        && all_pids_exist(&unclear_pids)
                    {
                        eprintln!("{triple} m(other-folder-quiet-{code}): ok");
                    } else {
                        failures.push(format!(
                            "{triple} m(other-folder-quiet-{code}): unexpected result (pids={unclear_pids:?} alive={}): {r}",
                            all_pids_exist(&unclear_pids)
                        ));
                    }
                }
                other => failures.push(format!(
                    "{triple} m(other-folder-quiet-{code}): got {other:?}"
                )),
            }
            let _ = call(&rt, "stop", json!({"env": id}));
        }
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["startother", &elsewhere, "0", "window", "win_m", "3000", "60000"],
                "ready_ms": 60000,
                "display": "headless"
            }),
        );
        match r {
            Ok(r) if r["state"] == "running" && has_title(&r["windows"], "win_m") => {
                eprintln!("{triple} m(other-folder-window): ok");
            }
            other => failures.push(format!("{triple} m(other-folder-window): got {other:?}")),
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // o. short-relay: the starter's own child ends after 6 s and leaves a quiet program of
        //    another folder: "starter_ended", not "running"; then
        // p. beside-quiet: a starter opened next to that program leaves a quiet child of its own
        //    folder, which counts as running at once and afterwards
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["start", "plain", "0", "0", "relay", &elsewhere, "6000", "quiet", "300000"],
                "ready_ms": 45000,
                "display": "headless"
            }),
        );
        match r {
            Ok(r)
                if r["state"] == "starter_ended"
                    && all_pids_exist(&running_pids(&r["starter"]["unclear"])) =>
            {
                eprintln!("{triple} o(short-relay): ok");
                let left = running_pids(&r["starter"]["unclear"]);
                let r2 = call(
                    &rt,
                    "launch",
                    json!({
                        "env": id,
                        "exe": dest,
                        "args": ["start", "plain", "0", "0", "quiet", "180000"],
                        "ready_ms": 30000,
                        "display": "headless"
                    }),
                );
                std::thread::sleep(Duration::from_secs(6));
                let st = call(&rt, "status", json!({"env": id}));
                match (r2, st) {
                    (Ok(r2), Ok(st))
                        if r2["state"] == "running"
                            && r2["session"]["mode"] == "beside"
                            && all_pids_exist(&running_pids(&r2["starter"]["running"]))
                            && st["status"][0]["state"] == "running"
                            && all_pids_exist(&left) =>
                    {
                        eprintln!("{triple} p(beside-quiet): ok");
                    }
                    other => failures.push(format!(
                        "{triple} p(beside-quiet): left alive={} got {other:?}",
                        all_pids_exist(&left)
                    )),
                }
            }
            other => failures.push(format!("{triple} o(short-relay): got {other:?}")),
        }
        let _ = call(&rt, "stop", json!({"env": id}));

        // n. crash-tool: starter spawns crashpad_handler.exe and exits (code 7 and code 0);
        //    crash tools never count as successors, so both fail with AppExitedEarly
        for code in [7i64, 0] {
            let code_s = code.to_string();
            let r = call(
                &rt,
                "launch",
                json!({
                    "env": id,
                    "exe": dest,
                    "args": ["startother", crash_tool, &code_s, "quiet", "180000"],
                    "ready_ms": 60000,
                    "display": "headless"
                }),
            );
            match r {
                Err(vmmate::error::Error::AppExitedEarly { code: Some(c), .. }) if c == code => {
                    eprintln!("{triple} n(crash-tool-{code}): ok");
                }
                other => failures.push(format!("{triple} n(crash-tool-{code}): got {other:?}")),
            }
            let _ = call(&rt, "stop", json!({"env": id}));
        }

        // q. service-left: a program registers and starts a Windows service and runs the
        //    service's file as an ordinary program too, shows a window for 5 s and exits. (Wine
        //    itself ends a service once no ordinary program is left, so the service alone never
        //    outlives its program.) Once wineserver has written system.reg, both processes are a
        //    registered service's: status says "background" with live pids in starter.unclear and
        //    the next launch starts beside them without ending them
        let r = call(
            &rt,
            "launch",
            json!({
                "env": id,
                "exe": dest,
                "args": ["svcowner", &svc_exe, "win_q", "5000"],
                "ready_ms": 60000,
                "display": "headless"
            }),
        );
        match r {
            Ok(r) if has_title(&r["windows"], "win_q") => {
                // Let wineserver flush system.reg before polling status.
                std::thread::sleep(Duration::from_secs(45));
                let until = Instant::now() + Duration::from_secs(90);
                let mut svc_pids = Vec::new();
                let mut last_status = String::new();
                while Instant::now() < until {
                    match call(&rt, "status", json!({"env": id})) {
                        Ok(st) => {
                            if st["status"][0]["state"] == "background" {
                                let pids = running_pids(&st["status"][0]["starter"]["unclear"]);
                                if all_pids_exist(&pids) {
                                    svc_pids = pids;
                                    break;
                                }
                            }
                            last_status = st.to_string();
                        }
                        Err(e) => last_status = format!("{e:?}"),
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
                if svc_pids.is_empty() {
                    failures.push(format!(
                        "{triple} q(service-left): never became background with live pid in starter.unclear within 90 s (launch={r}, status={last_status})"
                    ));
                } else {
                    match call(
                        &rt,
                        "launch",
                        json!({
                            "env": id,
                            "exe": dest,
                            "args": ["window", "beside_q", "0", "60000"],
                            "ready_ms": 60000,
                            "display": "headless"
                        }),
                    ) {
                        Ok(r2)
                            if has_title(&r2["windows"], "beside_q")
                                && r2["session"]["mode"] == "beside"
                                && all_pids_exist(&svc_pids) =>
                        {
                            eprintln!("{triple} q(service-left): ok");
                        }
                        Ok(r2) => failures.push(format!(
                            "{triple} q(service-left): beside launch unexpected (svc_pids={svc_pids:?} alive={}): {r2}",
                            all_pids_exist(&svc_pids)
                        )),
                        Err(e) => failures.push(format!(
                            "{triple} q(service-left): beside launch failed (svc_pids={svc_pids:?} alive={}): {e:?}",
                            all_pids_exist(&svc_pids)
                        )),
                    }
                }
            }
            Ok(r) => failures.push(format!(
                "{triple} q(service-left): initial launch missed window: {r}"
            )),
            Err(e) => failures.push(format!(
                "{triple} q(service-left): initial launch failed: {e:?}"
            )),
        }
        let _ = call(&rt, "stop", json!({"env": id}));
    }

    let destroyed = call(&rt, "env_destroy", json!({"env": id}));
    let _ = std::fs::remove_dir_all(&tmp);
    destroyed.expect("destroy");
    assert!(failures.is_empty(), "{failures:#?}");
}
