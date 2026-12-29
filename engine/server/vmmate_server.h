/* SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE) */
/*
 * C view of vmmate-server's registry mirror (crates/vmmate-server, docs/designs/
 * vmmate-server.md), linked into wineserver and ntdll.so through vmmate-ntmem's staticlib
 * (patch 0040). The only place C declares these functions; scripts/check-ffi.py verifies it
 * against the Rust source on every check. Booleans cross the boundary as int.
 */
#ifndef VMMATE_SERVER_H
#define VMMATE_SERVER_H
#include <stddef.h>
#include <stdint.h>

/* ---- writer (wineserver: server/registry.c, server/handle.c) ---- */

/* one subkey of a key being published (writer.rs ChildIn) */
struct vmm_regm_child
{
    uint64_t serial;
    uint32_t namelen;   /* bytes */
    uint32_t classlen;  /* bytes */
};

/* one value of a key being published (writer.rs ValueIn) */
struct vmm_regm_value
{
    const void *name;
    const void *data;
    uint32_t namelen;   /* bytes */
    uint32_t type;
    uint32_t len;
    uint32_t pad;
};

/* a key as the server holds it (writer.rs KeyIn) */
struct vmm_regm_key
{
    uint64_t serial;
    int64_t modif;
    const void *name;
    const void *class;
    const struct vmm_regm_child *subs;
    const struct vmm_regm_value *vals;
    uint32_t namelen;
    uint32_t classlen;
    uint32_t nsub;
    uint32_t nval;
    uint32_t content;   /* 1: subkeys and values too, 0: only the key's own information */
    uint32_t pathlen;   /* the key's full name (KeyNameInformation), bytes */
    const void *path;
};

int32_t vmm_regm_create( const char *path, int64_t server_start, const void *casemap, uint32_t casemap_len );
int32_t vmm_regm_publish( const void *key );
int32_t vmm_regm_has( uint64_t serial, int32_t content );
void vmm_regm_invalidate( uint64_t serial );
void vmm_regm_reset( void );
void vmm_regm_shadow( uint32_t pid, uint32_t index, uint64_t serial, uint32_t access );
void vmm_regm_proc_gone( uint32_t pid );
int32_t vmm_regm_active( void );

/* ---- reader (ntdll.so: dlls/ntdll/unix/server.c wine_server_call) ---- */

#define VMM_REG_GET_KEY_VALUE  1
#define VMM_REG_ENUM_KEY       2
#define VMM_REG_ENUM_KEY_VALUE 3
#define VMM_REG_OPEN_KEY       4  /* local opens (reg-v1): hkey parent, index access, info_class
                                   * attributes, pad VMM_RC_WOW64; reply: total = the handle */
#define VMM_REG_CLOSE          5  /* close_handle of a local handle the server never saw */
#define VMM_REG_CREATE_KEY     6  /* create_key of an existing key, as VMM_REG_OPEN_KEY (reply
                                   * status STATUS_OBJECT_NAME_EXISTS); a missing key: a miss */
#define VMM_RC_WOW64           1

/* one registry read request and, when served, its reply (reader.rs RegCall) */
struct vmm_reg_call
{
    const void *name;      /* get_key_value: the value name */
    void *reply;           /* the reply data buffer */
    uint32_t op;
    uint32_t hkey;
    int32_t index;
    int32_t info_class;
    uint32_t pid;
    uint32_t namelen;
    uint32_t reply_max;
    /* reply */
    uint32_t error;
    uint32_t reply_size;
    int32_t type;
    uint32_t total;
    uint32_t namelen_out;
    int32_t subkeys;
    int32_t max_subkey;
    int32_t max_class;
    int32_t values;
    int32_t max_value;
    int32_t max_data;
    uint32_t pad;
    int64_t modif;
};

int32_t vmm_regfast_open( const char *path, int64_t server_start );
int32_t vmm_regfast_call( void *call );
uint32_t vmm_regfast_stats( uint64_t *out, uint32_t n );

