/* SPDX-License-Identifier: LGPL-2.1-or-later
 * vmmate-nt (crates/vmmate-nt): VMMate's own NT kernel, K1 dispatcher (docs/designs/vmmate-nt.md).
 * Exported from libvmmate_ntmem.a (vmmate-ntmem re-exports vmmate-nt), linked into ntdll.so by
 * engine patch 0059. Checked against the Rust exports by scripts/check-ffi.py. */
#ifndef VMMATE_NT_H
#define VMMATE_NT_H

#include <stdint.h>
#include <sys/types.h>  /* ssize_t: vmm_io_preadv_fn */
#include <signal.h>  /* sigset_t: struct vmm_conring_held */

/* Installs system-call table `index` (0 = ntdll, 1 = win32u): `table` is its SYSTEM_SERVICE_TABLE
 * as the dispatcher reads it, `names` its calls' names. Served calls get their Rust handler in a
 * copy of the table; the rest keep Wine's function. Returns 1 when the dispatcher must call the
 * per-call hooks (thread_data->syscall_trace), else 0. */
int32_t vmm_nt_install(uint32_t index, void *table, const char * const *names);
/* 1 when every thread's syscall_trace must be set (counting every call, or tracing). */
int32_t vmm_nt_hooks(void);
/* The dispatcher's hooks, called from Wine's trace_syscall / trace_sysret. */
void vmm_nt_syscall_enter(uint32_t id, const uint64_t *args, uint32_t len);
void vmm_nt_syscall_exit(uint32_t id, uint64_t ret);
/* The Windows main executable (NUL-terminated UTF-16), for the counters and trace headers. */
void vmm_nt_set_image_name(const uint16_t *name);
/* Purgeable bytes of the APFS volume holding `fd` (file/volspace.rs, engine patch 0241): macOS's
 * "important usage" capacity less f_bavail, cached per volume; 0 when none or not a local APFS volume
 * outside /Volumes. Not signal safe (CoreFoundation). */
uint64_t vmm_nt_volume_purgeable(int32_t fd);
/* NtSetInformationFile(FileAllocationInformation) on a descriptor got for FILE_WRITE_DATA
 * (file/alloc.rs, engine patches-lane 0001): an NTSTATUS, VMM_ALLOC_TRUNCATE (truncate to the size
 * through the server's set_fd_eof_info) or VMM_ALLOC_OFF (VMMATE_NT_OFF=alloc_info: Wine's ntdll answer). */
#define VMM_ALLOC_OFF 0xffffffffu
#define VMM_ALLOC_TRUNCATE 0xfffffffeu
uint32_t vmm_nt_file_allocation(int32_t fd, int64_t size);

/* K2, the handle table (docs/designs/k2-handles.md, engine patch 0065). */

/* Request-code flag: send the opened file's descriptor (and its info) with the reply. ntdll sets it
 * on create_file / open_file_object while holding fd_cache_mutex; the server strips it and, after a
 * successful handler, sends exactly one struct vmm_push_fd message on the process's fd socket. */
#define VMM_REQ_PUSH_FD 0x20000000
/* first word of a push message: no Wine fd message carries it (handles stay below 2^26 or in the
 * global/pseudo ranges; other tags are small ids or the protocol version) */
#define VMM_PUSH_TAG    0xfeedf00d
#define VMM_PUSH_HAS_FD    1        /* an SCM_RIGHTS descriptor is attached */
#define VMM_PUSH_CACHEABLE 2
struct vmm_push_fd
{
    uint32_t tag;      /* VMM_PUSH_TAG: any ntdll receiver recognises it and stashes the message */
    uint32_t handle;   /* the handle the reply returned */
    uint32_t flags;    /* VMM_PUSH_* */
    uint32_t type;     /* enum server_fd_type */
    uint32_t access;   /* the handle's access */
    uint32_t options;  /* the fd's options */
};

/* Mirror entry types and flags (crates/vmmate-nt/src/obj/layout.rs). */
#define VMM_HT_ENTRIES 16384
enum vmm_ht_type
{
    VMM_HT_OTHER, VMM_HT_FILE, VMM_HT_DIRECTORY, VMM_HT_FILE_OTHER, VMM_HT_SECTION, VMM_HT_EVENT,
    VMM_HT_MUTANT, VMM_HT_SEMAPHORE, VMM_HT_TIMER, VMM_HT_KEYED_EVENT, VMM_HT_COMPLETION,
    VMM_HT_PROCESS, VMM_HT_THREAD, VMM_HT_TOKEN, VMM_HT_KEY, VMM_HT_DIRECTORY_OBJECT,
    VMM_HT_SYMBOLIC_LINK, VMM_HT_JOB, VMM_HT_WINSTATION, VMM_HT_DESKTOP, VMM_HT_DEBUG_OBJECT,
    VMM_HT_PIPE,  /* K4b: a named pipe end (was VMM_HT_FILE_OTHER) */
    VMM_HT_UNIX_DEVICE  /* K7a: a device file straight to a Unix device, \\Device\\Null (was VMM_HT_FILE_OTHER) */
};
#define VMM_HT_F_DEFER 2  /* a close may be queued in process */
#define VMM_HT_F_FD    4  /* a plain file or directory (a descriptor the client may cache) */

/* Writer (wineserver: server/handle.c, request.c). */
/* Creates and maps <server dir>/vmmate-handles and the doorbell FIFO; returns the FIFO's read fd
 * (non-blocking) or -1 (VMMATE_HANDLEMIRROR=0 or a failure: clients fall back). */
int32_t vmm_ht_init(int32_t dir_fd, uint64_t server_start);
void vmm_ht_remove(int32_t dir_fd);
int32_t vmm_ht_active(void);
/* A process's handle table appears (its region, -1 = not mirrored) / goes. */
int32_t vmm_ht_proc_new(uint32_t pid);
void vmm_ht_proc_gone(int32_t region, uint32_t pid);
/* Publishes / clears an entry; new_handle 1 when the index was just allocated (new generation). */
void vmm_ht_set(int32_t region, uint32_t index, uint32_t access, uint64_t obj, uint32_t ty, uint32_t flags, int32_t new_handle);
void vmm_ht_clear(int32_t region, uint32_t index);
/* Queued closes: 1 when a pass must run; then each (region, index) to close until 0. */
int32_t vmm_ht_drain_begin(void);
int32_t vmm_ht_take(int32_t *region, uint32_t *index);
void vmm_ht_note_bell(void);
void vmm_ht_note_refresh(uint32_t n);
/* K7b (crates/vmmate-nt/src/obj/token.rs): a change token queries could see (death 0), or a token
 * freed (death 1); imp_delta adds to the count of threads holding an impersonation token. */
void vmm_ht_token_changed(int32_t imp_delta, int32_t death);
/* TOK1: this server bumps the token epoch on token_set_sd (called before main): FEAT_TOKEN_SD */
void vmm_ht_token_sd_hooked(void);
/* K7c (crates/vmmate-nt/src/obj/procself.rs): before any process->debug_obj assignment. */
void vmm_ht_debug_seen(void);
/* TOK1 (crates/vmmate-nt/src/obj/writer.rs), get_handle: 1 = a kept token handle of
 * that process, closed to every request (closing_ok 1: except a close the client marked). Always 0
 * for a handle the server itself does not know as a read-only token handle, and when the server's
 * own VMMATE_TOKEN_FAST is 0. */
int32_t vmm_ht_hidden(int32_t region, uint32_t index, int32_t closing_ok);

/* Client (ntdll: server.c). */
#define VMM_OBJ_CACHE  1   /* the local table replaces Wine's fd cache */
#define VMM_OBJ_PUSH   2   /* opens ask for their descriptor */
#define VMM_OBJ_CLOSE  4   /* NtClose may queue */
#define VMM_OBJ_VERIFY 8   /* VMMATE_NT_VERIFY=OBJ: predict, send, compare */
#define VMM_OBJ_MIRROR 16  /* the server's handle mirror is mapped */
uint32_t vmm_nt_obj_init(const char *mirror_path, const char *bell_path, uint64_t server_start, uint32_t pid);
uint32_t vmm_nt_obj_features(void);
uint32_t vmm_nt_handle_gen(uint32_t handle);
/* 0 = cached (fd owned by the table), STATUS_INVALID_HANDLE = ask the server, else a cached error */
uint32_t vmm_nt_fd_get(uint32_t handle, int32_t *fd, uint32_t *ty, uint32_t *access, uint32_t *options);
int32_t vmm_nt_fd_add(uint32_t handle, uint32_t gen, int32_t fd, uint32_t ty, uint32_t access, uint32_t options);
int32_t vmm_nt_fd_add_error(uint32_t handle, uint32_t gen, uint32_t status);
int32_t vmm_nt_fd_remove(uint32_t handle);
/* after a same-process NtDuplicateObject (fd_cache_mutex held): share the source's descriptor */
int32_t vmm_nt_fd_share(uint32_t src, uint32_t dst);
/* NtClose in process: 1 = queued (STATUS_SUCCESS; close *fd if != -1), 0 = through the server */
int32_t vmm_nt_close(uint32_t handle, int32_t *fd);
int32_t vmm_nt_close_predict(uint32_t handle);
void vmm_nt_obj_verified(uint32_t what, int32_t same, uint64_t expected, uint64_t got);
void vmm_nt_obj_pushed(int32_t has_fd);
/* before a wait or signal (vmm_server_flush): ring the doorbell if this process queued closes */
void vmm_nt_obj_flush(void);

/* K7b: NtQueryInformationToken answered from the server's earlier replies (VMMATE_NT_ON=token_info). */
struct vmm_tok_ticket
{
    uint64_t key, epoch, deaths;
    uint32_t handle, hgen;
    uint32_t flags;    /* 1 learn, 2 verify, 4 predicted */
    uint32_t status;   /* the status of an answered query */
    uint32_t pstatus, pretlen;  /* verify mode: the prediction */
};
#define VMM_TOK_T_VERIFY 2
/* 1 = answered (t->status, *retlen, the buffer); 0 = ask the server, then call vmm_tok_done */
int32_t vmm_tok_query(uint32_t handle, uint32_t cls, uint8_t *info, uint32_t length, uint32_t *retlen,
                      struct vmm_tok_ticket *t);
/* verify mode: the cached answer formatted into shadow (a copy of info's length bytes) */
void vmm_tok_predict(struct vmm_tok_ticket *t, uint32_t cls, uint8_t *shadow, uint32_t length, const uint8_t *info);
/* TOK1 (crates/vmmate-nt/src/obj/tokopen.rs, VMMATE_TOKEN_FAST=1): NtOpenProcessTokenEx(GetCurrentProcess(), R, 0)
 * gets back a handle the program closed while nothing an open depends on changed. */
struct vmm_tokopen_ticket
{
    uint64_t epoch, obj;
    uint32_t req, granted;
    uint32_t flags;    /* 1 record, 2 verify prediction */
    uint32_t pad;
};
/* NtClose, first: queues the close of every stale kept handle by generation (the close queue); the
 * return value is a handle to send to NtClose, and is always 0: call until 0 */
uint32_t vmm_tokopen_stale(void);
/* 1 = *handle is the answer (STATUS_SUCCESS); 0 = ask the server, then call vmm_tokopen_opened */
int32_t vmm_tokopen_open(uint32_t process, uint32_t access, uint32_t attributes, uint32_t *handle,
                         struct vmm_tokopen_ticket *t);
void vmm_tokopen_opened(const struct vmm_tokopen_ticket *t, uint32_t status, uint32_t handle);
/* NtClose: 1 = kept (STATUS_SUCCESS), 2 = closed already (STATUS_INVALID_HANDLE), 0 = close as usual */
int32_t vmm_tokopen_close(uint32_t handle);
/* STATUS_NO_TOKEN for an open of the caller's own thread token (GetCurrentThread()) while no thread
 * impersonates; 0 = ask the server, then call vmm_tokopen_thread_done with *predicted and its status */
uint32_t vmm_tokopen_thread(uint32_t thread, uint32_t *predicted);
void vmm_tokopen_thread_done(uint32_t predicted, uint32_t status);
void vmm_tok_done(const struct vmm_tok_ticket *t, uint32_t cls, uint32_t status, const uint8_t *info, uint32_t length,
                  uint32_t ret, int32_t has_ret, const uint8_t *shadow);

/* K7c: process-start queries answered in the process (VMMATE_NT_ON=proc_self). */
#define VMM_PS_ON     1
#define VMM_PS_VERIFY 2
#define VMM_PS_IMAGE      0  /* ProcessImageInformation on the current process */
#define VMM_PS_DEBUG_PORT 1  /* ProcessDebugPort on the current process */
#define VMM_PS_CLOSE_NULL 2  /* NtClose(NULL) */
#define VMM_PS_KEY_SYNTAX 3  /* NtOpenKeyEx without a root and a name not starting with a backslash */
uint32_t vmm_ps_switches(void);

/* K7e (crates/vmmate-nt/src/layout.rs, docs/designs/k7e-two-stage-loader.md): where the low layout ends for this
 * process's loader (4 GB for stage 1, the 8 GB __PAGEZERO of the stage-2 loader wine-low.app); anything unexpected
 * gives 4 GB. Called by ntdll (patches-arm64 0025, which declares it locally). */
uint64_t vmm_nt_low_end(void);
/* 1 = no process of this server ever had a debug object: ProcessDebugPort is 0 */
int32_t vmm_ps_debug_free(void);
/* the server's process->image_info, from the init_process_done reply */
void vmm_ps_image_put(const uint8_t *p, uint32_t len);
/* 1 = len bytes of the kept pe_image_info copied to p */
int32_t vmm_ps_image_get(uint8_t *p, uint32_t len);
void vmm_ps_count(uint32_t what, int32_t local);
void vmm_ps_verified(uint32_t what, int32_t same, uint32_t expected, uint32_t got);

/* K8a: thread and process lifetime facts in shared memory (crates/vmmate-nt/src/obj/life.rs,
 * docs/designs/k8a-lifetime.md; VMMATE_NT_ON=lifetime). A record holds the whole get_thread_info /
 * get_process_info reply struct of an ended thread / process. */
#define VMM_LIFE_THREAD  1
#define VMM_LIFE_PROCESS 2
#define VMM_LIFE_ON             1
#define VMM_LIFE_VERIFY_THREAD  2
#define VMM_LIFE_VERIFY_PROCESS 4
uint32_t vmm_life_switches(void);
/* client: 1 = the record of handle's ended object copied to out (len = the reply struct's size) */
int32_t vmm_life_get(uint32_t kind, uint64_t handle, uint8_t *out, uint32_t len);
/* client, ThreadAmILastThread on the current thread: 1 last, 0 not, -1 ask the server */
int32_t vmm_life_last_thread(void);
void vmm_life_count(int32_t local);
void vmm_life_verified(uint32_t kind, int32_t same);
/* kernel-diet thr_self (default on, VMMATE_NT_OFF=thr_self; obj/life.rs): changes when a priority or affinity of a thread
 * of the process changes; ntdll keeps its answer about the current thread while it stays the same. */
void vmm_thrinfo_bump(int32_t region, uint32_t pid);
uint64_t vmm_thrinfo_epoch(void);
/* Server, whenever a process's class, base priority or first thread changes (first_tid 0:
 * none); its threads map their own priority sets from it (cpus.rs vmm_pe_prio_self_set / vmm_pe_prio_start) */
void vmm_prio_class_publish(int32_t region, uint32_t pid, int32_t klass, int32_t base, uint32_t first_tid);
/* kernel-diet ctxfast (default on, VMMATE_NT_OFF=ctxfast; fault/mod.rs): NtContinue to a context unwound to a call needs no signal */
int32_t vmm_ctxfast_on(void);
/* server: obj ended (data = its info reply from now on); obj destroyed or about to change; running threads */
void vmm_life_put(uint32_t kind, uint64_t obj, const uint8_t *data, uint32_t len);
void vmm_life_forget(uint64_t obj);
void vmm_life_running(int32_t region, uint32_t pid, uint32_t count);
/* K8b (docs/designs/k8b-lifetime.md A): folded thread start. client: 1 = new_thread may carry the new
 * thread's init; the first-resume epoch (read before new_thread); note a created-suspended thread (by
 * its object: any handle finds it) with its id and the server's creation generation; non-zero (the
 * thread id, generation in *tgen) = this NtResumeThread is the noted first resume (post it by thread id
 * and generation with VMM_REQ_NOREPLY, previous count 1); drop the thread's notes (NtSuspendThread).
 * server: a suspend, resume or kill reached a thread whose first resume is open (vmm_first) */
