/* qos-bench (docs/designs/pecores.md "Priorities as QoS"): how macOS treats the thread policies
 * Wine's server sets for Windows priorities, against QoS classes, on this Mac.
 *
 *   cc -O2 -o qos-bench tests/host/qos-bench.c && ./qos-bench [optout|place|wake|mix|lowio|all] [load]
 *
 * optout  which Mach policy flavors take a thread out of QoS for good (later pthread_set_qos_class_self_np EPERM),
 *         and whether THREAD_QOS_POLICY (private flavor 9) set through the thread port brings it back
 * place   share of samples on the fastest perflevel for a spinning thread, per arm, with <load> DEFAULT-QoS
 *         spinners competing (default: hw.logicalcpu)
 * wake    post-to-wake latency of a thread blocked on a semaphore, per arm, under the same load (p50/p99/max us)
 * lowio   (review F3) timer lateness (usleep 2 ms, p50/p99) and uncached disk read throughput, alone and against a
 *         DEFAULT reader, for the low priorities (1 IDLE, 2 LOWEST/4 NORMAL of the IDLE class): Wine's policies vs the
 *         QoS mapping vs alternatives. Files: QB_DIR (default .), 2 x QB_MB MB (default 128), removed afterwards.
 *
 * Arms: the policy sets Wine's apply_thread_priority makes (server/thread.c, macOS branch) for a normal-class thread
 * at BELOW_NORMAL / HIGHEST / TIME_CRITICAL, the realtime (time-constraint) tier, and the QoS classes the new
 * mapping uses. Host only: no Wine, no TCC. */
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <mach/thread_policy.h>
#include <pthread.h>
#include <pthread/qos.h>
#include <semaphore.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/qos.h>
#include <sys/sysctl.h>
#include <dispatch/dispatch.h>
#include <fcntl.h>
#include <unistd.h>

extern int pthread_cpu_number_np(size_t *);

#define THREAD_QOS_POLICY_PRIV 9
struct qos_policy { integer_t qos_tier, tier_importance; };

static mach_timebase_info_data_t tb;
static double us(uint64_t t) { return (double)t * tb.numer / tb.denom / 1000.0; }

/* ---- arms */
enum arm { A_DEFAULT, A_W_BELOW, A_W_HIGHEST, A_W_TC15, A_W_RT, A_Q_UI, A_Q_UIN, A_Q_UT, A_Q_BG, A_Q_UI_TC, A_L_PREC0, A_L_PREC9, A_L_LAT0, A_L_PRECM20, NARMS };
static const char *arm_name[NARMS] = {
    "default (QoS DEFAULT)", "wine BELOW_NORMAL (tiers 2/3, imp -4)", "wine HIGHEST (tiers 0/0, imp 9)",
    "wine TIME_CRITICAL (fixed, imp 32)", "wine realtime 24 (time-constraint)", "QoS USER_INTERACTIVE",
    "QoS USER_INITIATED", "QoS UTILITY", "QoS BACKGROUND", "QoS UI then time-constraint (audio)",
    "legacy: precedence 0 only", "legacy: precedence 9 only", "legacy: latency tier 0 only", "legacy: precedence -20 only" };

static unsigned ticks_per_s;

static void wine_policy(int latency, int throughput, int timeshare, int importance)
{
    mach_port_t p = mach_thread_self();
    struct thread_extended_policy ext = { timeshare };
    struct thread_precedence_policy prec = { importance };
    thread_policy_set(p, THREAD_LATENCY_QOS_POLICY, (thread_policy_t)&latency, THREAD_LATENCY_QOS_POLICY_COUNT);
    thread_policy_set(p, THREAD_THROUGHPUT_QOS_POLICY, (thread_policy_t)&throughput, THREAD_THROUGHPUT_QOS_POLICY_COUNT);
    thread_policy_set(p, THREAD_EXTENDED_POLICY, (thread_policy_t)&ext, THREAD_EXTENDED_POLICY_COUNT);
    thread_policy_set(p, THREAD_PRECEDENCE_POLICY, (thread_policy_t)&prec, THREAD_PRECEDENCE_POLICY_COUNT);
    mach_port_deallocate(mach_task_self(), p);
}

