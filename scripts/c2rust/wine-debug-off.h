/* Replaces Wine's include/wine/debug.h for a C2Rust translation
 * (docs/designs/c2rust-pilot.md; passed with -include by scripts/c2rust/translate.py, so the real
 * header's guard is taken first and its body never seen). Every debug channel macro is a no-op:
 * Wine's ERR/WARN/FIXME/TRACE need its PE runtime (winecrt0's __wine_dbg_* and variadic inline
 * printf helpers that stable Rust cannot define), and a translated module logs nothing (a
 * deliberate difference from Wine, listed in the port notes). The debugstr helpers stay callable
 * and return an empty string, for the rare use outside a debug macro. */
#ifndef __WINE_WINE_DEBUG_H
#define __WINE_WINE_DEBUG_H

#include <stdarg.h>
#include <windef.h>
#include <winbase.h>
#include <guiddef.h>

struct __wine_debug_channel { unsigned char flags; char name[15]; };

#define WINE_DEFAULT_DEBUG_CHANNEL(ch) static struct __wine_debug_channel __wine_dbch___default __attribute__((unused))
#define WINE_DECLARE_DEBUG_CHANNEL(ch) static struct __wine_debug_channel __wine_dbch_##ch __attribute__((unused))

#define __WINE_DBG_NOP(...) do { } while (0)
#define WINE_TRACE __WINE_DBG_NOP
#define WINE_WARN __WINE_DBG_NOP
#define WINE_FIXME __WINE_DBG_NOP
#define WINE_ERR __WINE_DBG_NOP
#define WINE_MESSAGE __WINE_DBG_NOP
#define WINE_TRACE_(ch) __WINE_DBG_NOP
#define WINE_WARN_(ch) __WINE_DBG_NOP
#define WINE_FIXME_(ch) __WINE_DBG_NOP
#define WINE_ERR_(ch) __WINE_DBG_NOP
#define WINE_TRACE_ON(ch) 0
#define WINE_WARN_ON(ch) 0
#define WINE_FIXME_ON(ch) 0
#define WINE_ERR_ON(ch) 0
#define TRACE WINE_TRACE
#define WARN WINE_WARN
#define FIXME WINE_FIXME
#define ERR WINE_ERR
#define MESSAGE WINE_MESSAGE
#define TRACE_(ch) WINE_TRACE_(ch)
#define WARN_(ch) WINE_WARN_(ch)
#define FIXME_(ch) WINE_FIXME_(ch)
#define ERR_(ch) WINE_ERR_(ch)
#define TRACE_ON(ch) 0
#define WARN_ON(ch) 0
#define FIXME_ON(ch) 0
#define ERR_ON(ch) 0

static inline const char *wine_dbg_nostr(void) { return ""; }
#define wine_dbgstr_a(s) wine_dbg_nostr()
#define wine_dbgstr_an(s, n) wine_dbg_nostr()
#define wine_dbgstr_w(s) wine_dbg_nostr()
#define wine_dbgstr_wn(s, n) wine_dbg_nostr()
#define wine_dbgstr_guid(g) wine_dbg_nostr()
#define wine_dbgstr_point(p) wine_dbg_nostr()
#define wine_dbgstr_rect(r) wine_dbg_nostr()
#define wine_dbgstr_longlong(l) wine_dbg_nostr()
#define wine_dbgstr_fourcc(f) wine_dbg_nostr()
#define debugstr_a wine_dbgstr_a
#define debugstr_an wine_dbgstr_an
#define debugstr_w wine_dbgstr_w
#define debugstr_wn wine_dbgstr_wn
#define debugstr_guid wine_dbgstr_guid
#define debugstr_fourcc wine_dbgstr_fourcc
#define wine_dbg_sprintf(...) wine_dbg_nostr()

#endif /* __WINE_WINE_DEBUG_H */