int32_t vmm_start_fold(void);
uint32_t vmm_start_epoch(void);
int32_t vmm_start_held_note(uint32_t handle, uint32_t tid, uint32_t tgen, uint32_t epoch);
uint32_t vmm_start_held_take(uint32_t handle, uint32_t *tgen, uint32_t *done);  /* K8c: *done = 1: resumed already */
int32_t vmm_life_post_claim(int32_t region, uint32_t tid, uint32_t tgen);  /* K8c: server, in-flight posted resume */
void vmm_start_held_drop(uint32_t handle);
void vmm_life_epoch_bump(int32_t region, uint32_t pid);
/* the fold block at the end of new_thread's request data (after a zeroed or name/SD-less objattr) */
#define VMM_FOLD_MAGIC 0x464d4d56u  /* "VMMF" */
struct vmm_fold
{
    uint64_t teb;        /* native TEB */
    uint64_t entry;      /* entry point */
    int32_t  reply_fd;   /* in flight from the creator */
    int32_t  wait_fd;    /* in flight from the creator */
    int32_t  unix_tid;   /* the new thread's Mach port name (as get_unix_tid) */
    uint32_t magic;      /* VMM_FOLD_MAGIC, last */
};
/* the new thread's start gate: a wake record on its wait pipe. cookie 0 = killed (signaled = exit
 * code), VMM_GATE_COOKIE = start (signaled = start suspended), VMM_GATE_CLASSIC = not folded: do
 * init_thread yourself */
#define VMM_GATE_COOKIE  1
#define VMM_GATE_CLASSIC 3
/* request code flag: the server runs the request and writes no reply (resume_thread only) */
#define VMM_REQ_NOREPLY 0x01000000
/* K8b B: msync pump ledger of client record references (crates/vmmate-nt/src/msledger.rs); pump only.
 * Keyed by the unix pid: the server's grants/sweeps name process->unix_pid, a client's release (Wine's
 * header-only destroy message) is attributed by its audit token, never by its payload */
void vmm_msl_grant(uint32_t pid, uint32_t ver, uint32_t idx);  /* K8c: ver = pid version */
int32_t vmm_msl_release(uint32_t pid, uint32_t ver, uint32_t idx);
uint32_t vmm_msl_sweep(uint32_t pid, uint32_t ver, void (*drop_ref)(uint32_t idx));
void vmm_msl_stats(uint64_t *out);  /* 6: grants, releases, ignored, sweeps, swept refs, held */
/* pump messages: first body word (bit 31 set: never a register message's index word); accepted only
 * from the server itself (audit token pid) */
#define VMM_MSL_GRANT   0x8d000001u  /* {op, unix pid, idx, pid version} */
#define VMM_MSL_SWEEP   0x8d000003u  /* {op, unix pid, 0, pid version} */

/* ---- K4: file I/O in the process (docs/designs/k4-file-io.md, engine patch 0070) ---- */
#define VMM_FD_OWN    1  /* this process opened the object (create_file): no other process holds it */
#define VMM_FD_NAME   2  /* VMM_FD_HIDDEN is known for the current name */
#define VMM_FD_HIDDEN 4  /* the Unix name is a dot file */
#define VMM_FD_NOWRITERS 8  /* K5.4d: the open excludes writers (data access, no FILE_SHARE_WRITE) */
#define VMM_FD_SKIP_PORT 16 /* IO1: FILE_SKIP_COMPLETION_PORT_ON_SUCCESS set through this handle */
/* sets/clears VMM_FD_* on handle's cached descriptor (1 = the slot holds it) */
int32_t vmm_nt_fd_mark(uint32_t handle, uint32_t set, uint32_t clear);
uint32_t vmm_nt_fd_flags(uint32_t handle);
/* the fd type of handle's cached descriptor (0 = none cached), not counted as a cache hit or miss */
uint32_t vmm_nt_fd_type(uint32_t handle);
#define VMM_FILE_HIDDEN_BIT 1     /* FileBasicInformation: the hidden bit from the cache */
#define VMM_FILE_DIR_CACHE  2     /* NtQueryDirectoryFile: listings of own directories in process */
#define VMM_FILE_CONSOLE_NOWAIT 4 /* console writes ask for VMM_REQ_NOWAIT (K4.2) */
#define VMM_FILE_VERIFY     0x100 /* VMMATE_NT_VERIFY=FILE */
uint32_t vmm_nt_file_features(void);
#define VMM_FILE_CTR_HIDDEN_LOCAL  0
#define VMM_FILE_CTR_HIDDEN_SERVER 1
#define VMM_FILE_CTR_DIR_LOCAL     2
#define VMM_FILE_CTR_DIR_SERVER    3
#define VMM_FILE_CTR_VERIFY        4
#define VMM_FILE_CTR_CONSOLE_NOWAIT 6  /* a flagged console write the server completed at once */
#define VMM_FILE_CTR_CONSOLE_WAITED 7  /* a flagged console write that went the usual way */
/* Request-code flag (K4.2): a console write (ioctl IOCTL_CONDRV_WRITE_CONSOLE/_WRITE_FILE, or
 * write) with no event, APC or completion context may complete at once: the server then queues
 * the data for conhost without the async (appending it to a write still waiting there), closes
 * the wait handle and replies STATUS_SUCCESS with wait 0; the client fills its IOSB itself. */
#define VMM_REQ_NOWAIT 0x10000000
/* K4b slice 1 (crates/vmmate-nt/src/file/pipeio.rs, docs/designs/k4b-io-pipes-console.md).
 * Request-code flag: a read, write or ioctl with no event, APC or completion context whose async
 * finishes in its own handler is completed there as the client's wait would complete it (result
 * stored, file object signaled, wait handle closed: the reply has wait 0); the client fills its
 * IOSB from the reply (vmm_io_done_seen). Handles with FILE_SYNCHRONOUS_IO_ALERT keep the wait. */
#define VMM_REQ_IODONE 0x02000000
int32_t vmm_io_done_ask(uint64_t event, uint64_t apc, uint64_t apc_context);
/* kernel-diet ovdone (VMMATE_NT_ON=ovdone; sync/iocp.rs): an overlapped read, write or ioctl with a
 * completion context, no event and no APC asks the server (VMM_REQ_IODONE) to finish it in its request. A
 * reply with a cookie leaves the packet to the caller: after writing the IOSB it posts with
 * vmm_ovdone_post; a non-zero return is the server port to post it to (add_completion). */
int32_t vmm_ovdone_ask(uint64_t event, uint64_t apc, uint64_t apc_context);
uint64_t vmm_ovdone_post(uint64_t cookie, uint64_t key, uint64_t value, uint32_t status, uint64_t info);

/* IO1 part b (VMMATE_IO_POOL=1 or VMMATE_NT_ON=io_pool, default off; io/pool.rs): NtReadFile's overlapped read of a
 * plain file at an explicit offset, length >= VMM_IO_POOL_MIN, IOSB (the 32-bit one when wow64) and buffer not on the
 * calling thread's stack. Returns STATUS_PENDING when the pool took it (it writes the IOSB, sets the event and posts
 * the packet itself), VMM_IO_NOT_TAKEN for Wine's own path. pread reads into the guest buffer from a worker thread
 * (no TEB) and returns the NTSTATUS of a failure, 0 with the count in *got otherwise. */
#define VMM_IO_NOT_TAKEN 0xffffffffu
#define VMM_IO_POOL_MIN 16384
typedef uint32_t (*vmm_io_pread_fn)(int32_t fd, void *buf, uint32_t len, int64_t off, uint32_t *got);
uint32_t vmm_io_pool_read(uint32_t handle, int32_t fd, uint64_t event, uint64_t apc, uint64_t cvalue, uint8_t *iosb,
                          uint32_t wow64, uint8_t *buffer, uint32_t len, int64_t offset, vmm_io_pread_fn pread);
/* NtCancelIoFile (only_thread 1) / NtCancelIoFileEx (iosb, 0 = all) on handle, before Wine's server call (io/pool.rs):
 * 1 when the pool had a read to cancel (queued ones complete with STATUS_CANCELLED, running ones finish) */
int32_t vmm_io_pool_cancel(uint32_t handle, uint64_t iosb, int32_t only_thread);

/* kernel-diet locklease (VMMATE_NT_ON=locklease; file/lease.rs): a file nobody else locks keeps its byte-range
 * locks in a shared page of the process until a lock request reaches the server. */
#define VMM_LEASE_AREA_SIZE 16384
#define VMM_LEASE_SLOTS 8
struct vmm_lease_lock
{
    uint64_t start;
    uint64_t end;
    uint32_t shared;
    uint32_t pad;
};
int32_t vmm_lease_lock(uint32_t handle, uint64_t offset, uint64_t count, int32_t shared);
int32_t vmm_lease_unlock(uint32_t handle, uint64_t offset, uint64_t count);
uint64_t vmm_lease_ask(uint32_t handle);
void vmm_lease_learn(uint32_t handle, uint64_t key, uint32_t lease, uint32_t generation);
int32_t vmm_lease_need_area(void);
void vmm_lease_set_area(uint8_t *area);
int32_t vmm_lease_srv_private(int32_t fd, int32_t config_dir_fd);
int32_t vmm_lease_srv_grant(uint8_t *area, uint64_t start, uint64_t end, int32_t shared, uint32_t *generation);
uint32_t vmm_lease_srv_break(uint8_t *area, uint32_t idx, struct vmm_lease_lock *out);
void vmm_lease_srv_free(uint8_t *area, uint32_t idx);
int32_t vmm_io_done_seen(uint32_t status, uint32_t wait_handle);
/* K4b: a console code (FILE_DEVICE_CONSOLE) on a pipe end, answered from the handle mirror: the
 * status to return, or 0 (ask the server). Verify mode: predict, then compare with the server. */
uint32_t vmm_pipe_condrv(uint32_t handle, uint32_t code);
uint32_t vmm_pipe_condrv_predict(uint32_t handle, uint32_t code);
void vmm_pipe_condrv_compare(uint32_t code, uint32_t predicted, uint32_t status);
void vmm_nt_file_count(uint32_t what, int32_t same);
/* K4.3's census: a successful create_file of fd type `ty` (counted by what a local open could take) */
void vmm_nt_file_open_seen(uint32_t ty, uint32_t access, uint32_t sharing, uint32_t disposition, uint32_t options);
/* Host pipes (engine patch 0086, crates/vmmate-nt/src/file/hostpipe.rs): a Unix FIFO or socket
 * held as a file handle (stdio from a Mac shell or controller) answers as an anonymous pipe end.
 * Asked for FD_TYPE_CHAR descriptors only (a Winsock socket is never a pipe end).
 * Each returns an NTSTATUS, or VMM_NOT_HOST_PIPE when fd is not one (or host_pipes is off). */
#define VMM_NOT_HOST_PIPE 0xffffffffu
uint32_t vmm_hostpipe_query(int32_t fd, uint32_t info_class, uint8_t *out, uint32_t len, uint64_t *info);
uint32_t vmm_hostpipe_set(int32_t fd, uint32_t completion_mode, uint32_t read_mode);
uint32_t vmm_hostpipe_peek(int32_t fd, uint8_t *out, uint32_t len, uint64_t *info);
/* a zero-length read by thread tid (IOSB client pointer iosb) waits for data; STATUS_CANCELLED once
 * vmm_hostpipe_cancel(tid, 0 or iosb) finds it (NtCancelSynchronousIoFile; returns 1 when found) */
uint32_t vmm_hostpipe_wait_readable(int32_t fd, uint32_t tid, uint64_t iosb);
uint32_t vmm_hostpipe_cancel(uint32_t tid, uint64_t iosb);
/* thread tid ended inside a zero-length read (pthread cleanup in NtReadFile): its wait slot goes back */
void vmm_hostpipe_thread_gone(uint32_t tid);
uint32_t vmm_hostpipe_eof(int32_t fd);

/* K4.3-wide (docs/designs/k4-file-io.md, engine patch 0089, lane number): existing plain files and
 * directories opened, renamed and linked in the process (crates/vmmate-nt file/open.rs,
 * file/share.rs). An open takes a handle from K5.4b's pool, sends its descriptor tagged on the
 * process's socket and queues an VMM_VIEW_FOPEN record; the server makes the same object from that
 * descriptor at that handle before any request. A rename to a new name queues VMM_VIEW_RENAMED. */
#define VMM_FILE_LOCAL_OPEN 8
#define VMM_FILE_LOCAL_LINK 16
#define VMM_FOPEN_TID 0x564d4d31  /* the thread-id word of a tagged descriptor message (never a tid) */
#define VMM_FILES_UNIX_MAX 1024   /* longest Unix name in a name slot (bytes) */
#define VMM_FILES_NT_MAX   1016   /* longest NT name in a name slot (bytes of UTF-16) */
#define VMM_VIEW_FOPEN   6  /* mapping = the reserved handle, base = pending counts, size = inode,
                             * start = device | (pending slot + 1) << 32, access = the requested access,
                             * pad[0] generation, pad[1] sharing, pad[2] options, pad[3] attributes,
                             * pad[4] name slot, pad[5] descriptor tag, pad[6] fd type */
#define VMM_VIEW_RENAMED 7  /* mapping = the handle, pad[4] name slot (the new Unix and NT names) */
/* ntdll */
void vmm_file_set_socket(int32_t fd);
/* 1 opened, 0 the request path, -1 withdrawn: close *handle through the server, restore the signal mask
 * *granted (left blocked), then the request path */
int32_t vmm_file_open_local(const char *unix_name, const uint8_t *nt, uint32_t nt_len, uint32_t access, uint32_t sharing,
                            uint32_t disposition, uint32_t options, uint32_t attrs, uint32_t *handle, int32_t *fd,
                            uint32_t *ty, uint32_t *granted);
/* K4.6 (engine patch 0187): as vmm_file_open_local, and a missing name is created in the
 * process (FILE_CREATE, FILE_OPEN_IF, FILE_OVERWRITE_IF, FILE_SUPERSEDE; plain files and directories)
 * and registered as an open. When the name was made but the open is not kept, *disposition FILE_CREATE
 * becomes FILE_OPEN_IF for the request path. */
#define VMM_FILE_LOCAL_CREATE 32
int32_t vmm_file_open_local2(const char *unix_name, const uint8_t *nt, uint32_t nt_len, uint32_t access, uint32_t sharing,
                             uint32_t *disposition, uint32_t options, uint32_t attrs, uint32_t file_attrs, uint64_t *made_id, uint32_t *handle,
                             int32_t *fd, uint32_t *ty, uint32_t *granted);
/* K4.6: a disposition with VMM_DISP_RESTORE_MODE (mode bits in bits 16-27) is a read-only file made here and
 * made writable for the request (which takes the low 16 bits); the caller gives it its mode back after (through
 * the new handle's descriptor, or -1: the name, only while it leads to the made file made_id = dev, ino), also
 * when it returns before the request. */
#define VMM_DISP_RESTORE_MODE 0x80000000u
void vmm_file_create_restore(const char *unix_name, uint32_t disposition, int32_t fd, const uint64_t *made_id);
/* INST1 (crates/vmmate-nt src/file/inst.rs; VMMATE_INSTALL_FAST: unset = files; 0/off = every function answers "as today") */
#define VMM_INST_BASIC  1
#define VMM_INST_CHMOD  2
#define VMM_INST_PARENT 4
#define VMM_INST_CASE   8
#define VMM_INST_REG    16
#define VMM_INST_COUNT  0x100  /* the census was asked for (census in the value): the hooks count, also when they change nothing */
/* The pieces that are on, and VMM_INST_COUNT. 0 = nothing of INST1 runs (VMMATE_INSTALL_FAST=0 or off without census, VMMATE_NT_FILE=0 or VMMATE_NT=0): the glue calls nothing else of B and C. */
uint32_t vmm_inst_features(void);
/* A1: NtSetInformationFile(FileBasicInformation). 1 = FileAttributes is 0 and the piece is on: leave the attributes
 * alone (no hidden-bit lookup, no fd_set_file_info). 0 = as today. */
int32_t vmm_inst_basic(uint32_t attrs);
/* A2: fd_set_file_info after its fstat. 1 = call fchmod (the mode changes, or the piece is off). 0 = skip it. */
int32_t vmm_inst_chmod(uint32_t old_mode, uint32_t new_mode);
/* B: lookup_unix_name's fstatat of the directory that holds a missing last element: its Unix path (dir_len bytes,
 * no trailing slash, exactly as the final Unix name spells it up to the last slash) and st_dev, noted for this
 * thread's next vmm_file_open_local2 (only for a lookup that may create: not FILE_OPEN or FILE_OVERWRITE).
 * dir NULL, dir_len 0: the lookup found the whole name, the note is dropped. Called only when
 * vmm_inst_features() != 0. */