static int time_constraint(unsigned period, unsigned computation, unsigned constraint, int preemptible)
{
    mach_port_t p = mach_thread_self();
    struct thread_time_constraint_policy tc = { period, computation, constraint, preemptible };
    kern_return_t kr = thread_policy_set(p, THREAD_TIME_CONSTRAINT_POLICY, (thread_policy_t)&tc,
                                         THREAD_TIME_CONSTRAINT_POLICY_COUNT);
    mach_port_deallocate(mach_task_self(), p);
    return kr;
}

static void apply_arm(int a)
{
    unsigned ms = ticks_per_s / 1000;
    switch (a)
    {
    case A_DEFAULT: break;
    case A_W_BELOW: wine_policy(LATENCY_QOS_TIER_3, THROUGHPUT_QOS_TIER_2, 1, -4); break;
    case A_W_HIGHEST: wine_policy(LATENCY_QOS_TIER_0, THROUGHPUT_QOS_TIER_0, 1, 9); break;
    case A_W_TC15: wine_policy(LATENCY_QOS_TIER_UNSPECIFIED, THROUGHPUT_QOS_TIER_UNSPECIFIED, 0, 32); break;
    case A_W_RT: /* effective 24, Wine: period 0, constraint 0.5 s, computation rt*max/16 */
        wine_policy(LATENCY_QOS_TIER_UNSPECIFIED, THROUGHPUT_QOS_TIER_UNSPECIFIED, 0, 32);
        time_constraint(0, 9 * (ticks_per_s / 20) / 16, ticks_per_s / 2, 1);
        break;
    case A_Q_UI: pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0); break;
    case A_Q_UIN: pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0); break;
    case A_Q_UT: pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0); break;
    case A_Q_BG: pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0); break;
    case A_L_PREC0: case A_L_PREC9: case A_L_PRECM20:
    {
        mach_port_t p = mach_thread_self();
        struct thread_precedence_policy prec = { a == A_L_PREC0 ? 0 : a == A_L_PREC9 ? 9 : -20 };
        thread_policy_set(p, THREAD_PRECEDENCE_POLICY, (thread_policy_t)&prec, THREAD_PRECEDENCE_POLICY_COUNT);
        mach_port_deallocate(mach_task_self(), p);
        break;
    }
    case A_L_LAT0:
    {
        mach_port_t p = mach_thread_self();
        int v = LATENCY_QOS_TIER_0;
        thread_policy_set(p, THREAD_LATENCY_QOS_POLICY, (thread_policy_t)&v, THREAD_LATENCY_QOS_POLICY_COUNT);
        mach_port_deallocate(mach_task_self(), p);
        break;
    }
    case A_Q_UI_TC: /* an audio period of 10 ms: 2 ms of work due within 5 ms */
        pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
        time_constraint(10 * ms, 2 * ms, 5 * ms, 1);
        break;
    }
}

/* ---- topology: CPUs of perflevel0 (fastest). Fallback rule of cpus.rs: the slowest levels take the lowest numbers */
static unsigned ncpu, nfast;
static int is_fast(size_t cpu) { return cpu >= ncpu - nfast; }

/* ---- load */
static volatile int stop_load;
static void *load_thread(void *x) { (void)x; while (!stop_load) { volatile int k; for (k = 0; k < 1000; k++); } return NULL; }
static pthread_t loads[256];
static unsigned nload;
/* every thread starts at QoS DEFAULT explicitly (a plain pthread_create inherits the creator's class) */
static pthread_attr_t dattr;
static void load_start(unsigned n)
{
    stop_load = 0; nload = n;
    for (unsigned i = 0; i < n; i++) pthread_create(&loads[i], &dattr, load_thread, NULL);
}
static void load_stop(void) { stop_load = 1; for (unsigned i = 0; i < nload; i++) pthread_join(loads[i], NULL); nload = 0; }

