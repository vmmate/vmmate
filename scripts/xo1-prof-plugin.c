/*
 * qemu TCG plugin for scripts/xo1-bench.py (block XO1): per guest instruction address (under
 * qemu-aarch64 user mode: an aarch64 instruction of vmmate-x86's generated code or of the test
 * binary) and vCPU (guest thread), the number of executions and of memory reads, written to the
 * file named by the plugin argument out=<path> when the program exits: one
 * "# cpu <n> insns <executions> reads <reads>" line per vCPU, then "<hex pc> <cpu> <executions>
 * <reads>" lines. Counts, not time. Reads are counted as libmem's track=r counts them, so the
 * sums equal libinsn's and libmem's totals.
 *
 * Build: gcc -shared -fPIC -O2 -I<qemu source>/include/qemu $(pkg-config --cflags glib-2.0) \
 *        -o libxo1prof.so xo1-prof-plugin.c
 */
#include <glib.h>
#include <inttypes.h>
#include <stdio.h>

#include <qemu-plugin.h>

QEMU_PLUGIN_EXPORT int qemu_plugin_version = QEMU_PLUGIN_VERSION;

/* vCPUs counted per instruction; later ones count in the last slot */
#define CPUS 8

typedef struct {
    uint64_t pc;
    uint64_t exec[CPUS];
    uint64_t reads[CPUS];
} Rec;

static GHashTable *recs;
static GMutex lock;
static char *out_path;

static unsigned int slot(unsigned int vcpu)
{
    return vcpu < CPUS ? vcpu : CPUS - 1;
}

static void on_exec(unsigned int vcpu, void *udata)
{
    __atomic_fetch_add(&((Rec *)udata)->exec[slot(vcpu)], 1, __ATOMIC_RELAXED);
}

static void on_mem(unsigned int vcpu, qemu_plugin_meminfo_t info, uint64_t vaddr, void *udata)
{
    __atomic_fetch_add(&((Rec *)udata)->reads[slot(vcpu)], 1, __ATOMIC_RELAXED);
}

static void tb_trans(qemu_plugin_id_t id, struct qemu_plugin_tb *tb)
{
    size_t n = qemu_plugin_tb_n_insns(tb);
    g_mutex_lock(&lock);
    for (size_t i = 0; i < n; i++) {
        struct qemu_plugin_insn *insn = qemu_plugin_tb_get_insn(tb, i);
        uint64_t pc = qemu_plugin_insn_vaddr(insn);
        Rec *r = g_hash_table_lookup(recs, &pc);
        if (!r) {
            r = g_new0(Rec, 1);
            r->pc = pc;
            g_hash_table_insert(recs, &r->pc, r);
        }
        qemu_plugin_register_vcpu_insn_exec_cb(insn, on_exec, QEMU_PLUGIN_CB_NO_REGS, r);
        qemu_plugin_register_vcpu_mem_cb(insn, on_mem, QEMU_PLUGIN_CB_NO_REGS, QEMU_PLUGIN_MEM_R, r);
    }
    g_mutex_unlock(&lock);
}

static void at_exit(qemu_plugin_id_t id, void *p)
{
    FILE *f = fopen(out_path, "w");
    if (!f) {
        return;
    }
    uint64_t exec[CPUS] = {0}, reads[CPUS] = {0};
    GHashTableIter it;
    gpointer k, v;
    g_mutex_lock(&lock);
    g_hash_table_iter_init(&it, recs);
    while (g_hash_table_iter_next(&it, &k, &v)) {
        Rec *r = v;
        for (int c = 0; c < CPUS; c++) {
            exec[c] += r->exec[c];
            reads[c] += r->reads[c];
        }
    }
    for (int c = 0; c < CPUS; c++) {
        if (exec[c]) {
            fprintf(f, "# cpu %d insns %" PRIu64 " reads %" PRIu64 "\n", c, exec[c], reads[c]);
        }
    }
    g_hash_table_iter_init(&it, recs);
    while (g_hash_table_iter_next(&it, &k, &v)) {
        Rec *r = v;
        for (int c = 0; c < CPUS; c++) {
            if (r->exec[c]) {
                fprintf(f, "%" PRIx64 " %d %" PRIu64 " %" PRIu64 "\n", r->pc, c, r->exec[c], r->reads[c]);
            }
        }
    }
    g_mutex_unlock(&lock);
    fclose(f);
}

QEMU_PLUGIN_EXPORT int qemu_plugin_install(qemu_plugin_id_t id, const qemu_info_t *info, int argc,
                                           char **argv)
{
    out_path = g_strdup("xo1prof.txt");
    for (int i = 0; i < argc; i++) {
        if (g_str_has_prefix(argv[i], "out=")) {
            g_free(out_path);
            out_path = g_strdup(argv[i] + 4);
        }
    }
    recs = g_hash_table_new(g_int64_hash, g_int64_equal);
    qemu_plugin_register_vcpu_tb_trans_cb(id, tb_trans);
    qemu_plugin_register_atexit_cb(id, at_exit, NULL);
    return 0;
}