void vmm_inst_parent(const char *dir, uint32_t dir_len, uint64_t dev);
/* C: cached = Wine's fs_cache answer for that directory's device (0 insensitive, 1 sensitive, -1 not cached or
 * not asked: the glue asks fs_cache only when VMM_INST_CASE is on). Returns the case sensitivity to use for the
 * last element's directory, or -1 = ask the volume as today; only a device this process already found to be a
 * local APFS or HFS+ disk is answered. Called only when vmm_inst_features() != 0. */
int32_t vmm_inst_case_dev(uint64_t dev, int32_t cached);
/* K4.6: after the request path's answer for a name vmm_file_open_local2 made but did not keep (and on early
 * returns): ends the creation slot held over that request */
void vmm_file_create_done(uint64_t *made_id);  /* made_id: the four values passed to vmm_file_open_local2 */
void vmm_file_open_predict(const char *unix_name, uint32_t nt_len, uint32_t access, uint32_t sharing, uint32_t disposition,
                           uint32_t options, uint32_t attrs, uint64_t *pred);
void vmm_file_open_compare(const uint64_t *pred, uint32_t status, uint32_t handle, int32_t fd);
int32_t vmm_file_rename_local(uint32_t handle, const char *unix_name, const uint8_t *nt, uint32_t nt_len, int32_t link);
int32_t vmm_file_rename_predict(uint32_t handle, const char *unix_name, int32_t link);
/* K4.5 step 1 (file/console.rs): a flagged IOCTL_CONDRV_GET_MODE answered from the server's table
 * (1: *mode, *options for the IOSB); the options learnt from a server answer; verify mode */
#define VMM_FILE_CONSOLE_MODE 64
int32_t vmm_console_mode_local(uint32_t handle, uint32_t *mode, uint32_t *options);
uint64_t vmm_console_mode_snapshot(uint32_t handle);
void vmm_console_mode_learn(uint32_t handle, uint64_t key, uint32_t options);
int32_t vmm_console_mode_predict(uint32_t handle, uint32_t *mode, uint32_t *token);
void vmm_console_mode_compare(uint32_t handle, uint32_t mode, uint32_t token, uint32_t status, uint32_t got);
/* wineserver */
int32_t vmm_files_active(void);
void vmm_files_epoch(int32_t enter);  /* 1 a request handler starts, 0 it returned; 2/3 the doorbell's drain (K4.6) */
void vmm_files_inode(uint64_t dev, uint64_t ino, uint32_t access, uint32_t share, int32_t open, int32_t unlink);
void vmm_files_open_done(int32_t region, uint32_t slot, uint32_t pend, uint64_t contrib, uint32_t tag, uint32_t outcome);
void vmm_files_open_result(int32_t region, uint32_t slot, uint32_t tag, uint32_t outcome);  /* before the summary */
#define VMM_FOPEN_CLEAN  1  /* outcomes of an op 6 record (crates/vmmate-nt file/share.rs outcome) */
#define VMM_FOPEN_FORCED 2
#define VMM_FOPEN_FAILED 3
int32_t vmm_files_names(int32_t region, uint32_t slot, uint8_t *unix_name, uint8_t *nt, uint32_t *unix_len, uint32_t *nt_len);
void vmm_files_name_free(int32_t region, uint32_t slot);
void vmm_files_note(uint32_t what);
/* K4.5: console objects' entries (kind VMM_CON_*: a screen buffer's mode, a console's active buffer's
 * mode, a console output object), and each process's console by K2 region */
#define VMM_CON_BUFFER  1
#define VMM_CON_CONSOLE 2
#define VMM_CON_OUTPUT  3
void vmm_console_mode_publish(uint32_t kind, uint64_t obj, uint32_t mode, int32_t known);
void vmm_console_process(int32_t region, uint64_t console);
/* CON1 (docs/designs/con1-console-ring.md, file/conring.rs): console writes through
 * a per-console shared ring that conhost's own ntdll drains (VMMATE_CON_RING=1; kill
 * VMMATE_NT_OFF=console_ring). Writers, at K4.2's flagged write (VMM_CONRING_*: the outcome) */
#define VMM_FILE_CONSOLE_RING 0x4000
#define VMM_FILE_IO_SKIP 0x8000  /* IO1 (VMMATE_NT_ON=io_skip): FILE_SKIP_COMPLETION_PORT_ON_SUCCESS served */
#define VMM_FILE_IO_HINTS 0x10000 /* VMMATE_NT_ON=io_hints: F_NOCACHE / F_RDAHEAD from the open's options */
#define VMM_FILE_IO_VEC 0x20000   /* on by default, VMMATE_NT_OFF=io_vec: NtReadFileScatter / NtWriteFileGather vectored */
/* NtReadFileScatter / NtWriteFileGather with an explicit offset (io/vec.rs, lane patch 0005): up to 64 page-sized
 * segments per preadv / pwritev, short transfers continued. Returns VMM_IO_VEC_NOT_TAKEN (io_vec off: Wine's
 * loop), 0, an errno, or (gather) VMM_IO_VEC_SHORT_WRITE when a call wrote nothing; *got / *put = bytes moved.
 * The read callback is file.c's virtual_locked_preadv wrapper: bytes read or -errno. */
#define VMM_IO_VEC_NOT_TAKEN 0xffffffffu
#define VMM_IO_VEC_SHORT_WRITE 0xfffffffeu
struct iovec;
typedef ssize_t (*vmm_io_preadv_fn)(int32_t fd, const struct iovec *iov, int32_t count, int64_t off);
uint32_t vmm_io_scatter(int32_t fd, const uint64_t *segs, uint32_t len, int64_t off, uint32_t page, vmm_io_preadv_fn preadv, uint32_t *got);
uint32_t vmm_io_gather(int32_t fd, const uint64_t *segs, uint32_t len, int64_t off, uint32_t page, uint32_t *put);
/* file.c (io/skip.rs, lane patch 0004, VMMATE_NT_ON=io_skip): a successful FileIoCompletionNotificationInformation's
 * flags; whether a synchronous success on handle skips its completion packet (1) */
void vmm_io_skip_set(uint32_t handle, uint32_t flags);
int32_t vmm_io_skip_port(uint32_t handle);
int32_t vmm_io_file_post(uint32_t handle, uint64_t cvalue, uint32_t status, uint64_t info);
void vmm_io_bind_dup(uint32_t source, uint32_t dest);
/* server.c (io/hints.rs, lane patch 0006, VMMATE_NT_ON=io_hints): a plain file's (plain_file = FD_TYPE_FILE) open options
 * become F_NOCACHE / F_RDAHEAD on fd as it enters the descriptor cache */
void vmm_io_hints(int32_t fd, int32_t plain_file, uint32_t options);
#define VMM_CONRING_NONE      0  /* K4.2's path as before */
#define VMM_CONRING_DONE      1  /* in the ring: set the IOSB (success, *options) */
#define VMM_CONRING_SYNC      2  /* the console uses the ring: make the request without VMM_REQ_NOWAIT */
/* the doorbell: a 0-byte flagged write on the handle (its status), rung inside vmm_conring_write
 * while signals are still blocked */
typedef uint32_t (*vmm_conring_bell_fn)(uint32_t handle);
/* what a ring write holds (file/conring.rs Held), in the caller's frame and zeroed: after a fault
 * inside the write (__EXCEPT), vmm_conring_fault puts the signal mask and the inflight count back */
struct vmm_conring_held
{
    sigset_t old;
    uint32_t masked;
    const uint32_t *inflight;
};
/* CON2 (docs/designs/con2-shm.md): whether to ask the server for the ring's objects at start, and the
 * descriptors it sent for request vmm_shared_fds (-1: not sent; both closed) mapped: 1 */
int32_t vmm_conring_wanted(void);
int32_t vmm_conring_map(int32_t hdr_fd, int32_t data_fd, uint64_t server_start);
/* CON2: the server's shared objects (crates/vmmate-nt shmobj.rs): object n's descriptor is tagged
 * VMM_SHARED_FD_TAG | n on the fd socket (never a handle, nor VMM_PUSH_TAG) */
#define VMM_SHARED_FD_TAG 0x7fff0000
/* CON2: Unix-namespace and root-relative names never reach the server directory (file/srvguard.rs):
 * the directory once at start, then 1 to refuse a name */
void vmm_srvdir_set(const char *path);
int32_t vmm_srvdir_refused(const char *name);
int32_t vmm_srvdir_refused_at(int32_t root_fd, const char *name);
/* CON3 (docs/designs/con3-srv-shm.md): the prefix (its dosdevices may not be entered or changed),
 * and a name Wine resolved through the dosdevices entry ending at offset end: 1 to refuse it */
void vmm_srvdir_prefix(const char *config_dir);
int32_t vmm_srvdir_drive_refused(const char *name, uint32_t end);
/* CON-rename (docs/designs/con4-srv-shm.md §8): NtSetInformationFile's rename refuses a source that is the server
 * directory, dosdevices or an ancestor of either; asked only while wanted (VMMATE_SRV_SHM=1) */
int32_t vmm_srvdir_rename_wanted(void);
int32_t vmm_srvdir_rename_refused(int32_t fd);
/* CON3: ntdll's fetch (sends vmm_shared_fds with mask, hands each descriptor to vmm_shared_fd_put,
 * returns sent), called by Rust at most once per process; the received descriptors by tag (take: -1
 * none), closed by vmm_shared_fds_close at the end of setup unless taken; ensure: fetch mask unless
 * this process fetched already */
typedef uint32_t (*vmm_shared_fds_fetch_fn)(uint32_t mask);
void vmm_shared_fds_hook(vmm_shared_fds_fetch_fn fetch);
void vmm_shared_fd_put(uint32_t tag, int32_t fd);
int32_t vmm_shared_fd_take(uint32_t tag);
void vmm_shared_fds_close(void);
void vmm_shared_fds_ensure(uint32_t mask);
/* C2 (docs/designs/rt-small-plan.md): every descriptor in one message. Server: -1 when mask
 * does not ask for it (send one per object), else 0 with *sent set, or the errno of the failed send
 * (EPIPE: the client is gone). Client, after the reply: 2 not a one-message reply (receive one per
 * object), 1 done (all in the stash), 0 a push message came first (*push_fd: stash it, call again),
 * -1 protocol error, -2 server closed. The reply's process machine (0: not reported, ask the server) */
int32_t vmm_shared_fds_send(int32_t sock, uint32_t mask, uint32_t *sent);
int32_t vmm_shared_fds_recv(int32_t sock, uint32_t sent, uint16_t machine, int32_t *push_fd);
uint16_t vmm_shared_machine(void);
int32_t vmm_conring_write(uint32_t handle, uint32_t code, const uint8_t *data, uint32_t len, uint32_t *options,
                          vmm_conring_bell_fn bell, struct vmm_conring_held *held);
void vmm_conring_fault(struct vmm_conring_held *held);
/* conhost's get_next_console_request (read = 0): the Rust hook's view of it (file/conring.rs ConReq) */
struct vmm_con_req
{
    uint32_t handle;
    int32_t signal;
    uint32_t status, in_size;
    const void *in_ptr;
    void *reply;
    uint32_t reply_cap;
    uint32_t code, output, out_size, reply_size, error;  /* the answer */
};
/* the glue's server call: plain 1 = a fetch with no report (status 0, no data, c->signal); 0 = the call
 * as made; both with VMM_REQ_NOWAIT (this conhost drains the ring); 2 = as made, without it */
typedef uint32_t (*vmm_con_fwd)(void *ctx, struct vmm_con_req *c, int32_t plain);
int32_t vmm_conhost_next(struct vmm_con_req *c, vmm_con_fwd fwd, void *ctx);  /* 0: the call as before */
void vmm_conhost_signal(int32_t signal);  /* a read = 1 call's input signal */
/* wineserver: the ring file, each console's slot, routes, the barrier (requests no caller waits for) */
int32_t vmm_conring_init(int32_t dir_fd, uint64_t server_start);
int32_t vmm_shared_fd(uint32_t tag);  /* CON2: the descriptor the server keeps for object tag, -1: none */
void vmm_conring_console(uint64_t console, uint64_t server_obj, int32_t on);
void vmm_conring_server_gone(uint64_t server_obj);
void vmm_conring_active(uint64_t console, uint32_t id);
void vmm_conring_buffer(uint64_t obj, uint64_t console, uint32_t id, int32_t live);
uint64_t vmm_conring_barrier(uint64_t console);  /* a token (0: no ring) for vmm_conring_unbarrier */
void vmm_conring_unbarrier(uint64_t token);
int32_t vmm_conring_has(uint64_t console);
int32_t vmm_conring_ready(uint64_t console);  /* conhost's hook fetched with the queue empty */

/* ---- K5: sections and image mapping (docs/designs/k5-sections.md, engine patches 0071, 0077) ----
 * K5.1: a pagefile-backed SEC_RESERVE section's committed pages are a bitmap after its data in its
 * backing file (crates/vmmate-nt/src/section/commit.rs). */
#define VMM_SEC_COMMIT_LOCAL 1      /* NtAllocateVirtualMemory(MEM_COMMIT) / committed-range queries in process */
#define VMM_SEC_VERIFY       0x100  /* VMMATE_NT_VERIFY=SECTION */
uint32_t vmm_sec_features(void);
#define VMM_SEC_CTR_COMMIT_SERVER 1
#define VMM_SEC_CTR_QUERY_SERVER  3
#define VMM_SEC_CTR_VERIFY        6
void vmm_sec_count(uint32_t what, int32_t same);
/* wineserver (server/mapping.c): the backing file size that carries a bitmap (0: none), mapping
 * and formatting it, and the two requests answered from it (1 = done, 0 = invalid parameter) */
uint64_t vmm_sec_commit_file_size(uint64_t size);
void *vmm_sec_commit_server_map(int32_t fd, uint64_t size);
void vmm_sec_commit_server_unmap(void *p, uint64_t size);
int32_t vmm_sec_commit_server_add(void *p, uint64_t size, uint64_t start, uint64_t view_size, uint64_t offset, uint64_t len);
int32_t vmm_sec_commit_server_find(void *p, uint64_t size, uint64_t start, uint64_t view_size, uint64_t offset, int32_t *committed, uint64_t *run);
/* ntdll (virtual.c, under virtual_mutex): register a SEC_RESERVE view (1 = answered in process),
 * forget it; query / commit (-1 = not registered: ask the server, 0 = invalid, 1 = done) */
int32_t vmm_sec_view_add(uint64_t base, uint64_t view_size, int32_t fd, uint64_t section, uint64_t start);
void vmm_sec_view_gone(uint64_t base);
int32_t vmm_sec_commit_query(uint64_t base, uint64_t offset, int32_t *committed, uint64_t *run);
int32_t vmm_sec_commit_note(uint64_t base, uint64_t offset, uint64_t size);

/* K5.2: get_mapping_info's answer comes with create_mapping / open_mapping and is kept per handle
 * (crates/vmmate-nt/src/section/info.rs). Request-code flag: the client gave a reply buffer for
 * it (stripped by the server like VMM_REQ_PUSH_FD). */
#define VMM_REQ_SECINFO     0x08000000
/* ... and assign a relocatable DLL's map address now (the client would ask get_image_map_address) */
#define VMM_REQ_SECINFO_ASLR 0x04000000
#define VMM_SEC_INFO_CACHE  2
#define VMM_SECINFO_MAGIC   0x4953564d  /* "MVSI" */
#define VMM_SECINFO_MAX     1016        /* largest answer kept (header + image data) */
struct vmm_sec_info
{
    uint32_t magic;     /* VMM_SECINFO_MAGIC */
    uint32_t flags;     /* SEC_* (get_mapping_info's flags) */
    uint64_t size;      /* the section's size */
    uint32_t name_len;  /* bytes of the NT file name after the image info */
    uint32_t total;     /* bytes after this header: pe_image_info + name + export name (0: not an image) */
    uint32_t shared;    /* the image has shared sections (get_mapping_info hands out a shared file) */
    uint32_t pad;
};
/* keep `len` bytes (header + image data) for handle (1 = kept); fetch for `access` (length or 0:
 * ask the server); forget at close; the map address get_image_map_address assigned */