/* local key handles (crates/vmmate-server/src/local.rs): opened from the mirror; adopted by the
 * native server (VMM_OP_ADOPT) before any request the mirror cannot serve names them */
struct vmm_local_key
{
    uint64_t serial;
    uint32_t keyid;
    uint32_t access;
    uint32_t attr;
    uint32_t pad;
};
int32_t vmm_regfast_adopt_begin( uint32_t handle, struct vmm_local_key *out );
void vmm_regfast_adopted( uint32_t handle, uint32_t status );
void vmm_regfast_closed( uint32_t handle, uint32_t status );
void vmm_regfast_to_server( uint32_t handle );

/* ==== the user mirror (window manager + message queue phase 1, patch 0049) ==== */

/* ---- writer (wineserver: server/window.c, server/hook.c, server/atom.c, server/user.c,
 *      server/thread.c) ---- */

/* one window property (user_writer.rs PropIn) */
struct vmm_userm_prop
{
    uint64_t data;
    uint32_t atom;
    uint32_t type;      /* server/window.c enum property_type */
};

/* one atom of the global atom table (user_writer.rs AtomIn) */
struct vmm_userm_atom
{
    const void *name;
    uint32_t atom;
    uint32_t len;       /* bytes */
};

/* one hook of a table a thread's hook record covers (user_writer.rs HookIn) */
struct vmm_userm_hook
{
    uint64_t proc;
    const void *module;
    uint32_t handle;
    uint32_t pid;       /* hook->process id, 0: any */
    uint32_t tid;       /* hook->thread id, 0: any */
    uint32_t flags;
    int32_t event_min;
    int32_t event_max;
    uint32_t unicode;
    uint32_t module_len; /* bytes */
    uint16_t table;     /* 0: the thread's queue table, 1: its desktop's global table */
    uint16_t index;     /* id - WH_MINHOOK */
    uint32_t pad;
};

/* a window (user_writer.rs WinIn): what get_window_info, get_window_tree and get_window_region read */
struct vmm_userm_win
{
    uint64_t id;
    uint64_t instance;
    uint64_t user_data;
    const void *extra;      /* nextra bytes */
    const int32_t *rects;   /* the window region's rectangles, 4 x nrects */
    uint32_t handle;
    uint32_t parent;        /* full handle, 0 without a parent */
    uint32_t owner;
    uint32_t flags;         /* 1: linked, 2: unicode, 4: has a window region */
    uint32_t tid;           /* 0 once detached from its thread */
    uint32_t style;
    uint32_t ex_style;
    uint32_t last_active;
    int32_t priv_off;
    int32_t priv_len;
    uint32_t nextra;
    uint32_t nrects;
    int32_t visible[4];
    int32_t window[4];      /* patch 0053: window, client and surface rectangles */
    int32_t client[4];
    int32_t surface[4];
    uint32_t paint;         /* paint_flags & (PAINT_CLIENT_FLAGS | PAINT_PIXEL_FORMAT_CHILD) */
    uint32_t pid;           /* process id of the window's thread, 0 without one */
};

int32_t vmm_userm_create( const char *path, const char *rw_path, int64_t server_start, const void *casemap,
                          uint32_t casemap_len );