/* ---- optout */
struct opt { int flavor; int qos_after, set_rc, mach_qos_kr, qos_after_mach; };
static void *optout_thread(void *x)
{
    struct opt *o = x;
    mach_port_t p = mach_thread_self();
    kern_return_t kr = 0;
    int v;
    struct thread_extended_policy ext = { 1 };
    struct thread_precedence_policy prec = { 0 };
    switch (o->flavor)
    {
    case 0: break;
    case 1: v = LATENCY_QOS_TIER_1; kr = thread_policy_set(p, THREAD_LATENCY_QOS_POLICY, (thread_policy_t)&v, 1); break;
    case 2: v = THROUGHPUT_QOS_TIER_1; kr = thread_policy_set(p, THREAD_THROUGHPUT_QOS_POLICY, (thread_policy_t)&v, 1); break;
    case 3: kr = thread_policy_set(p, THREAD_EXTENDED_POLICY, (thread_policy_t)&ext, 1); break;
    case 4: kr = thread_policy_set(p, THREAD_PRECEDENCE_POLICY, (thread_policy_t)&prec, 1); break;
    case 5: kr = time_constraint(0, ticks_per_s / 100, ticks_per_s / 20, 1); break;
    }
    o->qos_after = qos_class_self();
    o->set_rc = pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0);
    {
        struct qos_policy q = { 5 /* THREAD_QOS_USER_INITIATED */, 0 };
        o->mach_qos_kr = thread_policy_set(p, THREAD_QOS_POLICY_PRIV, (thread_policy_t)&q, 2);
        o->qos_after_mach = qos_class_self();
    }
    (void)kr;
    mach_port_deallocate(mach_task_self(), p);
    return NULL;
}

static void optout(void)
{
    static const char *fl[] = { "none", "latency tier", "throughput tier", "extended (timeshare 1)",
                                "precedence 0", "time-constraint" };
    printf("== optout: flavor -> qos after, then pthread_set_qos(UIN) rc, THREAD_QOS_POLICY kr, qos after\n");
    for (int f = 0; f < 6; f++)
    {
        struct opt o = { f };
        pthread_t t;
        pthread_create(&t, &dattr, optout_thread, &o);
        pthread_join(t, NULL);
        printf("%-24s qos 0x%02x  set_self rc %d  mach QOS_POLICY kr %d  qos 0x%02x\n", fl[f], o.qos_after, o.set_rc,
               o.mach_qos_kr, o.qos_after_mach);
    }
}

/* ---- place */
struct place { int arm; long on_fast, total; long hist[64]; };
static void *place_thread(void *x)
{
    struct place *s = x;
    apply_arm(s->arm);
    uint64_t end = mach_absolute_time() + (uint64_t)ticks_per_s * 3 / 10;
    while (mach_absolute_time() < end)
    {
        size_t cpu = 0;
        volatile int k;
        for (k = 0; k < 2000; k++);
        pthread_cpu_number_np(&cpu);
        s->total++;
        if (cpu < 64) s->hist[cpu]++;
        if (is_fast(cpu)) s->on_fast++;
    }
    return NULL;
}

/* ---- wake */
#define NWAKE 400
struct wake { int pri, maxpri; int arm; semaphore_t sem; volatile uint64_t posted; double lat[NWAKE]; int n; volatile int ready; };
static void *wake_thread(void *x)
{
    struct wake *w = x;
    apply_arm(w->arm);
    {
        struct thread_extended_info ti;
        mach_msg_type_number_t c = THREAD_EXTENDED_INFO_COUNT;
        mach_port_t p = mach_thread_self();
        if (thread_info(p, THREAD_EXTENDED_INFO, (thread_info_t)&ti, &c) == KERN_SUCCESS)
            w->pri = ti.pth_priority, w->maxpri = ti.pth_maxpriority;
        mach_port_deallocate(mach_task_self(), p);
    }
    w->ready = 1;
    for (int i = 0; i < NWAKE; i++)
    {
        semaphore_wait(w->sem);
        w->lat[w->n++] = us(mach_absolute_time() - w->posted);
        /* a little work per wake, as an audio callback does */
        volatile int k; for (k = 0; k < 20000; k++);
    }
    return NULL;
}
static int cmpd(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return x < y ? -1 : x > y; }