int32_t vmm_sec_info_put(uint32_t handle, const uint8_t *data, uint32_t len);
uint32_t vmm_sec_info_get(uint32_t handle, uint32_t access, uint8_t *buf, uint32_t cap);
void vmm_sec_info_forget(uint32_t handle);
void vmm_sec_info_set_map_addr(uint32_t handle, uint64_t addr);

/* K5.3a: Wine builtins mapped from the program's own image section when the engine's copy is
 * byte-identical (crates/vmmate-nt/src/section/same.rs) */
#define VMM_SEC_BUILTIN_SAME 4
/* 1: the builtin candidate `path` does not exist (stat), so Wine's open could only fail "not found" */
int32_t vmm_sec_builtin_missing(const char *path);
/* 1: `path` has exactly the contents of the open file `fd` (cached under <dir>/.vmmate-sections) */
int32_t vmm_sec_same_file(int32_t fd, const char *path, const char *dir);
/* the engine file at `path` was mapped through Wine's own builtin path (never shortcut later) */
void vmm_sec_builtin_loaded(const char *path);

/* K5.3b: view registrations (map_image_view / map_view / unmap_view) queued per K2 region in
 * <server dir>/vmmate-views and applied by the server before any request
 * (crates/vmmate-nt/src/section/views.rs) */
#define VMM_SEC_VIEW_QUEUE 8
/* K5.3d: NtGetNlsSectionPtr maps the NLS data file itself (no named section) */
#define VMM_SEC_NLS_LOCAL 16
#define VMM_SEC_CTR_NLS_LOCAL 17
/* K5.4a (verify only): NtCreateSection(SEC_IMAGE) reads the image header itself and compares it with
 * the server's kept answer `blob` (crates/vmmate-nt/src/section/image.rs); 1 = equal */
#define VMM_SEC_IMAGE_VERIFY 32
int32_t vmm_sec_image_verify(int32_t fd, const uint8_t *blob, uint32_t len);
#define VMM_VIEW_IMAGE 1
#define VMM_VIEW_MAP   2
#define VMM_VIEW_UNMAP 3
struct vmm_view_rec
{
    uint32_t op;       /* VMM_VIEW_* */
    uint32_t mapping;  /* the section handle (image, map) */
    uint64_t base;     /* the view's base */
    uint64_t size;     /* its size */
    uint64_t start;    /* map: offset in the section */
    uint32_t access;   /* map: the access map_view would check */
    uint32_t pad[7];
};
/* wineserver */
int32_t vmm_views_init(int32_t dir_fd, uint64_t server_start);
void vmm_views_remove(int32_t dir_fd);
int32_t vmm_views_drain_begin(void);
int32_t vmm_views_take(int32_t *region, struct vmm_view_rec *rec);
void vmm_views_region_gone(int32_t region);
/* ntdll */
int32_t vmm_sec_views_open(const char *path, uint64_t server_start);
void vmm_sec_views_ready(void);
int32_t vmm_sec_view_queue(uint32_t op, uint32_t mapping, uint64_t base, uint64_t size, uint64_t start, uint32_t access, uint32_t machine);
void vmm_sec_view_seen(uint32_t machine, uint32_t status, int32_t same);

/* K5.4b-e (docs/designs/k5-sections.md §10, engine patch 0081): image sections created in the process.
 * K5.4b: the server reserves a few handle indices per process that asked (VMM_SEC_HANDLE_POOL), hands
 * them out through the process's ring head (crates/vmmate-nt/src/section/views.rs) and publishes them
 * reserved in the handle mirror; a creation queued as an VMM_VIEW_CREATE record names one. */
#define VMM_SEC_HANDLE_POOL 64
#define VMM_SEC_IMAGE_LOCAL 128
#define VMM_VIEW_CREATE 4  /* mapping = the reserved handle, base = map address, size = map size,
                            * start = image-table slot | creating Unix pid << 32, access = section
                            * access, pad[0] file handle, pad[1] generation, pad[2] 1 = ASLR, pad[3]
                            * file access, pad[4] the low 32 bits of the fingerprint of the process's
                            * kept answer, pad[5] inode high bits, pad[6] inode low bits */
/* wineserver: how many indices region's process wants reserved (0: none); hand one out (1 = taken) */
int32_t vmm_views_pool_want(int32_t region);
int32_t vmm_views_pool_put(int32_t region, uint32_t index, uint32_t hgen);
/* wineserver: mirror entry `index` of `region` reserved (a new generation, returned; 0 = failed) */
uint32_t vmm_ht_reserve(int32_t region, uint32_t index);
/* wineserver: the generation entry `index` of `region` is reserved with (0: not reserved) */
uint32_t vmm_ht_reserved_gen(int32_t region, uint32_t index);
/* K5.4c: image files and map addresses in shared memory (crates/vmmate-nt/src/section/images.rs).
 * The server calls these instead of keeping its own ranges when vmm_img_active() is 1. */
int32_t vmm_img_active(void);
void vmm_img_free(uint64_t base, uint64_t size);
uint64_t vmm_img_fd_new(uint64_t dev, uint64_t ino, const uint8_t *name, uint32_t len, uint64_t *asize);
uint64_t vmm_img_assign(uint64_t dev, uint64_t ino, int32_t wide, uint64_t size, uint64_t *asize);
uint64_t vmm_img_addr(uint64_t dev, uint64_t ino, uint64_t *asize);
void vmm_img_fd_gone(uint64_t dev, uint64_t ino, uint64_t addr, uint64_t asize);
/* a creation of process pid counted on slot was applied or dropped (dev ~0: not known) */
void vmm_img_create_done(uint64_t slot, uint64_t dev, uint64_t ino, uint32_t pid);
/* a process went: its pending creations no longer hold any file */
void vmm_img_proc_gone(uint32_t pid);
/* vmm_img_fd_new's span when the descriptor must keep out of the table */
#define VMM_IMG_NOT_SHARED 0xffffffffffffffffull
void vmm_img_mismatch(void);
void vmm_img_failed(void);
uint64_t vmm_sec_blob_fingerprint(const uint8_t *blob, uint32_t len);
/* ntdll: K5.4d, an open's share mode and NT name (name NULL when relative to a root directory) */
void vmm_sec_file_opened(uint32_t handle, uint32_t access, uint32_t sharing, const uint8_t *name, uint32_t len);
/* ntdll: K5.4e, NtCreateSection(SEC_IMAGE) in process: 1 = created (*out), 0 = the request path */
int32_t vmm_sec_image_local(uint32_t file, int32_t fd, uint32_t access, uint32_t file_access, uint32_t protect,
                            int32_t aslr, uint32_t *out);
/* K5.4f: named permanent image sections (KnownDlls) published by the server in the views file and
 * opened in the process (crates/vmmate-nt/src/section/kobj.rs) */
#define VMM_SEC_KOBJ_LOCAL 0x200
#define VMM_VIEW_KOPEN 5   /* mapping = the reserved handle, base = catalogue slot, size = object identity,
                            * access = granted access, pad[0] generation, pad[1] attributes, pad[2] the
                            * slot's publication the process opened */
int32_t vmm_kobj_active(void);
int32_t vmm_kobj_publish(uint32_t slot, uint64_t dir, uint64_t obj, uint32_t access, uint32_t mode, const uint8_t *name, uint32_t name_len,
                         const uint8_t *path, uint32_t path_len, uint64_t dev, uint64_t ino, const uint8_t *blob, uint32_t blob_len);
void vmm_kobj_withdraw(uint32_t slot);
/* the current publication count of catalogue slot `slot` (an op 5 record must name it) */
uint32_t vmm_kobj_publication(uint32_t slot);
/* ntdll: NtOpenSection in process (1 = opened, *out); verify mode's comparison after the server's open */
int32_t vmm_sec_kobj_open(uint32_t root, const uint8_t *name, uint32_t len, uint32_t attributes, uint32_t access, uint32_t *out);
void vmm_sec_kobj_check(uint32_t root, const uint8_t *name, uint32_t len, uint32_t attributes, uint32_t access,
                        uint32_t handle, const uint8_t *blob, uint32_t blob_len);
/* K5.5: process start: what a pre-started loader warms while it waits (crates/vmmate-nt/src/start.rs;
 * VMM_SPARE_WARM_* bits, 0 = nothing; VMMATE_NT_OFF=spare_warm) */
#define VMM_SPARE_WARM_APPLE 1
#define VMM_SPARE_WARM_LOCALE 2
uint32_t vmm_nt_spare_warm(void);
/* K5.5: the names of each object directory that holds a published section, as a hash set in the
 * views file (crates/vmmate-nt/src/section/kdirs.rs). Server: publish slot `slot` as directory `dir`'s
 * `count` names (UTF-16 bytes one after another, lens[i] bytes each; 1 = usable set), free a slot.
 * ntdll: 1 = `name` is surely not in directory `root` (STATUS_OBJECT_NAME_NOT_FOUND without a
 * request); verify mode's comparison after the server's answer. Switch VMMATE_NT_OFF=kobj_negative. */
#define VMM_SEC_KOBJ_NEG 0x400
#define VMM_KDIR_SLOTS 8
#define VMM_KDIR_CAP 1024  /* names per published set (kdirs.rs CAP; K9b: the server counts against it) */
int32_t vmm_kdir_publish(uint32_t slot, uint64_t dir, const uint8_t *names, const uint32_t *lens, uint32_t count);
int32_t vmm_kdir_update(uint32_t slot, uint64_t dir, const uint8_t *name, uint32_t len, int32_t add);
void vmm_kdir_clear(uint32_t slot);
/* K9a: whether the server tracks BaseNamedObjects (default on; VMMATE_NT_OFF=names in its environment: off) */
int32_t vmm_names_srv_on(void);
/* K9b (k9b review): the server's per-slot name counts (kdirs.rs VmmKdirCount). reset after a whole recount (n < 0:
 * not known, every change recounts; 1 = the set may be published usable); step per link/unlink: a VMM_KDIR_STEP_* */
struct vmm_kdir_count { uint32_t total, bad, known, usable; };
#define VMM_KDIR_STEP_RECOUNT 0
#define VMM_KDIR_STEP_UNUSABLE 1
#define VMM_KDIR_STEP_COUNT 2
#define VMM_KDIR_STEP_UPDATE 3
int32_t vmm_kdir_count_reset(struct vmm_kdir_count *c, int32_t n, uint32_t bad);
int32_t vmm_kdir_count_step(struct vmm_kdir_count *c, int32_t add, int32_t unhashed);
int32_t vmm_sec_kobj_absent(uint32_t root, const uint8_t *name, uint32_t len, uint32_t attributes);
void vmm_sec_kobj_absent_check(uint32_t root, const uint8_t *name, uint32_t len, uint32_t attributes, uint32_t status);
/* K5.6a (crates/vmmate-nt/src/section/data.rs): unnamed read-only data sections of files made in the
 * process (an op 4 record with VMM_VIEW_CREATE_DATA in pad[2], the size in `size`). ntdll: 1 = created
 * (*out), 0 = the request path, -1 = close *out through the server, then the request path; verify
 * mode's comparison after the server's answer. Switch VMMATE_NT_OFF=data_local. */
#define VMM_SEC_DATA_LOCAL 0x800
#define VMM_VIEW_CREATE_DATA 2
int32_t vmm_sec_data_local(uint32_t file, int32_t fd, uint32_t access, uint32_t file_access, uint32_t *out);
void vmm_sec_data_check(int32_t fd, const uint8_t *server, uint32_t len);
/* K5.7 (crates/vmmate-nt/src/xproc.rs, engine patch arm64ec/0016): another process's memory through its task port
 * in the process (switch VMMATE_NT_OFF=xproc_mem), its lasting get_process_info facts and this process's
 * own object (VMMATE_NT_OFF=xproc_info). vmm_xp_read/_write: 0 done, 1/2 fetch the read/control port
 * (vmm_task_port) and call again, -1 the request path; vmm_xp_read below -1: the NTSTATUS the server
 * answers for a read the target's range fails (nothing copied). */
#define VMM_SEC_XP_MEM 0x2000
#define VMM_SEC_XP_INFO 0x4000
int32_t vmm_xp_read(uint64_t handle, uint64_t addr, uint8_t *buf, uint64_t size);
int32_t vmm_xp_write(uint64_t handle, uint64_t addr, const uint8_t *buf, uint64_t size);
void vmm_xp_write_check(uint64_t handle, uint64_t addr, const uint8_t *buf, uint64_t size);
void vmm_xp_note(int32_t same);
int32_t vmm_xp_verify(void);
uint32_t vmm_xp_port(void);
void vmm_xp_drain(void);
uint64_t vmm_xp_token(uint64_t handle);
int32_t vmm_xp_take(uint64_t handle, int32_t write, uint64_t token, uint32_t status, int32_t unix_pid);
/* K5.8: only handles with PROCESS_VM_WRITE, _VM_OPERATION, _CREATE_THREAD and _SUSPEND_RESUME get a port (the
 * control port); no read port is handed out (immovable: sending it kills the server). vmm_xp_read 3 (verify
 * mode): ask the server for the control port of a handle that may write without those rights and report the
 * answer with vmm_xp_deny_note (it must refuse and send no port), then take the request path. */
void vmm_xp_deny_note(uint32_t status);
/* K5.9 (docs/designs/k5-sections.md §21.9): after a remote write that fully succeeded on its first try, the
 * target's PEB word at peb + 0x34c (its x86 emulator's, or its ntdll's when it runs no x86 code) read through
 * the control port: 1 = skip arm64/0019's code check, 2 = verify mode (check anyway, then vmm_xp_code_note),
 * 0 = check. Switch VMMATE_NT_OFF=xproc_code. */
#define VMM_SEC_XP_CODE 0x8000
#define VMM_CODE_CLEAN 0x4b590000u
int32_t vmm_xp_code_word(uint64_t handle, uint64_t peb);
void vmm_xp_code_note(int32_t is_code);
void vmm_xp_info_put(uint64_t handle, uint64_t token, uint64_t peb, uint16_t machine, uint32_t pid, uint32_t ppid);
int32_t vmm_xp_info_get(uint64_t handle, uint64_t *peb, uint16_t *machine);
void vmm_xp_info_check(uint64_t handle, uint64_t peb, uint16_t machine);
int32_t vmm_obj_self(uint64_t handle);
void vmm_obj_self_note(uint64_t handle, uint64_t token, int32_t same);
/* wineserver: a data record was applied (made or not): its pending mapping (`start`) goes back (K5.6 review F1) */
void vmm_sec_data_applied(uint64_t start);
/* K5.6b (crates/vmmate-nt/src/section/answers.rs): wineserver, the get_mapping_info answer of a data or
 * pagefile-backed section object duplicated into another process, published by object address (ntdll's
 * kept-answer miss reads it); withdrawn when the object goes. Switch VMMATE_NT_OFF=section_received. */
void vmm_secans_publish(uint64_t obj, const uint8_t *blob, uint32_t len);
void vmm_secans_withdraw(uint64_t obj);
/* ntdll, verify mode: compares the process's answer for a section of `file` with the server's */
void vmm_sec_image_check(uint32_t file, int32_t fd, uint32_t file_access, int32_t aslr, const uint8_t *server, uint32_t len);

/* ---- K3: sync objects, waits, timers (docs/designs/k3-sync.md, engine patch 0064) ----
 * Unnamed private events/semaphores/mutants/timers created by the PE side live in the process
 * (crates/vmmate-nt/src/sync) with handles in their own range; Wine's functions that take a sync
 * handle start with a hook:
 *   if (vmm_sync_is_local(h) && (st = vmm_sync_<op> on h64 with &fwd) != VMM_SYNC_FORWARD) return st;
 * and go on with h = fwd when the object was promoted to a server object. */
#define VMM_SYNC_FORWARD 0xe1d00f0du
#define VMM_SYNC_HBASE   0x20000000u
#define VMM_SYNC_HANDLES (1u << 20)

/* K3's handle range (multiples of 4; the low two tag bits are ignored, as on Windows). */
static inline int vmm_sync_is_local(const void *h)
{
    return (uint64_t)(uintptr_t)h - (VMM_SYNC_HBASE + 4) < (uint64_t)VMM_SYNC_HANDLES << 2;
}

/* What K3 needs from Wine (filled by patch 0064 in start_main_thread). Types as in Rust's
 * sync/host.rs; handles are 64-bit. */
