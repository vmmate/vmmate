/* redirect.h: included by the oracle's test front ends after the Windows headers and before Wine's sync tests,
 * so the family resolves to sx.dll (oracle/README.md): direct calls by macro, GetProcAddress lookups through
 * sx_GetProcAddress. Everything else (events, mutexes, APCs, timers, SLists, barriers) stays the host's.
 * SPDX-License-Identifier: LGPL-2.1-or-later */
#define SX_IMPORT __declspec(dllimport)
SX_IMPORT void WINAPI sx_EnterCriticalSection( CRITICAL_SECTION * );
SX_IMPORT void WINAPI sx_LeaveCriticalSection( CRITICAL_SECTION * );
SX_IMPORT BOOL WINAPI sx_TryEnterCriticalSection( CRITICAL_SECTION * );
SX_IMPORT FARPROC WINAPI sx_GetProcAddress( HMODULE, LPCSTR );
#define EnterCriticalSection sx_EnterCriticalSection
#define LeaveCriticalSection sx_LeaveCriticalSection
#define TryEnterCriticalSection sx_TryEnterCriticalSection
#define GetProcAddress sx_GetProcAddress
