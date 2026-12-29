/* SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE) */
/*
 * C view of VMMate's NT memory layer (crates/vmmate-ntmem), linked into ntdll.so by
 * patch 0014. The only place C declares these functions; scripts/check-ffi.py verifies it
 * against the Rust source on every check. Booleans cross the boundary as int.
 */
#ifndef VMMATE_NTMEM_H
#define VMMATE_NTMEM_H
#include <stddef.h>
#include <stdint.h>

/* page protection table (one byte per page, sparse) */
int32_t vmm_vprot_init( size_t limit_pages );
uint8_t vmm_vprot_get( size_t idx );
uint8_t vmm_vprot_get_union( size_t idx, size_t count );
size_t vmm_vprot_range( size_t idx, size_t count, uint8_t mask, uint8_t *first );
void vmm_vprot_set( size_t idx, size_t end, uint8_t vprot );
void vmm_vprot_set_bits( size_t idx, size_t end, uint8_t set, uint8_t clear );
int32_t vmm_vprot_exec_write_protect( size_t idx, size_t end, uint8_t exec, uint8_t write, uint8_t ww );
/* V3: range reads, one call per run instead of one per page. runs_on: 0 with VMMATE_VPROT_RUNS=0.
 * runs: host pages (per_host pages each) from idx to end whose (union & ~clear) | set equals the first's,
 * that byte in *vprot. ww_collect: NtGetWriteWatch's scan, up to max addresses of pages without
 * VPROT_WRITEWATCH, *stop = the page the scan stopped at */
int32_t vmm_vprot_runs_on( void );
size_t vmm_vprot_runs( size_t idx, size_t end, size_t per_host, uint8_t set, uint8_t clear, uint8_t *vprot );
size_t vmm_vprot_ww_collect( size_t idx, size_t end, size_t *out, size_t max, size_t *stop );

/* a native code section's pages, page-aligned and readable, replaced by anonymous read-write pages with
 * the same contents, copied once (patches-arm64 0011, hardened runtime): 1 done, 0 no memory */
int32_t vmm_exec_copy( void *start, size_t len );

/* the same section mapped read-execute from the module's signed carrier (OPT-LAUNCH, carrier.rs), tried
 * first: fd the PE, base the view, rva and size the section's protection range. 1 mapped; 0 not, the
 * section keeps its bytes, copy it (VMMATE_IMG_CARRIER=0, no or stale carrier, relocated); -1 a failed
 * mapping lost the section's bytes, fail the section */
int32_t vmm_exec_map_section( int32_t fd, void *base, size_t rva, size_t size );

/* shared layout of a PE image's unaligned sections: count (rva, file_offset, size) triples */
int32_t vmm_image_layout_open( int32_t fd, const char *cache_dir, const uint64_t *sections, uint32_t count );

/* NtDelayExecution's timed sleep on a timer macOS does not coalesce (patch 0025):
 * 1 slept, 0 interrupted by a signal, -1 unavailable */
int32_t vmm_delay_us( uint64_t us );

/* the process's timer resolution, Windows' rules (patch 0047, timeres.rs): set returns the
 * NTSTATUS of NtSetTimerResolution; round turns a short relative NT timeout into one that ends
 * on the next tick (15.625 ms unless the process asked for a finer one; exact at <= 1 ms) */
uint32_t vmm_timeres_set( uint32_t desired, int32_t set, uint32_t *current );
uint32_t vmm_timeres_current( void );
int64_t vmm_timeres_round( uint64_t now, int64_t timeout );
void vmm_timeres_enable( int32_t on );
#define VMM_TIMERES_COARSEST 156250  /* timeres::DEFAULT_RES, 100 ns */
#define VMM_TIMERES_FINEST 5000      /* timeres::FINEST_RES */

