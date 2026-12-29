/* Message queue differential fuzz target (docs/designs/inproc-msgqueue-afd.md §5d; protocol: dfz.h).
 * The arms differ only in the client: the oracle runs with VMMATE_NT_OFF=msgq (every post and peek goes to the
 * wineserver), ours with the in-process queue. The wineserver is the driver's (scripts/diff-fuzz.py RouteServer), started
 * with the engine's defaults, so no arm's switch reaches it; TARGETS's proof_log ("msgq") fails a run in which ours made no
 * local post, so that a server without msgq cannot pass as "both arms agree".
 *
 * A case is an op stream on this thread and one helper thread: post (window, child, thread, a gone window), peek with
 * filters (window, child's parent, -1, ranges, PM_NOREMOVE), queue status with each flag set, posts from the helper (joined
 * before the next op, so the arms see one order), posted-then-destroyed windows, zero-timeout MsgWait, timers with a long
 * period set and killed, PostQuitMessage, DDE-range and hotkey-range posts (server side) mixed with local ones; and the
 * paths with real time in them, whose records hold the outcome and never a time: a due timer, a sleeping MsgWait and
 * GetMessage woken by a post from the helper (the lost wake), a sent message from the helper with posts queued (its
 * priority), injected keyboard input with posts queued, and detach (a fresh thread, as a detach is for the thread's
 * life): MWMO_WAITALL with queued posts, a window destroyed with posts for it, and a due timer that must still fire after.
 * Records hold return values, last errors, and message fields without handles or times. Each case destroys what it made and
 * empties the queue. */
#define DFZ_CASE_LEN 96
#include <windows.h>
#include "dfz.h"

#define NW 3
static HWND wins[NW], child;
static const WCHAR cls[] = L"dfz_msgq";
static DWORD me;

#define WM_DFZ_SENT (WM_APP + 5)

/* a sent message runs here, inside the peek or GetMessage that took it */
static LRESULT CALLBACK wndproc(HWND w, UINT msg, WPARAM wp, LPARAM lp)
{
    if (msg == WM_DFZ_SENT)
    {
        dfz_rec("sent wp=%llu", (unsigned long long)wp);
        return 11;
    }
    return DefWindowProcW(w, msg, wp, lp);
}

static void dfz_init(void)
{
    WNDCLASSW wc = {0};
    wc.lpfnWndProc = wndproc;
    wc.lpszClassName = cls;
    RegisterClassW(&wc);
    me = GetCurrentThreadId();
}

struct post { DWORD tid; HWND win; UINT msg; WPARAM wp; };

static HWND make_win(void)
{
    return CreateWindowW(cls, L"", WS_OVERLAPPED, 0, 0, 10, 10, NULL, NULL, NULL, NULL);
}

static DWORD WINAPI poster(void *arg)
{
    struct post *p = arg;
    /* the result is the arm's: a thread message to a thread, a window message to its window */
    return p->win ? PostMessageW(p->win, p->msg, p->wp, 7) : PostThreadMessageW(p->tid, p->msg, p->wp, 7);
}

/* posts after the owner has gone to sleep, as well as a sleep can be told apart without a shared clock */
static DWORD WINAPI late_poster(void *arg)
{
    struct post *p = arg;
    Sleep(5);
    return p->win ? PostMessageW(p->win, p->msg, p->wp, 7) : PostThreadMessageW(p->tid, p->msg, p->wp, 7);
}

static DWORD WINAPI sender(void *arg)
{
    struct post *p = arg;
    return (DWORD)SendMessageW(p->win, p->msg, p->wp, 7);
}

