/*
 * Engine probe `svcstart`: an installer's service round trip, the one the
 * Firefox installer's maintenanceservice.exe does. It opens the service manager, creates a
 * service whose binary is this exe (own process), starts it, polls QueryServiceStatus until the
 * service reports RUNNING (it runs StartServiceCtrlDispatcher and answers SERVICE_CONTROL_STOP),
 * stops it, waits for STOPPED and deletes it. Every step and the time it took go to the out
 * file; built 64-bit and 32-bit (an i386 service on a WoW64 engine), each run once as the
 * manager.
 *
 *   svcstart.exe <out-file>              the manager side
 *   svcstart.exe --service <name>        the service side (started by the service manager)
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static SERVICE_STATUS_HANDLE status_handle;
static SERVICE_STATUS status;
static HANDLE stop_event;
static WCHAR svc_name[64];

static DWORD WINAPI handler( DWORD control, DWORD type, void *data, void *ctx )
{
    if (control == SERVICE_CONTROL_STOP)
    {
        status.dwCurrentState = SERVICE_STOP_PENDING;
        SetServiceStatus( status_handle, &status );
        SetEvent( stop_event );
    }
    return NO_ERROR;
}

static void WINAPI service_main( DWORD argc, WCHAR **argv )
{
    status_handle = RegisterServiceCtrlHandlerExW( svc_name, handler, NULL );
    if (!status_handle) return;
    status.dwServiceType = SERVICE_WIN32_OWN_PROCESS;
    status.dwControlsAccepted = SERVICE_ACCEPT_STOP;
    status.dwCurrentState = SERVICE_RUNNING;
    SetServiceStatus( status_handle, &status );
    WaitForSingleObject( stop_event, 60000 );
    status.dwCurrentState = SERVICE_STOPPED;
    SetServiceStatus( status_handle, &status );
}

static DWORD wait_state( SC_HANDLE svc, DWORD want, DWORD ms )
{
    SERVICE_STATUS st;
    DWORD start = GetTickCount();
    for (;;)
    {
        if (!QueryServiceStatus( svc, &st )) return 0xffffffff;
        if (st.dwCurrentState == want) return GetTickCount() - start;
        if (GetTickCount() - start > ms) return 0xfffffffe;
        Sleep( 20 );
    }
}

int wmain( int argc, WCHAR **argv )
{
    SERVICE_TABLE_ENTRYW table[2] = { { 0 } };
    WCHAR path[MAX_PATH + 32], exe[MAX_PATH];
    SC_HANDLE scm, svc;
    SERVICE_STATUS st;
    FILE *out;
    DWORD t, ok = 1, start = GetTickCount();

    if (argc > 2 && !wcscmp( argv[1], L"--service" ))
    {
        lstrcpynW( svc_name, argv[2], 64 );
        stop_event = CreateEventW( NULL, TRUE, FALSE, NULL );
        table[0].lpServiceName = svc_name;
        table[0].lpServiceProc = service_main;
        return StartServiceCtrlDispatcherW( table ) ? 0 : 3;
    }
    if (argc < 2 || !(out = _wfopen( argv[1], L"w" ))) return 2;
    swprintf( svc_name, 64, L"VmmateSvcStart%u", (unsigned)(sizeof(void *) * 8) );
    GetModuleFileNameW( NULL, exe, MAX_PATH );
    swprintf( path, MAX_PATH + 32, L"\"%s\" --service %s", exe, svc_name );

    scm = OpenSCManagerW( NULL, NULL, SC_MANAGER_ALL_ACCESS );
    fprintf( out, "open manager: %s (%lu ms)\n", scm ? "ok" : "FAILED", GetTickCount() - start );
    if (!scm) { fclose( out ); return 1; }
    if ((svc = OpenServiceW( scm, svc_name, SERVICE_ALL_ACCESS )))  /* a leftover */
    {
        DeleteService( svc );
        CloseServiceHandle( svc );
    }
    svc = CreateServiceW( scm, svc_name, svc_name, SERVICE_ALL_ACCESS, SERVICE_WIN32_OWN_PROCESS,
                          SERVICE_DEMAND_START, SERVICE_ERROR_NORMAL, path, NULL, NULL, NULL, NULL, NULL );
    fprintf( out, "create: %s\n", svc ? "ok" : "FAILED" );
    if (!svc) { fclose( out ); return 1; }
    if (!StartServiceW( svc, 0, NULL ))
    {
        fprintf( out, "start: FAILED (error %lu)\n", GetLastError() );
        ok = 0;
    }
    else
    {
        t = wait_state( svc, SERVICE_RUNNING, 30000 );
        fprintf( out, "running: %s\n", t < 0xfffffffe ? "ok" : "TIMEOUT" );
        if (t >= 0xfffffffe) ok = 0;
        ControlService( svc, SERVICE_CONTROL_STOP, &st );
        t = wait_state( svc, SERVICE_STOPPED, 30000 );
        fprintf( out, "stopped: %s\n", t < 0xfffffffe ? "ok" : "TIMEOUT" );
        if (t >= 0xfffffffe) ok = 0;
    }
    fprintf( out, "delete: %s\n", DeleteService( svc ) ? "ok" : "FAILED" );
    CloseServiceHandle( svc );
    CloseServiceHandle( scm );
    fprintf( out, "%s in %lu ms\n== end\n", ok ? "PASS" : "FAIL", GetTickCount() - start );
    fclose( out );
    return ok ? 0 : 1;
}