struct vmm_sync_host
{
    uint32_t size;
    uint32_t msync;
    uint32_t (*tid)(void);
    void (*flush)(void);
    uint32_t (*create)(uint32_t kind, uint32_t access, int32_t a, int32_t b, int64_t due, uint32_t period, uint64_t *out);
    uint32_t (*close)(uint64_t h);
    uint32_t *(*tid_word)(void);
    uint32_t *(*alert_word)(int32_t *idx);
    void (*reg)(const int32_t *idx, uint32_t n, int32_t alert, uint32_t on);
    uint32_t (*sync_ref)(uint64_t h, uint32_t access, int32_t *idx, uint32_t *type, void **ref);
    void (*sync_unref)(void *ref);
    uint32_t (*try_acquire)(int32_t idx);
    uint32_t (*run_apcs)(void);
    uint32_t (*timeres)(void);
    uint32_t (*wait_single)(uint64_t h, uint32_t alertable, const int64_t *timeout);
    uint32_t (*alias_env)(uint8_t *buf, uint32_t cap);  /* patch 0075 */
};

/* Patch 0072: what same-process user APCs need from Wine (sync/apc.rs), registered once at start. */
struct vmm_sync_apc_host
{
    uint32_t size;
    uint32_t (*query_tid)(uint64_t h);
    uint32_t (*queue_srv)(uint64_t func, uint64_t a1, uint64_t a2, uint64_t a3);
};
void vmm_sync_apc_init(const struct vmm_sync_apc_host *host);

/* Patch 0080: what local completion ports and keyed events need from Wine (sync/iocp.rs,
 * sync/keyed.rs), registered once at start. create: kind 7 = completion port, 8 = keyed event. */
struct vmm_sync_port_host
{
    uint32_t size;
    uint32_t (*create)(uint32_t kind, uint32_t access, uint64_t *out);
    uint32_t (*post)(uint64_t h, uint64_t key, uint64_t value, uint32_t status, uint64_t info);
    uint64_t (*default_keyed)(void);
    /* patch 0186 (k3-sync.md 5.1): up to max packets of server port h in one request
     * (vmm_remove_completions); each 32 bytes: key, value, information, status, 4 bytes padding */
    uint32_t (*fetch)(uint64_t h, void *out, uint32_t max, uint32_t *count);
    /* patch 0186: n packets (as fetch's) back in front of server port h's queue, in order, all or
     * none (vmm_remove_completions with the packets as its data) */
    uint32_t (*put_front)(uint64_t h, const void *pkts, uint32_t n);
    /* patch 0186: a second handle of server port h with access (a port promoted through its feed) */
    uint32_t (*dup)(uint64_t h, uint32_t access, uint64_t *out);
    /* K9e (k9-server-trips.md 8c): feed h's packet ring (vmm_port_ring): the server makes the shm
     * object, this maps it (VMM_CRING_SIZE bytes, for the process's life); its address in out */
    uint32_t (*ring)(uint64_t h, uint64_t *out);
    /* K9e: feed h's ring goes off; its packets go in front of the feed's list */
    uint32_t (*ring_detach)(uint64_t h);
    /* k9g stage A (k9-server-trips.md 9c): a ring data packet's read completes here, in two steps, both
     * only after the record's commit (k9k: the IOSB; k9l: the data too, so a forced read is never
     * touched). Data step (a not NULL, iosb 0): copy up to the read's buffer size of alen + blen bytes
     * (a, then b) into user's buffer (user: the read's async_irp) under the virtual mutex with its
     * write check; returns status or the copy's failure. IOSB step (a NULL): the IOSB at iosb
     * (information, then status with release) under the virtual mutex with its write check (k9l: an
     * IOSB that is not writable is skipped, never a fault inside the commit); returns status. Both
     * idempotent. */
    uint32_t (*data_copy)(uint64_t user, uint64_t iosb, const uint8_t *a, uint32_t alen, const uint8_t *b,
                          uint32_t blen, uint32_t status, uint64_t info);
    /* k9g stage A: user's packet left the ring: free it (release_fileio) */
    void (*data_release)(uint64_t user);
};
void vmm_sync_port_init(const struct vmm_sync_port_host *host);
/* K9e (docs/designs/k9-server-trips.md 8c, crates/vmmate-nt/src/sync/cring.rs): the wineserver's side of a
 * local port feed's packet ring. The server keeps its own tail and dead flag here (never the guest's). */
#define VMM_CRING_SIZE 81920  /* k9g: 16 KiB packet ring + 64 KiB data area (stage A) */
#define VMM_CRING_CAP  256
struct vmm_cring_srv
{
    void    *ring;  /* the server's mapping of the shm object (NULL: none) */
    uint32_t tail;
    uint32_t dead;
    uint32_t sealed;  /* k9g: no more pushes (a consumer that is not the ring's process) */
    uint32_t dtail;   /* k9g: the data area's write counter */
    uint32_t dlast, dlive;  /* k9g: the server's own record of the last data packet */
};
/* k9g review: the layout of vmmate-nt cring::Srv (Rust asserts 32 bytes and SIZE == 81920 too) */
_Static_assert(sizeof(void *) != 8 || sizeof(struct vmm_cring_srv) == 32, "vmm_cring_srv != cring::Srv");
_Static_assert(VMM_CRING_SIZE == 16384 + 65536, "VMM_CRING_SIZE != cring::SIZE");
struct vmm_cring_pkt
{
    uint64_t key, value, info;
    uint32_t status, pad;
};
void vmm_cring_init(struct vmm_cring_srv *srv, uint8_t *ring);
int32_t vmm_cring_srv_on(void);
int32_t vmm_cring_push(struct vmm_cring_srv *srv, uint64_t key, uint64_t value, uint64_t info, uint32_t status);
uint32_t vmm_cring_publish(struct vmm_cring_srv *srv, uint32_t depth);
uint32_t vmm_cring_len(struct vmm_cring_srv *srv);
uint32_t vmm_cring_take(struct vmm_cring_srv *srv, struct vmm_cring_pkt *out, uint32_t max);
void vmm_cring_detach(struct vmm_cring_srv *srv);
/* k9g: seals the ring for a consumer that is not its process: no more pushes, nothing taken (the ring's
 * process drains the rest itself and then treats the feed as plain); 1 when it sealed now. */
int32_t vmm_cring_seal(struct vmm_cring_srv *srv);
/* k9g review: a sealing consumer claims the ring (Dekker with the process's drain): up to max packets
 * into out, oldest first, and the ring goes off; -1: not claimed (the process drains them itself). */
int32_t vmm_cring_claim_take(struct vmm_cring_srv *srv, struct vmm_cring_pkt *out, uint32_t max);
/* k9g (stage A, docs/designs/k9-server-trips.md 9c): a data packet (pkt's key/value/status/info, the
 * read's user/iosb, len bytes at data); 1 when it is in the ring, 0: Wine's path. has_data: 1 while a
 * data packet is in the ring (it must never go to the list). */
int32_t vmm_cring_push_data(struct vmm_cring_srv *srv, const struct vmm_cring_pkt *pkt, uint64_t user, uint64_t iosb, const uint8_t *data, uint32_t len);
int32_t vmm_cring_has_data(struct vmm_cring_srv *srv);
/* k9i: the server takes the ring back, data packets too (Dekker with the process's
 * busy count): its slots into out (oldest first) and the ring is off for good; -1: the process holds it.
 * dtail: the write counter after the last record; dhead: the process's validated read counter (1 when
 * valid); read_rec: len data bytes of the record starting at start (1 when copied). */
int32_t vmm_cring_reclaim(struct vmm_cring_srv *srv, struct vmm_cring_pkt *out, uint32_t max);
uint32_t vmm_cring_dtail(struct vmm_cring_srv *srv);
int32_t vmm_cring_dhead(struct vmm_cring_srv *srv, uint32_t *out);
int32_t vmm_cring_read_rec(struct vmm_cring_srv *srv, uint32_t start, uint8_t *out, uint32_t len);
/* k9j (k9i review): a forced reclaim of a ring held too long (*committing: a process thread is
 * delivering the record at dhead, leave it to the process until vmm_cring_committing is 0); a short
 * claim (1: claimed until vmm_cring_claim_end, 2: the server's for good, -1: held) to take single reads
 * back (vmm_cring_mark_taken: the process then skips that record) */
int32_t vmm_cring_reclaim_force(struct vmm_cring_srv *srv, struct vmm_cring_pkt *out, uint32_t max, int32_t *committing);
int32_t vmm_cring_committing(struct vmm_cring_srv *srv);
int32_t vmm_cring_claim_begin(struct vmm_cring_srv *srv);
void vmm_cring_claim_end(struct vmm_cring_srv *srv);
int32_t vmm_cring_mark_taken(struct vmm_cring_srv *srv, uint32_t start);

/* Patch 0186: FileCompletionInformation with port h: the server port the file completes to when h
 * is a local port (its feed; the port stays local), else 0 (wine_server_obj_handle promotes it). */
uint64_t vmm_sync_port_feed(uint64_t h);

/* NPIPE (docs/designs/npipe-ring.md, crates/vmmate-nt src/file/npipe/{ring,srv,client}.rs; glue: the npipe-ring
 * patch in engine/patches-arm64ec, server/named_pipe.c and ntdll sync.c): a connected byte-mode pipe's data moves
 * through a ring in a shm object the wineserver makes (vmm_npipe_ring request). While the ring owns the data the
 * server serves none of it: a process that asked for rings gets VMM_STATUS_NPIPE_RING (it redoes the call in the
 * ring), any other first moves the ring's unread bytes into Wine's queues (demote). Switches (every process and
 * the wineserver): VMMATE_NPIPE_INPROC=0, VMMATE_NT_OFF=pipe_ring. */
#define VMM_STATUS_NPIPE_RING 0xE0004E50  /* client.rs STATUS_VMM_NPIPE_RING (customer bit: never a Windows status) */
/* the server's record of a connection's ring (ring::Srv, #[repr(C)]) */
struct vmm_npipe_srv
{
    void    *ring;   /* the server's mapping of the shm object (NULL: none) */
    uint32_t cap;    /* each direction's data area */
    uint32_t flags;  /* 1: demoted, the unread bytes went to Wine's queues; 2: disconnected, the data dropped */
};
_Static_assert(sizeof(void *) != 8 || sizeof(struct vmm_npipe_srv) == 16, "vmm_npipe_srv != ring::Srv");
/* wineserver (srv.rs): wanted: the switches in the server's environment; eligible: byte mode, both ends
 * synchronous and not alertable, blocking, byte read mode; cap: the data area for the quotas; size: the shm
 * object's bytes for cap (0: bad cap); init: 0, or -1 (s has no ring then); quota_c: the client end's
 * buffer_size (it reads direction 0), quota_s the server end's. closed: end 0 (server) or 1 (client) went away;
 * disconnect: FSCTL_PIPE_DISCONNECT; owns: 1 while the ring owns the data (demote before serving any). */
int32_t vmm_npipe_srv_wanted(void);
int32_t vmm_npipe_srv_eligible(uint32_t message_mode, uint32_t flags_s, uint32_t flags_c, uint32_t opts_s, uint32_t opts_c);
uint32_t vmm_npipe_srv_cap(uint32_t insize, uint32_t outsize);
uint64_t vmm_npipe_srv_size(uint32_t cap);
int32_t vmm_npipe_srv_init(struct vmm_npipe_srv *s, uint8_t *map, uint32_t cap, uint32_t opts_s, uint32_t opts_c,
                           uint32_t quota_c, uint32_t quota_s, uint32_t generation);
void vmm_npipe_srv_closed(const struct vmm_npipe_srv *s, uint32_t end);
void vmm_npipe_srv_disconnect(struct vmm_npipe_srv *s);
int32_t vmm_npipe_srv_owns(const struct vmm_npipe_srv *s);
/* direction dir's unread bytes in the ring (0 when it owns none), clamped to the server's capacity */
uint64_t vmm_npipe_srv_avail(const struct vmm_npipe_srv *s, uint32_t dir);
/* demote (lock-free, never waits; returns 0): the data is Wine's from now on; emit is called once for every
 * direction with unread bytes, a then b, oldest first, and copies them before it returns. dir 0: the server
 * end wrote them, the client end reads them; dir 1: the other way. */
typedef void (*vmm_npipe_emit_fn)(void *ctx, uint32_t dir, const uint8_t *a, uint64_t alen, const uint8_t *b,
                                  uint64_t blen);
uint32_t vmm_npipe_srv_demote(struct vmm_npipe_srv *s, void *ctx, vmm_npipe_emit_fn emit);
/* ntdll (client.rs NpipeHost), registered once at start next to vmm_sync_port_init. ring: vmm_npipe_ring op (0 get,
 * 1 promote, 2 demote) on handle; NTSTATUS; kind 0 no ring, 1 no ring and not eligible, 2 ring: the shm object
 * was received and mapped read-write, vmm_npipe_srv_size(cap) bytes at addr; end 0 server end, 1 client end.
 * check: virtual_check_buffer_for_read (write 0) or _for_write (1), 1 when the whole range is accessible. */
struct vmm_npipe_host
{
    uint32_t size;
    uint32_t (*ring)(uint64_t handle, uint32_t op, uint32_t *kind, uint32_t *end, uint32_t *cap, uint64_t *addr);
    int32_t (*check)(const void *ptr, uint64_t size, int32_t write);
};
void vmm_npipe_init(const struct vmm_npipe_host *host);

/* Registers the host table; 1 when K3 is on (msync), else 0 (no local objects are made). */
int32_t vmm_sync_init(const struct vmm_sync_host *host);
uint32_t vmm_sync_close(uint64_t h);
uint32_t vmm_sync_dup(uint64_t src, uint32_t same_process, uint64_t *dst, uint32_t access, uint32_t attributes, uint32_t options, uint64_t *fwd);
/* The server handle of a local handle (promoting it): wine_server_obj_handle in ntdll's code. */
uint64_t vmm_sync_server_handle(uint64_t h);
uint32_t vmm_sync_set_handle_flags(uint64_t h, uint32_t inherit, uint32_t protect, uint64_t *fwd);
uint32_t vmm_sync_handle_flags(uint64_t h, uint8_t *out, uint64_t *fwd);
uint32_t vmm_sync_set_event(uint64_t h, int32_t *prev, uint64_t *fwd);
uint32_t vmm_sync_reset_event(uint64_t h, int32_t *prev, uint64_t *fwd);
uint32_t vmm_sync_pulse_event(uint64_t h, int32_t *prev, uint64_t *fwd);
uint32_t vmm_sync_query_event(uint64_t h, uint32_t *info, uint32_t *ret_len, uint64_t *fwd);
uint32_t vmm_sync_release_semaphore(uint64_t h, uint32_t count, int32_t *prev, uint64_t *fwd);
uint32_t vmm_sync_query_semaphore(uint64_t h, int32_t *info, uint32_t *ret_len, uint64_t *fwd);
uint32_t vmm_sync_release_mutant(uint64_t h, int32_t *prev, uint64_t *fwd);
uint32_t vmm_sync_query_mutant(uint64_t h, uint8_t *info, uint32_t *ret_len, uint64_t *fwd);
uint32_t vmm_sync_set_timer(uint64_t h, const int64_t *when, const void *callback, uint32_t resume, int32_t period, uint8_t *state, uint64_t *fwd);
uint32_t vmm_sync_cancel_timer(uint64_t h, uint8_t *state, uint64_t *fwd);
uint32_t vmm_sync_query_timer(uint64_t h, uint8_t *info, uint32_t *ret_len, uint64_t *fwd);
/* A wait with a local handle in it; VMM_SYNC_FORWARD: Wine waits on the `count` handles in fwd. */
uint32_t vmm_sync_wait(uint32_t count, const uint64_t *handles, uint32_t wait_all, uint32_t alertable, const int64_t *timeout, uint64_t *fwd);
uint32_t vmm_sync_signal_and_wait(uint64_t signal, uint64_t wait_h, uint32_t alertable, const int64_t *timeout, uint64_t *fwd);
/* NtDelayExecution (all callers); VMM_SYNC_FORWARD: Wine's own. */
uint32_t vmm_sync_delay(uint32_t alertable, const int64_t *timeout);
/* vmmate idle tick: ntdll's hooks around every blocking sleep in vmmate-nt (null: none) */
void vmm_nt_set_idle_hooks(void (*enter)(void), void (*leave)(void));
/* From Wine's SIGUSR1/SIGQUIT handlers: 1 = deferred (the thread is inside the dispatcher lock). */
int32_t vmm_sync_defer_signal(int32_t sig);
/* created, promoted, live, waits, blocked, mixed, alertable */
void vmm_sync_stats(uint64_t *out);
/* The calling thread parks for good in its SIGQUIT handler while the process exits (patch 0068):
 * release its K3 state (owned mutexes abandoned, its wait block) as its thread exit would. */