static void run_arm(int a, int what)
{
    pthread_t t;
    if (what == 0)
    {
        struct place s = { a };
        pthread_create(&t, &dattr, place_thread, &s);
        pthread_join(t, NULL);
        printf("%-40s on fastest level %5.1f %%  (%ld samples)\n", arm_name[a], s.total ? 100.0 * s.on_fast / s.total : 0,
               s.total);
        if (getenv("QB_HIST")) { for (unsigned c = 0; c < ncpu && c < 64; c++) printf(" %u:%ld", c, s.hist[c]); printf("\n"); }
        return;
    }
    struct wake *w = calloc(1, sizeof(*w));
    w->arm = a;
    semaphore_create(mach_task_self(), &w->sem, SYNC_POLICY_FIFO, 0);
    pthread_create(&t, &dattr, wake_thread, w);
    while (!w->ready) usleep(100);
    uint64_t period = ticks_per_s / 500; /* 2 ms */
    uint64_t next = mach_absolute_time() + period;
    for (int i = 0; i < NWAKE; i++)
    {
        mach_wait_until(next);
        next += period;
        w->posted = mach_absolute_time();
        semaphore_signal(w->sem);
    }
    pthread_join(t, NULL);
    qsort(w->lat, w->n, sizeof(double), cmpd);
    printf("%-40s base pri %2d  wake us p50 %7.1f  p99 %8.1f  max %8.1f\n", arm_name[a], w->pri, w->lat[w->n / 2],
           w->lat[w->n * 99 / 100], w->lat[w->n - 1]);
    semaphore_destroy(mach_task_self(), w->sem);
    free(w);
}

/* ---- mix: <load> threads of arm X against <load> threads of arm Y at once (who gets the fast cores, CPU share) */
static volatile int mix_go;
struct mixer { int arm; long on_fast, total; uint64_t end; };
static void *mix_thread(void *x)
{
    struct mixer *m = x;
    apply_arm(m->arm);
    while (!mix_go) usleep(50);
    while (mach_absolute_time() < m->end)
    {
        size_t cpu = 0;
        volatile int k;
        for (k = 0; k < 2000; k++);
        pthread_cpu_number_np(&cpu);
        m->total++;
        if (is_fast(cpu)) m->on_fast++;
    }
    return NULL;
}
static void mix(int x, int y, unsigned n)
{
    struct mixer m[512];
    pthread_t t[512];
    int arms[2] = { x, y };
    long fast[2] = { 0 }, tot[2] = { 0 };
    mix_go = 0;
    uint64_t end = mach_absolute_time() + (uint64_t)ticks_per_s * 6 / 10;
    for (unsigned i = 0; i < 2 * n; i++)
    {
        m[i] = (struct mixer){ arms[i & 1], 0, 0, end + ticks_per_s / 10 };
        pthread_create(&t[i], &dattr, mix_thread, &m[i]);
    }
    usleep(100000);
    mix_go = 1;
    for (unsigned i = 0; i < 2 * n; i++)
    {
        pthread_join(t[i], NULL);
        fast[i & 1] += m[i].on_fast, tot[i & 1] += m[i].total;
    }
    printf("%-38s fast %5.1f %%, work %7ld | %-38s fast %5.1f %%, work %7ld\n", arm_name[x],
           tot[0] ? 100.0 * fast[0] / tot[0] : 0, tot[0] / n, arm_name[y], tot[1] ? 100.0 * fast[1] / tot[1] : 0, tot[1] / n);
}

/* ---- lowio (review F3): what QoS BACKGROUND/UTILITY add for low priorities (I/O throttling, timer coalescing) */
enum low { L_DEFAULT, L_W_P1, L_Q_BG, L_Q_UT15, L_Q_DEF15, L_W_P2, L_Q_UT9, L_W_P4, L_Q_UT3, NLOW };
static const char *low_name[NLOW] = {
    "QoS DEFAULT (reference)", "wine prio 1 IDLE (tiers 3/5, imp -31)", "on prio 1: QoS BACKGROUND",
    "alt prio 1: QoS UTILITY -15", "alt prio 1: QoS DEFAULT -15", "wine prio 2 (tiers 3/5, imp -27)",
    "on prio 2: QoS UTILITY -9", "wine prio 4 (tiers 1/1, imp -18)", "on prio 4: QoS UTILITY -3" };