/* a thread of its own: a detach is one-way for a queue's life, and would leave the rest of the run on the server path */
static DWORD WINAPI detacher(void *arg)
{
    uint32_t how = (uint32_t)(ULONG_PTR)arg;
    HANDLE ev = CreateEventW(NULL, TRUE, TRUE, NULL);
    HWND w = make_win(), gone = make_win();
    DWORD a, b;
    MSG m;
    int i = 0, r;

    PeekMessageW(&m, NULL, 0, 0, PM_NOREMOVE); /* the queue, so these posts land where the arm puts them */
    if (how & 1) PostMessageW(w, WM_APP + 6, 1, 7);
    if (how & 2) PostThreadMessageW(GetCurrentThreadId(), WM_APP + 6, 2, 7);
    if (how & 4) PostMessageW(gone, WM_APP + 6, 3, 7);
    if (how & 8) SetTimer(w, 7, 1, NULL);
    if (how & 16) SetTimer(w, 8, 600000, NULL);
    DestroyWindow(gone);
    if (how & 8) Sleep(30);
    /* forces the detach: MWMO_WAITALL. The event is signaled, so this ends once the queue signals; a timer or post left
     * only in the process would make it time out. */
    a = MsgWaitForMultipleObjectsEx(1, &ev, 500, how & 8 ? QS_TIMER : QS_ALLPOSTMESSAGE, MWMO_WAITALL);
    dfz_rec("det wait=%lu", a);
    /* a look does not lose anything, and what came out is in order */
    while (PeekMessageW(&m, NULL, WM_APP, WM_APP + 16, PM_REMOVE) && i++ < 16)
        dfz_rec("det got w=%d wp=%llu", m.hwnd == w ? 1 : m.hwnd ? 99 : 0, (unsigned long long)m.wParam);
    /* posts after it land on the server; order against the earlier ones held above */
    r = PostMessageW(w, WM_APP + 6, 4, 7);
    b = PeekMessageW(&m, w, WM_APP + 6, WM_APP + 6, PM_REMOVE);
    dfz_rec("det post=%d peek=%lu wp=%llu", r, b, b ? (unsigned long long)m.wParam : 0);
    if (how & 8)
    {
        /* the timer the detach handed over keeps firing, and a kill finds it */
        a = MsgWaitForMultipleObjects(0, NULL, FALSE, 500, QS_TIMER);
        b = PeekMessageW(&m, w, WM_TIMER, WM_TIMER, PM_REMOVE);
        dfz_rec("det timer=%lu peek=%lu id=%llu", a, b, b ? (unsigned long long)m.wParam : 0);
        dfz_rec("det kill=%d kill2=%d", KillTimer(w, 7), KillTimer(w, 7));
    }
    if (how & 16)
    {
        /* a timer not yet due went along too */
        dfz_rec("det kill=%d", KillTimer(w, 8));
    }
    SetLastError(0);
    r = (int)SetTimer(w, 9, 600000, NULL);
    dfz_rec("det set=%d kill=%d", r == 9, KillTimer(w, 9));
    DestroyWindow(w);
    CloseHandle(ev);
    return 0;
}

/* the window as a stable name */
static int name_of(HWND w)
{
    int i;
    if (!w) return -1;
    if (w == child) return 90;
    for (i = 0; i < NW; i++) if (w == wins[i]) return i;
    return 99;
}

static UINT pick_msg(dfz_in *in)
{
    static const UINT msgs[] = { WM_NULL, WM_USER, WM_USER + 1, WM_APP, 0xc123, WM_TIMER, WM_PAINT,
                                 0x3e0 /* WM_DDE_FIRST: the server's */, 0x312 /* WM_HOTKEY: the server's */ };
    return msgs[dfz_pick(in, sizeof(msgs) / sizeof(msgs[0]))];
}

/* case 14's bounded poll for what a helper did, read from the queue status */
static void wait_for_queue_bit(UINT bit)
{
    int i;
    for (i = 0; i < 1000 && !(HIWORD(GetQueueStatus(bit)) & bit); i++) Sleep(1);
}

