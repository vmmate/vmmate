/* vmmate_vkrec.h: the C ABI of crates/vmmate-vkrec (docs/designs/vk-batch.md), linked into
 * winevulkan.dll (ARM64EC, src/pe.rs) and winevulkan.so (src/unix.rs) by the lane patch
 * winevulkan-vmmate-vkrec (glue/mkpatch.py). tests/ffi_header.rs checks it against the Rust side.
 * SPDX-License-Identifier: LGPL-2.1-or-later */
#ifndef __VMMATE_VKREC_H
#define __VMMATE_VKREC_H

/* PE side: what the recorder needs from winevulkan.dll */
struct vmmate_vkrec_host
{
    void *(*alloc)(size_t size);
    void (*free)(void *ptr);
    unsigned int (*unix_call)(unsigned int code, void *params);
    void (*log)(const char *line);
    unsigned long long (*now_ms)(void);
    unsigned long long state_offset;  /* of the vkrec field in struct VkCommandBuffer_T */
    unsigned long long pool_list_offset;  /* of command_buffers in struct vk_command_pool */
    unsigned long long pool_link_offset;  /* of pool_link in struct VkCommandBuffer_T */
    unsigned int replay_id;           /* unix_vkrec_replay */
    unsigned int unix_count;          /* unix_count */
};

/* non-zero once VMMATE_VK_BATCH turned the recorder on */
extern int vmmate_vkrec_on;
/* once, from DllMain; value is the switch's value or NULL; returns the mode (0 off, 1 count, 2 batch) */
extern int vmmate_vkrec_configure( const struct vmmate_vkrec_host *host, const char *value, int bstats );
/* every winevulkan unix call while vmmate_vkrec_on */
extern unsigned int vmmate_vkrec_call( unsigned int code, void *params );

/* unix side: unix call vkrec_replay; funcs is __wine_unix_call_funcs with count entries */
extern unsigned int vmmate_vkrec_replay( void *params, const void *funcs, unsigned int count );

#endif /* __VMMATE_VKREC_H */