static void apply_low(int a)
{
    switch (a)
    {
    case L_DEFAULT: break;
    case L_W_P1: wine_policy(LATENCY_QOS_TIER_3, THROUGHPUT_QOS_TIER_5, 1, -31); break;
    case L_Q_BG: pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0); break;
    case L_Q_UT15: pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, -15); break;
    case L_Q_DEF15: pthread_set_qos_class_self_np(QOS_CLASS_DEFAULT, -15); break;
    case L_W_P2: wine_policy(LATENCY_QOS_TIER_3, THROUGHPUT_QOS_TIER_5, 1, -27); break;
    case L_Q_UT9: pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, -9); break;
    case L_W_P4: wine_policy(LATENCY_QOS_TIER_1, THROUGHPUT_QOS_TIER_1, 1, -18); break;
    case L_Q_UT3: pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, -3); break;
    }
}
static char low_path[2][1024];
static size_t low_bytes;
static double read_mbs(const char *path)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    fcntl(fd, F_NOCACHE, 1);
    static __thread char *buf;
    if (!buf) buf = malloc(1 << 20);
    uint64_t t0 = mach_absolute_time();
    size_t total = 0;
    ssize_t n;
    while ((n = read(fd, buf, 1 << 20)) > 0) total += (size_t)n;
    double s = us(mach_absolute_time() - t0) / 1e6;
    close(fd);
    return total / 1048576.0 / s;
}
static volatile int low_stop;
static void *low_reader(void *x) { (void)x; while (!low_stop) read_mbs(low_path[1]); return NULL; }
struct lowres { int arm; double p50, p99, alone, contended; };
static void *low_thread(void *x)
{
    struct lowres *r = x;
    apply_low(r->arm);
    enum { N = 300 };
    static __thread double late[N];
    for (int i = 0; i < N; i++)
    {
        uint64_t t0 = mach_absolute_time();
        usleep(2000);
        late[i] = us(mach_absolute_time() - t0) - 2000.0;
    }
    qsort(late, N, sizeof(double), cmpd);
    r->p50 = late[N / 2];
    r->p99 = late[N * 99 / 100];
    r->alone = read_mbs(low_path[0]);
    pthread_t rd;
    low_stop = 0;
    pthread_create(&rd, &dattr, low_reader, NULL);
    usleep(200000);
    r->contended = read_mbs(low_path[0]);
    low_stop = 1;
    pthread_join(rd, NULL);
    return NULL;
}
static void lowio(void)
{
    const char *dir = getenv("QB_DIR") ? getenv("QB_DIR") : ".";
    unsigned mb = getenv("QB_MB") ? (unsigned)atoi(getenv("QB_MB")) : 128;
    if (mb < 8 || mb > 4096) mb = 128;
    low_bytes = (size_t)mb << 20;
    char *buf = malloc(1 << 20);
    for (int f = 0; f < 2; f++)
    {
        snprintf(low_path[f], sizeof(low_path[f]), "%s/qos-bench-lowio-%d-%d.bin", dir, (int)getpid(), f);
        int fd = open(low_path[f], O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW, 0600);
        if (fd < 0) { perror(low_path[f]); return; }
        fcntl(fd, F_NOCACHE, 1); /* written around the cache, so the timed reads go to the disk */
        for (size_t i = 0; i < low_bytes; i += 1 << 20)
        {
            for (size_t k = 0; k < (1 << 20); k += 8) *(uint64_t *)(buf + k) = (uint64_t)random() << 32 ^ i ^ k;
            if (write(fd, buf, 1 << 20) != 1 << 20) { perror("write"); close(fd); return; }
        }
        fsync(fd);
        close(fd);
    }
    printf("== lowio: %u MB uncached reads, timer = usleep(2 ms) lateness\n", mb);
    for (int a = 0; a < NLOW; a++)
    {
        struct lowres r = { a };
        pthread_t t;
        pthread_create(&t, &dattr, low_thread, &r);
        pthread_join(t, NULL);
        printf("%-40s timer late us p50 %7.1f p99 %8.1f | read MB/s alone %7.0f, vs DEFAULT reader %7.0f\n",
               low_name[a], r.p50, r.p99, r.alone, r.contended);
    }
    unlink(low_path[0]);
    unlink(low_path[1]);
    free(buf);
}