static void dfz_case(dfz_in *in)
{
    int ops = 0, i;
    MSG m;

    for (i = 0; i < NW; i++) wins[i] = make_win();
    child = CreateWindowW(cls, L"", WS_CHILD, 0, 0, 5, 5, wins[0], NULL, NULL, NULL);
    while (dfz_more(in) && ops++ < 32)
    {
        int k = dfz_pick(in, NW), r;
        HWND w = wins[k];
        uint32_t op = dfz_pick(in, 17);
        switch (op)
        {
        case 0: case 1: { /* post from this thread */
            UINT msg = pick_msg(in);
            SetLastError(0);
            r = PostMessageW(dfz_u8(in) & 1 ? child : w, msg, ops, 9);
            dfz_rec("post %x = %d le=%lu", msg, r, GetLastError());
            break; }
        case 2: { /* thread message */
            UINT msg = pick_msg(in);
            SetLastError(0);
            r = PostThreadMessageW(me, msg, ops, 9);
            dfz_rec("tpost %x = %d le=%lu", msg, r, GetLastError());
            break; }
        case 3: { /* from another thread, finished before going on */
            struct post p = { me, dfz_u8(in) & 1 ? w : NULL, pick_msg(in), (WPARAM)ops };
            DWORD code = 0;
            HANDLE t = CreateThread(NULL, 0, poster, &p, 0, NULL);
            WaitForSingleObject(t, INFINITE);
            GetExitCodeThread(t, &code);
            CloseHandle(t);
            dfz_rec("xpost %x = %lu", p.msg, code);
            break; }
        case 4: case 5: case 6: { /* peek */
            static const UINT firsts[] = { 0, WM_USER, WM_APP, 0x3e0 }, lasts[] = { 0, WM_USER, 0xffff, 0x3e8 };
            uint32_t which = dfz_pick(in, 5);
            HWND f = which == 0 ? NULL : which == 1 ? w : which == 2 ? wins[0] : which == 3 ? (HWND)-1 : child;
            UINT first = firsts[dfz_pick(in, 4)], last = lasts[dfz_pick(in, 4)];
            UINT flags = dfz_u8(in) & 1 ? PM_REMOVE : PM_NOREMOVE;
            /* a filter window that is gone (child after its parent's destroy): diff-fuzz's peek-dead-filter-lasterror */
            int dead = f && f != (HWND)-1 && !IsWindow(f);
            memset(&m, 0, sizeof(m));
            SetLastError(0);
            r = PeekMessageW(&m, f, first, last, flags);
            dfz_rec("peek %x-%x %x%s = %d le=%lu w=%d msg=%x wp=%llu lp=%lld", first, last, flags, dead ? " deadwin" : "",
                    r, GetLastError(), r ? name_of(m.hwnd) : -2, r ? m.message : 0,
                    r ? (unsigned long long)m.wParam : 0, r ? (long long)m.lParam : 0);
            break; }
        case 7: { /* queue status: words as bits, read twice for the clear */
            static const UINT sets[] = { QS_POSTMESSAGE, QS_ALLPOSTMESSAGE, QS_POSTMESSAGE | QS_ALLPOSTMESSAGE, QS_TIMER, QS_ALLEVENTS };
            UINT q = sets[dfz_pick(in, 5)];
            DWORD a = GetQueueStatus(q), b = GetQueueStatus(q);
            /* only the bits this block moves: paint, activation and input are the window manager's */
            DWORD mine = (QS_POSTMESSAGE | QS_ALLPOSTMESSAGE | QS_TIMER) * 0x10001;
            dfz_rec("qs %x = %lx %lx", q, a & mine, b & mine);
            break; }
        case 8: { /* destroys a window with messages for it */
            int gone = name_of(w);
            if (w)
            {
                PostMessageW(w, WM_APP + 2, ops, 0);
                r = DestroyWindow(w);
                wins[k] = make_win();
                dfz_rec("destroy %d = %d", gone, r);
            }
            break; }
        case 9: { /* a timer that never fires in a case: set, reset, kill, kill again */
            UINT_PTR id = dfz_pick(in, 3) + 1;
            SetLastError(0);
            r = (int)SetTimer(w, id, 600000, NULL);
            dfz_rec("settimer = %d", r == (int)id);
            if (dfz_u8(in) & 1) dfz_rec("reset = %d", SetTimer(w, id, 500000, NULL) == id);
            r = KillTimer(w, id);
            dfz_rec("kill = %d kill2 = %d", r, KillTimer(w, id));
            break; }
        case 10: { /* a zero-timeout wait; quit is the last thing to come out */
            DWORD s = MsgWaitForMultipleObjects(0, NULL, FALSE, 0, QS_ALLPOSTMESSAGE);
            dfz_rec("msgwait = %lu", s);
            if (dfz_pick(in, 4) == 0)
            {
                PostQuitMessage(3);
                dfz_rec("quit");
            }
            break; }
        case 11: { /* a timer due now, waited for and taken: two timers of different ids stay apart */
            UINT_PTR id = dfz_pick(in, 2) + 1;
            DWORD s;
            SetTimer(w, id, 1, NULL);
            s = MsgWaitForMultipleObjects(0, NULL, FALSE, 500, QS_TIMER);
            memset(&m, 0, sizeof(m));
            r = PeekMessageW(&m, w, WM_TIMER, WM_TIMER, dfz_u8(in) & 1 ? PM_REMOVE : PM_NOREMOVE);
            dfz_rec("timer wait=%lu peek=%d id=%llu", s, r, r ? (unsigned long long)m.wParam : 0);
            dfz_rec("timer kill=%d", KillTimer(w, id));
            PeekMessageW(&m, w, WM_TIMER, WM_TIMER, PM_REMOVE);
            break; }
        case 12: { /* a sleeping MsgWait a post from the helper ends */
            struct post p = { me, dfz_u8(in) & 1 ? w : NULL, WM_APP + 3, (WPARAM)ops };
            HANDLE t;
            DWORD s;
            for (r = 0; r < 1024 && PeekMessageW(&m, NULL, 0, 0, PM_REMOVE); r++); /* an empty queue, so the sleep is real */
            GetQueueStatus(QS_ALLINPUT);
            t = CreateThread(NULL, 0, late_poster, &p, 0, NULL);
            s = MsgWaitForMultipleObjects(0, NULL, FALSE, 2000, QS_ALLPOSTMESSAGE);
            WaitForSingleObject(t, INFINITE);
            CloseHandle(t);
            r = PeekMessageW(&m, NULL, WM_APP + 3, WM_APP + 3, PM_REMOVE);
            dfz_rec("sleep wait=%lu peek=%d wp=%llu", s, r, r ? (unsigned long long)m.wParam : 0);
            break; }
        case 13: { /* a sleeping GetMessage: its filter sees only the helper's message, earlier posts stay */
            struct post p = { me, w, WM_APP + 4, (WPARAM)ops };
            HANDLE t;
            PostMessageW(w, WM_USER + 1, ops, 0);
            t = CreateThread(NULL, 0, late_poster, &p, 0, NULL);
            r = GetMessageW(&m, w, WM_APP + 4, WM_APP + 4);
            WaitForSingleObject(t, INFINITE);
            CloseHandle(t);
            dfz_rec("get = %d msg=%x wp=%llu", r, r > 0 ? m.message : 0, r > 0 ? (unsigned long long)m.wParam : 0);
            break; }
        case 14: { /* a message sent from the helper goes before the posted ones the peek would take */
            struct post p = { 0, w, WM_DFZ_SENT, (WPARAM)ops };
            HANDLE t;
            DWORD code = 0;
            PostMessageW(w, WM_APP + 7, ops, 0);
            t = CreateThread(NULL, 0, sender, &p, 0, NULL);
            wait_for_queue_bit(QS_SENDMESSAGE);
            memset(&m, 0, sizeof(m));
            r = PeekMessageW(&m, w, WM_APP + 7, WM_APP + 7, PM_REMOVE);
            dfz_rec("sendpeek = %d msg=%x", r, r ? m.message : 0);
            WaitForSingleObject(t, INFINITE);
            GetExitCodeThread(t, &code);
            CloseHandle(t);
            dfz_rec("sender = %lu", code);
            break; }
        case 15: { /* keyboard input with posts queued: what comes out first is the arm's order to compare */
            INPUT in2[2];
            memset(in2, 0, sizeof(in2));
            in2[0].type = in2[1].type = INPUT_KEYBOARD;
            in2[0].ki.wVk = in2[1].ki.wVk = 'A';
            in2[1].ki.dwFlags = KEYEVENTF_KEYUP;
            SetForegroundWindow(w);
            PostMessageW(w, WM_APP + 8, ops, 0);
            r = SendInput(2, in2, sizeof(INPUT));
            dfz_rec("input = %d", r);
            /* drain to empty (cap 1024, as case 12): a KEYUP left queued survives into a later case, and whether Wine drops it
               when that case destroys the focus window depends on an unrelated get_message reaching the server */
            for (r = 0; r < 1024 && PeekMessageW(&m, NULL, 0, 0, PM_REMOVE); r++)
                if (m.message == WM_APP + 8 || (m.message >= WM_KEYFIRST && m.message <= WM_KEYLAST))
                    dfz_rec("inmsg %x vk=%llu", m.message, m.message == WM_APP + 8 ? 0 : (unsigned long long)m.wParam);
            break; }
        case 16: { /* detach: a thread of its own */
            ULONG_PTR how = dfz_u8(in) & 31;
            HANDLE t = CreateThread(NULL, 0, detacher, (void *)how, 0, NULL);
            WaitForSingleObject(t, INFINITE);
            CloseHandle(t);
            break; }
        }
    }
    i = 0;
    while (PeekMessageW(&m, NULL, 0, 0, PM_REMOVE) && i++ < 1024)
        if (m.message >= WM_USER || m.message == WM_QUIT)
            dfz_rec("rest w=%d msg=%x wp=%llu", name_of(m.hwnd), m.message, (unsigned long long)m.wParam);
    for (i = 0; i < NW; i++) DestroyWindow(wins[i]);
    child = NULL;
}