/* time zone result cached across processes (patch 0023, crates/vmmate-ntmem/src/tz.rs) */
uint64_t vmm_tz_host_id( void );
int32_t vmm_tz_window( int64_t now, int64_t *until );
size_t vmm_tz_record_make( uint8_t *out, size_t cap, uint64_t host, uint64_t tree, int64_t from, int64_t until, const uint8_t *tzi, size_t tzi_len );
int32_t vmm_tz_record_check( const uint8_t *rec, size_t len, uint64_t host, uint64_t tree, int64_t now, uint8_t *tzi, size_t tzi_len, int64_t *from, int64_t *until );
int32_t vmm_tz_names_get( const uint8_t *rec, size_t len, const uint8_t *key, uint8_t *names );
size_t vmm_tz_names_put( uint8_t *rec, size_t len, size_t cap, const uint8_t *entry );
#define VMM_TZ_RECORD_MAX 1824  /* tz::RECORD_MAX */
#define VMM_TZ_NAMES_ENTRY 168  /* tz::NAMES_ENTRY: 40 identifying bytes, then the names */

/* mountmgr's drive answer reused for 2 s per drive (patch 0033, volcache.rs): get returns the
 * length copied (0 = miss); keys: drive letter index + 1, or the unix device | 1<<63 */
uint32_t vmm_volcache_get( uint64_t key, uint64_t now_ns, uint8_t *out, uint32_t cap );
void vmm_volcache_put( uint64_t key, uint64_t now_ns, const uint8_t *data, uint32_t len );
void vmm_volcache_clear( void );
#define VMM_VOLCACHE_MAX 512  /* volcache::MAX_DATA */

/* serial ports, Darwin semantics (patch 0022, serial.rs): 0 or an errno value;
 * vmm_serial_tcsetattr returns 0 or -1 with errno set, as tcsetattr */
int32_t vmm_serial_tcsetattr( int32_t fd, int32_t action, const void *termios );
int32_t vmm_serial_get_speed( int32_t fd, uint32_t *rate );
int32_t vmm_serial_set_speed( int32_t fd, uint32_t rate );
int32_t vmm_serial_modem_get( int32_t fd, uint32_t *bits );
int32_t vmm_serial_modem_set( int32_t fd, uint32_t clear, uint32_t set );

/* the environment's private network namespace (G2/G3, netns.rs; patches 0034/0035): IPv4/IPv6
 * stream and datagram sockets are AF_UNIX sockets named <server dir>/lo/{t,u}{4,6}-<port>.
 * Windows addresses are SOCKADDR_IN/SOCKADDR_IN6 bytes. bind returns 0 or an errno value; dest
 * returns the sockaddr_un length or -errno; from_unix the Windows length or -1 (not ours).
 * bind's dgram: bit 0 datagram, bit 1 SO_REUSEADDR, bit 2 IPV6_V6ONLY (a wildcard IPv6 bind takes no IPv4 alias). */
int32_t vmm_netns_init( const char *server_dir, int32_t is_server );
int32_t vmm_netns_enabled( void );
int32_t vmm_netns_bind( int32_t fd, const uint8_t *ws, uint32_t ws_len, int32_t dgram, uint32_t *port );
/* the virtual adapter's interface index (its link-local scope id), 0 when it is not shown */
uint32_t vmm_netns_virtual_index( void );
void vmm_netns_unbind( int32_t fd );
int32_t vmm_netns_dest( const uint8_t *ws, uint32_t ws_len, int32_t dgram, uint8_t *sun, uint32_t sun_cap );
int32_t vmm_netns_from_unix( const uint8_t *sun, uint32_t sun_len, uint8_t *ws, uint32_t ws_cap );
int32_t vmm_netns_is_ns_fd( int32_t fd );
int32_t vmm_netns_own_name( const char *name );
/* multicast (patch 0102): bind's dgram is a flag set (1 datagram, 2 SO_REUSEADDR: a
 * datagram socket may share a taken port); dest's dgram too (1 datagram, 2 a send: a multicast
 * group is a destination of a send, not of a connect); after sending msg (a struct msghdr) to
 * a destination's first name, fanout sends copies to the port's shared names (multicast) or to
 * the first shared name when the port's own name was gone (unicast, delivered 0) */