int main(int argc, char **argv)
{
    const char *what = argc > 1 ? argv[1] : "all";
    size_t sz = sizeof(unsigned);
    mach_timebase_info(&tb);
    ticks_per_s = (unsigned)(1000000000ULL * tb.denom / tb.numer);
    sysctlbyname("hw.logicalcpu", &ncpu, &sz, NULL, 0);
    sz = sizeof(unsigned);
    if (sysctlbyname("hw.perflevel0.logicalcpu", &nfast, &sz, NULL, 0)) nfast = ncpu;
    unsigned load = argc > 2 ? (unsigned)atoi(argv[2]) : ncpu;
    if (load > 256) load = 256;
    {
        task_category_policy_data_t cat = { 0 };
        if (getenv("QB_ROLE"))
        {
            /* a task may give itself an application role (1 foreground, 2 background, 7 default); measured: QoS
             * classes above DEFAULT raise the thread's priority only in such a task */
            cat.role = atoi(getenv("QB_ROLE"));
            printf("set role %d: kr %d\n", cat.role,
                   task_policy_set(mach_task_self(), TASK_CATEGORY_POLICY, (task_policy_t)&cat, TASK_CATEGORY_POLICY_COUNT));
        }
        mach_msg_type_number_t c = TASK_CATEGORY_POLICY_COUNT;
        boolean_t def = 0;
        task_policy_get(mach_task_self(), TASK_CATEGORY_POLICY, (task_policy_t)&cat, &c, &def);
        printf("task role %d (0 unspecified, 1 foreground app, 2 background app, 3 control, 4 graphics server, "
               "5 throttle, 6 nonUI app, 7 default app)\n", cat.role);
    }
    printf("cpus %u, fastest level %u (cpus %u-%u by the fallback numbering), load %u spinners\n", ncpu, nfast,
           ncpu - nfast, ncpu - 1, load);
    pthread_attr_init(&dattr);
    pthread_attr_set_qos_class_np(&dattr, QOS_CLASS_DEFAULT, 0);
    /* the waker posts on time: it runs in the realtime band */
    pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    time_constraint(0, ticks_per_s / 2000, ticks_per_s / 1000, 1);
    if (!strcmp(what, "optout") || !strcmp(what, "all")) optout();
    if (!strcmp(what, "lowio")) lowio();
    if (!strcmp(what, "mix") || !strcmp(what, "all"))
    {
        printf("== mix: %u threads of each arm at once (work = samples per thread)\n", load);
        mix(A_Q_UI, A_DEFAULT, load);
        mix(A_Q_UIN, A_DEFAULT, load);
        mix(A_Q_UT, A_DEFAULT, load);
        mix(A_Q_BG, A_DEFAULT, load);
        mix(A_W_HIGHEST, A_DEFAULT, load);
        mix(A_W_BELOW, A_DEFAULT, load);
        mix(A_W_HIGHEST, A_Q_UI, load);
        mix(A_W_TC15, A_Q_UI, load);
    }
    for (int pass = 0; pass < 2; pass++)
    {
        int w = pass; /* 0 place, 1 wake */
        if (strcmp(what, "all") && strcmp(what, w ? "wake" : "place")) continue;
        for (int l = 0; l < 2; l++)
        {
            printf("== %s, %s\n", w ? "wake" : "place", l ? "loaded" : "idle");
            if (l) load_start(load);
            for (int a = 0; a < NARMS; a++) run_arm(a, w);
            if (l) load_stop();
        }
    }
    return 0;
}