void vmm_sync_thread_gone(void);
/* Patch 0075: the local handles a child created with inheritance gets, as (V << 32) | S (V the local
 * value, S its promoted server handle); the count, at most cap. */
uint32_t vmm_sync_inherit_aliases(uint64_t *out, uint32_t cap);
/* User APCs between this process's threads (patch 0072, sync/apc.rs). NtQueueApcThreadEx2 without
 * a reserve object or flags: STATUS_SUCCESS when queued in the target's ring, VMM_SYNC_FORWARD for
 * the wineserver. */
uint32_t vmm_sync_queue_apc(uint64_t thread, uint64_t func, uint64_t a1, uint64_t a2, uint64_t a3);
/* server_select with SELECT_ALERTABLE: op 0 = no objects, 1 = a wait, 2 = other. Returns 0 (go to
 * the server), 1 (out = func, arg1..3: return STATUS_USER_APC), 2 (return STATUS_TIMEOUT), 3 (go to
 * the server, then vmm_sync_apc_leave). */
uint32_t vmm_sync_apc_enter(uint32_t op, int64_t abs_timeout, uint64_t *out);
void vmm_sync_apc_leave(void);
/* The calling thread has APCs in its ring (msync's alertable waits). */
uint32_t vmm_sync_apc_pending(void);
/* queued here, queued through the server, taken from a ring, checks answered without a request */
void vmm_sync_apc_stats(uint64_t *out);
/* Completion ports and keyed events (patch 0080). A local port or keyed event is served here;
 * VMM_SYNC_FORWARD: Wine's call on *fwd (promoted; for a keyed event *fwd may be the handle itself,
 * 0 included, when K3 does not serve keyed events). io is an IO_STATUS_BLOCK, info an array of
 * FILE_IO_COMPLETION_INFORMATION. */
uint32_t vmm_sync_set_io_completion(uint64_t h, uint64_t key, uint64_t value, uint32_t status, uint64_t info, uint64_t *fwd);
uint32_t vmm_sync_remove_io_completion(uint64_t h, uint64_t *key, uint64_t *value, void *io, const int64_t *timeout, uint64_t *fwd);
uint32_t vmm_sync_remove_io_completion_ex(uint64_t h, void *info, uint32_t count, uint32_t *written, const int64_t *timeout, uint32_t alertable, uint64_t *fwd);
uint32_t vmm_sync_query_io_completion(uint64_t h, uint32_t *depth, uint64_t *fwd);
uint32_t vmm_sync_keyed(uint64_t h, uint64_t key, uint32_t release, uint32_t alertable, const int64_t *timeout, uint64_t *fwd);
/* posted, removed, removals that waited, keyed operations here, keyed operations that blocked */
void vmm_sync_port_stats(uint64_t *out);

/* Winsock on Darwin sockets (engine patch 0113 ("winsock"), crates/vmmate-nt/src/net/).
 * vmm_sock_getopt/vmm_sock_setopt: the option with Windows' value semantics (booleans 0/1, IPv4 byte
 * values, IPv6/TCP values longer than an int, IP_BOUND_IF byte order, TCP_KEEPCNT <= 255); return 0,
 * an errno, or VMM_SOCK_NOT_HANDLED (make the plain system call; also when sock_opts is off). */
#define VMM_SOCK_NOT_HANDLED (-2)
int32_t vmm_sock_getopt(int32_t fd, int32_t level, int32_t opt, uint8_t *out, uint32_t out_size, uint32_t *len);
int32_t vmm_sock_setopt(int32_t fd, int32_t level, int32_t opt, const uint8_t *val, uint32_t size);
/* a loopback-namespace (AF_UNIX) socket standing for an IP socket of family v6 (1: IPv6) and type stream (1: TCP),
 * whose IP/IPv6/TCP option values the wineserver keeps: get answers from the stored value (when
 * found) or Darwin's default for such an IP socket, set gives the value to store in *store; both return 0, an
 * errno (an option such a socket refuses, a value out of range), or VMM_SOCK_NOT_HANDLED (not an int option) */
int32_t vmm_sock_ns_getopt(int32_t v6, int32_t stream, int32_t level, int32_t opt, int32_t found, uint32_t stored,
                           uint8_t *out, uint32_t out_size, uint32_t *len);
int32_t vmm_sock_ns_setopt(int32_t v6, int32_t stream, int32_t level, int32_t opt, const uint8_t *val, uint32_t size,
                           uint32_t *store);
/* a received IPv4 control message Darwin labels IP_RECVTTL/IP_RECVTOS: 1 with Windows' type and int value */
int32_t vmm_sock_cmsg_int(int32_t level, int32_t ty, const uint8_t *data, uint32_t len, uint32_t *ws_type, uint32_t *value);
/* wineserver: revents from poll() on fd asked for events, with POLLPRI added when an urgent byte waits
 * (Darwin's poll() never reports it) */
int32_t vmm_sock_pollpri(int32_t fd, int32_t events, int32_t revents);
/* wineserver: an EVFILT_EXCEPT event for fd means urgent data for the program (1); Darwin also fires it for
 * ordinary data and at end of file, and keeps the mark after the byte was read */
int32_t vmm_sock_except_event(int32_t fd, uint32_t flags, uint32_t fflags);
/* wineserver: it let a recv(MSG_OOB) on fd go ahead (taken 1) */
void vmm_sock_oob_taken(int32_t fd, int32_t taken);
/* ntdll: 1 when sock_opts routes to Rust (IP_UNICAST_IF as IP_BOUND_IF needs it) */
int32_t vmm_sock_opts_on(void);
/* wineserver init_socket, before socket(): Windows' error (WSAESOCKTNOSUPPORT for an unknown non-zero type,
 * WSAEPROTONOSUPPORT for an IP stream socket other than TCP or an IP datagram socket other than UDP/ICMP) or 0 (engine patch 0125 ("wsasocket-errors")) */
uint32_t vmm_sock_create_check(int32_t family, int32_t ty, int32_t protocol, int32_t known_type);
/* wineserver, bind() failed with err on a Unix family / IPv6 scope id: the errno to map (EADDRNOTAVAIL for an
 * IPv6 scope id naming no interface, where Darwin says EINVAL) */
int32_t vmm_sock_bind_errno(int32_t family, uint32_t scope_id, int32_t err);
/* wineserver: 1 when the PF_ROUTE messages read into buf announce an address added or removed */
int32_t vmm_route_addr_change(const uint8_t *buf, uint32_t len);

/* SystemHandleInformation / SystemExtendedHandleInformation (engine patch 0114 ("handles")): this process's local
 * handles, 4 u32 per entry (value, access, OBJ_INHERIT|OBJ_PROTECT_CLOSE attributes, server type index);
 * fills up to max entries and returns the total */
uint32_t vmm_local_handle_list(uint32_t *out, uint32_t max);

/* K6, the host fault rules (docs/designs/k6-threads-signals.md, crates/vmmate-nt/src/fault; engine patch arm64ec/0014):
 * ntdll.so's arm64 signal handlers and virtual_handle_fault ask a rule for each verdict and carry it out. */
/* whose rules: 0 Wine's, 1 Rust's, 2 both (Wine's verdict used, differences logged); VMMATE_NT_FAULT */
uint32_t vmm_fault_mode(void);
/* ExceptionInformation[0] (0 read, 1 write, 8 execute) of a fault with host ESR esr */
uint32_t vmm_fault_access(uint64_t esr);
/* inputs of vmm_fault_mem beside the page's VPROT_* */
#define VMM_FI_HOST_WX   1   /* the host refuses W+X pages: W^X flips apply */
#define VMM_FI_GUEST     2   /* the page is part of a guest (x86) view */
#define VMM_FI_SIGSTACK  4   /* the handler runs on the signal stack */
#define VMM_FI_WRITE_EXC 8   /* writes to executable memory raise STATUS_IN_PAGE_ERROR on this thread */
#define VMM_FI_VM_4K     16  /* per-4 KiB guard and write-watch state in the Rust VM */
/* verdicts (low byte) */
#define VMM_FAULT_VIOLATION     0
#define VMM_FAULT_WX_TO_RX      1
#define VMM_FAULT_WX_TO_RW      2
#define VMM_FAULT_GUARD         3
#define VMM_FAULT_EXEC_WRITE    4
#define VMM_FAULT_WATCH_VM4K    5
#define VMM_FAULT_WATCH         6
#define VMM_FAULT_WRITE_RECHECK 7
#define VMM_FAULT_LIVELOCK      0x100  /* the W^X rule gave up at this fault (message written) */
/* the memory-fault verdict: vprot of the host page, err the access kind, inp VMM_FI_*; ll = the thread's three
 * live-lock words (last page, last pc, repeats) or NULL */
uint32_t vmm_fault_mem(uint32_t vprot, uint32_t err, uint32_t inp, uint64_t page, uint64_t pc, uint64_t *ll);
/* OPT-PLAT-RT wwblock (VMMATE_NT_ON=wwblock): 1 when a 4 KiB write-watch fault should clear the watch of its whole
 * 16 KiB block (the process takes more than 2 k such faults a second), else 0. Under the virtual mutex. */
int32_t vmm_ww_block(void);
/* the pages of the block to clear: vps byte i = VPROT_* of 4 KiB page i (0 outside the view), fault = the faulting
 * page's index; bit i set = clear page i's watch */
uint32_t vmm_ww_block_mask(uint32_t vps, uint32_t fault);
/* a SIGTRAP's exception: code | nparams << 32 | VMM_TRAP_* << 40 (reads the instruction at pc in AArch64 state) */
#define VMM_TRAP_SKIP           1  /* context pc + 4 (__debugbreak) */
#define VMM_TRAP_NONCONTINUABLE 2
#define VMM_TRAP_INFO0_X0       4  /* ExceptionInformation[0] = x0 (__fastfail) */
#define VMM_TRAP_RAISE_NOW      8  /* NtRaiseException at once (__fastfail) */
uint64_t vmm_fault_trap(int32_t si_code, uint64_t pc, uint64_t pstate);
/* a SIGILL: 0 raise, 1 + N emulate mrs xN, CurrentEL (xN = 0 unless N = 31, pc + 4) */
uint32_t vmm_fault_ill(uint64_t pc, uint64_t pstate);
/* verify mode: Wine's and Rust's verdicts for rule kind (0 access, 1 memory, 2 trap, 3 illegal, 4 dispatch, 5 suspend,
 * 6 context) differ */
void vmm_fault_mismatch(uint32_t kind, uint64_t wine, uint64_t rust);

/* K6 slice 2 (crates/vmmate-nt/src/fault/dispatch.rs): the stage order of the SIGSEGV/SIGBUS, SIGILL, SIGTRAP and
 * SIGFPE handlers. VMMATE_NT_FAULT=1: the handler fills vmm_fault_in and calls vmm_fault_dispatch, which runs the
 * stages through the callbacks; verify: Wine's own order runs, recording each stage (vmm_fault_trace_begin/_end),
 * and vmm_fault_replay compares the dispatcher with it before the exception is raised. rec = EXCEPTION_RECORD *. */
struct vmm_fault_in
{
    int32_t sig;
    int32_t si_code;
    uint64_t addr;     /* si_addr */
    uint64_t pc;
    uint64_t pstate;
    uint64_t esr;
    uint64_t x0;
};
#define VMM_FSTAGE_EMU_FIRST      1  /* emulator hook, WINE_EMU_FAULT_FIRST (rec NULL): 1 handled */
#define VMM_FSTAGE_HANDLE_FAULT   2  /* virtual_handle_fault: its status, 0 resolved */
#define VMM_FSTAGE_EMU_UNRESOLVED 3  /* emulator hook, WINE_EMU_FAULT_UNRESOLVED: 1 handled */
#define VMM_FSTAGE_SYSCALL_FAULT  4  /* handle_syscall_fault: 1 handled */
#define VMM_FSTAGE_FOREIGN        5  /* foreign_thread_fault: 1 handled */
#define VMM_FSTAGE_RAISE          6  /* setup_exception */
#define VMM_FSTAGE_RAISE_TRAP     7  /* save the context, VMM_TRAP_* flags (result), raise */
#define VMM_FSTAGE_EMULATE_MRS    8  /* mrs xN, CurrentEL: xN = 0 (N result; 31 xzr), pc + 4 */
struct vmm_fault_ops
{
    uint32_t size;
    uint32_t (*emulator)(void *cx, void *rec, uint32_t stage);  /* stage WINE_EMU_FAULT_* */
    uint32_t (*handle_fault)(void *cx, void *rec);
    uint32_t (*syscall_fault)(void *cx, void *rec);
    uint32_t (*foreign)(void *cx, void *rec);
    void (*raise)(void *cx, void *rec);
    void (*raise_trap)(void *cx, void *rec, uint32_t flags);
    void (*emulate_mrs)(void *cx, uint32_t reg);
};
void vmm_fault_dispatch(const struct vmm_fault_in *f, const struct vmm_fault_ops *ops, void *cx);
struct vmm_fault_fp { uint32_t code, flags, nparams, pad; uint64_t address, info[3]; };
struct vmm_fault_event { uint32_t stage, result; struct vmm_fault_fp before, after; };
#define VMM_FAULT_TRACE_EVENTS 8
struct vmm_fault_trace { uint32_t n, pad; struct vmm_fault_event ev[VMM_FAULT_TRACE_EVENTS]; };
uint32_t vmm_fault_trace_begin(struct vmm_fault_trace *t, uint32_t stage, const void *rec);
void vmm_fault_trace_end(struct vmm_fault_trace *t, uint32_t slot, uint32_t result, const void *rec);
/* 0 the dispatcher calls the recorded stages with the same records, else 1 + the first differing stage (logged) */
uint32_t vmm_fault_replay(const struct vmm_fault_in *f, const struct vmm_fault_trace *t);

/* K6 slice 4 (crates/vmmate-nt/src/fault/suspend.rs): the order of the SIGUSR1 (suspend) and SIGQUIT (exit)
 * handlers: the emulator's suspend hook (it may run the rest itself through its continuation), K3's deferral, then
 * SIGUSR1: context in or out of a syscall + wait_suspend; SIGQUIT: exit park, user-mode abort, abort_thread.
 * VMMATE_NT_SUSPEND=1: vmm_suspend_dispatch (the hook's continuation runs vmm_suspend_rest); verify: Wine's order
 * records each stage (vmm_suspend_trace/_end) and vmm_suspend_replay compares (partial: before a stage that never
 * returns). Mismatch kind 5 (suspend). */
uint32_t vmm_suspend_mode(void);
#define VMM_SSTAGE_EMU          1  /* the emulator's suspend hook: 1 handled */
#define VMM_SSTAGE_CONT         2  /* the hook ran the rest (its continuation) */
#define VMM_SSTAGE_K3_DEFER     3  /* vmm_sync_defer_signal: 1 deferred */
#define VMM_SSTAGE_IN_SYSCALL   4  /* is_inside_syscall: 1 inside */
#define VMM_SSTAGE_WAIT_SYSCALL 5  /* NtGetContextThread, wait_suspend, NtSetContextThread */
#define VMM_SSTAGE_WAIT_USER    6  /* save_context, wait_suspend, restore_context */
#define VMM_SSTAGE_EXIT_PARK    7  /* patch 0068's park */
#define VMM_SSTAGE_ABORT_USER   8  /* user_mode_abort_thread (never returns) */
#define VMM_SSTAGE_ABORT        9  /* abort_thread (never returns) */
struct vmm_suspend_ops
{
    uint32_t size;
    uint32_t (*emulator)(void *cx);
    uint32_t (*k3_defer)(void *cx);
    uint32_t (*in_syscall)(void *cx);
    void (*wait_syscall)(void *cx);
    void (*wait_user)(void *cx);
    void (*exit_park)(void *cx);
    void (*abort_user)(void *cx);
    void (*abort)(void *cx);
};
void vmm_suspend_dispatch(int32_t sig, const struct vmm_suspend_ops *ops, void *cx);
void vmm_suspend_rest(int32_t sig, const struct vmm_suspend_ops *ops, void *cx);
struct vmm_suspend_event { uint32_t stage, result; };
#define VMM_SUSPEND_TRACE_EVENTS 12
struct vmm_suspend_trace { uint32_t n, checked; struct vmm_suspend_event ev[VMM_SUSPEND_TRACE_EVENTS]; };
uint32_t vmm_suspend_trace(struct vmm_suspend_trace *t, uint32_t stage);
void vmm_suspend_trace_end(struct vmm_suspend_trace *t, uint32_t slot, uint32_t result);

