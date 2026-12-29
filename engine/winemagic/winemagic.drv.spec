# SPDX-License-Identifier: LGPL-2.1-or-later
# Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors. Free software under the GNU Lesser General Public License
# 2.1 or (at your option) any later version; no warranty (COPYING.LIB in the engine source drop).
@ cdecl magic_present_bgra(ptr ptr long long)
@ cdecl magic_gpu_attach(ptr int64 ptr int64)
@ cdecl magic_gpu_kick(int64)
@ cdecl magic_gpu_detach(int64)
@ cdecl magic_gpu_wait(int64 int64 long)
@ cdecl magic_gpu_kick_async(int64 int64)
@ cdecl magic_gpu_window_layer(ptr long)
@ cdecl magic_gpu_test_surface(long long long)
@ cdecl magic_gpu_surface_check(long long long long)