int32_t vmm_netns_fanout( int32_t fd, const void *msg, const uint8_t *ws, uint32_t ws_len, int32_t delivered );
/* a UDP connect to a port nobody holds: connect the namespace datagram socket to the
 * wineserver's sink instead (0 or an errno value) */
int32_t vmm_netns_sink_connect( int32_t fd );
/* 1 if a Windows address is one the namespace serves (loopback, the virtual adapter's own
 * addresses): the egress proxy must not take a connect to it */
int32_t vmm_netns_is_local( const uint8_t *ws, uint32_t ws_len );
/* the machine's own name: 1 and the IPv4 address it resolves to (127.0.0.1 for
 * localhost, the virtual adapter's 192.0.2.2 for the host names when shown), 0 if not own or
 * the namespace is off */
int32_t vmm_netns_own_v4( const char *name, uint8_t *out );
/* DNS servers in a namespace environment: -1 namespace off (host as before), 0 none,
 * 1 the virtual adapter's gateway 192.0.2.1 in out (4 bytes); never the host's resolvers */
int32_t vmm_netns_dns_v4( uint8_t *out );
/* 1 if the virtual adapter is shown (namespace on); its IPv4 address 192.0.2.2 into out:
 * the local address of a UDP socket connected through its default route (to the sink) */
int32_t vmm_netns_virtual_on( void );
int32_t vmm_netns_virtual_v4( uint8_t *out );
/* 1 if a Windows address is an off-machine IPv4 unicast destination (plain or v4-mapped; not
 * multicast or broadcast) the adapter's default route carries: a UDP connect to it goes to the sink */
int32_t vmm_netns_offlink_v4( const uint8_t *ws, uint32_t ws_len );
/* the environment's IPv4 interfaces (SIO_GET_INTERFACE_LIST): loopback and the virtual
 * adapter, never the host's; up to cap entries into out, returns the count or -1 namespace off */
struct vmm_if4 { uint8_t addr[4]; uint8_t mask[4]; uint32_t flags; };
int32_t vmm_netns_ifaces_v4( void *out, uint32_t cap );
/* the internet broker's client side (engine lane patch 0001, netegress.rs; docs/designs/network.md):
 * on only with VMMATE_EGRESS and VMMATE_EGRESS_MODE=internet. connect: a host TCP socket from the
 * broker (connect in progress) and its id, or -errno; closed: the wineserver closed it; peer: a
 * namespace datagram socket's UDP connect (ws NULL: disconnect), 0 or an errno value; offlink: 1 for
 * an off-machine unicast destination (IPv4 or IPv6) the broker may carry; sink_connected: 1 for a
 * namespace datagram socket connected to the sink; udp_send: 1 handled (sent or dropped), 0 not for
 * the broker; recv_fixup: a datagram received on namespace socket fd into a 32-byte (VMM_NET_HDR_LEN) scratch
 * iovec plus iov; a header counts as the broker's only with the association's tag (see netegress.rs);
 * resolve: up to cap 17-byte entries (family 4/6, 16 address bytes), count, 0 n/a, -1 refused;
 * mask_local: a brokered socket's local address becomes the virtual adapter's */
int32_t vmm_net_on( void );
int32_t vmm_net_connect( const uint8_t *ws, uint32_t ws_len, int32_t v6_socket, const char *app, uint32_t *id );
void vmm_net_closed( uint32_t id );
int32_t vmm_net_peer( int32_t fd, const uint8_t *ws, uint32_t ws_len );
int32_t vmm_net_offlink( const uint8_t *ws, uint32_t ws_len );
int32_t vmm_net_sink_connected( int32_t fd );
int32_t vmm_net_udp_send( int32_t fd, const void *iov, uint32_t iovcnt, const uint8_t *ws, uint32_t ws_len, const char *app );
#define VMM_NET_HDR_LEN 32
int64_t vmm_net_recv_fixup( int32_t fd, const uint8_t *scratch, const void *iov, uint32_t iovcnt, int64_t got,
                            const uint8_t *from, uint32_t from_len, uint8_t *name_out, uint32_t *name_len,
                            int32_t *msg_flags );