/* J1 (crates/vmmate-nt/src/fault/vmsig.rs, docs/designs/j1-vm-sigmask.md, engine patch arm64ec/0092): virtual_mutex
 * holds without pthread_sigmask. vmm_vm_sig_init (virtual_init, once): 1 = the holds skip the mask and call enter
 * before every lock and leave after every unlock (VMMATE_RUST_VM_SIGDEFER=0: 0, Wine's mask). vmm_vm_sig_defer, first
 * in the SIGUSR1, SIGUSR2 and SIGINT handlers: 1 = inside a hold, recorded and raised again by the outermost leave.
 * All but init are async-signal-safe. */
int32_t vmm_vm_sig_init(void);
void vmm_vm_sig_enter(void);
void vmm_vm_sig_leave(void);
int32_t vmm_vm_sig_defer(int32_t sig);
/* ntdll_set_exception_jmp_buf with a buffer: the depth a fault caught by it goes back to (K8d's vmm_held_jmp);
 * handle_syscall_fault: the depth goes back to that mark, or to 0 with to_user, raising what is pending at 0 */
void vmm_vm_sig_mark(void);
void vmm_vm_sig_fault(int32_t to_user);

/* crates/vmmate-nt/src/fault/settle.rs: NtSuspendThread returns once the target has stopped.
 * vmm_suspend_wait_ms: the budget (VMMATE_NT_SUSPEND_WAIT=1, VMMATE_NT_SUSPEND_WAIT_MS), 0 off: ntdll asks the server
 * for no handle. wineserver's suspend_thread replies with a SYNCHRONIZE handle to the sync event of the target's pending
 * context (never the context object, which get_thread_context accepts) only when vmm_suspend_wait_wanted(VMM_SWANT_*)
 * is 1; ntdll then calls vmm_suspend_settle, which waits at most the budget (a timeout or a failed wait returns anyway,
 * counted and logged) and closes the handle on every path. The flags, results and struct vmm_settle_ops are checked
 * against settle.rs by settle::tests (header_flags_match, settle_ops_match). */
uint32_t vmm_suspend_wait_ms(void);
#define VMM_SWANT_SELF        1   /* the caller suspends itself */
#define VMM_SWANT_PENDING     2   /* the target's context object is still pending */
#define VMM_SWANT_STARTED     4   /* the target has a host thread (unix_tid set) */
#define VMM_SWANT_INIT_DONE   8   /* its process finished initialising (stop_thread signalled it) */
int32_t vmm_suspend_wait_wanted(uint32_t flags);

/* OPT-PLAT-RT item 1 (crates/vmmate-nt/src/fault/lsus.rs, docs/designs/k6-threads-signals.md §13): in-process
 * SuspendThread diagnostic path. Wine's server path is the authoritative default:
 * `suspfast` requires an explicit case-sensitive `VMMATE_NT_ON=suspfast` (no wildcards) plus
 * `NtQueryInformationThread` installed at table 0 without `F_FALLBACK`. When off, `vmm_lsus_set_ops` returns 1
 * (xtajit `ACTIVE` stays false, no `lsus:` stats row, no local hold ops called; thread registration/teardown and
 * SIGQUIT owner invalidation still run) and all entries return 0. In opt-in mode, ntdll calls xtajit's
 * `struct vmm_lsus_ops` (refused without `serial_tid`); unmirrored aliases (`index >= 16384`) and cross-process
 * handles cannot observe or release local holds (no post-server-success TBI repair), M-1/L-1 transient retry /
 * undercount stay diagnostic-only, and no performance claim is made. Return codes: 0 = Wine's server path
 * (`vmm_lsus_resume` short-circuits to 0 when `LIVE_HOLDS == 0`, M-2); `vmm_lsus_suspend`: 1 held, 2 learn via
 * `vmm_lsus_learn`, 3 `STATUS_SUSPEND_COUNT_EXCEEDED`; `vmm_lsus_resume`: 1 released (`*count` unaligned-safe, L-2),
 * 2 `STATUS_RETRY` (`*count`/holds untouched). Layouts checked against lsus.rs (size 792, v at 272). */
struct vmm_lsus_ec
{
    uint64_t x[29], fp, lr, sp, pc;
    uint32_t cpsr, pad;
    uint64_t v[32][2];
    uint32_t fpsr, fpcr;
};
struct vmm_lsus_ops;
int32_t vmm_lsus_set_ops(const struct vmm_lsus_ops *ops);
uint32_t vmm_lsus_on(void);
int32_t vmm_lsus_suspend(uint32_t handle, uint32_t *count);
int32_t vmm_lsus_learn(uint32_t handle, uint64_t teb);
int32_t vmm_lsus_resume(uint32_t handle, uint32_t *count);
int32_t vmm_lsus_get_ec(uint32_t handle, uint32_t access, struct vmm_lsus_ec *out);
int32_t vmm_lsus_set_ec(uint32_t handle, const struct vmm_lsus_ec *v);
int32_t vmm_lsus_get_i386(uint32_t handle, uint8_t *out, uint32_t size);
int32_t vmm_lsus_set_i386(uint32_t handle, const uint8_t *ctx, uint32_t size);
#define VMM_SETTLE_SETTLED   0
#define VMM_SETTLE_TIMED_OUT 1
#define VMM_SETTLE_FAILED    2
struct vmm_settle_ops
{
    uint32_t size;
    uint32_t (*wait)(void *cx, uint32_t handle, int64_t timeout);  /* NtWaitForSingleObject, relative timeout */
    void (*close)(void *cx, uint32_t handle);                      /* NtClose */
};
uint32_t vmm_suspend_settle(uint32_t handle, const struct vmm_settle_ops *ops, void *cx);
uint32_t vmm_suspend_replay(int32_t sig, struct vmm_suspend_trace *t, uint32_t partial);

/* K6e (crates/vmmate-nt/src/fault/kapc.rs): from SIGUSR1 inside a system call, 1 when no interrupted frame (pc,
 * lr, the frame records from fp up to the syscall frame, [lo, hi) the kernel stack) holds a lock a system APC takes
 * (K6h: a deny list: libsystem_malloc, libsystem_c, libsystem_info, libdyld, dyld, libobjc, libsystem_pthread above
 * anything but a kernel trap), so system APCs may run in the handler; 0: wait out the suspension without them
 * (wait_suspend_no_kapc) and run them when the call returns. Always 1 with VMMATE_NT_KAPC=0 or VMMATE_NT=0,
 * always 0 with VMMATE_NT_KAPC=all (probes). vmm_kapc_stats: in place, deferred, deferred for a chain deeper than
 * 128 records, in place in a wait's window, waits that polled again (5 values). */
uint32_t vmm_kapc_safe(uint64_t pc, uint64_t lr, uint64_t fp, uint64_t lo, uint64_t hi);
void vmm_kapc_stats(uint64_t *out);
/* K6f: ntdll's poll for deferred system APCs (vmm_kapc_poll), which K3's thread waits call before they block;
 * set at the first deferral (null clears it). vmm_kapc_wait_begin/end bracket ntdll's own blocking waits
 * (msync's ulock waits) right around the call, after the idle hook: begin polls a deferral that came since the
 * thread's last poll and opens the wait's window (a SIGUSR1 in it runs the system APCs in place); end closes it
 * with begin's value. */
void vmm_kapc_set_poll(void (*poll)(void));
size_t vmm_kapc_wait_begin(void);
void vmm_kapc_wait_end(size_t prev);

/* K6d (crates/vmmate-nt/src/fault/context.rs): ntdll.so's thread context views context_to_server and
 * context_from_server (dlls/ntdll/unix/thread.c; i386, AMD64, ARM and ARM64 contexts, CONTEXT_EX/XSTATE) in Rust.
 * VMMATE_NT_CONTEXT=1: the Rust conversions; verify: Wine's run and the Rust ones on a copy (vmm_context_span
 * bytes of the context, 0 = no comparison), vmm_context_check compares: a difference is mismatch kind 6 (context).
 * to/from are struct context_data *; the status is an NTSTATUS. */
uint32_t vmm_context_mode(void);
uint32_t vmm_context_to_server(void *to, uint32_t to_machine, const void *src, uint32_t from_machine);
uint32_t vmm_context_from_server(void *dst, const void *from, uint32_t machine);
size_t vmm_context_span(const void *ctx, uint32_t machine);
uint32_t vmm_context_check(uint32_t dir, uint32_t wst, uint32_t rst, const void *wine, const void *rust, size_t len);
/* K6e: verify comparisons that did not happen are counted (vmm_context_skips: no span, span over the caller's copy
 * buffer) and the first 8 per process logged; vmm_context_skip_big reports the second kind */
void vmm_context_skip_big(size_t span, uint32_t machine);
void vmm_context_skips(uint64_t *out);

/* winemac.drv (engine patch 0204 "winemac-app-name"): the name of this process's program for the Dock and menu bar
 * (version resource FileDescription, else ProductName, else the executable's file name without extension) into
 * out (UTF-8, NUL-terminated); returns its length, 0 for none. base: the main image (PEB ImageBaseAddress, read
 * only through the kernel); path/path_len: its path in UTF-16 code units, the fallback */
uint32_t vmm_app_display_name(size_t base, const uint16_t *path, uint32_t path_len, uint8_t *out, uint32_t out_size);
/* winemac.drv (lane patch 0003, appnap.rs): the NSActivityOptions to hold for state (1 agent, 2 fullscreen,
 * 4 hidden, 8 EnableAppNap); 0 = none */
uint64_t vmm_appnap_options(uint32_t state);
/* memory status on macOS (memstatus.rs, lane patch 0002): get_performance_info takes these bytes when it
 * returns 1 (available = free + inactive + purgeable, only free under memory pressure; swap reported as a
 * pagefile of at least the RAM size) */
struct vmm_memstatus
{
    uint64_t total_phys;
    uint64_t avail_phys;
    uint64_t total_swap;
    uint64_t avail_swap;
};
int32_t vmm_nt_memstatus(struct vmm_memstatus *out);

/* pecores (crates/vmmate-nt/src/cpus.rs, docs/designs/pecores.md; opt-in VMMATE_NT_ON=pecores): hybrid cores.
 * Windows numbers the fastest level first: vmm_cpu_current is the calling thread's processor in
 * that numbering (pthread_cpu_number_np mapped; the host number when off). vmm_pe_on: 1 when on and the host is hybrid.
 * vmm_cpu_topology: up to max entries, returns the count (0 = off: keep Wine's tables). The thread entries change the
 * calling thread's QoS class only; call them when the handle names the current thread. */
struct vmm_cpu
{
    uint8_t efficiency_class; /* Windows EfficiencyClass, higher = faster */
    uint8_t level;            /* hw.perflevel index, 0 = fastest */
    uint8_t cluster;          /* L2 cluster index */
    uint8_t reserved;
    uint32_t l1i, l1d, l2;    /* bytes */
};
uint32_t vmm_pe_on(void);
uint32_t vmm_cpu_topology(struct vmm_cpu *out, uint32_t max);
uint32_t vmm_cpu_current(void);
uint32_t vmm_cpu_win_index(uint32_t host); /* host CPU number -> Windows logical processor */
void vmm_pe_thread_affinity(uint64_t mask);
uint32_t vmm_pe_thread_cpu_sets(const uint32_t *ids, uint32_t count); /* NTSTATUS */
void vmm_pe_thread_throttle(uint32_t control, uint32_t state);
uint32_t vmm_pe_thread_qos(void);
/* pecores-qos (docs/designs/pecores.md "Priorities as QoS"): with vmm_pe_prio_on, a thread maps its own effective
 * Windows priority (ThreadBasicInformation.Priority, with the epoch read before the query) to a QoS class and
 * relative priority (15 and up stay with the server's Mach policies); vmm_pe_prio_changed when the process class or
 * another process-wide input changed (each thread re-reads at its next wait when vmm_pe_thread_stale);
 * vmm_pe_prio_other(tid) when another thread of the process got a new priority (at the waits that find
 * the thread stale, vmm_pe_prio_local(tid) returns 1 when only other threads changed, with no query);
 * vmm_pe_process_init before init_first_thread gives a task without a role TASK_DEFAULT_APPLICATION (returns the
 * role; -2 = off). The server drops Wine's legacy policies only for app-role tasks and priorities below 15. */
uint32_t vmm_pe_prio_on(void);
uint32_t vmm_pe_prio_epoch(void);
void vmm_pe_prio_changed(void);
void vmm_pe_prio_other(uint32_t tid);
uint32_t vmm_pe_prio_local(uint32_t tid);
uint32_t vmm_pe_thread_stale(void);
void vmm_pe_thread_priority(int32_t priority, uint32_t epoch, uint32_t tid);
/* Local priority mapping (VMMATE_NT_OFF=prio_local; VMMATE_NT_ON=prio_verify also queries and counts disagreements): a
 * ThreadPriority / ThreadBasePriority set on GetCurrentThread() calls vmm_pe_prio_self_begin(class, value) before
 * its request and, after it succeeded, vmm_pe_prio_self_set(tid): 1 = mapped with no query. A thread start calls
 * vmm_pe_prio_start(tid, folded, suspended, poke) with the poke word it cleared: 1 = mapped with no query. On 0 the
 * caller queries (vmm_prio_refresh). */
void vmm_pe_prio_self_begin(uint32_t kind, int32_t value);
uint32_t vmm_pe_prio_self_set(uint32_t tid);
uint32_t vmm_pe_prio_start(uint32_t tid, int32_t folded, int32_t suspended, int32_t poke);
/* RENDER-QOS (VMMATE_RENDER_QOS=1): libvmmate_display's present entries mark the presenting
 * thread (found with dlsym; no Wine caller): its class is lifted to USER_INITIATED 0 across priority re-applies. */
void vmm_pe_frame_thread(void);
/* pecores-mmcss (docs/designs/pecores.md "MMCSS"): avrt's ThreadVmmMmcss on the calling thread (req is a
 * struct vmm_mmcss_req, include/wine/vmm_mmcss.h; NTSTATUS, STATUS_NOT_IMPLEMENTED when off); CPU-set records:
 * per-thread (live threads of this process only, GetThreadSelectedCpuSets; STATUS_NO_MEMORY when the table is
 * full) and the process default; the record (and time-constraint slot) of an exiting thread is freed. */
uint32_t vmm_pe_mmcss(const void *req, int32_t priority, uint32_t epoch);
uint32_t vmm_pe_cpu_sets_store(uint32_t tid, const uint32_t *ids, uint32_t count, uint32_t own);
uint32_t vmm_pe_cpu_sets_query(uint32_t tid, uint32_t *out, uint32_t max, uint32_t *needed);
uint32_t vmm_pe_proc_cpu_sets_store(const uint32_t *ids, uint32_t count);
uint32_t vmm_pe_proc_cpu_sets_query(uint32_t *out, uint32_t max, uint32_t *needed);
void vmm_pe_thread_exit(uint32_t tid);
int32_t vmm_pe_process_init(void);
/* MC1 (docs/designs/pecores.md "MC1", VMMATE_CPU_TOPO=1): vmm_pe_topo_on is 1 when on (pecores on, host hybrid).
 * Affinity / EcoQoS on another live thread of this process (own 0) are recorded and mapped at its next wait; the
 * calling thread's own (own 1) map at once and drop such a record. vmm_pe_hints_drop frees a tid's records (it ended
 * between the store and the re-check). Process affinity / EcoQoS: every thread at its next wait. Never fail. */
uint32_t vmm_pe_topo_on(void);
void vmm_pe_affinity_store(uint32_t tid, uint64_t mask, uint32_t own);
void vmm_pe_throttle_store(uint32_t tid, uint32_t control, uint32_t state, uint32_t own);
void vmm_pe_hints_drop(uint32_t tid);
void vmm_pe_proc_affinity(uint64_t mask);
void vmm_pe_proc_throttle(uint32_t control, uint32_t state);
/* pecores-qos2 (review F2): a change made by another process (SetPriorityClass on a child, SetThreadPriority on a
 * foreign thread) cannot bump the target's epoch, so the server writes a nonzero int at this offset of the target
 * thread's 64-bit TEB (struct ntdll_thread_data.vmm_prio_poke; ntdll C_ASSERTs the offset) and the thread re-reads
 * its priority at its next wait, as for the epoch. */
