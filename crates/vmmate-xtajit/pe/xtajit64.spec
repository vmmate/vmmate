# SPDX-License-Identifier: LGPL-2.1-or-later
# Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors. Free software under the GNU Lesser General Public License
# 2.1 or (at your option) any later version; no warranty (COPYING.LIB in the engine source drop).
# xtajit64.dll exports (the ARM64EC emulator interface ntdll resolves; VMMate implementation)
@ stdcall BTCpu64FlushInstructionCache(ptr long)
@ stdcall BTCpu64IsProcessorFeaturePresent(long)
@ stdcall BTCpu64NotifyMemoryDirty(ptr long)
@ stdcall BTCpu64NotifyReadFile(ptr ptr long long long)
@ extern DispatchJump
@ extern RetToEntryThunk
@ extern ExitToX64
@ stdcall BeginSimulation()
@ stdcall FlushInstructionCacheHeavy(ptr long)
@ stdcall NotifyMapViewOfSection(ptr ptr ptr long long long)
@ stdcall NotifyMemoryAlloc(ptr long long long long long)
@ stdcall NotifyMemoryFree(ptr long long long long)
@ stdcall NotifyMemoryProtect(ptr long long long long)
@ stdcall NotifyUnmapViewOfSection(ptr long long)
@ stdcall ProcessInit()
@ stdcall ProcessTerm(ptr long long)
@ stdcall ResetToConsistentState(ptr ptr ptr)
@ stdcall ThreadInit()
@ stdcall ThreadTerm(ptr long)
@ stdcall UpdateProcessorInformation(ptr)
@ stdcall VmmateXStateFeatures()
@ stdcall VmmateX87ContextLoad(ptr)
@ stdcall VmmateX87ContextCapture(ptr)