int32_t vmm_net_resolve( const char *node, const char *app, uint8_t *out, uint32_t cap );
void vmm_net_mask_local( uint8_t *ws, uint32_t ws_len );
/* VFS phase 1 (patch 0037, vfs.rs): directory listings kept per directory state; callers hold
 * Wine's dir_mutex, entries stay valid until the next put/clear. stamp: mtime ns, ctime ns,
 * size, nlink of the directory, taken before the listing was read */
struct vmm_vfs_name { const uint16_t *long_name; const uint16_t *short_name; const char *unix_name; };
uint32_t vmm_vfs_dir_get( uint64_t dev, uint64_t ino, const uint64_t *stamp, void **names );
int32_t vmm_vfs_dir_put( uint64_t dev, uint64_t ino, const uint64_t *stamp, uint64_t now_ns, const void *names, uint32_t count );
void vmm_vfs_dir_clear( void );
void vmm_vfs_dir_stats( int64_t *out );
/* bit 0: name a in the listxattr name list, bit 1: name b */
uint32_t vmm_vfs_xattr_scan( const uint8_t *list, int64_t len, const char *a, const char *b );
/* files seen without Wine's xattrs, by (dev, ino) and ctime (ns); put refuses a change within 20 ms of now */
int32_t vmm_vfs_noxattr_known( uint64_t dev, uint64_t ino, uint64_t ctime_ns );
int32_t vmm_vfs_noxattr_put( uint64_t dev, uint64_t ino, uint64_t ctime_ns, uint64_t now_ns );
void vmm_vfs_noxattr_forget( uint64_t dev, uint64_t ino );
/* index of the longest of count roots (NULL = skipped) that is path or a directory above it, -1 if none */
int32_t vmm_vfs_longest_root( const char *path, const char * const *roots, uint32_t count );
/* directory attribute sweeps (patch arm64ec/0069, dirbulk.rs; VMMATE_DIRBULK=1, default off). Rust decides
 * everything: prepare, before an NtQueryDirectoryFile call reads entries pos..count of its scan (total = entries
 * of the whole listing, 0 = unknown) from the directory open at dirfd, gets, keeps or drops the scan's
 * getattrlistbulk sweep; *scan is NULL or the scan's state (allocated there, freed by free); returns the step
 * (trace only). stat fills *st (a struct stat) with what lstat answers for name when the sweep stands for it
 * (1), else 0: stat it. file_changed / file_opened(disposition) bump the process's file-change generation
 * (writes, set information, xattr writes; truncating opens), which drops sweeps. Never from a signal handler */
int32_t vmm_vfs_bulk_prepare( void **scan, int32_t dirfd, int32_t restart, uint32_t pos, uint32_t count, uint32_t total );
int32_t vmm_vfs_bulk_stat( void *scan, const char *name, void *st );
uint32_t vmm_vfs_bulk_count( void *scan );
void vmm_vfs_bulk_free( void *scan );
void vmm_vfs_file_changed( void );
void vmm_vfs_file_opened( uint32_t disposition );

/* process creation without a fork (patch 0043, spawn.rs): the creator starts the loader with one
 * posix_spawn and a reaper thread collects it. Vectors are NULL-terminated; argv[0] is set to
 * each candidate path in turn; env_set entries are applied to envp in order like putenv
 * ("NAME=value") and unsetenv ("NAME"); stdin_fd/stdout_fd -1 = /dev/null; close_fds and then
 * cwd_fd (after fchdir) are closed in the child, -1 = none. Returns 0 and *pid, or an errno
 * value (nothing started). */
#define VMM_SPAWN_NEW_SESSION  1  /* spawn::NEW_SESSION: setsid() */
#define VMM_SPAWN_DISABLE_ASLR 2  /* spawn::DISABLE_ASLR */
#define VMM_SPAWN_STDERR_FD    4  /* spawn::STDERR_FD: the child's 2 is stderr_fd (patch 0086) */
struct vmm_spawn
{
    const char * const *paths;
    const char **argv;
    const char * const *envp;
    const char * const *env_set;
    int32_t stdin_fd;
    int32_t stdout_fd;
    int32_t close_fds[2];
    int32_t cwd_fd;
    int32_t flags;
    int32_t stderr_fd;
};
int32_t vmm_spawn_loader( const struct vmm_spawn *req, int32_t *pid );
void vmm_spawn_counts( uint64_t *started, uint64_t *reaped );