int32_t vmm_userm_publish_win( const void *win );
int32_t vmm_userm_publish_children( uint32_t parent, const void *children, uint32_t n );
int32_t vmm_userm_has_win( uint32_t handle, int32_t what );
void vmm_userm_win_changed( uint32_t handle, int32_t what );
int32_t vmm_userm_active( void );
int32_t vmm_userm_publish_props( uint32_t handle, const void *props, uint32_t n );
int32_t vmm_userm_has_props( uint32_t handle );
void vmm_userm_handle_changed( uint32_t handle );
int32_t vmm_userm_publish_atoms( const void *atoms, uint32_t n );
int32_t vmm_userm_has_atoms( void );
void vmm_userm_atoms_changed( void );
int32_t vmm_userm_publish_hooks( uint32_t tid, const void *hooks, uint32_t n, uint32_t flags );
int32_t vmm_userm_has_hooks( uint32_t tid );
void vmm_userm_hooks_changed( uint32_t tid );
uint32_t vmm_userm_local_chains( uint32_t tid, int32_t index );
void vmm_userm_thread_reset( uint32_t tid );
void vmm_userm_set_features( uint32_t features );  /* VMM_USER_FEAT_* (patch 0050) */
void vmm_userm_add_features( uint32_t bits );  /* OR into them (idle tick) */
/* idle tick (docs/designs/server-idle-tick.md): a thread's running word, the tick's parked flag */
void vmm_userm_thread_running( uint32_t tid, int32_t on );
int32_t vmm_userm_thread_is_running( uint32_t tid );
void vmm_userm_set_parked( int32_t parked );
/* C1 (docs/designs/c1-idle-unpark.md): the KUSER clock's writer token while the tick is parked */
int32_t vmm_userm_kuser_open( void );
int32_t vmm_userm_kuser_begin( int32_t parked );
void vmm_userm_kuser_end( int32_t open );
uint32_t vmm_userm_kuser_holder( void );
int32_t vmm_userm_kuser_reap_aged( int32_t dead, int64_t now, int32_t parked );
int32_t vmm_userm_publish_caret( uint32_t tid, uint32_t caret, const int32_t *rect, int32_t hide, int32_t state );  /* patch 0060 */
/* patch 0061: a window's update record (update region, update paint flags, DPI) */
int32_t vmm_userm_publish_update( uint32_t handle, uint32_t paint, uint32_t dpi, uint32_t mdpi, uint32_t flags,
                                  const int32_t *rects, uint32_t n );
int32_t vmm_userm_update_changed( uint32_t handle );
int32_t vmm_userm_has_update( uint32_t handle );
void vmm_userm_set_thread( uint32_t tid );
uint64_t vmm_userm_drops( uint32_t tid, uint64_t *own );
uint64_t vmm_userfast_drops( uint32_t tid, uint64_t *own );
uint64_t vmm_user_hash( const void *data, uint32_t len, uint64_t seed );
void vmm_userm_caret_changed( uint32_t tid );
#define VMM_USER_FEAT_BATCH 1                        /* the server runs vmm_batch requests */
#define VMM_USER_FEAT_IDLE_TICK 2                    /* the server parks its clock tick (idle tick) */
#define VMM_USER_FEAT_ATOMS 4                        /* K9b: clients answer find_atom (VMMATE_NT_ON=atoms) */
#define VMM_USER_FEAT_WINEVENT 8                     /* K9d: clients serve in-context WH_WINEVENT chains (VMMATE_NT_ON=winevent) */
#define VMM_USER_FEAT_KUSER_UNPARK 16                /* C1: woken clients write the parked KUSER clock and post the unpark */

/* ---- reader (ntdll.so: dlls/ntdll/unix/server.c wine_server_call) ---- */

#define VMM_USER_GET_PROP   1   /* get_window_property */
#define VMM_USER_GET_PROPS  2   /* get_window_properties */
#define VMM_USER_HOOK_INFO  3   /* get_hook_info */
#define VMM_USER_HOOK_START 4   /* start_hook_chain */
#define VMM_USER_WIN_INFO   5   /* get_window_info */
#define VMM_USER_WIN_TREE   6   /* get_window_tree */
#define VMM_USER_WIN_LIST   7   /* get_window_list (siblings of a linked window, not recursive) */
#define VMM_USER_WIN_REGION 8   /* get_window_region (flags: the surface region, patch 0053) */
#define VMM_USER_VIS_REGION 9   /* get_visible_region (patch 0053) */
#define VMM_USER_FIND_ATOM  10  /* K9b: find_atom (global table; r_data = the atom), with FEAT_ATOMS */