#define VMM_TEB_PRIO_POKE 0x3e8

/* cpufeatures (crates/vmmate-nt src/cpus.rs, vmmate-cputopo src/arm.rs; opt-in VMMATE_NT_ON=cpufeatures, lane patch
 * "ntdll-arm64-cpu-features-from-rust"): the Windows ARM64 processor features of this Mac from hw.optional.arm.FEAT_*
 * (M1 features present when a sysctl is unreadable, newer ones only when it reads 1). Sets, never clears: features
 * (count BOOLEANs, KUSER_SHARED_DATA.ProcessorFeatures) and ext (2 words, the SystemProcessorFeaturesBitMapInformation
 * bitmap, PF 64..191); either may be NULL. Returns the number of features present, 0 when off (keep Wine's). */
uint32_t vmm_cpu_features(uint8_t *features, uint32_t count, uint64_t *ext);

/* perf-quickwins (engine patch 0242, docs/designs/perf-quickwins.md 1.1): ntdll's user-mode
 * RtlQueryPerformanceCounter on aarch64 / ARM64EC. 1 = the PE side may compute
 * (counter + *(uint64_t *)offset) * numer / divisor itself (libSystem's mach_continuous_time, scaled
 * as the Rust NtQueryPerformanceCounter scales it; a product that overflows takes the system call);
 * 0 = keep the system call (VMMATE_QPC_USER=0, VMMATE_NT=0, verify/count/trace modes, or a host
 * whose commpage does not reproduce mach_continuous_time). Shared by ntdll's PE and unix sides. */
struct vmm_qpc_user
{
    uint64_t counter;   /* 1 isb + CNTVCT_EL0, 2 CNTVCTSS_EL0, 3 ACNTVCT_EL0 (s3_4_c15_c10_6) */
    uint64_t offset;    /* address of the commpage's continuous-time offset */
    uint64_t numer;
    uint64_t divisor;   /* timebase denom * 100 */
};
int32_t vmm_nt_qpc_user(struct vmm_qpc_user *out);

/* acpi (crates/vmmate-nt/src/acpi.rs, engine patch 0244): one SystemFirmwareTableInformation request for the 'ACPI'
 * (FACP, APIC, SRAT, DSDT synthesised for ncpu processors) or 'FIRM' (no tables) provider. Returns the NTSTATUS
 * (STATUS_NOT_IMPLEMENTED: not served); *len = the table buffer length needed, also on STATUS_BUFFER_TOO_SMALL; out
 * is written only when it fits in cap. */
uint32_t vmm_acpi_query(uint32_t provider, uint32_t action, uint32_t id, uint32_t ncpu, uint8_t *out, uint32_t cap,
                        uint32_t *len);

/* msgq (docs/designs/inproc-msgqueue-afd.md §5, §5d; crates/vmmate-nt src/msgq/): a thread's posted messages from
 * threads of its process and its own timers live in the process. Server: VMMATE_NT_ON=msgq; struct vmm_msgq_srv is
 * the server's private state over the process's shm object (VMM_MSGQ_SIZE, server-created, one per process); an index
 * is an area, one per thread with a queue. Process: vmm_nt_msgq_mode 0 off (VMMATE_NT_OFF=msgq), 1 on, 2 verify
 * (VMMATE_NT_VERIFY=msgq); vmm_nt_msgq_state 0 ask, 1 active, 2 off. vmm_nt_msgq_check is win32u's window test, called
 * outside every lock: 0 no match, 1 match, 2 the message's window is gone. vmm_nt_msgq_wait answers count - 1 for the
 * local queue; VMM_MSGQ_FORWARD: detach (MWMO_WAITALL too): messages, timers and changed bits all go to the server, for
 * good, so the queue object tells the truth for Wine's wait. */
#define VMM_MSGQ_SIZE (16384 + 256 * 16384)
#define VMM_MSGQ_AREA_NODES 246
#define VMM_MSGQ_AREA_TIMERS 64
#define VMM_MSGQ_FORWARD 0xE1D00F0Du
#define VMM_MSGQ_FD_TAG 0x6d736751u  /* tags the object's descriptor, which has no handle */
struct vmm_msgq_srv;
#ifndef VMM_MSGQ_TYPES
#define VMM_MSGQ_TYPES  /* include/wine/vmm_msgq.h has the same, for win32u */
struct vmm_msgq_msg
{
    uint32_t win;
    uint32_t msg;
    uint64_t wparam;
    uint64_t lparam;
    uint32_t time;
    int32_t x;
    int32_t y;
    uint32_t poster;
};
struct vmm_msgq_timer
{
    uint32_t win;
    uint32_t msg;
    uint64_t id;
    uint64_t lparam;
    uint64_t left;  /* until it is due, in 100 ns units; 0: due now */
    uint32_t rate_ms;
    uint32_t pad;
};
typedef uint32_t (*vmm_msgq_check)( uint32_t filter_win, uint32_t msg_win );
#endif
int32_t vmm_msgq_srv_on(void);
struct vmm_msgq_srv *vmm_msgq_srv_new(uint8_t *map);
void vmm_msgq_srv_free(struct vmm_msgq_srv *t);
int32_t vmm_msgq_srv_alloc(struct vmm_msgq_srv *t, uint32_t tid, uint32_t posted, uint32_t timers, uint32_t *idx, uint32_t *gen);
void vmm_msgq_srv_release(struct vmm_msgq_srv *t, uint32_t idx);
void vmm_msgq_srv_posted(struct vmm_msgq_srv *t, uint32_t idx, uint32_t n);
void vmm_msgq_srv_timers(struct vmm_msgq_srv *t, uint32_t idx, uint32_t n);
int32_t vmm_msgq_srv_pending(struct vmm_msgq_srv *t, uint32_t idx, uint32_t wake_mask, uint32_t changed_mask);
int32_t vmm_msgq_srv_undrained(struct vmm_msgq_srv *t, uint32_t idx);
uint32_t vmm_msgq_srv_settle(struct vmm_msgq_srv *t, uint32_t idx, uint32_t changed);
uint32_t vmm_msgq_srv_detach_changed(struct vmm_msgq_srv *t, uint32_t idx, uint32_t changed, uint32_t added, int32_t list_empty);
uint64_t vmm_msgq_srv_access(struct vmm_msgq_srv *t, uint32_t idx);
uint32_t vmm_nt_msgq_mode(void);
uint32_t vmm_nt_msgq_state(void);
int32_t vmm_nt_msgq_table_begin(void);
int32_t vmm_nt_msgq_table_end(uint8_t *map);
void vmm_nt_msgq_bind(int32_t idx, uint32_t gen);
int32_t vmm_nt_msgq_can_post(uint32_t tid, uint32_t msg);
int32_t vmm_nt_msgq_post(uint32_t tid, uint32_t poster, uint32_t win, uint32_t msg, uint64_t wparam, uint64_t lparam, uint32_t time, int32_t x, int32_t y);
void vmm_nt_msgq_peek_begin(uint32_t clear, uint64_t access_time);
int32_t vmm_nt_msgq_peek(uint32_t win, uint32_t first, uint32_t last, vmm_msgq_check check, struct vmm_msgq_msg *out);
void vmm_nt_msgq_commit(int32_t remove);
void vmm_nt_msgq_note_server_first(void);
int32_t vmm_nt_msgq_timer(uint32_t win, uint32_t first, uint32_t last, int32_t remove, vmm_msgq_check check, struct vmm_msgq_msg *out);
int32_t vmm_nt_msgq_set_timer(uint32_t win, uint32_t msg, uint64_t id, uint32_t rate_ms, uint64_t lparam, uint64_t *out);
int32_t vmm_nt_msgq_kill_timer(uint32_t tid, uint32_t win, uint32_t msg, uint64_t id);
int32_t vmm_nt_msgq_update_timer(uint32_t tid, uint32_t win, uint32_t msg, uint64_t id, uint32_t rate_ms, uint64_t lparam);
void vmm_nt_msgq_bits(uint32_t clear, vmm_msgq_check check, uint32_t *wake_bits, uint32_t *changed_bits);
int32_t vmm_nt_msgq_signaled(uint32_t wake_mask, uint32_t changed_mask);
uint32_t vmm_nt_msgq_wait(uint32_t count, const uint64_t *handles, uint32_t alertable, const int64_t *timeout, uint32_t wake_mask, uint32_t changed_mask);
uint32_t vmm_nt_msgq_detach(struct vmm_msgq_msg *out, uint32_t max, struct vmm_msgq_timer *tout, uint32_t tmax, uint32_t *tcount, uint32_t *changed);
void vmm_nt_msgq_verified(int32_t same);
/* hitcache (crates/vmmate-nt src/msgq/hit.rs): window_from_point's children list kept in the process
 * under the server's window-tree stamp (msgq header, offset VMM_MSGQ_STAMP_OFF; 0 = off). Server: VMMATE_NT_ON=msgq,hitcache,
 * vmm_msgq_srv_wtree at every change a hit test reads, before that request's reply. Process: vmm_nt_msgq_hit_get answers
 * the count with the list in out, or -1 to ask the server; after a successful answer that fit, vmm_nt_msgq_hit_put with
 * the stamp hit_get wrote; kept = patch 0050's vmm_server_pending (non-zero: ask the server, counted as hit.kept).
 * VMMATE_NT_OFF=hitcache, VMMATE_NT_VERIFY=hitcache (always asks, compares). */
#define VMM_MSGQ_STAMP_OFF 64
void vmm_msgq_srv_wtree(void);
int32_t vmm_nt_msgq_hit_get(uint32_t parent, int32_t x, int32_t y, uint32_t dpi, uint32_t *out, uint32_t max, uint64_t *stamp_out, int32_t kept);
void vmm_nt_msgq_hit_put(uint64_t stamp, uint32_t parent, int32_t x, int32_t y, uint32_t dpi, const uint32_t *list, uint32_t n);

/* afdfast (docs/designs/inproc-msgqueue-afd.md §4, block A; crates/vmmate-nt src/net/afd.rs): a non-blocking
 * recv completes in the process while the server's word for the socket says FAST. The table is a 32 KiB shm
 * object per process (page 0 server-written: header line, then u32 gen:24|flags:8 per slot; page 1
 * process-written: u32 fast_reads per slot). Server: VMMATE_NT_ON=afdfast; vmm_afd_fast_flags packs the
 * decision over VMM_AFD_ST_* state bits; struct vmm_afd_srv is the server's private state (one reference per
 * holder; the last unref unmaps). Process: vmm_nt_afd_mode 0 off (VMMATE_NT_OFF=afdfast), 1 on, 2 verify;
 * recv_check returns the slot (>= 0) or a negative slow answer; VMM_AFD_ARG_* are the call's ineligible
 * arguments. vmm_nt_afd_ioctl (M0 a): kind 0 recvmsg, 1 sendmsg, 2 poll, 3 poll with zero timeout, 4 other. */
#define VMM_AFD_SIZE 32768
#define VMM_AFD_ST_NONBLOCKING 0x1
#define VMM_AFD_ST_MASK        0x2
#define VMM_AFD_ST_READQ       0x4
#define VMM_AFD_ST_WRITEQ      0x8
#define VMM_AFD_ST_POLL        0x10
#define VMM_AFD_ST_RD_SHUT     0x20
#define VMM_AFD_ST_RESET       0x40
#define VMM_AFD_ST_NEVER_CONN  0x80
#define VMM_AFD_ST_OOB         0x100
#define VMM_AFD_ST_COMPLETION  0x200
#define VMM_AFD_ST_DGRAM       0x400
#define VMM_AFD_ST_STREAM      0x800
#define VMM_AFD_ST_ICMP        0x1000
#define VMM_AFD_ST_UNINIT      0x2000
#define VMM_AFD_ARG_APC            0x1
#define VMM_AFD_ARG_NO_EVENT       0x2
#define VMM_AFD_ARG_NOT_SYNC_EVENT 0x4
#define VMM_AFD_ARG_FORCE_ASYNC    0x8
#define VMM_AFD_ARG_OOB            0x10
#define VMM_AFD_ARG_COUNT          0x20
struct vmm_afd_srv;
uint32_t vmm_afd_fast_flags(uint32_t state, int32_t on);
int32_t vmm_afd_srv_on(void);
struct vmm_afd_srv *vmm_afd_srv_new(uint8_t *map);
void vmm_afd_srv_ref(struct vmm_afd_srv *t);
void vmm_afd_srv_unref(struct vmm_afd_srv *t);
int32_t vmm_afd_srv_alloc(struct vmm_afd_srv *t, uint32_t *gen);
void vmm_afd_srv_release(struct vmm_afd_srv *t, uint32_t slot);
void vmm_afd_srv_publish(struct vmm_afd_srv *t, uint32_t slot, uint32_t flags);
uint32_t vmm_afd_srv_gen(struct vmm_afd_srv *t, uint32_t slot);
int32_t vmm_afd_srv_reads_moved(struct vmm_afd_srv *t, uint32_t slot);
uint32_t vmm_nt_afd_mode(void);
int32_t vmm_nt_afd_table_begin(void);
int32_t vmm_nt_afd_table_end(uint8_t *map);
uint64_t vmm_nt_afd_slot_begin(uint32_t handle);
void vmm_nt_afd_slot_end(uint32_t handle, uint64_t token, int32_t slot, uint32_t gen);
void vmm_nt_afd_forget(uint32_t handle);
int32_t vmm_nt_afd_recv_check(uint32_t handle, uint32_t args);
void vmm_nt_afd_recv_begin(uint32_t slot);
int32_t vmm_nt_afd_recv_end(uint32_t slot, uint32_t status);  /* 1: redo through the server (stream EAGAIN) */
int32_t vmm_nt_afd_verify(uint32_t handle, uint32_t status, int32_t nonblocking);
void vmm_nt_afd_ioctl(uint32_t kind);
/* M0 (b, c) (crates/vmmate-nt src/qstat.rs): why win32u's check_queue_bits went to the server (reason 0 local,
 * 1 kept requests (bits: 1 redraw, 2 set timer, 4 kill timer, 8 init window, 16 window text, 32 other), 2 internal,
 * 3 masks, 4 signalled QS bits, 5 QS bits to clear, 6 hung refresh, 7 no shared queue); one get_message round
 * trip in CLOCK_UPTIME_RAW ns (srv_start 0: no server stamps; batched: behind kept requests). */
void vmm_nt_qbits(uint32_t reason, uint32_t bits);
int32_t vmm_nt_getmsg_timing(void);  /* 1: VMMATE_NT_ON=gmtime, time get_message round trips (M0 (c)) */
void vmm_nt_getmsg_time(uint64_t sent, uint64_t srv_start, uint64_t srv_ns, uint64_t done, int32_t batched);
/* SC1 (crates/vmmate-nt src/lib.rs, docs/designs/stall-counters.md): one request on Wine's pipe transport, counted in
 * the boundary counters' srv_pipe and timed into srv_pipe_ns (VMMATE_BOUNDARY_STATS=1). begin returns the start
 * (monotonic ns), 0 when counting is off: then end is not called. */
uint64_t vmm_nt_srv_pipe_begin(void);
void vmm_nt_srv_pipe_end(uint64_t start);
/* OPT-LAUNCH (docs/designs/opt-launch-pipe-census.md): as vmm_nt_srv_pipe_end, and code (Wine's request number, read
 * before the reply overwrote it) goes into the pipe census's boundary-req lines. Signal safe. */
void vmm_nt_srv_pipe_end_req(uint64_t start, uint32_t code);

/* KAPC-T75 (crates/vmmate-nt src/reqlog.rs): one line of the census request log (<prefix>/.vmmate-reqlog), formatted
 * without libc so ntdll's reqlog_write is safe in a signal handler (server_select from SIGUSR1's suspend: snprintf's
 * locale lock on top of an interrupted snprintf aborted the process). kind: 0 "<tid> <code> <ret>", 1 get_message
 * "<tid> <code> M <v0> <v1>", 2 window "<tid> <code> <ret> S <v0> <v1> <v2> <v3>"; v: 4 fields or NULL. Returns the
 * length written (newline included, at most size). */
#define VMM_REQLOG_PLAIN   0
#define VMM_REQLOG_MESSAGE 1
#define VMM_REQLOG_WINDOW  2
size_t vmm_reqlog_line(uint8_t *buf, size_t size, uint32_t kind, uint32_t tid, uint32_t code, uint32_t ret, const uint32_t *v);

#endif