/* pre-started loaders (patch 0045, spare.rs): a creator keeps one spare that waits after
 * loading ntdll.so; claim hands it a creation (req as for vmm_spawn_loader, argv[0] the spare's
 * loader; 0 and *pid, else an errno value and nothing started), want asks for the next one. In
 * the spare (VMMATE_SPARE=<fd>:mvsp1, vmm_spare_fd), wait decodes the request (0, or -1: exit)
 * into argv/envp (WINESERVERSOCKET set to fds[0]) and the descriptors: server socket, stdin,
 * stdout, stderr, directory (-1 = not sent; stdin/stdout not sent = /dev/null) */
#define VMM_SPARE_SETSID 1  /* spare::F_SETSID */
struct vmm_spare_req
{
    int32_t argc;
    char **argv;
    char **envp;
    uint32_t flags;
    uint32_t sigmask;
    int32_t fds[5];
};
int32_t vmm_spare_claim( const struct vmm_spawn *req, int32_t server_fd, int32_t stderr_fd, uint32_t sigmask, int32_t *pid );
void vmm_spare_want( const char *loader );
int32_t vmm_spare_fd( const char *value );
int32_t vmm_spare_wait( int32_t fd, struct vmm_spare_req *out );
int32_t vmm_spare_place_args( char **old_argv, int32_t old_argc, char **new_argv, int32_t new_argc );
void vmm_spare_counts( uint64_t *claimed, uint64_t *started, uint64_t *failed );

/* Game Mode's loader bundle (gameloader.rs): with game_bundle in nt_on (VMMATE_NT_ON,
 * NULL = unset), writes <dir>/wine-game.app/Contents/MacOS/wine NUL-terminated into out (size
 * bytes) and returns 1 when that loader is an executable file, else 0 */
int32_t vmm_game_loader( const char *dir, const char *nt_on, char *out, uint32_t size );

/* shared pre-relocated pages of PE images (patch 0044, reloc.rs): open returns a layout fd and
 * *nruns (rva, length) pairs to map MAP_PRIVATE over the view instead of relocating, or -1; save
 * writes one from a view Wine just relocated (1 = written). forbid: (start, end) view ranges no
 * relocation or run may touch (headers, shared sections), at most 64 */
#define VMM_RELOC_MAX_RUNS 240  /* reloc::MAX_RUNS */
int32_t vmm_reloc_open( int32_t fd, const char *cache_dir, int64_t delta, uint64_t total, const uint64_t *forbid, uint32_t nforbid, uint64_t *runs, uint32_t max_runs, uint32_t *nruns );
int32_t vmm_reloc_save( int32_t fd, const char *cache_dir, int64_t delta, const uint8_t *base, uint64_t total, uint64_t dir_rva, uint64_t dir_size, const uint64_t *forbid, uint32_t nforbid );
void vmm_reloc_counts( uint64_t *hits, uint64_t *saves );

/* the Rust virtual memory manager (patches 0055-0056, vm.rs, docs/designs/rust-vm.md): init reads
 * VMMATE_RUST_VM once (0 off: Wine alone; 2 verify: both, Wine answers, differences on stderr;
 * otherwise 1: Rust answers); the view hooks mirror Wine's views (caller holds the virtual mutex);
 * query answers NtQueryVirtualMemory(MemoryBasicInformation): 0, STATUS_INVALID_PARAMETER, or
 * VMM_VM_FALLBACK (let Wine answer) */