/* one request and, when served, its reply (user_reader.rs UserCall) */
struct vmm_user_call
{
    const void *name;      /* get_window_property: the property name */
    void *reply;           /* the reply data buffer */
    uint32_t op;
    uint32_t handle;       /* window or hook handle */
    uint32_t atom;
    uint32_t namelen;
    uint32_t reply_max;
    uint32_t pid;          /* calling process and thread (Windows ids) */
    uint32_t tid;
    int32_t id;            /* hook id */
    int32_t event;
    int32_t get_next;
    /* reply */
    uint32_t error;
    uint32_t reply_size;
    uint32_t r_handle;
    int32_t r_id;
    uint32_t r_pid;
    uint32_t r_tid;
    int32_t r_unicode;
    int32_t r_total;
    uint64_t r_data;
    uint64_t r_proc;
    uint32_t local;        /* start_hook_chain: counted in process (finish with vmm_userfast_hook_finish) */
    uint32_t pad;
    /* window requests */
    int32_t offset;        /* get_window_info */
    uint32_t size;
    uint32_t flags;        /* get_window_list: children; get_window_region: surface */
    uint32_t filter_tid;   /* get_window_list: tid */
    uint32_t r_tree[8];    /* get_window_tree: parent, owner, next, prev, first/last sibling, first/last child */
    int32_t r_rect[4];     /* get_window_region: visible_rect; get_visible_region: top_rect */
    uint32_t r_size;       /* get_window_region, get_visible_region: total_size */
    uint32_t pad2;
    int32_t r_rect2[4];    /* get_visible_region: win_rect (top_win is r_handle) */
    uint32_t r_flags;      /* get_visible_region: paint_flags; prediction: set_window_pos new_style */
    uint32_t pad3;
    void *overlay;         /* patch 0054: the thread's overlay of kept window writes (VMM_OVERLAY_SIZE bytes) */
    int32_t in_rects[16];  /* prediction: set_window_pos window, client, then in_len extra rectangles */
    uint64_t in_value;     /* prediction: set_window_info new_info, init_window_info is_unicode */
    uint32_t in_len;
    uint32_t pad4;
};

/* patch 0054: kept window writes predicted in process (user_overlay.rs). Inputs: handle, pid,
 * tid, overlay; set_window_pos: flags = swp_flags, offset = paint_flags, atom = previous,
 * in_rects/in_len;
 * set_window_info: offset, size, in_value; init_window_info: flags = style, size = ex_style,
 * in_value = is_unicode. Reply: set_window_pos r_flags = new_style, r_size = new_ex_style,
 * r_handle = surface_win; set_window_info r_data = old_info. */
#define VMM_USER_PREDICT_SWP  20
#define VMM_USER_PREDICT_INFO 21
#define VMM_USER_PREDICT_INIT 22
#define VMM_USER_PREDICT_CARET 23  /* patch 0060: set_caret_info; flags, handle, x = in_rects[0], y = in_rects[1],
                                    * hide = in_rects[2], state = size; reply r_handle, r_rect, r_tree[0..1] */
#define VMM_USER_PREDICT_UPDATE 24  /* patch 0061: get_update_region; handle = window, atom = from_child, flags,
                                     * reply (reply_max); reply r_flags, r_handle = child, r_size = total_size,
                                     * reply_size, r_data = the reply's hash (vmm_user_hash) */
#define VMM_USER_PREDICT_REDRAW 25  /* patch 0061: redraw_window's repaint in the overlay; handle, flags,
                                     * name/namelen = the rectangles */
#define VMM_OVERLAY_SIZE 10520
#define VMM_OVERLAY_CARET_OFFSET 7112  /* the overlay's caret entry (its first u32: set) */
#define VMM_OVERLAY_UPD_OFFSET 7152  /* patch 0061: update entries in use (u32), update state unknown (u32) */
/* patch 0061: a kept get_update_region carries, at this offset of its request (union
 * generic_request), VMM_UPD_KEPT_MAGIC (u32), 4 unused bytes, the hash (u64) of the reply ntdll
 * returned and the record drops at the prediction (all, the thread's: vmm_userfast_drops, two
 * u64); the server validates only when its reply has the same hash */
#define VMM_UPD_KEPT_OFFSET 32
#define VMM_UPD_KEPT_MAGIC 0x55564d4d
int32_t vmm_userfast_predict( void *call );
uint32_t vmm_userfast_overlay_size( void );

