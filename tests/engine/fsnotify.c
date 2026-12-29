/* Probe fsnotify (engine patch 0082): directory change notifications the way
 * file watchers use them. libuv (node's fs.watch, VS Code's watcher) reads a directory tree with
 * ReadDirectoryChangesW, overlapped, its completions on an I/O completion port; simpler programs
 * wait on FindFirstChangeNotification. Each step makes one change and prints the actions that
 * came back ("ev <action> <name>"), then the latency of the change to its completion.
 *
 *   fsnotify.exe            (works in %TEMP%\fsnotify-probe)
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static HANDLE dir, port;
static OVERLAPPED ov;
static DWORD buf[16384];
static LARGE_INTEGER freq;
static double lat_sum;
static int lat_n;

static double now_us(void)
{
    LARGE_INTEGER c;
    QueryPerformanceCounter(&c);
    return c.QuadPart * 1e6 / freq.QuadPart;
}

static BOOL arm(void)
{
    memset(&ov, 0, sizeof(ov));
    return ReadDirectoryChangesW(dir, buf, sizeof(buf), TRUE,
                                 FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME |
                                 FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE,
                                 NULL, &ov, NULL);
}

/* waits for the completion of the armed read, prints its actions, arms the next read */
static void collect(const char *step, double t0)
{
    DWORD n;
    ULONG_PTR key;
    OVERLAPPED *o;
    int got = 0;
    while (GetQueuedCompletionStatus(port, &n, &key, &o, got ? 150 : 3000))
    {
        FILE_NOTIFY_INFORMATION *fni = (FILE_NOTIFY_INFORMATION *)buf;
        if (!got)
        {
            lat_sum += now_us() - t0;
            lat_n++;
        }
        got = 1;
        while (n)
        {
            char name[MAX_PATH];
            int len = WideCharToMultiByte(CP_UTF8, 0, fni->FileName, fni->FileNameLength / 2, name, sizeof(name) - 1,
                                          NULL, NULL);
            name[len] = 0;
            printf("ev %s %lu %s\n", step, fni->Action, name);
            if (!fni->NextEntryOffset) break;
            fni = (FILE_NOTIFY_INFORMATION *)((char *)fni + fni->NextEntryOffset);
        }
        if (!arm()) printf("rearm failed %lu\n", GetLastError());
    }
    if (!got) printf("ev %s none\n", step);
    fflush(stdout);
}

int main(void)
{
    char root[MAX_PATH], p[MAX_PATH], q[MAX_PATH];
    HANDLE f, ch;
    DWORD w;
    double t0;

    QueryPerformanceFrequency(&freq);
    GetTempPathA(sizeof(root), root);
    strcat(root, "fsnotify-probe");
    CreateDirectoryA(root, NULL);
    dir = CreateFileA(root, FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                      OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED, NULL);
    port = CreateIoCompletionPort(dir, NULL, 1, 0);
    if (dir == INVALID_HANDLE_VALUE || !port || !arm())
    {
        printf("setup failed %lu\n", GetLastError());
        return 1;
    }

    snprintf(p, sizeof(p), "%s\\a.txt", root);
    t0 = now_us();
    f = CreateFileA(p, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    CloseHandle(f);
    collect("create", t0);

    f = CreateFileA(p, GENERIC_WRITE, 0, NULL, OPEN_EXISTING, 0, NULL);
    t0 = now_us();
    WriteFile(f, "hello", 5, &w, NULL);
    CloseHandle(f);
    collect("write", t0);

    snprintf(q, sizeof(q), "%s\\b.txt", root);
    t0 = now_us();
    MoveFileA(p, q);
    collect("rename", t0);

    snprintf(p, sizeof(p), "%s\\sub", root);
    t0 = now_us();
    CreateDirectoryA(p, NULL);
    collect("mkdir", t0);

    snprintf(p, sizeof(p), "%s\\sub\\c.txt", root);
    t0 = now_us();
    f = CreateFileA(p, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    CloseHandle(f);
    collect("subfile", t0);

    t0 = now_us();
    DeleteFileA(q);
    collect("delete", t0);

    printf("time rdcw_latency_us %.0f\n", lat_n ? lat_sum / lat_n : -1.0);
    CancelIo(dir);
    CloseHandle(dir);
    CloseHandle(port);

    /* FindFirstChangeNotification: one wait per change */
    ch = FindFirstChangeNotificationA(root, FALSE, FILE_NOTIFY_CHANGE_FILE_NAME);
    snprintf(q, sizeof(q), "%s\\d.txt", root);
    t0 = now_us();
    f = CreateFileA(q, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    CloseHandle(f);
    w = WaitForSingleObject(ch, 3000);
    printf("ffcn wait %lu\n", w);
    printf("time ffcn_latency_us %.0f\n", now_us() - t0);
    FindCloseChangeNotification(ch);

    DeleteFileA(q);
    DeleteFileA(p);
    snprintf(p, sizeof(p), "%s\\sub", root);
    RemoveDirectoryA(p);
    RemoveDirectoryA(root);
    printf("fsnotify done\n");
    return 0;
}