#define VMM_VM_OFF 0
#define VMM_VM_ON 1
#define VMM_VM_VERIFY 2
#define VMM_VM_FALLBACK 1  /* vmquery::FALLBACK */
struct vmm_mbi
{
    uint64_t base;
    uint64_t alloc_base;
    uint64_t region_size;
    uint32_t alloc_prot;
    uint32_t state;
    uint32_t protect;
    uint32_t type;
};
int32_t vmm_vm_init( void );
/* the view hooks return 1 while the map is the only view map (VMM_VM_ON, never refused a change;
 * patch arm64ec/0094): find_view, find_view_range, mmap_is_in_reserved_area and the reserved-area
 * placement are then answered here and Wine keeps no free ranges; 0 = rebuild them, Wine from now
 * on. cookie = the struct file_view pointer, returned by find (the view holding [addr, addr+size))
 * and find_range (the lowest view overlapping it), 0 = none. reserved_clear/push copy Wine's
 * reserved-area list after each change; reserved_in is mmap_is_in_reserved_area on the copy.
 * find_verify (verify mode): kind 0 find_view, 1 find_view_range, 2 mmap_is_in_reserved_area,
 * 1 = Wine's answer differs (stderr) */
int32_t vmm_vm_view_insert( size_t base, size_t size, uint32_t prot, size_t cookie );
int32_t vmm_vm_view_remove( size_t base );
int32_t vmm_vm_view_set_prot( size_t base, uint32_t prot );
size_t vmm_vm_view_find( size_t addr, size_t size );
size_t vmm_vm_view_find_range( size_t addr, size_t size );
void vmm_vm_reserved_clear( void );
int32_t vmm_vm_reserved_push( size_t base, size_t size );
int32_t vmm_vm_reserved_in( size_t addr, size_t size );
int32_t vmm_vm_find_verify( int32_t kind, size_t addr, size_t size, size_t wine );
/* the owned flag the hooks return, read from the map's own state (vmm_owns_views in 0094) */
int32_t vmm_vm_owned( void );
uint32_t vmm_vm_query( size_t addr, size_t limit, struct vmm_mbi *out );
int32_t vmm_vm_query_verify( size_t addr, size_t limit, uint32_t status, const struct vmm_mbi *wine );
/* patch 0275 (crates/vmmate-ntmem vmseq.rs): every hold of virtual_mutex is a writer section
 * (enter right after taking it, leave right before releasing it; async-signal-safe, nestable);
 * vmm_vm_query_nolock answers without the mutex or VMM_VM_FALLBACK (take the mutex, ask vmm_vm_query) */
void vmm_vm_seq_enter( void );
void vmm_vm_seq_leave( void );
uint32_t vmm_vm_query_nolock( size_t addr, size_t limit, struct vmm_mbi *out );
/* write watches per 4 KiB on larger host pages (vmww.rs; VMM_VM_ON and host_page_size > 4 KiB):
 * fault returns 1 when the host page should be made writable ignoring write watches; collect is
 * NtGetWriteWatch's scan (returns the count, *scanned = bytes scanned; reset re-arms them);
 * release drops fingerprints of re-armed / freed (0) or decommitted (1: count as written) pages */
int32_t vmm_vm_ww_fault( size_t addr, size_t host_size );
size_t vmm_vm_ww_collect( size_t base, size_t size, size_t *out, size_t max, int32_t reset, size_t host_size, size_t *scanned );
void vmm_vm_ww_release( size_t base, size_t size, int32_t mark_written );
/* before mprotect_range recomputes a range's host protection: fingerprinted pages there are judged
 * (written if changed) and drop their fingerprints */
void vmm_vm_ww_settle( size_t base, size_t size, size_t host_size );
/* guard pages per 4 KiB on larger host pages (vmguard.rs): a fault in a host page holding a guard
 * page (access: 0 read, 1 write, 8 execute; in_stack: inside the current thread stack starting at
 * stack_start with `guaranteed` bytes) returns STATUS_SUCCESS (retry), STATUS_GUARD_PAGE_VIOLATION,
 * STATUS_STACK_OVERFLOW or STATUS_ACCESS_VIOLATION (not a guard fault); *limit = new StackLimit
 * (0: unchanged); the caller re-protects [*lo, *hi) */