int32_t vmm_userfast_open( const char *path, const char *rw_path, int64_t server_start );
int32_t vmm_userfast_call( void *call );
int32_t vmm_userfast_hook_finish( uint32_t tid, int32_t index );
uint32_t vmm_userfast_hook_describe( uint32_t tid, int32_t index, uint32_t handle, uint8_t *out, uint32_t cap );  /* K9d: request-log diagnostics (index -1: by handle) */
uint32_t vmm_userfast_stats( uint64_t *out, uint32_t n );
uint32_t vmm_userfast_features( void );
void vmm_userfast_wait_enter( uint32_t tid );
int32_t vmm_userfast_wait_leave( uint32_t tid );
int32_t vmm_userfast_kuser_fresh( uint32_t tid );
/* C1 rule 8: the signal section around a ticking wake's token hold (no system call; null enter: none, the masked path) */
typedef uint32_t (*vmm_kuser_enter_fn)(void);
typedef void (*vmm_kuser_leave_fn)(uint32_t held);
void vmm_userfast_set_kuser( void *rw, vmm_kuser_enter_fn enter, vmm_kuser_leave_fn leave );
int32_t vmm_userfast_kuser_unpark( uint32_t tid, void (*post)(void), void (*pause)(void *ctx), void *ctx );
/* ---- the ring client (ntdll.so's bridge to the native vmmate-server, patch 0046;
 * crates/vmmate-server/src/proto.rs and client.rs) ---- */

/* request ops (proto.rs OP_*) */
#define VMM_OP_CREATE_KEY                1
#define VMM_OP_OPEN_KEY                  2
#define VMM_OP_DELETE_KEY                3
#define VMM_OP_FLUSH_KEY                 4
#define VMM_OP_ENUM_KEY                  5
#define VMM_OP_SET_KEY_VALUE             6
#define VMM_OP_GET_KEY_VALUE             7
#define VMM_OP_ENUM_KEY_VALUE            8
#define VMM_OP_DELETE_KEY_VALUE          9
#define VMM_OP_LOAD_REGISTRY             10
#define VMM_OP_UNLOAD_REGISTRY           11
#define VMM_OP_SAVE_REGISTRY             12
#define VMM_OP_SET_REGISTRY_NOTIFICATION 13
#define VMM_OP_RENAME_KEY                14
#define VMM_OP_RESTORE_KEY               15  /* regf-load: NtRestoreKey (save_registry fields, flags at 24; extra: file status, content) */
#define VMM_OP_CLOSE_HANDLE              20
#define VMM_OP_SET_HANDLE_INFO           21
#define VMM_OP_DUP_HANDLE                22
#define VMM_OP_COMPARE_OBJECTS           23
#define VMM_OP_SET_OBJECT_PERMANENCE     24
#define VMM_OP_GET_OBJECT_INFO           25
#define VMM_OP_GET_OBJECT_NAME           26
#define VMM_OP_GET_OBJECT_TYPE           27
#define VMM_OP_GET_SECURITY_OBJECT       28
#define VMM_OP_SET_SECURITY_OBJECT       29
#define VMM_OP_INHERIT                   40
#define VMM_OP_PING                      41
#define VMM_OP_STATS                     42
#define VMM_OP_ADOPT                     43  /* fixed: handle, key id, serial lo/hi, access, attributes */
#define VMM_OP_MAX                       44

#define VMM_MF_TOKEN            1           /* request flag: extra starts with a token description */
#define VMM_CF_WOW64            1           /* process flag */
#define VMM_STATUS_NEED_TOKEN   0xe0de0001  /* reply: send the request again with the token */
#define VMM_MSG_HEADER          32
#define VMM_REP_HEADER          16
#define VMM_FIXED               64

/* token description records: [u32 kind][u32 len][len bytes, padded to 4] */
#define VMM_TOKEN_USER          1
#define VMM_TOKEN_OWNER         2
#define VMM_TOKEN_PRIMARY_GROUP 3
#define VMM_TOKEN_DEFAULT_DACL  4
#define VMM_TOKEN_GROUP         5
#define VMM_TOKEN_PRIV          6

/* key handles: a range the wineserver never produces */
#define VMM_HANDLE_BASE 0x10000000u
#define VMM_HANDLE_END  (VMM_HANDLE_BASE + (0x01000000u << 2))
static inline int vmm_is_native_handle( unsigned int h )
{
    return h >= VMM_HANDLE_BASE + 4 && h < VMM_HANDLE_END && !(h & 3);
}

/* local key handles: indices VMM_LOCAL_BASE.. of the key-handle range (local.rs) */
#define VMM_LOCAL_BASE 0x800000u
#define VMM_LOCAL_MAX  16384u
static inline int vmm_is_local_key_handle( unsigned int h )
{
    return vmm_is_native_handle( h ) && ((h - VMM_HANDLE_BASE) >> 2) - 1 - VMM_LOCAL_BASE < VMM_LOCAL_MAX;
}

/* one piece of a request (client.rs Iov) */
struct vmm_srv_iov
{
    const void *ptr;
    uint32_t len;
    uint32_t pad;
};

int32_t vmm_srv_open( const char *path, int64_t server_start, uint32_t win_pid, uint32_t flags );
int32_t vmm_srv_ready( void );
void vmm_srv_set_flags( uint32_t flags );  /* patch 0091 */
int64_t vmm_srv_call( const void *iov, uint32_t n, uint8_t *out, uint32_t cap );
int64_t vmm_srv_rest( uint8_t *out, uint32_t total );
uint32_t vmm_srv_counts( uint64_t *out, uint32_t n );

/* CON4 (docs/designs/con4-srv-shm.md, srvshm.rs): with VMMATE_SRV_SHM=1 the registry mirror, the ring and the
 * user mirror are objects handed out on vmm_shared_fds (tags 6 to 9), not files. ntdll's vmm_obj_setup maps
 * this process's objects (before CON3's vmm_shared_fds_close); the wineserver takes the native server's ready
 * byte, with the mirror's and the ring's descriptors, through vmm_srv_native_ready. vmm_srv_shm_adopt first
 * checks that this process's VMMATE_SRV_SHM matches the wineserver's (tag 10 in the hand-off, or the
 * vmmate-srv-shm marker in dir for a switch-off process) and ends the process with a message otherwise. */
void vmm_srv_shm_adopt( const char *dir, int64_t server_start );
/* CON4 §9: the wineserver at start (fd.c main_loop, working directory = server directory): with the switch, the
 * vmmate-srv-shm marker for switch-off processes (one stderr line when it cannot be made). */
void vmm_srv_shm_mark( int64_t server_start );
int32_t vmm_srv_shm( void );
int32_t vmm_srv_native_ready( int32_t sock, int32_t timeout_ms );
/* Fd.c main_loop, once on the main-loop thread after the daemon fork(): the loop at
 * QOS_CLASS_USER_INTERACTIVE unless VMMATE_WINESERVER_QOS=0, then one stderr line with qos_class_self(). */
void vmm_server_qos( void );
/* srvptid.rs: process.c alloc_ptid, once before the session's first id: how many indexes to
 * shift Wine's first process/thread id (0x20) by, at random in [0, 4096) unless VMMATE_PTID_SHIFT=0 (then 0), and one
 * stderr line with the first id. Ids that repeat across sessions let a killed app's pid lock pass for a live one. */
uint32_t vmm_server_ptid_shift( void );
/* kusertick.rs: the KUSER tick timer's leeway in microseconds from VMMATE_KUSER_TICK_LEEWAY_MS (0: keep the
 * 16 ms main-loop timeout), and its period in microseconds */
uint32_t vmm_kuser_tick_leeway_us( void );
uint32_t vmm_kuser_tick_period_us( void );
/* C1 (kusertick.rs): woken clients write the parked clock themselves, unless VMMATE_IDLE_UNPARK=0 */
int32_t vmm_kuser_unpark_on( void );

#endif /* VMMATE_SERVER_H */