uint32_t vmm_vm_guard_fault( size_t addr, uint32_t access, size_t host_size, int32_t in_stack, size_t stack_start, size_t guaranteed, size_t *limit, size_t *lo, size_t *hi );
/* 1 if every 4 KiB page of [base, base+size) inside a view may be read (write 0) or written by its
 * own protection (pages outside views and guard pages are left to the caller's probe) */
int32_t vmm_vm_check_access( size_t base, size_t size, int32_t write );
/* the same without the mutex, or -1: take the mutex and ask vmm_vm_check_access (patch 0275) */
int32_t vmm_vm_check_access_nolock( size_t base, size_t size, int32_t write );
/* for the emulator's code-write tracking (vmmate-x86 smc.rs, looked up with dlsym): the PROT_*
 * mask ntdll wants on the host page at host_page_addr now (what mprotect_range would apply), -1 if
 * unknown (not a view, system view, map off, change in progress); lock-free, async-signal-safe.
 * set_force_exec mirrors virtual_set_force_exec. */
int32_t vmm_vm_host_prot( size_t host_page_addr );
void vmm_vm_set_force_exec( int32_t on );
/* Wine's map_free_area from the address-space map (patch 0062, vmplace.rs; macOS): the mapped
 * address, 0 if nothing fits; views from the map, host memory from a per-process cache of host
 * regions (mach_vm_region on a miss), the fixed mapping only where both are free */
size_t vmm_vm_map_free_area( size_t base, size_t end, size_t size, int32_t top_down, int32_t prot, size_t align_mask );
/* Wine's map_reserved_area search from the address-space map (patch 0063, vmplace.rs): the address
 * inside the reserved areas (count (base, size) pairs, address order; areas NULL = the copy kept by
 * vmm_vm_reserved_push, patch arm64ec/0094) for the request, 0 if none fits; verify compares Wine's answer with it (1 = different, reported on stderr) */
struct vmm_reserved_req
{
    const uint64_t *areas;
    size_t count;
    size_t limit_low;
    size_t limit_high;
    size_t size;
    int32_t top_down;
    size_t align_mask;
    size_t host_mask;
    size_t preload_start;
    size_t preload_end;
};
size_t vmm_vm_reserved_free_area( const struct vmm_reserved_req *req );
int32_t vmm_vm_reserved_verify( const struct vmm_reserved_req *req, size_t wine );
/* MEM_RESET / MEM_RESET_UNDO (vmreset.rs, lane patch 0001): private = is_view_valloc, host_size =
 * host_page_mask + 1; reset_undo returns STATUS_SUCCESS or STATUS_CONFLICTING_ADDRESSES (data may be lost) */
void vmm_vm_reset( size_t base, size_t size, int32_t private_, size_t host_size );
uint32_t vmm_vm_reset_undo( size_t base, size_t size, int32_t private_, size_t host_size );
size_t vmm_vm_stats( uint64_t *out, size_t count );
void vmm_vm_report( void );

/* Directory change notifications for the wineserver on macOS (patch 0082, fswatch.rs): a kqueue backend
 * in place of inotify. vmm_fsw_add watches a directory object (token) through its descriptor with
 * Windows' FILE_NOTIFY_CHANGE_* filter and returns the kqueue descriptor to poll, -1 when not watched
 * (report an overflow), -2 when not watched and its reader was told within the last second (report
 * nothing: the backend's timer reports it through vmm_fsw_poll); vmm_fsw_queue is that kqueue (-1 none);
 * vmm_fsw_poll reads the pending changes and reports FILE_ACTION_* with the path below the directory
 * ('/' separated; a rename's two halves share a non-zero cookie). */
typedef void (*vmm_fsw_report_fn)( uint64_t token, uint32_t action, uint32_t cookie, const uint8_t *name, uint32_t len );
int32_t vmm_fsw_add( uint64_t token, int32_t dir_fd, uint32_t filter, int32_t subtree );
void vmm_fsw_remove( uint64_t token );
int32_t vmm_fsw_queue( void );
uint32_t vmm_fsw_poll( vmm_fsw_report_fn report );

#endif
